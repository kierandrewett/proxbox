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
