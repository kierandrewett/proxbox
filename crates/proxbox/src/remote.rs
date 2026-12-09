//! The operations that stream: `exec`, `push` and `pull`.
//!
//! Each opens one WebSocket to the node, sends a JSON request, then moves
//! bytes. See `proxbox_api::types` for the messages. `run_exec`,
//! `send_file` and `receive_file` speak the protocol; the CLI commands and
//! the MCP tools supply the bytes and decide where output goes.

use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use nix::sys::termios::{self, SetArg, Termios};
use proxbox_api::pve::segment;
use proxbox_api::types::{
    Archive, BOXES_SINCE, ExecRequest, FILES_SINCE, JobRequest, JobState, PullRequest, PushRequest, STDERR, STDOUT,
    StreamEvent, TTY_SINCE, Tty,
};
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
/// sent. `file_size` is the whole file's size for a range.
#[derive(Debug, Clone)]
pub struct Received {
    pub size: u64,
    pub sha256: String,
    pub mode: u32,
    pub file_size: Option<u64>,
}

/// What the client sends a running command.
pub enum Input {
    /// Bytes for its standard input.
    Data(Vec<u8>),
    /// The terminal window has this many rows and columns now.
    Resize { rows: u16, cols: u16 },
}

/// Runs `request` in box `id`. Input from `input` goes to the command; its
/// standard input ends when the channel closes. Each output chunk goes to
/// `output` with its stream, `STDOUT` or `STDERR`.
pub async fn run_exec(
    api: &Api,
    id: &str,
    request: &ExecRequest,
    mut input: mpsc::Receiver<Input>,
    mut output: impl FnMut(u8, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<Exit> {
    let mut socket = api.websocket(&box_path(id, "exec")).await?;
    socket.send(json(request)?).await?;
    let (mut sink, mut stream) = socket.split();
    let mut input_open = true;
    loop {
        tokio::select! {
            next = input.recv(), if input_open => match next {
                Some(Input::Data(data)) => sink.send(Message::Binary(data.into())).await?,
                Some(Input::Resize { rows, cols }) => sink.send(json(&StreamEvent::Resize { rows, cols })?).await?,
                None => {
                    input_open = false;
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

/// What the box reports after a push: where the file is, and for a part
/// of an upload, how large the file is so far.
#[derive(Debug, Clone)]
pub struct Sent {
    pub path: String,
    pub file_size: Option<u64>,
}

/// Sends `source` into box `id` as `request` describes it, after which the
/// box's size and SHA-256 match the request. `progress` counts the bytes
/// sent.
pub async fn send_file(
    api: &Api,
    id: &str,
    request: &PushRequest,
    mut source: impl AsyncRead + Unpin,
    progress: Option<&Counter>,
) -> anyhow::Result<Sent> {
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
        StreamEvent::Done { path, size, sha256, file_size, .. } => {
            if size != request.size || !sha256.eq_ignore_ascii_case(&request.sha256) {
                bail!(
                    "the box has {size} bytes with SHA-256 {sha256}; expected {} bytes with {}",
                    request.size,
                    request.sha256
                );
            }
            Ok(Sent { path, file_size })
        }
        StreamEvent::Error { message } => bail!("{message}"),
        other => bail!("unexpected answer {other:?}"),
    }
}

/// Reads what `request` names from box `id` into `sink`: a file, a range of
/// it, or a directory as an archive. Fails past `limit` bytes and when the
/// size or SHA-256 differ from what the box sent. On failure `sink` may
/// hold part of it. `progress` counts the bytes received.
pub async fn receive_file(
    api: &Api,
    id: &str,
    request: &PullRequest,
    sink: &mut (impl AsyncWrite + Unpin),
    limit: Option<u64>,
    progress: Option<&Counter>,
) -> anyhow::Result<Received> {
    let mut socket = api.websocket(&box_path(id, "pull")).await?;
    socket.send(json(request)?).await?;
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
                StreamEvent::Done { size: sent, sha256, mode, file_size, .. } => {
                    let ours = digest::hex(&hasher.finalize());
                    if sent != size || sha256 != ours {
                        bail!("received {size} bytes with SHA-256 {ours}; the box sent {sent} bytes with {sha256}");
                    }
                    sink.flush().await?;
                    return Ok(Received { size, sha256: ours, mode, file_size });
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
    /// User name or uid in the box. Default: the box's user, root unless
    /// the box was made with --user.
    #[arg(long)]
    user: Option<String>,
    /// Kill the command after this many seconds and exit with 124.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
    /// Run the command on a terminal in the box, for shells and full-screen
    /// programs. Needs a terminal here.
    #[arg(short = 't', long)]
    tty: bool,
    /// Accepted for `docker exec -i` habits: standard input always goes to
    /// the command.
    #[arg(short = 'i', long)]
    interactive: bool,
    /// Working directory in the box.
    #[arg(short = 'w', long, value_name = "DIR")]
    cwd: Option<String>,
    /// Environment variable for the command, as NAME=VALUE. Repeat for more.
    #[arg(short = 'e', long = "env", value_name = "NAME=VALUE", value_parser = crate::cli::parse_label)]
    env: Vec<(String, String)>,
    /// Start the command as a background job and print its ID. Read its
    /// output with `proxbox logs`; it keeps running when this returns.
    #[arg(short = 'd', long, conflicts_with = "tty")]
    detach: bool,
    /// The command and its arguments, run directly (not through a shell).
    /// Everything from the command on belongs to it, so `--` is optional.
    #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// Starts the user's login shell: bash when the image has it, else sh.
const LOGIN_SHELL: &str = "if command -v bash >/dev/null 2>&1; then exec bash -l; fi; exec sh -l";

/// `proxbox shell`: a login shell on a terminal in the box.
pub async fn shell(context: Option<&str>, id: String, user: Option<String>) -> anyhow::Result<i32> {
    let command = ["sh", "-c", LOGIN_SHELL].map(str::to_owned).into();
    let args = ExecArgs {
        id,
        user,
        timeout: None,
        tty: true,
        interactive: true,
        cwd: None,
        env: Vec::new(),
        detach: false,
        command,
    };
    exec(context, args).await
}

/// Runs a command in a box and returns its exit code. Standard input goes
/// to the command; its output comes back on the matching local stream, or
/// all on standard output with a terminal. With `--detach` it starts a job
/// instead and returns at once.
pub async fn exec(context: Option<&str>, args: ExecArgs) -> anyhow::Result<i32> {
    let _ = args.interactive;
    let api = Api::new(&resolve_context(context)?)?;
    if args.cwd.is_some() || !args.env.is_empty() || args.detach {
        require_node(&api, BOXES_SINCE, "--cwd, --env and --detach").await?;
    }
    let tty = if args.tty { Some(terminal(&api).await?) } else { None };
    let request = ExecRequest {
        argv: args.command,
        user: args.user,
        timeout_secs: args.timeout,
        tty: tty.clone(),
        cwd: args.cwd,
        env: args.env.into_iter().collect(),
    };
    if args.detach {
        let job = api.start_job(&args.id, &JobRequest { exec: request, stdin: None }).await?;
        ui::success(&format!("Started job {} in {}", job.id, args.id));
        ui::next(&format!("proxbox logs -f {} {}", args.id, job.id));
        if !ui::stdout_is_terminal() {
            ui::data(&job.id);
        }
        return Ok(0);
    }

    // A plain thread reads stdin: a blocked read there cannot keep the
    // process alive once the command has finished.
    let (input_tx, input_rx) = mpsc::channel::<Input>(4);
    let stdin_tx = input_tx.clone();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = vec![0u8; CHUNK];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            if stdin_tx.blocking_send(Input::Data(buf[..n].to_vec())).is_err() {
                return;
            }
        }
    });
    // Keys go to the box as typed, Ctrl-C included, until this is dropped.
    let raw = match tty {
        Some(_) => {
            tokio::spawn(follow_window(input_tx));
            Some(RawMode::enter()?)
        }
        None => {
            drop(input_tx);
            None
        }
    };

    let exit = run_exec(&api, &args.id, &request, input_rx, |tag, data| {
        if tag == STDOUT {
            write_out(&mut std::io::stdout().lock(), data)
        } else {
            write_out(&mut std::io::stderr().lock(), data)
        }
    })
    .await;
    drop(raw);
    let exit = exit?;
    if exit.timed_out {
        let secs = request.timeout_secs.unwrap_or_default();
        ui::failure(&format!("the command ran longer than {secs}s and was stopped (exit 124)"));
    }
    Ok(exit.code)
}

/// This terminal's size and type for `exec -t`, after checking that there
/// is a terminal and that the node can run a command on one.
async fn terminal(api: &Api) -> anyhow::Result<Tty> {
    if !std::io::stdin().is_terminal() {
        bail!("-t needs a terminal on standard input; leave it out to pipe input in");
    }
    require_node(api, TTY_SINCE, "-t").await?;
    let (rows, cols) = window_size().unwrap_or((24, 80));
    let term = std::env::var("TERM").ok().filter(|t| !t.is_empty()).unwrap_or_else(|| "xterm-256color".to_owned());
    Ok(Tty { rows, cols, term })
}

/// Fails unless the node runs proxbox `since` or later; `feature` names
/// what needs it. Older nodes ignore request fields they do not know, so
/// a request that relies on one must not reach them.
pub async fn require_node(api: &Api, since: (u32, u32), feature: &str) -> anyhow::Result<()> {
    let version = node_version(api).await?;
    if !at_least(&version, since) {
        bail!("the node runs proxbox {version}; {feature} needs {}.{} or later there", since.0, since.1);
    }
    Ok(())
}

/// True when the node runs proxbox `since` or later.
pub async fn node_since(api: &Api, since: (u32, u32)) -> anyhow::Result<bool> {
    Ok(at_least(&node_version(api).await?, since))
}

async fn node_version(api: &Api) -> anyhow::Result<String> {
    let node: serde_json::Value = api.get("/api/v1/version").await?;
    Ok(node.get("version").and_then(serde_json::Value::as_str).unwrap_or("0.0.0").to_owned())
}

fn at_least(version: &str, since: (u32, u32)) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= since
}

/// Rows and columns of the terminal on stdout or stdin.
fn window_size() -> Option<(u16, u16)> {
    [libc::STDOUT_FILENO, libc::STDIN_FILENO].into_iter().find_map(|fd| {
        // SAFETY: winsize is plain data; TIOCGWINSZ fills it in.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ writes one winsize to a valid pointer.
        let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) } == 0;
        (ok && size.ws_row > 0 && size.ws_col > 0).then_some((size.ws_row, size.ws_col))
    })
}

/// Sends the window size to the box each time this terminal is resized.
async fn follow_window(input: mpsc::Sender<Input>) {
    let Ok(mut changes) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()) else {
        return;
    };
    while changes.recv().await.is_some() {
        if let Some((rows, cols)) = window_size()
            && input.send(Input::Resize { rows, cols }).await.is_err()
        {
            return;
        }
    }
}

/// This terminal in raw mode; dropping it restores the old settings.
struct RawMode(Termios);

impl RawMode {
    fn enter() -> anyhow::Result<Self> {
        let saved = termios::tcgetattr(std::io::stdin()).context("cannot read the terminal settings")?;
        let mut raw = saved.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(std::io::stdin(), SetArg::TCSANOW, &raw).context("cannot set up the terminal")?;
        Ok(Self(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(std::io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

#[derive(Debug, clap::Args)]
pub struct PushArgs {
    /// Box ID or name.
    id: String,
    /// Local file; with -r a directory, with --extract an archive.
    local: PathBuf,
    /// Absolute path in the box, or an existing directory there.
    remote: String,
    /// Copy a directory. It lands in REMOTE under its own name, as with
    /// `scp -r`.
    #[arg(short = 'r', long)]
    recursive: bool,
    /// Unpack a local .tar, .tar.gz or .tar.xz file into the directory
    /// REMOTE.
    #[arg(long, conflicts_with = "recursive")]
    extract: bool,
    /// User name or uid in the box that writes and owns the files.
    /// Default: root.
    #[arg(long)]
    user: Option<String>,
    /// Create missing directories on the way to REMOTE.
    #[arg(short = 'p', long)]
    parents: bool,
    /// Permission bits of the file in the box, in octal, such as 755.
    /// Default: those of the local file.
    #[arg(long, value_parser = parse_mode)]
    mode: Option<u32>,
}

#[derive(Debug, clap::Args)]
pub struct PullArgs {
    /// Box ID or name.
    id: String,
    /// Absolute path of a file in the box; with -r a directory.
    remote: String,
    /// Local path, or an existing local directory.
    local: PathBuf,
    /// Copy a directory, as with `scp -r`: into LOCAL under its own name
    /// when LOCAL is an existing directory, else as LOCAL.
    #[arg(short = 'r', long)]
    recursive: bool,
    /// User name or uid in the box that reads the files. Default: root.
    #[arg(long)]
    user: Option<String>,
}

/// Octal permission bits such as `644` or `0755`.
pub fn parse_mode(text: &str) -> Result<u32, String> {
    u32::from_str_radix(text, 8)
        .ok()
        .filter(|m| *m <= 0o777)
        .ok_or_else(|| format!("{text:?} is not octal permission bits such as 644"))
}

/// Copies a local file, a directory or the contents of an archive into a
/// box. The node writes to a hidden file and moves it into place only after
/// its size and SHA-256 match.
pub async fn push(context: Option<&str>, args: PushArgs) -> anyhow::Result<()> {
    let PushArgs { id, local, remote, recursive, extract, user, parents, mode } = args;
    let meta = std::fs::metadata(&local).with_context(|| format!("cannot read {}", local.display()))?;
    let name = local_name(&local)?;
    let api = Api::new(&resolve_context(context)?)?;
    if user.is_some() || parents || recursive || extract {
        require_node(&api, FILES_SINCE, "--user, -p, -r and --extract").await?;
    }
    // A directory travels as a .tar.gz made here first, so its size and
    // checksum are known before it is sent.
    let packed = if recursive {
        if !meta.is_dir() {
            bail!("{} is not a directory", local.display());
        }
        let temp = TempFile::new("push");
        let (dir, out, inner) = (local.clone(), temp.0.clone(), name.clone());
        tokio::task::spawn_blocking(move || pack_dir(&dir, &inner, &out)).await??;
        Some(temp)
    } else {
        if meta.is_dir() {
            bail!("{} is a directory; copy it with -r", local.display());
        }
        if !meta.is_file() {
            bail!("{} is not a regular file", local.display());
        }
        None
    };
    let source = packed.as_ref().map_or(local.clone(), |t| t.0.clone());
    let archive = match (recursive, extract) {
        (true, _) => Some(Archive::TarGz),
        (false, true) => Some(
            Archive::from_name(&name)
                .with_context(|| format!("--extract needs a .tar, .tar.gz or .tar.xz file, not {name}"))?,
        ),
        (false, false) => None,
    };
    let hashed = source.clone();
    let (size, sha256) = tokio::task::spawn_blocking(move || hash_file(&hashed)).await??;
    let request = PushRequest {
        path: remote,
        name,
        mode: mode.unwrap_or(meta.permissions().mode() & 0o777),
        size,
        sha256: sha256.clone(),
        user,
        parents,
        part: None,
        extract: archive,
    };
    let file = tokio::fs::File::open(&source).await.with_context(|| format!("cannot open {}", source.display()))?;
    let activity = ui::activity(format!("Pushing {} to {id}", local.display()));
    activity.track(size);
    let path = send_file(&api, &id, &request, file, Some(&activity.counter())).await?.path;
    let what = if archive.is_some() { format!("unpacked into {id}:{path}") } else { format!("to {id}:{path}") };
    activity.done(&format!("Pushed {} {what} · {}", local.display(), ui::bytes(size)));
    ui::detail("sha256", &format!("{sha256} (checked in the box)"));
    Ok(())
}

/// Copies a regular file, or with -r a directory, out of a box. A file
/// appears only after its SHA-256 matches; a directory is unpacked only
/// after the archive's does.
pub async fn pull(context: Option<&str>, args: PullArgs) -> anyhow::Result<()> {
    let PullArgs { id, remote, local, recursive, user } = args;
    let api = Api::new(&resolve_context(context)?)?;
    if user.is_some() || recursive {
        require_node(&api, FILES_SINCE, "--user and -r").await?;
    }
    let base = remote.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty() && *n != "." && *n != "..");
    let target: PathBuf = if local.is_dir() {
        local.join(base.with_context(|| format!("{remote} names no file; give a local name"))?)
    } else {
        local.clone()
    };
    let request =
        PullRequest { path: remote.clone(), user, archive: recursive.then_some(Archive::TarGz), ..Default::default() };
    let temp = if recursive {
        TempFile::new("pull")
    } else {
        let dir = match target.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
            _ => PathBuf::from("."),
        };
        let file_name =
            target.file_name().and_then(|n| n.to_str()).context("the local file name is not valid UTF-8")?;
        TempFile(dir.join(format!(".{file_name}.proxbox-{}", digest::random_hex(4))))
    };
    let mut file =
        tokio::fs::File::create_new(&temp.0).await.with_context(|| format!("cannot create {}", temp.0.display()))?;
    let activity = ui::activity(format!("Pulling {id}:{remote}"));
    let counter = activity.counter();
    let received = receive_file(&api, &id, &request, &mut file, None, Some(&counter)).await?;
    file.sync_all().await?;
    drop(file);
    if recursive {
        let (archive, dir) = (temp.0.clone(), target.clone());
        tokio::task::spawn_blocking(move || unpack_here(&archive, &dir)).await??;
    } else {
        std::fs::set_permissions(&temp.0, std::fs::Permissions::from_mode(received.mode & 0o777))?;
        std::fs::rename(&temp.0, &target).with_context(|| format!("cannot replace {}", target.display()))?;
    }
    activity.done(&format!("Pulled {id}:{remote} to {} · {}", target.display(), ui::bytes(received.size)));
    ui::detail("sha256", &format!("{} (checked here)", received.sha256));
    Ok(())
}

/// A local file removed when dropped, unless it was renamed away first.
struct TempFile(PathBuf);

impl TempFile {
    fn new(what: &str) -> Self {
        Self(std::env::temp_dir().join(format!("proxbox-{what}-{}", digest::random_hex(6))))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The last component of a local path, as UTF-8.
fn local_name(path: &Path) -> anyhow::Result<String> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .with_context(|| format!("{} has no UTF-8 file name", path.display()))
}

/// Writes directory `dir` as a .tar.gz to `out`, its entries under `name/`.
/// Symbolic links go in as links.
fn pack_dir(dir: &Path, name: &str, out: &Path) -> anyhow::Result<()> {
    let file = std::fs::File::create_new(out).with_context(|| format!("cannot create {}", out.display()))?;
    let gz = flate2::write::GzEncoder::new(std::io::BufWriter::new(file), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.follow_symlinks(false);
    tar.append_dir_all(name, dir).with_context(|| format!("cannot read {}", dir.display()))?;
    tar.into_inner()?.finish()?.flush()?;
    Ok(())
}

/// Unpacks the .tar.gz `archive` into `dir`, made first if missing. Files
/// get the box's permission bits and belong to the local user.
fn unpack_here(archive: &Path, dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(true);
    tar.set_overwrite(true);
    tar.unpack(dir).with_context(|| format!("cannot unpack into {}", dir.display()))
}

/// `proxbox jobs BOX`: the background jobs in a box.
pub async fn jobs(context: Option<&str>, id: &str, json: bool) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    require_node(&api, BOXES_SINCE, "jobs").await?;
    let jobs = api.jobs(id).await?;
    if json {
        ui::data(&serde_json::to_string_pretty(&jobs)?);
        return Ok(());
    }
    if jobs.is_empty() {
        ui::hint(&format!("No jobs in {id}."));
        ui::next(&format!("proxbox exec -d {id} make"));
        return Ok(());
    }
    let rows: Vec<Vec<ui::Cell>> = jobs
        .iter()
        .map(|j| {
            let (text, tone) = match (j.state, j.exit_code) {
                (JobState::Running, _) => ("● running".to_owned(), ui::Tone::Good),
                (JobState::Exited, Some(0)) => ("exited 0".to_owned(), ui::Tone::Dim),
                (JobState::Exited, code) => (format!("exited {}", code.unwrap_or(-1)), ui::Tone::Warn),
                (state, _) => (format!("{state:?}").to_lowercase(), ui::Tone::Bad),
            };
            vec![
                ui::Cell::new(&j.id, ui::Tone::Accent),
                ui::Cell::new(text, tone),
                ui::Cell::new(j.argv.join(" "), ui::Tone::Plain),
            ]
        })
        .collect();
    ui::table(&["JOB", "STATE", "COMMAND"], &rows);
    Ok(())
}

/// `proxbox logs BOX JOB`: the output a job kept, on the matching local
/// streams. With `follow`, keeps reading until the job ends, then exits
/// with its exit code.
pub async fn logs(context: Option<&str>, id: &str, job: &str, follow: bool) -> anyhow::Result<i32> {
    let api = Api::new(&resolve_context(context)?)?;
    require_node(&api, BOXES_SINCE, "logs").await?;
    let (mut stdout, mut stderr) = (0, 0);
    loop {
        let out = api.job(id, job, stdout, stderr, if follow { 25 } else { 0 }).await?;
        if out.stdout_offset > stdout || out.stderr_offset > stderr {
            ui::warning("older output was dropped; the node keeps the last 8 MiB of each stream");
        }
        write_out(&mut std::io::stdout().lock(), out.stdout.as_bytes())?;
        write_out(&mut std::io::stderr().lock(), out.stderr.as_bytes())?;
        (stdout, stderr) = (out.stdout_next, out.stderr_next);
        let more = out.stdout_next > out.stdout_offset || out.stderr_next > out.stderr_offset;
        if out.job.state != JobState::Running && !more {
            return Ok(out.job.exit_code.unwrap_or(255));
        }
        if !follow && !more {
            return Ok(0);
        }
    }
}

/// `proxbox kill BOX JOB`: stops a job's command.
pub async fn kill(context: Option<&str>, id: &str, job: &str) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    require_node(&api, BOXES_SINCE, "kill").await?;
    let mut info = api.kill_job(id, job).await?;
    // The command gets SIGTERM, then SIGKILL 2 seconds later; wait for the
    // end, reading past any output.
    let past = 1 << 62;
    for _ in 0..3 {
        if info.state != JobState::Running {
            break;
        }
        info = api.job(id, job, past, past, 5).await?.job;
    }
    let state = format!("{:?}", info.state).to_lowercase();
    ui::success(&format!("Stopped job {} in {id} ({state})", info.id));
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
