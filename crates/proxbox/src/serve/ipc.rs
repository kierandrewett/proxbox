//! Messages between the front and the worker over their socketpair.
//!
//! One JSON object per line. The worker sends `FrontInit` once, then answers
//! each `WorkerRequest` with a `WorkerResponse` carrying the same `id`.
//! Requests may be answered out of order. Streaming requests also carry
//! file descriptors, sent ahead of them through `fdpass`.

use std::collections::HashMap;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use proxbox_api::types::{
    BoxInfo, CloneRequest, CreateRequest, ExecRequest, NodeStatus, PullRequest, PushRequest, ResizeRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};

use super::cluster::Member;
use super::fdpass::FdSender;
use crate::settings::Settings;

/// Everything the front needs, sent by the worker before the first request.
/// The front cannot read these files itself: it runs as an unprivileged user.
#[derive(Serialize, Deserialize)]
pub struct FrontInit {
    pub node: String,
    pub settings: Settings,
    pub tls_cert_pem: String,
    pub tls_key_pem: String,
    /// Fingerprint of the certificate the local Proxmox API serves.
    pub pve_fingerprint: String,
    /// The node certificate the cluster CA signed, and its key. The front
    /// presents it when it forwards a request to another node.
    pub peer_cert_pem: String,
    pub peer_key_pem: String,
}

/// The only actions the worker takes for the front.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerOp {
    Create {
        owner: String,
        request: CreateRequest,
    },
    Delete {
        vmid: u32,
    },
    /// Runs a command in the box. Descriptors: the command's stdin, stdout
    /// and stderr. Answered when the command ends.
    Exec {
        vmid: u32,
        request: ExecRequest,
    },
    /// Writes a file into the box from the one descriptor, a socket the
    /// front writes the file into and then shuts down.
    Push {
        vmid: u32,
        request: PushRequest,
    },
    /// Reads a file from the box into the one descriptor, a socket.
    Pull {
        vmid: u32,
        request: PullRequest,
    },
    /// Stops the exec started by request `id`, because its client left.
    Cancel {
        id: u64,
    },
    /// The cluster's nodes, their addresses and certificate fingerprints.
    Members,
    /// The online node with the most free memory, for a new box.
    Place,
    /// Every node with its CPU and memory use.
    Nodes,
    /// Pulls an image into the image storage, ahead of a create, so the
    /// front can report that step. `None` is the default image.
    Image {
        image: Option<String>,
    },
    /// Changes a box's CPU cores and memory and grows its disk.
    Resize {
        vmid: u32,
        request: ResizeRequest,
    },
    /// A new box for `owner` with a copy of box `vmid`'s disk.
    Clone {
        owner: String,
        vmid: u32,
        request: CloneRequest,
    },
    Snapshot {
        vmid: u32,
        action: SnapshotAction,
    },
}

/// What to do with a box's snapshots.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum SnapshotAction {
    Create {
        name: String,
        description: String,
    },
    /// Puts the box back to the snapshot and starts it again.
    Rollback {
        name: String,
    },
    Delete {
        name: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerRequest {
    pub id: u64,
    pub op: WorkerOp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerReply {
    Created(BoxInfo),
    Deleted,
    Exited {
        code: i32,
        timed_out: bool,
        /// A `Cancel` stopped the command, not its own exit or the timeout.
        #[serde(default)]
        cancelled: bool,
    },
    Transferred {
        path: String,
        size: u64,
        sha256: String,
        mode: u32,
        #[serde(default)]
        file_size: Option<u64>,
    },
    Cancelled,
    Members(Vec<Member>),
    Placed {
        node: String,
    },
    Nodes(Vec<NodeStatus>),
    /// An action finished that returns nothing.
    Done,
}

/// Why a worker request failed. `kind` lets the front choose an HTTP status.
#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerError {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Invalid,
    NotFound,
    /// The disks on the box storage would add up to more than it holds.
    NoSpace,
    /// The request clashes with one in progress, such as a create retried
    /// before the first attempt finished.
    Conflict,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WorkerResponse {
    pub id: u64,
    pub result: Result<WorkerReply, WorkerError>,
}

/// Writes one message as a JSON line.
pub async fn write_line<T: Serialize>(writer: &mut OwnedWriteHalf, message: &T) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    writer.write_all(&line).await.context("socket to the other half of proxbox serve closed")?;
    Ok(())
}

/// Reads one JSON line. `None` at end of stream.
pub async fn read_line<T: for<'de> Deserialize<'de>>(
    reader: &mut BufReader<OwnedReadHalf>,
) -> anyhow::Result<Option<T>> {
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&line).context("bad message on the worker socket")?))
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<WorkerReply, WorkerError>>>>>;

/// The front's handle on the worker.
#[derive(Clone)]
pub struct WorkerClient {
    writer: Arc<Mutex<OwnedWriteHalf>>,
    fds: Arc<FdSender>,
    pending: Pending,
    next: Arc<AtomicU64>,
}

/// A request on its way. `id` names it in a later `WorkerOp::Cancel`.
pub struct Call {
    pub id: u64,
    rx: oneshot::Receiver<Result<WorkerReply, WorkerError>>,
}

impl Call {
    pub async fn reply(self) -> Result<WorkerReply, WorkerError> {
        self.rx.await.unwrap_or_else(|_| {
            Err(WorkerError { kind: ErrorKind::Failed, message: "worker dropped the request".into() })
        })
    }
}

impl WorkerClient {
    /// Starts reading responses. Exits the process when the worker goes away,
    /// because the front cannot do anything useful without it.
    pub fn start(reader: BufReader<OwnedReadHalf>, writer: OwnedWriteHalf, fds: FdSender) -> Self {
        let pending: Pending = Arc::default();
        let reader_pending = pending.clone();
        tokio::spawn(async move {
            let mut reader = reader;
            loop {
                match read_line::<WorkerResponse>(&mut reader).await {
                    Ok(Some(response)) => {
                        if let Some(tx) = reader_pending.lock().await.remove(&response.id) {
                            let _ = tx.send(response.result);
                        }
                    }
                    Ok(None) => {
                        eprintln!("[front] worker closed the socket; exiting");
                        std::process::exit(1);
                    }
                    Err(e) => {
                        eprintln!("[front] {e:#}; exiting");
                        std::process::exit(1);
                    }
                }
            }
        });
        Self { writer: Arc::new(Mutex::new(writer)), fds: Arc::new(fds), pending, next: Arc::new(AtomicU64::new(1)) }
    }

    pub async fn call(&self, op: WorkerOp) -> Result<WorkerReply, WorkerError> {
        self.begin(op, &[]).await?.reply().await
    }

    /// Sends a request with its descriptors and returns without waiting for
    /// the answer. The worker holds its own copies of `fds` once this returns.
    pub async fn begin(&self, op: WorkerOp, fds: &[BorrowedFd<'_>]) -> Result<Call, WorkerError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let sent = async {
            if !fds.is_empty() {
                self.fds.send(id, fds).await?;
            }
            write_line(&mut *self.writer.lock().await, &WorkerRequest { id, op }).await
        };
        if let Err(e) = sent.await {
            self.pending.lock().await.remove(&id);
            return Err(WorkerError { kind: ErrorKind::Failed, message: format!("{e:#}") });
        }
        Ok(Call { id, rx })
    }
}

/// Splits a connected socket into a buffered reader and a writer.
pub fn split(stream: UnixStream) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let (read, write) = stream.into_split();
    (BufReader::new(read), write)
}

/// Shorthand for building errors on the worker side.
pub fn err(kind: ErrorKind, message: impl Into<String>) -> WorkerError {
    WorkerError { kind, message: message.into() }
}

impl From<anyhow::Error> for WorkerError {
    fn from(e: anyhow::Error) -> Self {
        Self { kind: ErrorKind::Failed, message: format!("{e:#}") }
    }
}

impl From<proxbox_api::pve::PveError> for WorkerError {
    fn from(e: proxbox_api::pve::PveError) -> Self {
        Self { kind: ErrorKind::Failed, message: e.to_string() }
    }
}
