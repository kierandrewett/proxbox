//! The front's half of exec, push and pull: it relays one client WebSocket
//! to the descriptors the worker uses. The front never opens anything in a
//! box itself; it only moves bytes and reports the worker's answer.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use nix::fcntl::{FcntlArg, OFlag};
use proxbox_api::types::{
    ExecRequest, JobInfo, JobRequest, JobState, PullRequest, PushRequest, STDERR, STDOUT, StreamEvent, Tty,
};
use serde::de::DeserializeOwned;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::ipc::{WorkerClient, WorkerError, WorkerOp, WorkerReply};
use super::jobs::{self, Job, Jobs};
use crate::digest::CHUNK;

/// After the command exits, output still buffered in the pipes is sent; a
/// pipe that stays quiet this long is held open by a background process and
/// is left behind.
const DRAIN_IDLE: Duration = Duration::from_millis(200);

/// Longest a terminal command's first input waits for lxc-attach to set up
/// the terminal.
const RAW_WAIT: Duration = Duration::from_secs(5);

/// The front's ends of a command's streams.
enum Ends {
    /// Three pipes: stdin to write, stdout and stderr to read.
    Pipes { stdin: OwnedFd, stdout: OwnedFd, stderr: OwnedFd },
    /// The controlling side of the command's terminal.
    Tty(Arc<AsyncFd<OwnedFd>>),
}

/// The command's descriptors for the worker, and the front's ends.
fn streams(tty: Option<&Tty>) -> Result<(Vec<OwnedFd>, Ends), String> {
    match tty {
        None => {
            let (stdin_r, stdin_w) = pipe_pair().map_err(|e| format!("cannot create pipes: {e}"))?;
            let (stdout_r, stdout_w) = pipe_pair().map_err(|e| format!("cannot create pipes: {e}"))?;
            let (stderr_r, stderr_w) = pipe_pair().map_err(|e| format!("cannot create pipes: {e}"))?;
            Ok((vec![stdin_r, stdout_w, stderr_w], Ends::Pipes { stdin: stdin_w, stdout: stdout_r, stderr: stderr_r }))
        }
        Some(tty) => {
            let size = window(tty.rows, tty.cols);
            let pty = nix::pty::openpty(Some(&size), None::<&nix::sys::termios::Termios>)
                .map_err(|e| format!("cannot open a terminal: {e}"))?;
            nix::fcntl::fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))
                .map_err(|e| format!("cannot set up the terminal: {e}"))?;
            let slave = pty.slave;
            let copies = (0..2).map(|_| slave.try_clone()).collect::<std::io::Result<Vec<_>>>();
            let mut fds = copies.map_err(|e| format!("cannot set up the terminal: {e}"))?;
            fds.insert(0, slave);
            // SAFETY: the OwnedFd is a valid descriptor that nothing else
            // replaces or closes while the AsyncFd owns it.
            let master =
                unsafe { AsyncFd::register(pty.master) }.map_err(|e| format!("cannot set up the terminal: {e}"))?;
            Ok((fds, Ends::Tty(Arc::new(master))))
        }
    }
}

pub async fn exec(worker: WorkerClient, vmid: u32, mut socket: WebSocket) {
    let request: ExecRequest = match first_request(&mut socket).await {
        Ok(request) => request,
        Err(message) => return finish(socket, StreamEvent::Error { message }).await,
    };
    let (theirs, ours) = match streams(request.tty.as_ref()) {
        Ok(streams) => streams,
        Err(message) => return finish(socket, error(&message)).await,
    };
    let op = WorkerOp::Exec { vmid, request };
    let fds: Vec<_> = theirs.iter().map(AsFd::as_fd).collect();
    let call = match worker.begin(op, &fds).await {
        Ok(call) => call,
        Err(e) => return finish(socket, error(&e.message)).await,
    };
    // The worker has its own copies; keeping ours would hold the streams
    // open after the command ends.
    drop(fds);
    drop(theirs);
    let call_id = call.id;

    let (mut sink, stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Message>(16);
    let mut writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sink.send(message).await.is_err() {
                return;
            }
        }
        let _ = sink.close().await;
    });
    let (exited_tx, exited_rx) = watch::channel(false);
    let (outputs, mut input): (Vec<JoinHandle<()>>, JoinHandle<()>) = match ours {
        Ends::Pipes { stdin, stdout, stderr } => (
            vec![
                tokio::spawn(pump(stdout, STDOUT, tx.clone(), exited_rx.clone())),
                tokio::spawn(pump(stderr, STDERR, tx.clone(), exited_rx)),
            ],
            tokio::spawn(forward_stdin(stream, stdin)),
        ),
        Ends::Tty(master) => (
            vec![tokio::spawn(pump_tty(master.clone(), tx.clone(), exited_rx))],
            tokio::spawn(forward_tty(stream, master)),
        ),
    };

    let reply = call.reply();
    tokio::pin!(reply);
    let mut writer_done = false;
    let replied = tokio::select! {
        result = &mut reply => Some(result),
        _ = &mut input => None,
        _ = &mut writer => { writer_done = true; None }
    };
    let result = match replied {
        Some(result) => result,
        None => {
            // The client went away: stop the command, then wait for the worker.
            let _ = worker.call(WorkerOp::Cancel { id: call_id }).await;
            reply.await
        }
    };
    input.abort();
    let _ = exited_tx.send(true);
    for output in outputs {
        let _ = output.await;
    }
    let event = match result {
        Ok(WorkerReply::Exited { code, timed_out, .. }) => StreamEvent::Exit { code, timed_out },
        Ok(other) => error(&format!("unexpected worker reply {other:?}")),
        Err(e) => error(&e.message),
    };
    let _ = tx.send(text(&event)).await;
    drop(tx);
    if !writer_done {
        let _ = writer.await;
    }
}

pub async fn push(worker: WorkerClient, vmid: u32, mut socket: WebSocket) {
    let request: PushRequest = match first_request(&mut socket).await {
        Ok(request) => request,
        Err(message) => return finish(socket, StreamEvent::Error { message }).await,
    };
    let Ok((ours, theirs)) = socket_pair() else {
        return finish(socket, error("cannot create a socket for the file")).await;
    };
    let call = match worker.begin(WorkerOp::Push { vmid, request }, &[theirs.as_fd()]).await {
        Ok(call) => call,
        Err(e) => return finish(socket, error(&e.message)).await,
    };
    drop(theirs);
    let mut ours = ours;
    let reply = call.reply();
    tokio::pin!(reply);
    // Copy until the client says the file is complete or leaves, or the
    // worker answers first, which only happens on an error.
    let early = loop {
        tokio::select! {
            result = &mut reply => break Some(result),
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(data))) => {
                    if ours.write_all(&data).await.is_err() {
                        // The worker stopped reading; its answer says why.
                        break None;
                    }
                }
                Some(Ok(Message::Text(t))) if is_eof(&t) => break None,
                Some(Ok(Message::Close(_)) | Err(_)) | None => break None,
                Some(Ok(_)) => {}
            }
        }
    };
    // End of input for the worker. A short file fails its size check.
    let _ = ours.shutdown().await;
    drop(ours);
    let result = match early {
        Some(result) => result,
        None => reply.await,
    };
    finish(socket, transfer_event(result)).await;
}

pub async fn pull(worker: WorkerClient, vmid: u32, mut socket: WebSocket) {
    let request: PullRequest = match first_request(&mut socket).await {
        Ok(request) => request,
        Err(message) => return finish(socket, StreamEvent::Error { message }).await,
    };
    let Ok((ours, theirs)) = socket_pair() else {
        return finish(socket, error("cannot create a socket for the file")).await;
    };
    let call = match worker.begin(WorkerOp::Pull { vmid, request }, &[theirs.as_fd()]).await {
        Ok(call) => call,
        Err(e) => return finish(socket, error(&e.message)).await,
    };
    drop(theirs);
    let mut ours = ours;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match ours.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if socket.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
            // The client left. Closing our end makes the worker stop.
            drop(ours);
            let _ = call.reply().await;
            return;
        }
    }
    drop(ours);
    finish(socket, transfer_event(call.reply().await)).await;
}

/// Why `start_job` did not start a job.
pub enum StartJobError {
    /// The owner already has `jobs::PER_OWNER` running jobs on this node.
    Full(String),
    Failed(String),
}

/// Starts `request` as a background job in box `vmid` and returns at once.
/// The command's output goes into the job, where `jobs` keeps it for
/// readers; the job ends when the worker reports the command's end. The
/// caller has refused `tty`.
pub async fn start_job(
    worker: WorkerClient,
    jobs: Arc<Jobs>,
    vmid: u32,
    box_id: String,
    owner: String,
    request: JobRequest,
) -> Result<JobInfo, StartJobError> {
    // Before the command starts: a refused command must not run at all.
    jobs.make_room(&owner).map_err(StartJobError::Full)?;
    let (theirs, ours) = streams(None).map_err(StartJobError::Failed)?;
    let Ends::Pipes { stdin, stdout, stderr } = ours else { unreachable!("streams(None) makes pipes") };
    let argv = request.exec.argv.clone();
    let fds: Vec<_> = theirs.iter().map(AsFd::as_fd).collect();
    let call = worker
        .begin(WorkerOp::Exec { vmid, request: request.exec }, &fds)
        .await
        .map_err(|e| StartJobError::Failed(e.message))?;
    drop(fds);
    drop(theirs);
    let info = JobInfo {
        id: crate::digest::random_hex(6),
        box_id,
        owner,
        argv,
        state: JobState::Running,
        exit_code: None,
        error: None,
        started: jobs::unix_now(),
        ended: None,
    };
    let job = Job::new(info.clone(), call.id);
    // Another start may have taken the last slot since make_room; then this
    // command is stopped at once.
    if let Err(e) = jobs.add(job.clone()) {
        let _ = worker.call(WorkerOp::Cancel { id: call.id }).await;
        let _ = call.reply().await;
        return Err(StartJobError::Full(e));
    }
    tokio::spawn(async move {
        // Standard input gets the request's text, then ends.
        let input = request.stdin.unwrap_or_default();
        tokio::spawn(async move {
            if let Ok(mut pipe) = pipe::Sender::from_owned_fd(stdin) {
                let _ = pipe.write_all(input.as_bytes()).await;
            }
        });
        let (exited_tx, exited_rx) = watch::channel(false);
        let outputs = [
            tokio::spawn(collect(stdout, true, job.clone(), exited_rx.clone())),
            tokio::spawn(collect(stderr, false, job.clone(), exited_rx)),
        ];
        let result = call.reply().await;
        let _ = exited_tx.send(true);
        for output in outputs {
            let _ = output.await;
        }
        match result {
            // The worker says whether the kill stopped the command, so a
            // command that ends on its own while a kill is on its way still
            // reads as exited.
            Ok(WorkerReply::Exited { code, timed_out, cancelled }) => {
                let state = if cancelled {
                    JobState::Killed
                } else if timed_out {
                    JobState::TimedOut
                } else {
                    JobState::Exited
                };
                job.finish(state, Some(code), None);
            }
            Ok(other) => job.finish(JobState::Failed, None, Some(format!("unexpected worker reply {other:?}"))),
            Err(e) => job.finish(JobState::Failed, None, Some(e.message)),
        }
    });
    Ok(info)
}

/// Reads one output pipe of a job into it, as `pump` does for a WebSocket.
async fn collect(fd: OwnedFd, stdout: bool, job: Arc<Job>, mut exited: watch::Receiver<bool>) {
    let Ok(mut pipe) = pipe::Receiver::from_owned_fd(fd) else { return };
    let mut buf = vec![0u8; CHUNK];
    let mut draining = false;
    loop {
        let read = if draining {
            match tokio::time::timeout(DRAIN_IDLE, pipe.read(&mut buf)).await {
                Ok(read) => read,
                Err(_) => return,
            }
        } else {
            tokio::select! {
                read = pipe.read(&mut buf) => read,
                _ = exited.changed() => { draining = true; continue }
            }
        };
        match read {
            Ok(0) | Err(_) => return,
            Ok(n) => job.output(stdout, &buf[..n]),
        }
    }
}

/// Reads output from one pipe and sends it tagged with its stream.
async fn pump(fd: OwnedFd, tag: u8, tx: mpsc::Sender<Message>, mut exited: watch::Receiver<bool>) {
    let Ok(mut pipe) = pipe::Receiver::from_owned_fd(fd) else { return };
    let mut buf = vec![0u8; CHUNK];
    let mut draining = false;
    loop {
        let read = if draining {
            match tokio::time::timeout(DRAIN_IDLE, pipe.read(&mut buf)).await {
                Ok(read) => read,
                Err(_) => return,
            }
        } else {
            tokio::select! {
                read = pipe.read(&mut buf) => read,
                _ = exited.changed() => { draining = true; continue }
            }
        };
        let n = match read {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if tx.send(tagged(tag, &buf[..n])).await.is_err() {
            return;
        }
    }
}

/// Writes client input to the command until the client leaves. Returns
/// when the connection ends.
async fn forward_stdin(mut stream: SplitStream<WebSocket>, stdin: OwnedFd) {
    let mut stdin = pipe::Sender::from_owned_fd(stdin).ok();
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(data) => {
                if let Some(pipe) = stdin.as_mut()
                    && pipe.write_all(&data).await.is_err()
                {
                    // The command closed its input; drop the rest.
                    stdin = None;
                }
            }
            Message::Text(t) if is_eof(&t) => stdin = None,
            Message::Close(_) => return,
            _ => {}
        }
    }
}

/// Reads the terminal and sends it as standard output. Ends when the
/// terminal closes (read fails with EIO once the command and lxc-attach
/// are gone), or after the command exits and the terminal stays quiet.
async fn pump_tty(master: Arc<AsyncFd<OwnedFd>>, tx: mpsc::Sender<Message>, mut exited: watch::Receiver<bool>) {
    let mut buf = vec![0u8; CHUNK];
    let mut draining = false;
    loop {
        let ready = if draining {
            match tokio::time::timeout(DRAIN_IDLE, master.readable()).await {
                Ok(ready) => ready,
                Err(_) => return,
            }
        } else {
            tokio::select! {
                ready = master.readable() => ready,
                _ = exited.changed() => { draining = true; continue }
            }
        };
        let Ok(mut guard) = ready else { return };
        match guard.try_io(|fd| nix::unistd::read(fd.get_ref(), &mut buf).map_err(std::io::Error::from)) {
            Ok(Ok(0) | Err(_)) => return,
            Ok(Ok(n)) => {
                if tx.send(tagged(STDOUT, &buf[..n])).await.is_err() {
                    return;
                }
            }
            Err(_would_block) => {}
        }
    }
}

/// Writes client input to the terminal and applies window size changes,
/// until the client leaves. End of input means nothing on a terminal: the
/// user types Ctrl-D for that.
async fn forward_tty(mut stream: SplitStream<WebSocket>, master: Arc<AsyncFd<OwnedFd>>) {
    let mut ready = false;
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Binary(data) => {
                if !ready {
                    wait_for_raw(&master).await;
                    ready = true;
                }
                if write_all(&master, &data).await.is_err() {
                    return;
                }
            }
            Message::Text(t) => {
                if let Ok(StreamEvent::Resize { rows, cols }) = serde_json::from_str(&t)
                    && rows > 0
                    && cols > 0
                {
                    let size = window(rows, cols);
                    // SAFETY: TIOCSWINSZ reads one winsize from a valid pointer.
                    unsafe { libc::ioctl(master.get_ref().as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
                }
            }
            Message::Close(_) => return,
            _ => {}
        }
    }
}

/// Waits until lxc-attach has put the terminal in raw mode, at most
/// `RAW_WAIT`. Input written before then was lost (seen on Proxmox VE 9.3),
/// so keys typed while the command starts would not reach it.
async fn wait_for_raw(master: &AsyncFd<OwnedFd>) {
    let deadline = tokio::time::Instant::now() + RAW_WAIT;
    while tokio::time::Instant::now() < deadline {
        // SAFETY: termios is plain data; tcgetattr fills it in. On Linux the
        // master reports the settings of the terminal pair.
        let mut settings: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr writes one termios to a valid pointer.
        let ok = unsafe { libc::tcgetattr(master.get_ref().as_raw_fd(), &raw mut settings) } == 0;
        if !ok || settings.c_lflag & libc::ICANON == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn write_all(fd: &AsyncFd<OwnedFd>, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let mut guard = fd.writable().await?;
        match guard.try_io(|fd| nix::unistd::write(fd.get_ref(), data).map_err(std::io::Error::from)) {
            Ok(Ok(n)) => data = &data[n..],
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => {}
        }
    }
    Ok(())
}

fn window(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// One output message: the stream tag, then the bytes.
fn tagged(tag: u8, data: &[u8]) -> Message {
    let mut message = Vec::with_capacity(data.len() + 1);
    message.push(tag);
    message.extend_from_slice(data);
    Message::Binary(message.into())
}

/// The JSON request every stream starts with.
async fn first_request<T: DeserializeOwned>(socket: &mut WebSocket) -> Result<T, String> {
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(&t).map_err(|e| format!("bad request: {e}")),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(_)) => return Err("the first message must be the JSON request".into()),
            Some(Err(_)) | None => return Err("the connection closed before the request".into()),
        }
    }
}

async fn finish(mut socket: WebSocket, event: StreamEvent) {
    let _ = socket.send(text(&event)).await;
    let _ = socket.send(Message::Close(None)).await;
}

fn transfer_event(result: Result<WorkerReply, WorkerError>) -> StreamEvent {
    match result {
        Ok(WorkerReply::Transferred { path, size, sha256, mode, file_size }) => {
            StreamEvent::Done { path, size, sha256, mode, file_size }
        }
        Ok(other) => error(&format!("unexpected worker reply {other:?}")),
        Err(e) => error(&e.message),
    }
}

fn is_eof(text: &str) -> bool {
    serde_json::from_str::<StreamEvent>(text).is_ok_and(|e| e == StreamEvent::Eof)
}

fn text(event: &StreamEvent) -> Message {
    Message::Text(serde_json::to_string(event).expect("events always serialise").into())
}

fn error(message: &str) -> StreamEvent {
    StreamEvent::Error { message: message.to_owned() }
}

fn pipe_pair() -> nix::Result<(OwnedFd, OwnedFd)> {
    nix::unistd::pipe2(OFlag::O_CLOEXEC)
}

/// A connected socket pair: ours as a Tokio stream, theirs blocking for the
/// worker's file thread.
fn socket_pair() -> std::io::Result<(tokio::net::UnixStream, std::os::unix::net::UnixStream)> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    Ok((tokio::net::UnixStream::from_std(ours)?, theirs))
}
