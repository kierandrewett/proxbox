//! MCP tools: the box operations of the CLI, for AI agents.
//!
//! The tools are clients of a proxbox node, like the CLI. `proxbox mcp`
//! serves them over stdio with a saved context. The node service serves them
//! at `/mcp`, and `proxbox mcp --listen` serves them over HTTP from any
//! machine. Over HTTP each call uses the caller's own token against a node's
//! API, so authentication, permissions and forwarding to other nodes are the
//! same as for the CLI.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context as _;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use proxbox_api::types::{
    Archive, CreateRequest, ErrorBody, ExecRequest, FILES_SINCE, PullRequest, PushPart, PushRequest, STDOUT, WhoAmI,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::{Api, HttpStatus, Saved, resolve_context, resolve_node};
use crate::{digest, remote};

/// Output kept per stream of one `exec`. Beyond it the rest is counted, not
/// kept, so a noisy command cannot fill the agent's context or memory.
const MAX_OUTPUT: usize = 1 << 20;
/// Largest file `push_file` and `pull_file` move. Bigger files belong to the
/// CLI, which streams them.
const MAX_FILE: u64 = 16 << 20;
/// Largest MCP request body over HTTP: a 16 MiB `push_file` as base64, with
/// room.
const MAX_BODY: usize = 24 << 20;

/// Where the tools send their requests.
#[derive(Clone)]
enum Backend {
    /// A saved CLI context: `proxbox mcp` over stdio.
    Context(Arc<Api>),
    /// A node, with the token of each HTTP request: `/mcp` on a node, and
    /// `proxbox mcp --listen`.
    Node { base: String, fingerprint: Option<String> },
}

#[derive(Clone)]
pub struct Tools {
    backend: Backend,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, clap::Args)]
pub struct McpArgs {
    /// Serve over HTTP at this address, for example 0.0.0.0:8080, instead of
    /// stdio. Every request sends its own token as `Authorization:
    /// PVEAPIToken=...`; the node comes from PROXBOX_URL or the context.
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// A host name callers may use besides loopback and the listen address,
    /// such as a container name. Repeat for more.
    #[arg(long = "allow-host", requires = "listen")]
    allow_hosts: Vec<String>,
}

pub async fn run(context: Option<&str>, args: McpArgs) -> anyhow::Result<()> {
    match args.listen {
        None => stdio(context).await,
        Some(listen) => http(context, listen, args.allow_hosts).await,
    }
}

/// Serves the tools over stdio with the selected context.
async fn stdio(context: Option<&str>) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    let tools = Tools { backend: Backend::Context(Arc::new(api)), tool_router: Tools::tool_router() };
    let running = tools.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

/// Serves the tools at `http://LISTEN/mcp` for the node of the context. The
/// server keeps no token: each request's own goes to the node, so the node
/// decides what the caller may do. Plain HTTP, so the token crosses the
/// network between the caller and this server in the clear: listen on
/// loopback or a private network only.
async fn http(context: Option<&str>, listen: SocketAddr, extra_hosts: Vec<String>) -> anyhow::Result<()> {
    let (base, fingerprint) = resolve_node(context)?;
    let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(str::to_owned).into();
    if !listen.ip().is_unspecified() {
        hosts.push(listen.ip().to_string());
    }
    hosts.extend(extra_hosts);
    let node = (base.clone(), fingerprint.clone());
    let app = axum::Router::new()
        .route_service("/mcp", http_service(base.clone(), fingerprint, hosts))
        .route_layer(axum::middleware::from_fn_with_state(node, require_token));
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("cannot listen on {listen}"))?;
    eprintln!("[mcp] serving the box tools at http://{listen}/mcp for node {base}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Refuses a request whose token the node does not accept, or that lacks the
/// `ProxboxUser` role, with the node's own status, as `/mcp` on a node does.
async fn require_token(
    State((base, fingerprint)): State<(String, Option<String>)>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let token = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("PVEAPIToken="))
        .map(str::to_owned);
    let refuse = |status: u16, error: String| {
        let status = axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
        (status, axum::Json(ErrorBody { error })).into_response()
    };
    let Some(token) = token else {
        return refuse(401, "send a Proxmox API token: Authorization: PVEAPIToken=USER@REALM!NAME=SECRET".into());
    };
    let checked = async {
        let api = Api::new(&Saved { url: base, token, fingerprint })?;
        api.get::<WhoAmI>("/api/v1/whoami").await
    };
    match checked.await {
        Ok(who) if who.can_create => next.run(request).await,
        Ok(who) => refuse(403, format!("token {} lacks the ProxboxUser role on /pool/proxbox", who.token_id)),
        Err(e) => match e.downcast_ref::<HttpStatus>() {
            Some(status) => refuse(status.status, status.message.clone()),
            None => refuse(502, format!("{e:#}")),
        },
    }
}

/// The MCP service over Streamable HTTP, stateless, so a gateway may send
/// each call anywhere: tools for the node at `base`, a `Host` check against
/// `allowed_hosts` to stop DNS rebinding, and JSON answers.
pub fn http_service(
    base: String,
    fingerprint: Option<String>,
    allowed_hosts: Vec<String>,
) -> StreamableHttpService<Tools, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_BODY)
        .with_allowed_hosts(allowed_hosts);
    StreamableHttpService::new(
        move || {
            let backend = Backend::Node { base: base.clone(), fingerprint: fingerprint.clone() };
            Ok(Tools { backend, tool_router: Tools::tool_router() })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

impl Tools {
    /// The client for one call: the saved context, or the node with the
    /// token from the call's HTTP request.
    fn api(&self, context: &RequestContext<RoleServer>) -> Result<Arc<Api>, String> {
        match &self.backend {
            Backend::Context(api) => Ok(api.clone()),
            Backend::Node { base, fingerprint } => {
                let token = context
                    .extensions
                    .get::<axum::http::request::Parts>()
                    .and_then(|parts| parts.headers.get(axum::http::header::AUTHORIZATION))
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("PVEAPIToken="))
                    .ok_or("send a Proxmox API token: Authorization: PVEAPIToken=USER@REALM!NAME=SECRET")?;
                let saved = Saved { url: base.clone(), token: token.to_owned(), fingerprint: fingerprint.clone() };
                Api::new(&saved).map(Arc::new).map_err(text)
            }
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateParams {
    /// Box name: lower-case letters, digits and '-'. Default: box-<id>.
    name: Option<String>,
    /// CPU cores. Default 2.
    cpu: Option<u32>,
    /// Memory in GB. Default 4.
    mem_gb: Option<u32>,
    /// Root disk in GB. Default 12.
    disk_gb: Option<u32>,
    /// OCI image with a tag, for example docker.io/library/debian:trixie. Default: the node's default image.
    image: Option<String>,
    /// Proxmox node to create the box on. Default: the online node with the most free memory.
    node: Option<String>,
    /// Idle time before the box is deleted, for example 30m, 6h or 2d. Default 6h.
    ttl: Option<String>,
    /// Never delete the box for being idle.
    #[serde(default)]
    keep: bool,
    /// Any unique string. A retry with the same request_id returns the same box instead of making another.
    request_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoxParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// The command and its arguments, run directly, not through a shell. For shell syntax use ["sh", "-c", "..."].
    argv: Vec<String>,
    /// Text given to the command on standard input. Default: none.
    stdin: Option<String>,
    /// User name or uid in the box. Default: root.
    user: Option<String>,
    /// Stop the command after this many seconds; the exit code is then 124. Default: no limit.
    timeout_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct ExecResult {
    /// The command's exit code; 124 when timeout_secs stopped it.
    exit_code: i32,
    timed_out: bool,
    /// Standard output as UTF-8 (invalid bytes replaced), at most 1 MiB.
    stdout: String,
    /// Standard error as UTF-8 (invalid bytes replaced), at most 1 MiB.
    stderr: String,
    /// Bytes of standard output left out past the 1 MiB limit.
    stdout_omitted: u64,
    /// Bytes of standard error left out past the 1 MiB limit.
    stderr_omitted: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PushParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Absolute path of the file in the box. With extract, the directory to unpack into.
    path: String,
    /// Content as text. Give this or content_base64.
    content: Option<String>,
    /// Content as base64. Give this or content.
    content_base64: Option<String>,
    /// Permission bits in octal, for example "755". Default "644".
    mode: Option<String>,
    /// User name or uid in the box that writes and owns the file. Default: root.
    user: Option<String>,
    /// Create missing parent directories (mkdir -p). Default false.
    #[serde(default)]
    parents: bool,
    /// "tar", "tar.gz" or "tar.xz": the content is an archive to unpack into the directory path.
    extract: Option<String>,
    /// For files over 16 MiB: a name for this upload (a-z, 0-9, - and _), the same in every part. Send parts of at most 16 MiB with offset; the file appears after the part with last: true.
    upload: Option<String>,
    /// With upload: where this part starts in the file. Send offset 0 first; it starts the upload again.
    offset: Option<u64>,
    /// With upload: true on the final part.
    #[serde(default)]
    last: bool,
    /// With upload, required on the last part: SHA-256 of the whole file, checked before the file goes into place.
    file_sha256: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PushResult {
    /// Where the box wrote the file, or the directory it unpacked into.
    path: String,
    /// Bytes this call sent.
    size: u64,
    /// SHA-256 of the bytes this call sent, as checked in the box.
    sha256: String,
    /// With upload: bytes the box holds for the file so far; after the last part, its full size.
    #[serde(skip_serializing_if = "Option::is_none")]
    file_size: Option<u64>,
    /// False after a part that is not the last: the file is not in place yet.
    complete: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PullParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Absolute path of a regular file in the box; with archive, of a directory.
    path: String,
    /// User name or uid in the box that reads the file. Default: root.
    user: Option<String>,
    /// Read from this byte on. Default 0. A call returns at most 16 MiB; read larger files in ranges.
    offset: Option<u64>,
    /// Read at most this many bytes. Default and maximum 16 MiB.
    length: Option<u64>,
    /// "tar", "tar.gz" or "tar.xz": return the directory path as an archive (base64, at most 16 MiB).
    archive: Option<String>,
    /// "auto" (default: utf-8 when the bytes are valid UTF-8, else base64), "utf-8" or "base64".
    encoding: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PullResult {
    /// The path read.
    path: String,
    /// Where the returned bytes start in the file.
    offset: u64,
    /// Bytes returned.
    size: u64,
    /// SHA-256 of the returned bytes, checked against what the box sent.
    sha256: String,
    /// Size of the whole file. For an archive, the archive's size.
    file_size: u64,
    /// True when the returned bytes reach the end of the file.
    eof: bool,
    /// Permission bits in octal.
    mode: String,
    /// How content is encoded: "utf-8" or "base64".
    encoding: String,
    /// The bytes, encoded as encoding says.
    content: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SweepParams {
    /// Must be true: sweep deletes every box of this API token.
    confirm: bool,
}

/// A tool's answer: one JSON text block, or an error the agent sees as the
/// tool failing.
type Reply = Result<CallToolResult, String>;

fn reply(value: &impl Serialize) -> Reply {
    let block = ContentBlock::json(value).map_err(|e| e.message.to_string())?;
    Ok(CallToolResult::success(vec![block]))
}

#[tool_router]
impl Tools {
    /// Creates a box and waits until it runs. Returns its ID, name, node and lease.
    #[tool]
    async fn create_box(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<CreateParams>) -> Reply {
        let api = self.api(&context)?;
        let ttl_secs = p.ttl.as_deref().map(crate::cli::parse_duration).transpose()?;
        if p.keep && ttl_secs.is_some() {
            return Err("give ttl or keep, not both".into());
        }
        let request = CreateRequest {
            request_id: p.request_id.unwrap_or_else(|| digest::random_hex(16)),
            name: p.name,
            cpu: p.cpu.unwrap_or(2),
            mem_gb: p.mem_gb.unwrap_or(4),
            disk_gb: p.disk_gb.unwrap_or(12),
            image: p.image,
            node: p.node,
            ttl_secs,
            keep: p.keep,
        };
        reply(&api.create(&request).await.map_err(text)?)
    }

    /// Lists the boxes of this API token on every node.
    #[tool]
    async fn list_boxes(&self, context: RequestContext<RoleServer>) -> Reply {
        let api = self.api(&context)?;
        reply(&api.list().await.map_err(text)?)
    }

    // Doc comments keep their line breaks in the description an agent sees;
    // a string with `\` continuations does not.
    #[tool(description = "Runs a command in a box and returns its exit code and output. \
        A non-zero exit code is a result, not an error.")]
    async fn exec(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<ExecParams>) -> Reply {
        let api = self.api(&context)?;
        let request = ExecRequest { argv: p.argv, user: p.user, timeout_secs: p.timeout_secs, tty: None };
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel(1);
        if let Some(stdin) = p.stdin {
            // Room for one chunk: this never waits.
            let _ = stdin_tx.try_send(remote::Input::Data(stdin.into_bytes()));
        }
        drop(stdin_tx);
        let mut out = Captured::default();
        let mut err = Captured::default();
        let exit = remote::run_exec(&api, &p.target, &request, stdin_rx, |tag, data| {
            if tag == STDOUT {
                out.push(data)
            } else {
                err.push(data)
            }
            Ok(())
        })
        .await
        .map_err(text)?;
        reply(&ExecResult {
            exit_code: exit.code,
            timed_out: exit.timed_out,
            stdout: String::from_utf8_lossy(&out.kept).into_owned(),
            stderr: String::from_utf8_lossy(&err.kept).into_owned(),
            stdout_omitted: out.omitted,
            stderr_omitted: err.omitted,
        })
    }

    #[tool(description = "Writes a file into a box. The file appears only after its size and SHA-256 \
        match, and replaces an existing file. One call carries at most 16 MiB; send a larger file in \
        parts with upload, offset and last. With extract, the content is a tar, tar.gz or tar.xz \
        archive unpacked into the directory path. Returns {path, size, sha256, file_size, complete}.")]
    async fn push_file(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<PushParams>) -> Reply {
        let api = self.api(&context)?;
        let bytes = match (p.content, p.content_base64) {
            (Some(content), None) => content.into_bytes(),
            (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|e| format!("content_base64 is not valid base64: {e}"))?,
            _ => return Err("give content or content_base64, not both or neither".into()),
        };
        if bytes.len() as u64 > MAX_FILE {
            return Err(format!(
                "one call carries at most {MAX_FILE} bytes; send the file in parts with upload, offset and last"
            ));
        }
        let extract = p.extract.as_deref().map(archive_format).transpose()?;
        let part = match p.upload {
            Some(upload) => {
                Some(PushPart { upload, offset: p.offset.unwrap_or(0), last: p.last, file_sha256: p.file_sha256 })
            }
            None if p.offset.is_some() || p.last || p.file_sha256.is_some() => {
                return Err("offset, last and file_sha256 belong to an upload: give upload too".into());
            }
            None => None,
        };
        let name = p
            .path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty() && *n != "." && *n != "..")
            .unwrap_or("file")
            .to_owned();
        let mode = match p.mode.as_deref() {
            None => 0o644,
            Some(mode) => remote::parse_mode(mode)?,
        };
        if p.user.is_some() || p.parents || extract.is_some() || part.is_some() {
            remote::require_node(&api, FILES_SINCE, "user, parents, extract and upload").await.map_err(text)?;
        }
        let last = part.as_ref().is_none_or(|part| part.last);
        let size = bytes.len() as u64;
        let sha256 = digest::hex(&Sha256::digest(&bytes));
        let request = PushRequest {
            path: p.path,
            name,
            mode,
            size,
            sha256: sha256.clone(),
            user: p.user,
            parents: p.parents,
            part,
            extract,
        };
        let sent = remote::send_file(&api, &p.target, &request, bytes.as_slice(), None).await.map_err(text)?;
        reply(&PushResult { path: sent.path, size, sha256, file_size: sent.file_size, complete: last })
    }

    #[tool(description = "Reads a regular file from a box, checked against its SHA-256. One call \
        returns at most 16 MiB; read a larger file in ranges with offset and length until eof is \
        true. With archive, returns the directory path as a tar, tar.gz or tar.xz archive in base64. \
        Returns {path, offset, size, sha256, file_size, eof, mode, encoding, content}; content is \
        UTF-8 text or base64 as encoding says.")]
    async fn pull_file(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<PullParams>) -> Reply {
        let api = self.api(&context)?;
        let archive = p.archive.as_deref().map(archive_format).transpose()?;
        let offset = p.offset.unwrap_or(0);
        let length = p.length.unwrap_or(MAX_FILE).min(MAX_FILE);
        if p.user.is_some() || archive.is_some() || offset > 0 {
            remote::require_node(&api, FILES_SINCE, "user, archive and offset").await.map_err(text)?;
        }
        // Nodes before 0.7 ignore offset and length and send the whole file;
        // the limit below then stops a file over 16 MiB.
        let request = PullRequest {
            path: p.path.clone(),
            user: p.user,
            offset: (offset > 0).then_some(offset),
            length: archive.is_none().then_some(length),
            archive,
        };
        let mut bytes = Vec::new();
        let received = remote::receive_file(&api, &p.target, &request, &mut bytes, Some(MAX_FILE), None)
            .await
            .map_err(|e| match archive {
                Some(_) => format!(
                    "{}; for a larger directory run tar in the box with exec and read the archive with offset and length",
                    text(e)
                ),
                None => text(e),
            })?;
        let file_size = received.file_size.unwrap_or(offset + received.size);
        let (encoding, content) = encode(bytes, p.encoding.as_deref().unwrap_or("auto"))?;
        reply(&PullResult {
            path: p.path,
            offset,
            size: received.size,
            sha256: received.sha256,
            file_size,
            eof: offset + received.size >= file_size,
            mode: format!("{:o}", received.mode & 0o777),
            encoding: encoding.to_owned(),
            content,
        })
    }

    /// Deletes a box and its disk.
    #[tool]
    async fn delete_box(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<BoxParams>) -> Reply {
        let api = self.api(&context)?;
        api.delete(&p.target).await.map_err(text)?;
        reply(&serde_json::json!({ "deleted": p.target }))
    }

    /// Deletes every box of this API token on every node, and nothing else.
    #[tool]
    async fn sweep_boxes(&self, context: RequestContext<RoleServer>, Parameters(p): Parameters<SweepParams>) -> Reply {
        if !p.confirm {
            return Err("sweep deletes every box of this token; call it with confirm: true".into());
        }
        let api = self.api(&context)?;
        reply(&api.sweep().await.map_err(text)?)
    }
}

// The macro takes only literal strings.
#[tool_handler(
    router = self.tool_router,
    name = "proxbox",
    instructions = "Disposable Linux boxes (unprivileged LXC containers) on Proxmox VE. Create a box, run \
commands in it with exec, move files with push_file and pull_file, and delete it when done. A box is \
deleted after it has been idle for its lease (6 hours by default); every call on it renews the lease. \
Boxes reach the internet but not the Proxmox nodes or private networks."
)]
impl ServerHandler for Tools {}

/// Output of one stream: the first `MAX_OUTPUT` bytes, and a count of the
/// rest.
#[derive(Default)]
struct Captured {
    kept: Vec<u8>,
    omitted: u64,
}

impl Captured {
    fn push(&mut self, data: &[u8]) {
        let room = MAX_OUTPUT.saturating_sub(self.kept.len()).min(data.len());
        self.kept.extend_from_slice(&data[..room]);
        self.omitted += (data.len() - room) as u64;
    }
}

fn text(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// An archive format named as the tools take it: "tar", "tar.gz" or "tar.xz".
fn archive_format(name: &str) -> Result<Archive, String> {
    serde_json::from_value(serde_json::Value::String(name.to_owned()))
        .map_err(|_| format!("{name:?} is not an archive format: give \"tar\", \"tar.gz\" or \"tar.xz\""))
}

/// The bytes as `pull_file` returns them, with the encoding it used.
fn encode(bytes: Vec<u8>, wanted: &str) -> Result<(&'static str, String), String> {
    let base64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    match wanted {
        "base64" => Ok(("base64", base64(&bytes))),
        "utf-8" | "utf8" => String::from_utf8(bytes)
            .map(|text| ("utf-8", text))
            .map_err(|_| "the bytes are not valid UTF-8; ask for encoding \"base64\"".to_owned()),
        "auto" => Ok(match String::from_utf8(bytes) {
            Ok(text) => ("utf-8", text),
            Err(e) => ("base64", base64(e.as_bytes())),
        }),
        other => Err(format!("{other:?} is not an encoding: give \"auto\", \"utf-8\" or \"base64\"")),
    }
}
