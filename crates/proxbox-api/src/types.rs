//! Request and response bodies of the proxbox HTTP API.

use serde::{Deserialize, Serialize};

/// Major API version. Changes inside one version are additive only.
pub const API_VERSION: u32 = 1;

/// Proxmox pool that holds every box.
pub const POOL: &str = "proxbox";

/// Proxmox tag that marks a container as a box.
pub const TAG: &str = "proxbox";

/// Default port of `proxbox serve`.
pub const DEFAULT_PORT: u16 = 8009;

/// Body of `POST /api/v1/boxes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRequest {
    /// Client-chosen ID that makes retries safe: a second request with the
    /// same ID returns the box the first one made.
    pub request_id: String,
    pub name: Option<String>,
    pub cpu: u32,
    pub mem_gb: u32,
    pub disk_gb: u32,
    /// OCI image reference with a tag. `None` uses the server default.
    pub image: Option<String>,
    /// Target node. `None` uses the node that takes the request.
    pub node: Option<String>,
    /// Idle lease in seconds. `None` uses the server default.
    pub ttl_secs: Option<u64>,
    pub keep: bool,
}

/// One box as the API reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoxInfo {
    pub id: String,
    pub name: String,
    pub vmid: u32,
    pub node: String,
    pub status: String,
    pub image: String,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds when the idle lease ends. `None` for kept boxes.
    pub lease_until: Option<i64>,
}

/// Body of `GET /api/v1/whoami`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoAmI {
    pub token_id: String,
    pub node: String,
    pub version: String,
    /// True when the token holds the privileges that `create` needs.
    pub can_create: bool,
}

/// Body of every error response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}
