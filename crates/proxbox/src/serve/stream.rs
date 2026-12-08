//! The front's half of exec, push and pull: it relays one client WebSocket
//! to the descriptors the worker uses. The front never opens anything in a
//! box itself; it only moves bytes and reports the worker's answer.

use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use nix::fcntl::OFlag;
use proxbox_api::types::{ExecRequest, PullRequest, PushRequest, STDERR, STDOUT, StreamEvent};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{mpsc, watch};

use super::ipc::{WorkerClient, WorkerError, WorkerOp, WorkerReply};
use crate::digest::CHUNK;

/// After the command exits, output still buffered in the pipes is sent; a
/// pipe that stays quiet this long is held open by a background process and
/// is left behind.
const DRAIN_IDLE: Duration = Duration::from_millis(200);

pub async fn exec(worker: WorkerClient, vmid: u32, mut socket: WebSocket) {
    let request: ExecRequest = match first_request(&mut socket).await {
        Ok(request) => request,
        Err(message) => return finish(socket, StreamEvent::Error { message }).await,
    };
    let pipes = (|| Ok::<_, nix::Error>((pipe_pair()?, pipe_pair()?, pipe_pair()?)))();
    let Ok(((stdin_r, stdin_w), (stdout_r, stdout_w), (stderr_r, stderr_w))) = pipes else {
        return finish(socket, error("cannot create pipes for the command")).await;
    };
    let op = WorkerOp::Exec { vmid, request };
    let call = match worker.begin(op, &[stdin_r.as_fd(), stdout_w.as_fd(), stderr_w.as_fd()]).await {
        Ok(call) => call,
        Err(e) => return finish(socket, error(&e.message)).await,
    };
    // The worker has its own copies; keeping ours would hold the pipes open.
    drop((stdin_r, stdout_w, stderr_w));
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
    let stdout = tokio::spawn(pump(stdout_r, STDOUT, tx.clone(), exited_rx.clone()));
    let stderr = tokio::spawn(pump(stderr_r, STDERR, tx.clone(), exited_rx));
    let mut input = tokio::spawn(forward_stdin(stream, stdin_w));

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
    let _ = stdout.await;
    let _ = stderr.await;
    let event = match result {
        Ok(WorkerReply::Exited { code, timed_out }) => StreamEvent::Exit { code, timed_out },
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
        let mut message = Vec::with_capacity(n + 1);
        message.push(tag);
        message.extend_from_slice(&buf[..n]);
        if tx.send(Message::Binary(message.into())).await.is_err() {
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
        Ok(WorkerReply::Transferred { path, size, sha256, mode }) => StreamEvent::Done { path, size, sha256, mode },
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
