//! The operations that stream: `exec`, `push` and `pull`.
//!
//! Each opens one WebSocket to the node, sends a JSON request, then moves
//! bytes. See `proxbox_api::types` for the messages. `run_exec`,
//! `send_file` and `receive_file` speak the protocol; the CLI commands and
//! the MCP tools supply the bytes and decide where output goes.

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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::cli::{Api, Socket, resolve_context};
use crate::digest::{self, CHUNK};
use crate::ui::{self, Counter};

/// How a command ended.
#[derive(Debug, Clone, Copy)]
pub struct Exit {
    pub code: i32,
    /// The request's timeout stopped it; `code` is then 124.
    pub timed_out: bool,
}

/// What `receive_file` got: checked against the size and SHA-256 the box
/// sent.
#[derive(Debug, Clone)]
pub struct Received {
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
}

/// Runs `request` in box `id`. Chunks from `stdin` go to the command; the
/// command's input ends when the channel closes. Each output chunk goes to
/// `output` with its stream, `STDOUT` or `STDERR`.
pub async fn run_exec(
    api: &Api,
    id: &str,
    request: &ExecRequest,
    mut stdin: mpsc::Receiver<Vec<u8>>,
    mut output: impl FnMut(u8, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<Exit> {
    let mut socket = api.websocket(&box_path(id, "exec")).await?;
    socket.send(json(request)?).await?;
    let (mut sink, mut stream) = socket.split();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            chunk = stdin.recv(), if stdin_open => match chunk {
                Some(data) => sink.send(Message::Binary(data.into())).await?,
                None => {
                    stdin_open = false;
                    sink.send(json(&StreamEvent::Eof)?).await?;
                }
            },
            message = stream.next() => match message {
                Some(Ok(Message::Binary(data))) => match data.split_first() {
                    Some((&tag, rest)) if tag == STDOUT || tag == STDERR => output(tag, rest)?,
                    _ => {}
                },
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<StreamEvent>(&text)? {
                    StreamEvent::Exit { code, timed_out } => {
                        let _ = sink.close().await;
                        return Ok(Exit { code, timed_out });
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

/// Sends `source` into box `id` as `request` describes it, and returns the
/// path the box wrote, after the box's size and SHA-256 match the request.
/// `progress` counts the bytes sent.
pub async fn send_file(
    api: &Api,
    id: &str,
    request: &PushRequest,
    mut source: impl AsyncRead + Unpin,
    progress: Option<&Counter>,
) -> anyhow::Result<String> {
    let mut socket = api.websocket(&box_path(id, "push")).await?;
    socket.send(json(request)?).await?;
    let (mut sink, stream) = socket.split();
    // The node answers early only on an error; watch for that while sending.
    let mut answer = tokio::spawn(next_event(stream));
    let mut buf = vec![0u8; CHUNK];
    let mut answered = None;
    loop {
        let n = source.read(&mut buf).await.context("cannot read the file to send")?;
        if n == 0 {
            break;
        }
        tokio::select! {
            sent = sink.send(Message::Binary(buf[..n].to_vec().into())) => if sent.is_err() { break },
            event = &mut answer => { answered = Some(event); break }
        }
        if let Some(progress) = progress {
            progress.advance(n as u64);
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
        StreamEvent::Done { path, size, sha256, .. } => {
            if size != request.size || sha256 != request.sha256 {
                bail!(
                    "the box has {size} bytes with SHA-256 {sha256}; expected {} bytes with {}",
                    request.size,
                    request.sha256
                );
            }
            Ok(path)
        }
        StreamEvent::Error { message } => bail!("{message}"),
        other => bail!("unexpected answer {other:?}"),
    }
}

/// Reads file `remote` from box `id` into `sink`. Fails past `limit` bytes
/// and when the size or SHA-256 differ from what the box sent. On failure
/// `sink` may hold part of the file. `progress` counts the bytes received.
pub async fn receive_file(
    api: &Api,
    id: &str,
    remote: &str,
    sink: &mut (impl AsyncWrite + Unpin),
    limit: Option<u64>,
    progress: Option<&Counter>,
) -> anyhow::Result<Received> {
    let mut socket = api.websocket(&box_path(id, "pull")).await?;
    socket.send(json(&PullRequest { path: remote.to_owned() })?).await?;
    let result = receive_into(&mut socket, sink, limit, progress).await;
    let _ = socket.close(None).await;
    result
}

async fn receive_into(
    socket: &mut Socket,
    sink: &mut (impl AsyncWrite + Unpin),
    limit: Option<u64>,
    progress: Option<&Counter>,
) -> anyhow::Result<Received> {
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    loop {
        match socket.next().await {
            Some(Ok(Message::Binary(data))) => {
                size += data.len() as u64;
                if let Some(limit) = limit
                    && size > limit
                {
                    bail!("the file is larger than {limit} bytes");
                }
                sink.write_all(&data).await.context("cannot write the received file")?;
                hasher.update(&data);
                if let Some(progress) = progress {
                    progress.advance(data.len() as u64);
                }
            }
            Some(Ok(Message::Text(text))) => match serde_json::from_str::<StreamEvent>(&text)? {
                StreamEvent::Done { size: sent, sha256, mode, .. } => {
                    let ours = digest::hex(&hasher.finalize());
                    if sent != size || sha256 != ours {
                        bail!("received {size} bytes with SHA-256 {ours}; the box sent {sent} bytes with {sha256}");
                    }
                    sink.flush().await?;
                    return Ok(Received { size, sha256: ours, mode });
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
    /// Everything from the command on belongs to it, so `--` is optional.
    #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// Runs a command in a box and returns its exit code. Standard input goes
/// to the command; its output comes back on the matching local stream.
pub async fn exec(context: Option<&str>, args: ExecArgs) -> anyhow::Result<i32> {
    let api = Api::new(&resolve_context(context)?)?;
    let request = ExecRequest { argv: args.command, user: args.user, timeout_secs: args.timeout };

    // A plain thread reads stdin: a blocked read there cannot keep the
    // process alive once the command has finished.
    let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>(4);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; CHUNK];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            if stdin_tx.blocking_send(buf[..n].to_vec()).is_err() {
                return;
            }
        }
    });

    let exit = run_exec(&api, &args.id, &request, stdin_rx, |tag, data| {
        if tag == STDOUT {
            write_out(&mut std::io::stdout().lock(), data)
        } else {
            write_out(&mut std::io::stderr().lock(), data)
        }
    })
    .await?;
    if exit.timed_out {
        let secs = request.timeout_secs.unwrap_or_default();
        ui::failure(&format!("the command ran longer than {secs}s and was stopped (exit 124)"));
    }
    Ok(exit.code)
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
    let file = tokio::fs::File::open(local).await.with_context(|| format!("cannot open {}", local.display()))?;
    let activity = ui::activity(format!("Pushing {} to {id}", local.display()));
    activity.track(size);
    let path = send_file(&api, id, &request, file, Some(&activity.counter())).await?;
    activity.done(&format!("Pushed {} to {id}:{path} · {}", local.display(), ui::bytes(size)));
    ui::detail("sha256", &format!("{sha256} (checked in the box)"));
    Ok(())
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
    let mut file =
        tokio::fs::File::create_new(&temp).await.with_context(|| format!("cannot create {}", temp.display()))?;
    let activity = ui::activity(format!("Pulling {id}:{remote}"));
    let counter = activity.counter();
    let result = async {
        let received = receive_file(&api, id, remote, &mut file, None, Some(&counter)).await?;
        file.set_permissions(std::fs::Permissions::from_mode(received.mode & 0o777)).await?;
        file.sync_all().await?;
        std::fs::rename(&temp, &target).with_context(|| format!("cannot replace {}", target.display()))?;
        Ok::<_, anyhow::Error>(received)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    let received = result?;
    activity.done(&format!("Pulled {id}:{remote} to {} · {}", target.display(), ui::bytes(received.size)));
    ui::detail("sha256", &format!("{} (checked here)", received.sha256));
    Ok(())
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
