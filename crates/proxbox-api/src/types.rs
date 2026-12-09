//! Request and response bodies of the proxbox HTTP API.

use serde::{Deserialize, Serialize};

/// Major API version. Changes inside one version are additive only.
pub const API_VERSION: u32 = 1;

/// Proxmox pool that holds every box.
pub const POOL: &str = "proxbox";

/// Proxmox tag that marks a container as a box.
pub const TAG: &str = "proxbox";

/// Datacenter firewall security group every box gets.
pub const FIREWALL_GROUP: &str = "proxbox";

/// Datacenter firewall security group, referenced from the datacenter
/// rules, that stops boxes from reaching any address of a node.
pub const HOST_FIREWALL_GROUP: &str = "proxbox-host";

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

/// Body of `POST /api/v1/sweep`, which deletes every box of the caller.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SweepResult {
    /// IDs of the boxes deleted.
    pub deleted: Vec<String>,
    /// Boxes that could not be deleted, with the reason.
    pub failed: Vec<SweepFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepFailure {
    pub id: String,
    pub error: String,
}

/// Body of every error response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

/// First message on `GET /api/v1/boxes/{key}/exec` (WebSocket).
///
/// After it, the client sends standard input as binary messages and
/// `StreamEvent::Eof` when it ends. The server sends output as binary
/// messages whose first byte is the stream (`STDOUT` or `STDERR`), then
/// one `StreamEvent::Exit`.
///
/// With `tty`, the command runs on a terminal: its output and errors arrive
/// together as `STDOUT`, and the client sends `StreamEvent::Resize` when its
/// window changes. Nodes before 0.6.0 ignore `tty`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Program and arguments. Run directly, not through a shell.
    pub argv: Vec<String>,
    /// User name or numeric uid in the box. `None` runs as root.
    pub user: Option<String>,
    /// Kill the command after this many seconds. `None` sets no limit.
    pub timeout_secs: Option<u64>,
    /// Run the command on a terminal of this size and type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<Tty>,
}

/// The client's terminal, for `ExecRequest::tty`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tty {
    pub rows: u16,
    pub cols: u16,
    /// `TERM` for the command, such as `xterm-256color`.
    pub term: String,
}

/// The first proxbox version whose nodes run `exec` on a terminal.
pub const TTY_SINCE: (u32, u32) = (0, 6);

/// First byte of an exec output message: standard output.
pub const STDOUT: u8 = 1;
/// First byte of an exec output message: standard error.
pub const STDERR: u8 = 2;

/// Exit code `exec` reports when `timeout_secs` ran out, as timeout(1) does.
pub const TIMED_OUT_CODE: i32 = 124;

/// First message on `GET /api/v1/boxes/{key}/push` (WebSocket). The file
/// follows as binary messages, then `StreamEvent::Eof`. The server answers
/// with `StreamEvent::Done` after the file is in place and its SHA-256
/// matches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushRequest {
    /// Absolute path in the box. If it names a directory, the file goes into
    /// it as `name`.
    pub path: String,
    /// File name to use when `path` is a directory.
    pub name: String,
    /// Permission bits for the new file.
    pub mode: u32,
    pub size: u64,
    /// Lower-case hex SHA-256 of the whole file.
    pub sha256: String,
}

/// First message on `GET /api/v1/boxes/{key}/pull` (WebSocket). The server
/// sends the file as binary messages, then `StreamEvent::Done`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequest {
    /// Absolute path of a regular file in the box.
    pub path: String,
}

/// Text messages on the exec, push and pull WebSockets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// Client to server: no more standard input, or the whole file was sent.
    Eof,
    /// The command ended. `code` is its exit code, or 128 plus the signal
    /// number that ended it.
    Exit {
        code: i32,
        timed_out: bool,
    },
    /// Client to server, with `ExecRequest::tty`: the window size changed.
    Resize {
        rows: u16,
        cols: u16,
    },
    /// A push or pull finished and the checksum matched. `path` is where the
    /// file is in the box; `mode` holds its permission bits.
    Done {
        path: String,
        size: u64,
        sha256: String,
        mode: u32,
    },
    Error {
        message: String,
    },
}
