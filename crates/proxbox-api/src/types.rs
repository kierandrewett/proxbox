//! Request and response bodies of the proxbox HTTP API.
//!
//! Every body derives `JsonSchema`, so the MCP tools can declare the shape
//! of what they return.

use std::collections::BTreeMap;

use schemars::JsonSchema;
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
    /// Always false: since 0.10 every box has an idle lease and nodes refuse
    /// true. Clients still send the field because older nodes require it.
    #[serde(default)]
    pub keep: bool,
    /// Labels to find the box by later, `key = value`. Needs 0.7
    /// (`BOXES_SINCE`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// User that `exec`, `push` and `pull` run as when the request names
    /// none. `None` is root. Needs 0.7 (`BOXES_SINCE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// The first proxbox version whose nodes take labels and a default user on
/// create, filters on list and sweep, and serve `/api/v1/info`, jobs,
/// `cwd` and `env` on exec, resize, clone and snapshots.
pub const BOXES_SINCE: (u32, u32) = (0, 7);

/// One box as the API reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct BoxInfo {
    /// Box ID: 10 characters, a-z and 0-9.
    pub id: String,
    pub name: String,
    /// Proxmox container ID.
    pub vmid: u32,
    /// Proxmox node the box runs on.
    pub node: String,
    /// Proxmox status, such as "running" or "stopped".
    pub status: String,
    /// OCI image the box was made from.
    pub image: String,
    /// Unix seconds.
    pub created: i64,
    /// Unix seconds when the box is deleted unless used again: the idle
    /// lease end, never later than `max_age_secs` after `created`. `None`
    /// only for a box that a node before 0.10 kept, until a 0.10 node gives
    /// it a lease.
    pub lease_until: Option<i64>,
    /// Idle lease length in seconds.
    #[serde(default)]
    pub ttl_secs: u64,
    /// Age in seconds at which the box is deleted, however much it is used.
    /// 0 from nodes before 0.11, which have no such limit.
    #[serde(default)]
    pub max_age_secs: u64,
    /// CPU cores.
    #[serde(default)]
    pub cpu: u32,
    /// Memory in GB.
    #[serde(default)]
    pub mem_gb: u32,
    /// Root disk in GB.
    #[serde(default)]
    pub disk_gb: u32,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// User that commands and files use when a request names none; `None`
    /// is root.
    #[serde(default)]
    pub user: Option<String>,
    /// Token that made the box, `user@realm!name`. A list shows the boxes
    /// of every token of the caller's Proxmox user; only this token can use
    /// or delete the box. Empty from older nodes, which list only the
    /// caller's own boxes.
    #[serde(default)]
    pub owner: String,
}

impl BoxInfo {
    /// True when the box has every label in `wanted`.
    pub fn has_labels(&self, wanted: &BTreeMap<String, String>) -> bool {
        wanted.iter().all(|(k, v)| self.labels.get(k) == Some(v))
    }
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

/// Body of `GET /api/v1/info`: who the caller is, what its boxes use, and
/// what the cluster offers.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Info {
    /// The caller's API token, as `user@realm!name`.
    pub token_id: String,
    /// The node that answered.
    pub node: String,
    /// proxbox version of that node.
    pub version: String,
    /// True when the token holds the privileges that `create` needs.
    pub can_create: bool,
    pub usage: Usage,
    /// Image `create` uses when it names none.
    pub default_image: String,
    /// Idle lease `create` uses when it names none, in seconds.
    pub default_ttl_secs: u64,
    /// Age in seconds at which a box is deleted, however much it is used. 0
    /// from nodes before 0.11, which have no such limit.
    #[serde(default)]
    pub max_age_secs: u64,
    pub nodes: Vec<NodeStatus>,
    /// What boxes cannot do, for agents planning work in them.
    pub limits: Vec<String>,
}

/// What the caller's boxes use together, over every node.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    pub boxes: u32,
    pub cpu: u32,
    pub mem_gb: u32,
    pub disk_gb: u32,
}

/// One Proxmox node, as `create` sees it when it picks one.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NodeStatus {
    pub name: String,
    pub online: bool,
    /// CPU threads of the node.
    pub cpus: u32,
    /// Share of the node's CPU in use, 0 to 1.
    pub cpu_load: f64,
    pub mem_gb: f64,
    pub mem_free_gb: f64,
}

/// Body of `POST /api/v1/sweep`, which deletes every box of the caller.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SweepResult {
    /// IDs of the boxes deleted.
    pub deleted: Vec<String>,
    /// Boxes that could not be deleted, with the reason.
    pub failed: Vec<SweepFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SweepFailure {
    pub id: String,
    pub error: String,
}

/// Body of `POST /api/v1/sweep`. Without labels it deletes every box of
/// the caller; with labels, only boxes that have all of them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SweepRequest {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// Body of every error response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    /// What kind of error, from `ERROR_CODES`, else "failed". Nodes before
    /// 0.7 send none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// The HTTP status of each error `code`. Any other status has code "failed".
pub const ERROR_CODES: [(u16, &str); 7] = [
    (400, "invalid"),
    (401, "unauthorized"),
    (403, "forbidden"),
    (404, "not_found"),
    (409, "conflict"),
    (429, "quota"),
    (507, "no_space"),
];

/// The error `code` for an HTTP status.
pub fn error_code(status: u16) -> &'static str {
    ERROR_CODES.iter().find(|(s, _)| *s == status).map_or("failed", |(_, code)| code)
}

/// The HTTP status for an error `code`; 500 for "failed" or an unknown code.
pub fn error_status(code: &str) -> u16 {
    ERROR_CODES.iter().find(|(_, c)| *c == code).map_or(500, |(status, _)| *status)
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Program and arguments. Run directly, not through a shell.
    pub argv: Vec<String>,
    /// User name or numeric uid in the box. `None` runs as the box's
    /// default user, root unless the box was made with another.
    pub user: Option<String>,
    /// Kill the command after this many seconds. `None` sets no limit.
    pub timeout_secs: Option<u64>,
    /// Run the command on a terminal of this size and type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<Tty>,
    /// Working directory in the box. `None` is `/`. Needs 0.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables. Needs 0.7.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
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
///
/// `user`, `parents`, `part` and `extract` need nodes from 0.7.0
/// (`FILES_SINCE`); older nodes ignore them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushRequest {
    /// Absolute path in the box. If it names a directory, the file goes into
    /// it as `name`. With `extract`, the directory to unpack into.
    pub path: String,
    /// File name to use when `path` is a directory.
    pub name: String,
    /// Permission bits for the new file.
    pub mode: u32,
    /// Size of the bytes this request sends: the whole file, or the part.
    pub size: u64,
    /// Lower-case hex SHA-256 of the bytes this request sends.
    pub sha256: String,
    /// User name or numeric uid in the box that writes the file and owns
    /// it. `None` writes as root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Create missing parent directories, as `mkdir -p` does.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parents: bool,
    /// The bytes are one part of a larger file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<PushPart>,
    /// The bytes are an archive to unpack into the directory `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<Archive>,
}

/// One part of a file sent in several pushes, for clients that cannot
/// stream a large file in one request (MCP). The box keeps the parts in a
/// hidden file next to the target, `.proxbox-upload-<upload>`, and moves it
/// into place with the last part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPart {
    /// Client-chosen name of the upload: 1 to 64 of `a-z`, `0-9`, `-` and
    /// `_`. Every part of one file uses the same name.
    pub upload: String,
    /// Where this part starts in the file. The part at offset 0 starts the
    /// upload again from empty, so send it first.
    pub offset: u64,
    /// True on the last part: the file must then be `offset + size` bytes
    /// long, and it goes into place.
    pub last: bool,
    /// SHA-256 of the whole file. Required with the last part: the part
    /// checksums alone cannot show that no part is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_sha256: Option<String>,
}

/// Archive formats for `PushRequest::extract` and `PullRequest::archive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Archive {
    #[serde(rename = "tar")]
    Tar,
    #[serde(rename = "tar.gz")]
    TarGz,
    #[serde(rename = "tar.xz")]
    TarXz,
}

impl Archive {
    /// The format a file name's extension names, such as `x.tar.gz`.
    pub fn from_name(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        if name.ends_with(".tar") {
            Some(Self::Tar)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
            Some(Self::TarXz)
        } else {
            None
        }
    }
}

/// The first proxbox version whose nodes take `PushRequest::user`,
/// `parents`, `part` and `extract`, and `PullRequest::user`, `offset`,
/// `length` and `archive`.
pub const FILES_SINCE: (u32, u32) = (0, 7);

/// First message on `GET /api/v1/boxes/{key}/pull` (WebSocket). The server
/// sends the file as binary messages, then `StreamEvent::Done`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PullRequest {
    /// Absolute path of a regular file in the box; with `archive`, of a
    /// directory.
    pub path: String,
    /// User name or numeric uid in the box that reads the file. `None`
    /// reads as root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Send the file from this byte on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Send at most this many bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// Send the directory `path` as an archive of this format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<Archive>,
}

fn is_false(b: &bool) -> bool {
    !*b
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
    /// file is in the box; `mode` holds its permission bits. `size` and
    /// `sha256` cover the bytes sent; `file_size` is the size of the whole
    /// file when that differs (a part, or a range of a pull).
    Done {
        path: String,
        size: u64,
        sha256: String,
        mode: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
    },
    Error {
        message: String,
    },
}

/// Body of `POST /api/v1/boxes/{key}/jobs`: a command that keeps running
/// after the request returns. Its output stays on the box's node to read
/// with `GET .../jobs/{job}`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobRequest {
    /// The command, as for exec. `tty` is not allowed.
    #[serde(flatten)]
    pub exec: ExecRequest,
    /// Text given to the command on standard input, which then ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    /// The command ended by itself; see `exit_code`.
    Exited,
    /// `timeout_secs` stopped it.
    TimedOut,
    /// A kill request stopped it.
    Killed,
    /// It could not start or the node lost it.
    Failed,
}

/// One job.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobInfo {
    /// Job ID, unique on its node.
    pub id: String,
    /// ID of the box it runs in.
    pub box_id: String,
    /// API token that started it.
    pub owner: String,
    pub argv: Vec<String>,
    pub state: JobState,
    /// Exit code once it ended; 124 after a timeout.
    pub exit_code: Option<i32>,
    /// Why it failed, for state "failed".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unix seconds.
    pub started: i64,
    pub ended: Option<i64>,
}

/// Body of `GET /api/v1/boxes/{key}/jobs/{job}`: the job and its output
/// from the offsets asked for. A stream keeps its last 8 MiB; an offset
/// before that starts at the oldest kept byte.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobOutput {
    pub job: JobInfo,
    /// Where `stdout` starts in the whole standard output.
    pub stdout_offset: u64,
    /// Standard output as UTF-8 (invalid bytes replaced), at most 1 MiB.
    pub stdout: String,
    /// Offset to ask for next.
    pub stdout_next: u64,
    /// Bytes of standard output so far.
    pub stdout_end: u64,
    pub stderr_offset: u64,
    pub stderr: String,
    pub stderr_next: u64,
    pub stderr_end: u64,
}

/// Body of `POST /api/v1/boxes/{key}/resize`. Each field left out stays as
/// it is. Disks only grow.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResizeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gb: Option<u32>,
}

/// Body of `POST /api/v1/boxes/{key}/clone`: a new box with a copy of the
/// box's disk, on the same node. Leaving a field out copies it from the
/// source.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloneRequest {
    /// Makes retries safe, as for create.
    pub request_id: String,
    pub name: Option<String>,
    /// Copy the box as it was at this snapshot instead of as it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    pub ttl_secs: Option<u64>,
    /// Always false, as for create.
    #[serde(default)]
    pub keep: bool,
    /// Labels of the new box. `None` copies the source's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
}

/// One snapshot of a box.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SnapshotInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Unix seconds.
    pub taken: Option<i64>,
}

/// Body of `POST /api/v1/boxes/{key}/snapshots`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotRequest {
    /// 2 to 40 of a-z, A-Z, 0-9, `-` and `_`, starting with a letter.
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// One line of `POST /api/v1/boxes` with `Accept: application/x-ndjson`:
/// steps as they happen, then the box or an error. Nodes before 0.7 answer
/// with plain JSON instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CreateEvent {
    /// A step started, such as "image" or "create".
    Progress { step: String, message: String },
    Created {
        #[serde(rename = "box")]
        info: BoxInfo,
    },
    Error {
        error: String,
        #[serde(default)]
        code: Option<String>,
    },
}

/// Media type of a create that reports its steps.
pub const NDJSON: &str = "application/x-ndjson";
