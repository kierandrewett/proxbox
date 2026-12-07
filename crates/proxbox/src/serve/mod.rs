//! `proxbox serve`: the node service.
//!
//! The process systemd starts runs as root and becomes the worker. It reads
//! the files only root may read, then starts the front as the unprivileged
//! `proxbox` user with one end of a socketpair on file descriptor 3. The
//! front faces the network; the worker holds the service token and does the
//! privileged work. This mirrors the `pveproxy`/`pvedaemon` split.

pub mod front;
pub mod ipc;
pub mod worker;

use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use proxbox_api::pve::Pve;
use proxbox_api::tls;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;

use crate::paths;
use crate::settings::Settings;
use ipc::{FrontInit, WorkerResponse};

/// File descriptor the front finds its end of the socketpair on.
pub const FRONT_FD: i32 = 3;

pub async fn run() -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("proxbox serve must run as root; it is started by proxbox.service");
    }
    if !Path::new(paths::PVE_LOCAL).exists() {
        bail!("{} is missing; proxbox serve runs only on a Proxmox VE node", paths::PVE_LOCAL);
    }
    let node = node_name()?;
    let token = wait_for_token().await?;
    let settings = Settings::load()?;

    let (cert_path, key_path) = if Path::new(paths::PVEPROXY_CERT).exists() {
        (paths::PVEPROXY_CERT, paths::PVEPROXY_KEY)
    } else {
        (paths::PVE_CERT, paths::PVE_KEY)
    };
    let tls_cert_pem = std::fs::read_to_string(cert_path).with_context(|| format!("cannot read {cert_path}"))?;
    let tls_key_pem = std::fs::read_to_string(key_path).with_context(|| format!("cannot read {key_path}"))?;
    // pveproxy serves the same certificate, so its fingerprint pins the local API.
    let pve_fingerprint = leaf_fingerprint(&tls_cert_pem).with_context(|| format!("no certificate in {cert_path}"))?;

    let pve = Pve::connect(paths::PVE_API, &pve_fingerprint, format!("PVEAPIToken={token}"))?;
    let worker = Arc::new(worker::Worker::new(pve, node.clone(), settings.clone()));

    let (ours, theirs) = std::os::unix::net::UnixStream::pair().context("cannot create the worker socketpair")?;
    let mut front = spawn_front(&theirs)?;
    drop(theirs);
    ours.set_nonblocking(true)?;
    let (mut reader, mut writer) = ipc::split(UnixStream::from_std(ours)?);

    let init = FrontInit { node: node.clone(), settings, tls_cert_pem, tls_key_pem, pve_fingerprint };
    ipc::write_line(&mut writer, &init).await?;
    let writer = Arc::new(Mutex::new(writer));
    eprintln!("[serve] node {node}: worker ready");

    let mut term = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            request = ipc::read_line::<ipc::WorkerRequest>(&mut reader) => {
                let Some(request) = request? else {
                    bail!("the front closed its socket");
                };
                let worker = worker.clone();
                let writer = writer.clone();
                tokio::spawn(async move {
                    let result = worker.handle(request.op).await;
                    let response = WorkerResponse { id: request.id, result };
                    if let Err(e) = ipc::write_line(&mut *writer.lock().await, &response).await {
                        eprintln!("[worker] cannot answer request {}: {e:#}", request.id);
                    }
                });
            }
            status = front.wait() => {
                bail!("the front exited: {}", status?);
            }
            _ = term.recv() => {
                eprintln!("[serve] stopping");
                let _ = front.start_kill();
                return Ok(());
            }
        }
    }
}

/// Starts `proxbox __front` as the service user with `socket` on fd 3.
fn spawn_front(socket: &std::os::unix::net::UnixStream) -> anyhow::Result<tokio::process::Child> {
    let user = nix::unistd::User::from_name(paths::SERVICE_USER)
        .context("cannot look up the proxbox system user")?
        .with_context(|| format!("system user {} is missing; reinstall the proxbox package", paths::SERVICE_USER))?;
    let fd = socket.as_raw_fd();
    let mut command = tokio::process::Command::new("/proc/self/exe");
    command.arg("__front").uid(user.uid.as_raw()).gid(user.gid.as_raw()).kill_on_drop(true);
    // SAFETY: the closure runs between fork and exec and calls only
    // async-signal-safe functions (dup2, fcntl).
    unsafe {
        command.pre_exec(move || {
            if fd == FRONT_FD {
                // dup2 onto itself keeps close-on-exec set; clear it instead.
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(fd, FRONT_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("cannot start the front process")
}

/// The local node name, from the `/etc/pve/local` link.
fn node_name() -> anyhow::Result<String> {
    let target = std::fs::read_link(paths::PVE_LOCAL).with_context(|| format!("cannot read {}", paths::PVE_LOCAL))?;
    let name = target.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    name.with_context(|| format!("{} points to {}, not a node directory", paths::PVE_LOCAL, target.display()))
}

/// Waits until `proxbox init` has written the service token. In a cluster,
/// nodes installed before `init` ran pick the token up here.
async fn wait_for_token() -> anyhow::Result<String> {
    let mut told = false;
    loop {
        match std::fs::read_to_string(paths::SERVICE_TOKEN) {
            Ok(token) => return Ok(token.trim().to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !told {
                    eprintln!("[serve] waiting for the service token; run `proxbox init` on any node");
                    told = true;
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", paths::SERVICE_TOKEN)),
        }
    }
}

/// Fingerprint of the first certificate in a PEM bundle.
pub fn leaf_fingerprint(pem: &str) -> Option<String> {
    let first = CertificateDer::pem_slice_iter(pem.as_bytes()).next()?.ok()?;
    Some(tls::fingerprint(first.as_ref()))
}
