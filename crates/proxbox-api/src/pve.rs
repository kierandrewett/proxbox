//! A small Proxmox VE API client.
//!
//! It covers only the calls proxbox makes. Every call carries one
//! `Authorization` header: either the proxbox service token, or a client's own
//! token passed through so Proxmox checks that client's permissions.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::{Client, Method};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::tls;

#[derive(Debug, thiserror::Error)]
pub enum PveError {
    #[error("could not reach the Proxmox API: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Proxmox API returned {status} for {path}: {message}")]
    Status { status: u16, path: String, message: String },
    #[error("Proxmox API returned an unexpected body for {path}: {source}")]
    Decode { path: String, source: serde_json::Error },
    #[error("Proxmox task failed: {exit}{log}")]
    Task { exit: String, log: String },
    #[error("Proxmox task {upid} did not finish in {secs} seconds")]
    TaskTimeout { upid: String, secs: u64 },
}

impl PveError {
    /// HTTP status from Proxmox, if the request reached it.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Proxmox answered and surely did nothing: a failed task, or a 4xx
    /// answer. A 5xx answer leaves the outcome open: it can come from a
    /// proxy while the request still runs behind it.
    pub fn refused(&self) -> bool {
        matches!(self, Self::Task { .. }) || self.status().is_some_and(|s| (400..500).contains(&s))
    }
}

#[derive(Clone)]
pub struct Pve {
    http: Client,
    base: String,
    auth: String,
}

/// One entry of `GET /cluster/resources`.
#[derive(Debug, Clone, Deserialize)]
pub struct Resource {
    #[serde(rename = "type")]
    pub kind: String,
    pub vmid: Option<u32>,
    pub node: Option<String>,
    pub name: Option<String>,
    pub status: Option<String>,
    pub pool: Option<String>,
    pub tags: Option<String>,
    pub maxmem: Option<u64>,
    pub mem: Option<u64>,
    /// CPU threads (nodes) or cores (guests).
    pub maxcpu: Option<f64>,
    /// Share of `maxcpu` in use, 0 to 1.
    pub cpu: Option<f64>,
}

impl Resource {
    /// True when the resource is a container in the proxbox pool.
    pub fn in_pool(&self) -> bool {
        self.kind == "lxc" && self.pool.as_deref() == Some(crate::types::POOL)
    }

    /// True when the resource is a container in the proxbox pool with the
    /// proxbox tag.
    pub fn is_box(&self) -> bool {
        self.in_pool()
            && self.tags.as_deref().is_some_and(|tags| tags.split([';', ',', ' ']).any(|t| t == crate::types::TAG))
    }
}

impl Pve {
    /// A client for the Proxmox API at `base` (for example
    /// `https://127.0.0.1:8006`) that trusts only the certificate with the
    /// given fingerprint.
    pub fn connect(base: &str, fingerprint: &str, authorization: String) -> Result<Self, PveError> {
        let config = tls::pinned_config(fingerprint).map_err(|e| PveError::Status {
            status: 0,
            path: String::new(),
            message: format!("TLS setup failed: {e}"),
        })?;
        let http = Client::builder()
            .use_preconfigured_tls(config)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self { http, base: base.trim_end_matches('/').to_owned(), auth: authorization })
    }

    /// The same connection with another `Authorization` header.
    pub fn with_authorization(&self, authorization: String) -> Self {
        Self { http: self.http.clone(), base: self.base.clone(), auth: authorization }
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T, PveError> {
        self.send(Method::GET, path, query, None).await
    }

    pub async fn post<T: DeserializeOwned>(&self, path: &str, form: &[(&str, String)]) -> Result<T, PveError> {
        self.send(Method::POST, path, &[], Some(form)).await
    }

    pub async fn put<T: DeserializeOwned>(&self, path: &str, form: &[(&str, String)]) -> Result<T, PveError> {
        self.send(Method::PUT, path, &[], Some(form)).await
    }

    pub async fn delete<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T, PveError> {
        self.send(Method::DELETE, path, query, None).await
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        form: Option<&[(&str, String)]>,
    ) -> Result<T, PveError> {
        let url = format!("{}/api2/json{}", self.base, path);
        let mut request = self.http.request(method, &url).header("Authorization", &self.auth);
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(form) = form {
            request = request.form(form);
        }
        let response = request.send().await?;
        let status = response.status();
        let body = response.bytes().await?;
        if !status.is_success() {
            return Err(PveError::Status {
                status: status.as_u16(),
                path: path.to_owned(),
                message: error_message(status.canonical_reason().unwrap_or("error"), &body),
            });
        }
        #[derive(Deserialize)]
        struct Envelope<T> {
            data: T,
        }
        serde_json::from_slice::<Envelope<T>>(&body)
            .map(|envelope| envelope.data)
            .map_err(|source| PveError::Decode { path: path.to_owned(), source })
    }

    /// Waits for a Proxmox task to stop and returns its result.
    pub async fn wait_task(&self, node: &str, upid: &str, timeout: Duration) -> Result<(), PveError> {
        #[derive(Deserialize)]
        struct TaskStatus {
            status: String,
            exitstatus: Option<String>,
        }
        let path = format!("/nodes/{}/tasks/{}/status", segment(node), segment(upid));
        let deadline = Instant::now() + timeout;
        loop {
            let status: TaskStatus = self.get(&path, &[]).await?;
            if status.status == "stopped" {
                let exit = status.exitstatus.unwrap_or_default();
                if exit == "OK" || exit.starts_with("WARNINGS") {
                    return Ok(());
                }
                let log = self.task_log_tail(node, upid).await;
                return Err(PveError::Task { exit, log });
            }
            if Instant::now() >= deadline {
                return Err(PveError::TaskTimeout { upid: upid.to_owned(), secs: timeout.as_secs() });
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// The last lines of a task log, formatted for an error message. Empty
    /// when the log cannot be read.
    async fn task_log_tail(&self, node: &str, upid: &str) -> String {
        #[derive(Deserialize)]
        struct Line {
            t: String,
        }
        let path = format!("/nodes/{}/tasks/{}/log", segment(node), segment(upid));
        let Ok(lines) = self.get::<Vec<Line>>(&path, &[("limit", "500".into())]).await else {
            return String::new();
        };
        let tail: Vec<String> =
            lines.into_iter().rev().take(8).map(|l| l.t).collect::<Vec<_>>().into_iter().rev().collect();
        if tail.is_empty() { String::new() } else { format!("\n  {}", tail.join("\n  ")) }
    }

    /// Every guest in the cluster that the caller can see.
    pub async fn guests(&self) -> Result<Vec<Resource>, PveError> {
        self.get("/cluster/resources", &[("type", "vm".into())]).await
    }

    /// The config of one container.
    pub async fn lxc_config(&self, node: &str, vmid: u32) -> Result<HashMap<String, Value>, PveError> {
        self.get(&format!("/nodes/{}/lxc/{vmid}/config", segment(node)), &[]).await
    }

    /// The privileges the caller holds on `path`.
    pub async fn privileges(&self, path: &str) -> Result<Vec<String>, PveError> {
        let map: HashMap<String, HashMap<String, Value>> =
            self.get("/access/permissions", &[("path", path.to_owned())]).await?;
        Ok(map.get(path).map(|privs| privs.keys().cloned().collect()).unwrap_or_default())
    }

    /// The live state of one container, such as `running` or `stopped`.
    /// `/cluster/resources` is a cache that pvestatd refreshes every few
    /// seconds, so right after a start or stop it can be wrong; this reads
    /// the container itself.
    pub async fn lxc_status(&self, node: &str, vmid: u32) -> Result<String, PveError> {
        #[derive(Deserialize)]
        struct Current {
            status: String,
        }
        let current: Current = self.get(&format!("/nodes/{}/lxc/{vmid}/status/current", segment(node)), &[]).await?;
        Ok(current.status)
    }

    /// The next free guest ID.
    pub async fn next_id(&self) -> Result<u32, PveError> {
        let value: Value = self.get("/cluster/nextid", &[]).await?;
        let id = match &value {
            Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
            Value::String(s) => s.parse().ok(),
            _ => None,
        };
        id.ok_or_else(|| PveError::Status {
            status: 0,
            path: "/cluster/nextid".into(),
            message: format!("unexpected value {value}"),
        })
    }

    /// True when no guest has `vmid`. Proxmox answers 400 for a taken ID.
    pub async fn id_is_free(&self, vmid: u32) -> Result<bool, PveError> {
        match self.get::<Value>("/cluster/nextid", &[("vmid", vmid.to_string())]).await {
            Ok(_) => Ok(true),
            Err(e) if e.status() == Some(400) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Builds a readable message from a Proxmox error body.
fn error_message(reason: &str, body: &[u8]) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return reason.to_owned();
    };
    let mut parts = Vec::new();
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        parts.push(message.trim().to_owned());
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_object) {
        for (field, error) in errors {
            parts.push(format!("{field}: {}", error.as_str().unwrap_or_default().trim()));
        }
    }
    if parts.is_empty() { reason.to_owned() } else { parts.join("; ") }
}

/// Percent-encodes one path segment.
pub fn segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
