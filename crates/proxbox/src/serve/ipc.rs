//! Messages between the front and the worker over their socketpair.
//!
//! One JSON object per line. The worker sends `FrontInit` once, then answers
//! each `WorkerRequest` with a `WorkerResponse` carrying the same `id`.
//! Requests may be answered out of order.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use proxbox_api::types::{BoxInfo, CreateRequest};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, oneshot};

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
}

/// The only actions the worker takes for the front.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerOp {
    Create { owner: String, request: CreateRequest },
    Delete { vmid: u32 },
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
    pending: Pending,
    next: Arc<AtomicU64>,
}

impl WorkerClient {
    /// Starts reading responses. Exits the process when the worker goes away,
    /// because the front cannot do anything useful without it.
    pub fn start(reader: BufReader<OwnedReadHalf>, writer: OwnedWriteHalf) -> Self {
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
        Self { writer: Arc::new(Mutex::new(writer)), pending, next: Arc::new(AtomicU64::new(1)) }
    }

    pub async fn call(&self, op: WorkerOp) -> Result<WorkerReply, WorkerError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let sent = write_line(&mut *self.writer.lock().await, &WorkerRequest { id, op }).await;
        if let Err(e) = sent {
            self.pending.lock().await.remove(&id);
            return Err(WorkerError { kind: ErrorKind::Failed, message: format!("{e:#}") });
        }
        rx.await.unwrap_or_else(|_| {
            Err(WorkerError { kind: ErrorKind::Failed, message: "worker dropped the request".into() })
        })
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
