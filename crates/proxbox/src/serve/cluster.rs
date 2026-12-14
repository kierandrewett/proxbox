//! What the worker knows about the cluster: its members and their
//! certificates, the cluster-wide create lock, and create reservations.
//! Everything here reads or writes files under `/etc/pve` that only root
//! may read, so it runs in the worker.

use std::collections::HashMap;
use std::fs::{File, FileTimes};
use std::io::ErrorKind as IoKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::leaf_fingerprint;
use crate::paths;

/// One cluster node, as the front needs it to forward a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    /// The node's cluster address. `None` on a node that is in no cluster.
    pub address: Option<String>,
    pub online: bool,
    /// Fingerprints of the node's certificates: the one the cluster CA
    /// signed, which it presents to other nodes, and the custom one it may
    /// serve instead.
    pub fingerprints: Vec<String>,
}

/// The cluster's nodes from the cluster filesystem. A node that is in no
/// cluster lists only itself.
pub fn members(local: &str) -> anyhow::Result<Vec<Member>> {
    #[derive(Deserialize)]
    struct Members {
        #[serde(default)]
        nodelist: HashMap<String, HashMap<String, Value>>,
    }
    let text =
        std::fs::read_to_string(paths::PVE_MEMBERS).with_context(|| format!("cannot read {}", paths::PVE_MEMBERS))?;
    let parsed: Members =
        serde_json::from_str(&text).with_context(|| format!("{} is not valid", paths::PVE_MEMBERS))?;
    let mut nodes: Vec<(String, Option<String>, bool)> = parsed
        .nodelist
        .into_iter()
        .map(|(name, entry)| {
            let address = entry.get("ip").and_then(Value::as_str).map(str::to_owned);
            let online = entry.get("online").is_some_and(|v| v.as_u64() == Some(1) || v.as_bool() == Some(true));
            (name, address, online)
        })
        .collect();
    if nodes.is_empty() {
        nodes.push((local.to_owned(), None, true));
    }
    nodes.sort();
    Ok(nodes
        .into_iter()
        .filter(|(name, ..)| valid_node_name(name))
        .map(|(name, address, online)| {
            let fingerprints = ["pve-ssl.pem", "pveproxy-ssl.pem"]
                .iter()
                .filter_map(|file| std::fs::read_to_string(Path::new(paths::PVE_NODES).join(&name).join(file)).ok())
                .filter_map(|pem| leaf_fingerprint(&pem))
                .collect();
            Member { name, address, online, fingerprints }
        })
        .collect())
}

/// The cluster-wide lock every create takes while it reserves a VMID.
/// Proxmox's own `cfs_lock` works the same way: `mkdir` in
/// the lock directory is atomic across the cluster, and touching an
/// existing lock with time 0 asks the cluster filesystem to drop it once it
/// has known the lock for 120 seconds (checked on Proxmox VE 9.3: dropped
/// after 123 seconds of asking). A live holder could lose it the same way,
/// so the work under it stops after `HOLD`.
pub struct CreateLock(PathBuf);

impl CreateLock {
    const NAME: &str = "proxbox-create";
    const WAIT: Duration = Duration::from_secs(15);
    /// The longest the lock is held, as cfs_lock allows its holders.
    pub const HOLD: Duration = Duration::from_secs(60);

    pub async fn acquire() -> anyhow::Result<Self> {
        tokio::task::spawn_blocking(Self::acquire_blocking).await.context("the lock task failed")?
    }

    fn acquire_blocking() -> anyhow::Result<Self> {
        let path = Path::new(paths::CLUSTER_LOCKS).join(Self::NAME);
        // Proxmox creates the directory; make sure, as cfs_lock does.
        let _ = std::fs::create_dir(paths::CLUSTER_LOCKS);
        let deadline = Instant::now() + Self::WAIT;
        loop {
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == IoKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("cannot create {}", path.display())),
            }
            if Instant::now() >= deadline {
                bail!("another create held the cluster lock for over {} seconds; retry", Self::WAIT.as_secs());
            }
            if let Ok(dir) = File::open(&path) {
                let epoch = FileTimes::new().set_accessed(UNIX_EPOCH).set_modified(UNIX_EPOCH);
                let _ = dir.set_times(epoch);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

impl Drop for CreateLock {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir(&self.0) {
            eprintln!("[create] cannot release {}: {e}", self.0.display());
        }
    }
}

/// A box being created: written under the create lock before the container
/// exists, removed once the create ends. Creates on every node skip its VMID
/// and count its disk on `storage` until the volume exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    pub vmid: u32,
    pub owner: String,
    pub request_id: String,
    /// Storage and size of the box's root disk. Reservations from nodes
    /// before 0.9 have neither and count as no disk.
    #[serde(default)]
    pub storage: String,
    #[serde(default)]
    pub disk_gb: u32,
    pub node: String,
    /// Unix time after which the reservation no longer counts, in case the
    /// node making the box stopped before removing it.
    pub until: i64,
}

/// How long a reservation counts: longer than a create can take.
pub const RESERVATION_SECS: i64 = 15 * 60;

/// Reservations that still count. Removes expired and unreadable ones.
pub fn reservations(now: i64) -> anyhow::Result<Vec<Reservation>> {
    let entries = match std::fs::read_dir(paths::RESERVATIONS) {
        Ok(entries) => entries,
        Err(e) if e.kind() == IoKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", paths::RESERVATIONS)),
    };
    let mut live = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let parsed = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Reservation>(&bytes).ok());
        match parsed {
            Some(r) if r.until > now => live.push(r),
            _ => {
                eprintln!("[create] dropping stale reservation {}", path.display());
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(live)
}

pub fn reserve(reservation: &Reservation) -> anyhow::Result<()> {
    match std::fs::create_dir(paths::RESERVATIONS) {
        Ok(()) => {}
        Err(e) if e.kind() == IoKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("cannot create {}", paths::RESERVATIONS)),
    }
    let path = reservation_path(reservation.vmid);
    std::fs::write(&path, serde_json::to_vec(reservation)?).with_context(|| format!("cannot write {}", path.display()))
}

pub fn release(vmid: u32) {
    let path = reservation_path(vmid);
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != IoKind::NotFound
    {
        eprintln!("[create] cannot remove {}: {e}", path.display());
    }
}

fn reservation_path(vmid: u32) -> PathBuf {
    Path::new(paths::RESERVATIONS).join(format!("{vmid}.json"))
}

/// A Proxmox node name: a host name label. Names reach paths and URLs.
pub fn valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
