//! The client commands that stream: `exec`, `push` and `pull`.
//!
//! Each opens one WebSocket to the node, sends a JSON request, then moves
//! bytes. See `proxbox_api::types` for the messages.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use proxbox_api::pve::segment;
use proxbox_api::types::{ExecRequest, PullRequest, PushRequest, STDERR, STDOUT, StreamEvent};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

use crate::cli::{Api, Socket, resolve_context};
use crate::digest::{self, CHUNK};

#[derive(Debug, clap::Args)]
pub struct ExecArgs {
    /// Box ID or name.
    id: String,
    /// User name or uid in the box. Default: root.
    #[arg(long)]
    user: Option<String>,
    /// Kill the command after this many seconds and exit with 124.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
    /// The command and its arguments, run directly (not through a shell).
    #[arg(last = true, required = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// Runs a command in a box and returns its exit code. Standard input goes
/// to the command; its output comes back on the matching local stream.
pub async fn exec(context: Option<&str>, args: ExecArgs) -> anyhow::Result<i32> {
    let api = Api::new(&resolve_context(context)?)?;
    let mut socket = api.websocket(&box_path(&args.id, "exec")).await?;
    let request = ExecRequest { argv: args.command, user: args.user, timeout_secs: args.timeout };
    socket.send(json(&request)?).await?;
    let (mut sink, mut stream) = socket.split();

    // A plain thread reads stdin: a blocked read there cannot keep the
    // process alive once the command has finished.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::channel::<Option<Vec<u8>>>(4);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; CHUNK];
        loop {
            let chunk = match stdin.read(&mut buf) {
                Ok(0) | Err(_) => None,
                Ok(n) => Some(buf[..n].to_vec()),
            };
            let last = chunk.is_none();
            if stdin_tx.blocking_send(chunk).is_err() || last {
                return;
            }
        }
    });

    let mut stdin_open = true;
    loop {
        tokio::select! {
            chunk = stdin_rx.recv(), if stdin_open => match chunk {
                Some(Some(data)) => sink.send(Message::Binary(data.into())).await?,
                _ => {
                    stdin_open = false;
                    sink.send(json(&StreamEvent::Eof)?).await?;
                }
            },
            message = stream.next() => match message {
                Some(Ok(Message::Binary(data))) => match data.split_first() {
                    Some((&STDOUT, rest)) => write_out(&mut std::io::stdout().lock(), rest)?,
                    Some((&STDERR, rest)) => write_out(&mut std::io::stderr().lock(), rest)?,
                    _ => {}
                },
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<StreamEvent>(&text)? {
                    StreamEvent::Exit { code, timed_out } => {
                        if timed_out {
                            let secs = request.timeout_secs.unwrap_or_default();
                            eprintln!("proxbox: the command ran longer than {secs}s and was stopped");
                        }
                        let _ = sink.close().await;
                        return Ok(code);
                    }
                    StreamEvent::Error { message } => bail!("{message}"),
                    _ => {}
                },
                Some(Ok(Message::Close(_))) | None => bail!("the node closed the connection before the command ended"),
                Some(Err(e)) => return Err(e).context("connection to the node failed"),
                Some(Ok(_)) => {}
            }
        }
    }
}

/// Copies a local file into a box. `remote` is an absolute path, or an
/// existing directory to put the file in under its own name.
pub async fn push(context: Option<&str>, id: &str, local: &Path, remote: &str) -> anyhow::Result<()> {
    let meta = std::fs::metadata(local).with_context(|| format!("cannot read {}", local.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", local.display());
    }
    let name = local.file_name().and_then(|n| n.to_str()).context("the local file name is not valid UTF-8")?;
    let path = local.to_owned();
    let (size, sha256) = tokio::task::spawn_blocking(move || hash_file(&path)).await??;
    let request = PushRequest {
        path: remote.to_owned(),
        name: name.to_owned(),
        mode: meta.permissions().mode() & 0o777,
        size,
        sha256: sha256.clone(),
    };

    let api = Api::new(&resolve_context(context)?)?;
    let mut socket = api.websocket(&box_path(id, "push")).await?;
    socket.send(json(&request)?).await?;
    let (mut sink, stream) = socket.split();
    // The node answers early only on an error; watch for that while sending.
    let mut answer = tokio::spawn(next_event(stream));
    let mut file = tokio::fs::File::open(local).await.with_context(|| format!("cannot open {}", local.display()))?;
    let mut buf = vec![0u8; CHUNK];
    let mut answered = None;
    loop {
        let n = file.read(&mut buf).await.with_context(|| format!("cannot read {}", local.display()))?;
        if n == 0 {
            break;
        }
        tokio::select! {
            sent = sink.send(Message::Binary(buf[..n].to_vec().into())) => if sent.is_err() { break },
            event = &mut answer => { answered = Some(event); break }
        }
    }
    let event = match answered {
        Some(event) => event??,
        None => {
            let _ = sink.send(json(&StreamEvent::Eof)?).await;
            answer.await??
        }
    };
    let _ = sink.close().await;
    match event {
        StreamEvent::Done { path, size: got, sha256: got_sha, .. } => {
            if got != size || got_sha != sha256 {
                bail!("the box has {got} bytes with SHA-256 {got_sha}; expected {size} bytes with {sha256}");
            }
            eprintln!("Pushed {} to {id}:{path} ({size} bytes, SHA-256 {sha256}).", local.display());
            Ok(())
        }
        StreamEvent::Error { message } => bail!("{message}"),
        other => bail!("unexpected answer {other:?}"),
    }
}

/// Copies a regular file out of a box. `local` may be an existing
/// directory; the file then keeps its name. The file appears only after its
/// SHA-256 matches.
pub async fn pull(context: Option<&str>, id: &str, remote: &str, local: &Path) -> anyhow::Result<()> {
    let target: PathBuf = if local.is_dir() {
        let name = remote.rsplit('/').next().filter(|n| !n.is_empty() && *n != "." && *n != "..");
        local.join(name.with_context(|| format!("{remote} names no file"))?)
    } else {
        local.to_owned()
    };
    let dir = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
        _ => PathBuf::from("."),
    };
    let file_name = target.file_name().and_then(|n| n.to_str()).context("the local file name is not valid UTF-8")?;
    let temp = dir.join(format!(".{file_name}.proxbox-{}", digest::random_hex(4)));

    let api = Api::new(&resolve_context(context)?)?;
    let mut socket = api.websocket(&box_path(id, "pull")).await?;
    socket.send(json(&PullRequest { path: remote.to_owned() })?).await?;
    let result = receive_file(&mut socket, &temp, &target).await;
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    let _ = socket.close(None).await;
    let (size, sha256) = result?;
    eprintln!("Pulled {id}:{remote} to {} ({size} bytes, SHA-256 {sha256}).", target.display());
    Ok(())
}

async fn receive_file(socket: &mut Socket, temp: &Path, target: &Path) -> anyhow::Result<(u64, String)> {
    let mut file =
        tokio::fs::File::create_new(temp).await.with_context(|| format!("cannot create {}", temp.display()))?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    loop {
        match socket.next().await {
            Some(Ok(Message::Binary(data))) => {
                file.write_all(&data).await.with_context(|| format!("cannot write {}", temp.display()))?;
                hasher.update(&data);
                size += data.len() as u64;
            }
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<StreamEvent>(&text)? {
                StreamEvent::Done { size: sent, sha256, mode, .. } => {
                    let ours = digest::hex(&hasher.finalize());
                    if sent != size || sha256 != ours {
                        bail!("received {size} bytes with SHA-256 {ours}; the box sent {sent} bytes with {sha256}");
                    }
                    file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777)).await?;
                    file.sync_all().await?;
                    drop(file);
                    std::fs::rename(temp, target).with_context(|| format!("cannot replace {}", target.display()))?;
                    return Ok((size, ours));
                }
                StreamEvent::Error { message } => bail!("{message}"),
                _ => {}
            },
            Some(Ok(Message::Close(_))) | None => bail!("the node closed the connection before the file was complete"),
            Some(Err(e)) => return Err(e).context("connection to the node failed"),
            Some(Ok(_)) => {}
        }
    }
}

/// The first text event from the node.
async fn next_event(mut stream: SplitStream<Socket>) -> anyhow::Result<StreamEvent> {
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
            Some(Ok(Message::Close(_))) | None => bail!("the node closed the connection without an answer"),
            Some(Err(e)) => return Err(e).context("connection to the node failed"),
            Some(Ok(_)) => {}
        }
    }
}

fn hash_file(path: &Path) -> anyhow::Result<(u64, String)> {
    let mut file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    digest::copy_sha256(&mut file, &mut std::io::sink()).with_context(|| format!("cannot read {}", path.display()))
}

fn write_out(out: &mut impl Write, data: &[u8]) -> anyhow::Result<()> {
    out.write_all(data)?;
    out.flush()?;
    Ok(())
}

fn box_path(id: &str, action: &str) -> String {
    format!("/api/v1/boxes/{}/{action}", segment(id))
}

fn json(value: &impl Serialize) -> anyhow::Result<Message> {
    Ok(Message::Text(serde_json::to_string(value)?.into()))
}
