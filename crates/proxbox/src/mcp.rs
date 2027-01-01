//! MCP tools: the box operations of the CLI, for AI agents.
//!
//! The tools are clients of a proxbox node, like the CLI. `proxbox mcp`
//! serves them over stdio with a saved context. The node service serves them
//! at `/mcp`, and `proxbox mcp --listen` serves them over HTTP from any
//! machine. Over HTTP each call uses the caller's own token against a node's
//! API, so authentication, permissions and forwarding to other nodes are the
//! same as for the CLI.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use proxbox_api::types::{
    Archive, BOXES_SINCE, BoxInfo, CloneRequest, CreateRequest, ErrorBody, ExecRequest, FILES_SINCE, Info, JobInfo,
    JobOutput, JobRequest, JobState, PullRequest, PushPart, PushRequest, ResizeRequest, STDOUT, SnapshotInfo,
    SnapshotRequest, SweepResult, WhoAmI,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ProgressNotificationParam;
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

impl Tools {
    /// The tools for `backend`, without those named in `disabled`.
    fn new(backend: Backend, disabled: &[String]) -> Self {
        let mut tool_router = Self::tool_router();
        for name in disabled {
            tool_router.remove_route(name);
        }
        Self { backend, tool_router }
    }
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
    /// A tool not to offer, such as sweep_boxes when several agents share
    /// one token. Repeat for more.
    #[arg(long = "disable-tool", value_name = "TOOL")]
    disabled: Vec<String>,
}

pub async fn run(context: Option<&str>, args: McpArgs) -> anyhow::Result<()> {
    if let Some(error) = unknown_tools(&args.disabled) {
        anyhow::bail!(error);
    }
    match args.listen {
        None => stdio(context, &args.disabled).await,
        Some(listen) => http(context, listen, args.allow_hosts, args.disabled).await,
    }
}

/// An error naming the first entry of `names` that is not a tool, if any.
/// A misspelt name would otherwise leave the tool it meant to disable on offer.
pub fn unknown_tools(names: &[String]) -> Option<String> {
    let known: Vec<String> = Tools::tool_router().list_all().into_iter().map(|t| t.name.into_owned()).collect();
    let unknown = names.iter().find(|name| !known.contains(name))?;
    Some(format!("there is no tool {unknown}; the tools are {}", known.join(", ")))
}

/// Serves the tools over stdio with the selected context.
async fn stdio(context: Option<&str>, disabled: &[String]) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    let tools = Tools::new(Backend::Context(Arc::new(api)), disabled);
    let running = tools.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}

/// Serves the tools at `http://LISTEN/mcp` for the node of the context. The
/// server keeps no token: each request's own goes to the node, so the node
/// decides what the caller may do. Plain HTTP, so the token crosses the
/// network between the caller and this server in the clear: listen on
/// loopback or a private network only.
async fn http(
    context: Option<&str>,
    listen: SocketAddr,
    extra_hosts: Vec<String>,
    disabled: Vec<String>,
) -> anyhow::Result<()> {
    let (base, fingerprint) = resolve_node(context)?;
    let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(str::to_owned).into();
    if !listen.ip().is_unspecified() {
        hosts.push(listen.ip().to_string());
    }
    hosts.extend(extra_hosts);
    let node = (base.clone(), fingerprint.clone());
    let app = axum::Router::new()
        .route_service("/mcp", http_service(base.clone(), fingerprint, hosts, disabled))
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
        let code = match status.as_u16() {
            401 => "unauthorized",
            403 => "forbidden",
            _ => "failed",
        };
        (status, axum::Json(ErrorBody { error, code: Some(code.to_owned()) })).into_response()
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
/// each call anywhere: tools for the node at `base` without those in
/// `disabled`, a `Host` check against `allowed_hosts` to stop DNS
/// rebinding, and JSON answers.
pub fn http_service(
    base: String,
    fingerprint: Option<String>,
    allowed_hosts: Vec<String>,
    disabled: Vec<String>,
) -> StreamableHttpService<Tools, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_BODY)
        .with_allowed_hosts(allowed_hosts);
    StreamableHttpService::new(
        move || {
            let backend = Backend::Node { base: base.clone(), fingerprint: fingerprint.clone() };
            Ok(Tools::new(backend, &disabled))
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
// Unknown fields are refused, not dropped: a caller that sends the removed
// `keep` must not get an expiring box it thinks is kept.
#[serde(deny_unknown_fields)]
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
    /// Proxmox node to create the box on. Default: the online node with the most free memory and least CPU load.
    node: Option<String>,
    /// Idle time before the box is deleted, for example 30m or 6h. Default 6h, at most the node's maximum box age (1d by default).
    ttl: Option<String>,
    /// Any unique string. A retry with the same request_id returns the same box instead of making another.
    request_id: Option<String>,
    /// Labels to find the box by later, for example {"project": "web"}.
    labels: Option<BTreeMap<String, String>>,
    /// User that exec, push_file and pull_file use when they name none. Default: root.
    user: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListParams {
    /// Only boxes with all of these labels.
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct BoxList {
    boxes: Vec<BoxInfo>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoxParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Deleted {
    /// The box ID or name that was deleted.
    deleted: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// The command and its arguments, run directly, not through a shell. Give this or command.
    argv: Option<Vec<String>>,
    /// A shell command line, run with bash -lc (sh -lc without bash). Give this or argv.
    command: Option<String>,
    /// Text given to the command on standard input. Default: none.
    stdin: Option<String>,
    /// User name or uid in the box. Default: the box's user, root unless create_box named one.
    user: Option<String>,
    /// Working directory in the box. Default: /.
    cwd: Option<String>,
    /// Extra environment variables, for example {"RUST_LOG": "debug"}.
    env: Option<BTreeMap<String, String>>,
    /// Stop the command after this many seconds; the exit code is then 124. Default: no limit.
    timeout_secs: Option<u64>,
    /// Wait at most this long for the command, default 45 seconds, at most 600. A command still running then goes on as a job: read it with job_output. Gateways often stop a call after 60 seconds, so keep it lower behind one.
    wait_secs: Option<u64>,
    /// Start the command as a job and return at once, as wait_secs 0.
    #[serde(default)]
    background: bool,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExecResult {
    /// "exited", "timed_out", "killed", "failed", or "running" when the command goes on as a job.
    state: String,
    /// The command's exit code; 124 when timeout_secs stopped it; null while it runs.
    exit_code: Option<i32>,
    timed_out: bool,
    /// Standard output as UTF-8 (invalid bytes replaced), at most 1 MiB.
    stdout: String,
    /// Standard error as UTF-8 (invalid bytes replaced), at most 1 MiB.
    stderr: String,
    /// Bytes of standard output not in this answer: past 1 MiB, or written after it.
    stdout_omitted: u64,
    /// Bytes of standard error not in this answer.
    stderr_omitted: u64,
    /// The job that ran the command, for job_output and kill_job. None on nodes before 0.7.
    job: Option<String>,
    /// Offsets for job_output to read on from.
    stdout_next: u64,
    stderr_next: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct JobParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Job ID, from exec.
    job: String,
    /// Read standard output from here: stdout_next of the last answer. Default 0.
    stdout_offset: Option<u64>,
    /// Read standard error from here. Default 0.
    stderr_offset: Option<u64>,
    /// Wait up to this many seconds (at most 30) for new output or the end. Default 0.
    wait_secs: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct KillParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Job ID.
    job: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct JobList {
    jobs: Vec<JobInfo>,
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
    /// User name or uid in the box that writes and owns the file. Default: the box's user.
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
    /// User name or uid in the box that reads the file. Default: the box's user.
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
    /// Must be true: sweep deletes every box of this API token, or with labels every box that has them.
    confirm: bool,
    /// Only boxes with all of these labels.
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResizeParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// CPU cores.
    cpu: Option<u32>,
    /// Memory in GB.
    mem_gb: Option<u32>,
    /// Root disk in GB. Disks only grow.
    disk_gb: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloneParams {
    /// Box ID or name to copy.
    #[serde(rename = "box")]
    target: String,
    /// Name of the new box.
    name: Option<String>,
    /// Copy the box as it was at this snapshot instead of as it is now.
    snapshot: Option<String>,
    /// Idle time before the new box is deleted, for example 6h, at most the node's maximum box age. Default: the node's default.
    ttl: Option<String>,
    /// Labels of the new box. Default: the source's.
    labels: Option<BTreeMap<String, String>>,
    /// Any unique string; a retry with the same request_id returns the same box.
    request_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SnapshotParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Snapshot name: 2 to 40 letters, digits, '-' and '_', starting with a letter.
    name: String,
    /// Optional note.
    description: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SnapshotNameParams {
    /// Box ID or name.
    #[serde(rename = "box")]
    target: String,
    /// Snapshot name.
    name: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SnapshotList {
    snapshots: Vec<SnapshotInfo>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Done {
    /// What was done, in a few words.
    done: String,
}

/// A tool's answer: the value as structured content with its JSON text, or
/// an error the agent sees as the tool failing.
type Reply<T> = Result<Json<T>, String>;

/// How long `create_box` waits before it tells the agent to ask again:
/// below the 60 seconds many gateways allow one call.
const CREATE_WAIT: Duration = Duration::from_secs(45);

/// Default and largest `wait_secs` of `exec`.
const EXEC_WAIT: u64 = 45;
const EXEC_WAIT_MAX: u64 = 600;

/// Runs a shell command line as `exec`'s `command` does.
const SHELL: &str = "if command -v bash >/dev/null 2>&1; then exec bash -lc \"$1\"; fi; exec sh -lc \"$1\"";

#[tool_router]
impl Tools {
    #[tool(description = "Creates a box and waits until it runs. Returns the box: id, name, node, status, \
        cpu, mem_gb, disk_gb, labels and lease. Ask for the disk you need now, not the most you might need: \
        a disk larger than the node's free storage is refused (no_space), and every box shares that storage. \
        resize_box grows a disk later. If it takes longer than 45 seconds \
        (pulling a new image can), the call fails with a message: call create_box again with the same \
        request_id to get the box.")]
    async fn create_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<CreateParams>,
    ) -> Result<Json<BoxInfo>, String> {
        let api = self.api(&context)?;
        let ttl_secs = p.ttl.as_deref().map(crate::cli::parse_ttl).transpose()?;
        let labels = p.labels.unwrap_or_default();
        if !labels.is_empty() || p.user.is_some() {
            remote::require_node(&api, BOXES_SINCE, "labels and user").await.map_err(text)?;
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
            keep: false,
            labels,
            user: p.user,
        };
        let request_id = request.request_id.clone();
        let progress = Progress::new(&context);
        // The create goes on in its own task when this call gives up, so a
        // retry with the same request ID finds the box.
        let mut task = tokio::spawn(async move { api.create(&request, |step| progress.send(step)).await });
        match tokio::time::timeout(CREATE_WAIT, &mut task).await {
            Ok(joined) => Ok(Json(joined.map_err(|e| e.to_string())?.map_err(text)?)),
            Err(_) => Err(format!(
                "the box is still being created after {}s (pulling a new image can take minutes); \
                 call create_box again with request_id {request_id:?} to get it",
                CREATE_WAIT.as_secs()
            )),
        }
    }

    #[tool(description = "Lists the boxes of every API token of this token's Proxmox user on every node, \
        optionally only those with all of the given labels. Each box has owner, the token that made it; \
        only boxes this token owns take exec, files, jobs, delete and the other box tools. Returns \
        {boxes: [...]}.")]
    async fn list_boxes(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<ListParams>,
    ) -> Result<Json<BoxList>, String> {
        let api = self.api(&context)?;
        let labels = p.labels.unwrap_or_default();
        let boxes = api.list(&labels).await.map_err(text)?;
        // Nodes before 0.7 ignore the filter.
        Ok(Json(BoxList { boxes: boxes.into_iter().filter(|b| b.has_labels(&labels)).collect() }))
    }

    #[tool(description = "Who this token is, what its boxes use (boxes, memory, CPU, disk), the default \
        image, the nodes with their free memory and CPU load, and what boxes cannot do. Read it before \
        planning work.")]
    async fn info(&self, context: RequestContext<RoleServer>) -> Result<Json<Info>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "info").await.map_err(text)?;
        Ok(Json(api.info().await.map_err(text)?))
    }

    #[tool(description = "Runs a command in a box: argv directly, or command as a shell line. Waits up to \
        wait_secs (default 45) for it; a command still running then goes on as a job (state \"running\") \
        whose output job_output reads. A non-zero exit code is a result, not an error. Returns {state, \
        exit_code, timed_out, stdout, stderr, stdout_omitted, stderr_omitted, job, stdout_next, stderr_next}.")]
    async fn exec(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<ExecParams>,
    ) -> Result<Json<ExecResult>, String> {
        let api = self.api(&context)?;
        let argv = match (p.argv, p.command) {
            (Some(argv), None) if !argv.is_empty() => argv,
            (None, Some(command)) => {
                ["sh", "-c", SHELL, "proxbox-exec"].map(str::to_owned).into_iter().chain([command]).collect()
            }
            _ => return Err("give argv or command, not both or neither".into()),
        };
        let env = p.env.unwrap_or_default();
        let request = ExecRequest { argv, user: p.user, timeout_secs: p.timeout_secs, tty: None, cwd: p.cwd, env };
        if !remote::node_since(&api, BOXES_SINCE).await.map_err(text)? {
            if request.cwd.is_some() || !request.env.is_empty() || p.background || p.wait_secs.is_some() {
                return Err("the node runs proxbox before 0.7; cwd, env, background and wait_secs need 0.7".into());
            }
            return exec_streaming(&api, &p.target, request, p.stdin).await;
        }
        let job = api.start_job(&p.target, &JobRequest { exec: request, stdin: p.stdin }).await.map_err(text)?;
        let wait = if p.background { 0 } else { p.wait_secs.unwrap_or(EXEC_WAIT).min(EXEC_WAIT_MAX) };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
        // Wait for the end with reads past any output, at most 25 seconds
        // each, so no one request to the node runs long.
        let past = 1 << 62;
        let mut state = job.state;
        while state == JobState::Running {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs();
            if left == 0 {
                break;
            }
            state = api.job(&p.target, &job.id, past, past, left.min(25)).await.map_err(text)?.job.state;
        }
        let out = api.job(&p.target, &job.id, 0, 0, 0).await.map_err(text)?;
        Ok(Json(exec_result(out)))
    }

    #[tool(description = "A job's state and output from the offsets given (stdout_next and stderr_next of \
        the last answer). With wait_secs (at most 30) waits for new output or the end. Each stream keeps \
        its last 8 MiB; an answer holds at most 1 MiB of each.")]
    async fn job_output(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<JobParams>,
    ) -> Result<Json<JobOutput>, String> {
        let api = self.api(&context)?;
        let wait = p.wait_secs.unwrap_or(0).min(30);
        let out = api
            .job(&p.target, &p.job, p.stdout_offset.unwrap_or(0), p.stderr_offset.unwrap_or(0), wait)
            .await
            .map_err(text)?;
        Ok(Json(out))
    }

    /// Lists the jobs this token started in a box, oldest first.
    #[tool]
    async fn list_jobs(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<BoxParams>,
    ) -> Result<Json<JobList>, String> {
        let api = self.api(&context)?;
        Ok(Json(JobList { jobs: api.jobs(&p.target).await.map_err(text)? }))
    }

    /// Stops a job's command: SIGTERM to its process group, SIGKILL 2 seconds later.
    #[tool]
    async fn kill_job(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<KillParams>,
    ) -> Result<Json<JobInfo>, String> {
        let api = self.api(&context)?;
        let mut info = api.kill_job(&p.target, &p.job).await.map_err(text)?;
        let past = 1 << 62;
        for _ in 0..3 {
            if info.state != JobState::Running {
                break;
            }
            info = api.job(&p.target, &p.job, past, past, 5).await.map_err(text)?.job;
        }
        Ok(Json(info))
    }

    #[tool(description = "Writes a file into a box. The file appears only after its size and SHA-256 \
        match, and replaces an existing file. One call carries at most 16 MiB; send a larger file in \
        parts with upload, offset and last. With extract, the content is a tar, tar.gz or tar.xz \
        archive unpacked into the directory path. Returns {path, size, sha256, file_size, complete}.")]
    async fn push_file(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<PushParams>,
    ) -> Result<Json<PushResult>, String> {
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
        Ok(Json(PushResult { path: sent.path, size, sha256, file_size: sent.file_size, complete: last }))
    }

    #[tool(description = "Reads a regular file from a box, checked against its SHA-256. One call \
        returns at most 16 MiB; read a larger file in ranges with offset and length until eof is \
        true. With archive, returns the directory path as a tar, tar.gz or tar.xz archive in base64. \
        Returns {path, offset, size, sha256, file_size, eof, mode, encoding, content}; content is \
        UTF-8 text or base64 as encoding says.")]
    async fn pull_file(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<PullParams>,
    ) -> Result<Json<PullResult>, String> {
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
        Ok(Json(PullResult {
            path: p.path,
            offset,
            size: received.size,
            sha256: received.sha256,
            file_size,
            eof: offset + received.size >= file_size,
            mode: format!("{:o}", received.mode & 0o777),
            encoding: encoding.to_owned(),
            content,
        }))
    }

    #[tool(description = "Changes a running box's CPU cores and memory, and grows its disk (disks only \
        grow). Returns the box.")]
    async fn resize_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<ResizeParams>,
    ) -> Result<Json<BoxInfo>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "resize_box").await.map_err(text)?;
        let request = ResizeRequest { cpu: p.cpu, mem_gb: p.mem_gb, disk_gb: p.disk_gb };
        Ok(Json(api.resize(&p.target, &request).await.map_err(text)?))
    }

    #[tool(description = "Makes a new box with a full copy of a box's disk, as it is now or at a snapshot, \
        on the same node: set up one box, then clone it instead of setting up each. Needs storage that \
        can snapshot (LVM-thin, ZFS) for a running source. Returns the new box.")]
    async fn clone_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<CloneParams>,
    ) -> Result<Json<BoxInfo>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "clone_box").await.map_err(text)?;
        let ttl_secs = p.ttl.as_deref().map(crate::cli::parse_ttl).transpose()?;
        let request = CloneRequest {
            request_id: p.request_id.unwrap_or_else(|| digest::random_hex(16)),
            name: p.name,
            snapshot: p.snapshot,
            ttl_secs,
            keep: false,
            labels: p.labels,
        };
        Ok(Json(api.clone_box(&p.target, &request).await.map_err(text)?))
    }

    /// Lists a box's snapshots, oldest first.
    #[tool]
    async fn list_snapshots(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<BoxParams>,
    ) -> Result<Json<SnapshotList>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "list_snapshots").await.map_err(text)?;
        Ok(Json(SnapshotList { snapshots: api.snapshots(&p.target).await.map_err(text)? }))
    }

    /// Takes a snapshot of a box's disk and config, to roll back to or clone from later.
    #[tool]
    async fn snapshot_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<SnapshotParams>,
    ) -> Result<Json<SnapshotInfo>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "snapshot_box").await.map_err(text)?;
        let request = SnapshotRequest { name: p.name, description: p.description.unwrap_or_default() };
        Ok(Json(api.snapshot(&p.target, &request).await.map_err(text)?))
    }

    /// Puts a box back to a snapshot; the box restarts, so running commands and jobs end.
    #[tool]
    async fn rollback_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<SnapshotNameParams>,
    ) -> Result<Json<BoxInfo>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "rollback_box").await.map_err(text)?;
        Ok(Json(api.rollback(&p.target, &p.name).await.map_err(text)?))
    }

    /// Deletes a snapshot of a box.
    #[tool]
    async fn delete_snapshot(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<SnapshotNameParams>,
    ) -> Result<Json<Done>, String> {
        let api = self.api(&context)?;
        remote::require_node(&api, BOXES_SINCE, "delete_snapshot").await.map_err(text)?;
        api.delete_snapshot(&p.target, &p.name).await.map_err(text)?;
        Ok(Json(Done { done: format!("deleted snapshot {} of {}", p.name, p.target) }))
    }

    /// Deletes a box and its disk.
    #[tool]
    async fn delete_box(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<BoxParams>,
    ) -> Result<Json<Deleted>, String> {
        let api = self.api(&context)?;
        api.delete(&p.target).await.map_err(text)?;
        Ok(Json(Deleted { deleted: p.target }))
    }

    #[tool(description = "Deletes every box of this API token on every node, or with labels only the boxes \
        that have all of them, and nothing else. Needs confirm: true. Several agents may share one token: \
        prefer labels or delete_box.")]
    async fn sweep_boxes(
        &self,
        context: RequestContext<RoleServer>,
        Parameters(p): Parameters<SweepParams>,
    ) -> Result<Json<SweepResult>, String> {
        if !p.confirm {
            return Err("sweep deletes every box of this token; call it with confirm: true".into());
        }
        let api = self.api(&context)?;
        let labels = p.labels.unwrap_or_default();
        if !labels.is_empty() {
            // A node before 0.7 would ignore the labels and delete every box.
            remote::require_node(&api, BOXES_SINCE, "sweep_boxes with labels").await.map_err(text)?;
        }
        Ok(Json(api.sweep(&labels).await.map_err(text)?))
    }
}

// The macro takes only literal strings.
#[tool_handler(
    router = self.tool_router,
    name = "proxbox",
    instructions = "Disposable Linux boxes (unprivileged LXC containers) on Proxmox VE. Read info first for \
the nodes and what boxes cannot do. Create a box, run commands in it with exec (long ones go on as jobs: job_output), move \
files with push_file and pull_file, and delete it when done. Set a box up once, then clone_box it, or \
snapshot_box it before risky work. Label boxes to find and sweep your own: several agents may share one \
token. A box is deleted after it has been idle for its lease (6 hours by default); every call on it, and \
every running job, renews the lease. A box is also deleted at the node's maximum box age (1 day by default) however \
much it is used: make a new box for each task. Boxes reach the internet but not the Proxmox nodes or private networks."
)]
impl ServerHandler for Tools {}

/// Runs `request` over the exec WebSocket, as nodes before 0.7 need.
async fn exec_streaming(api: &Api, target: &str, request: ExecRequest, stdin: Option<String>) -> Reply<ExecResult> {
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel(1);
    if let Some(stdin) = stdin {
        // Room for one chunk: this never waits.
        let _ = stdin_tx.try_send(remote::Input::Data(stdin.into_bytes()));
    }
    drop(stdin_tx);
    let mut out = Captured::default();
    let mut err = Captured::default();
    let exit = remote::run_exec(api, target, &request, stdin_rx, |tag, data| {
        if tag == STDOUT {
            out.push(data)
        } else {
            err.push(data)
        }
        Ok(())
    })
    .await
    .map_err(text)?;
    Ok(Json(ExecResult {
        state: if exit.timed_out { "timed_out" } else { "exited" }.to_owned(),
        exit_code: Some(exit.code),
        timed_out: exit.timed_out,
        stdout_next: out.kept.len() as u64,
        stderr_next: err.kept.len() as u64,
        stdout: String::from_utf8_lossy(&out.kept).into_owned(),
        stderr: String::from_utf8_lossy(&err.kept).into_owned(),
        stdout_omitted: out.omitted,
        stderr_omitted: err.omitted,
        job: None,
    }))
}

/// `exec`'s answer from a job's state and output.
fn exec_result(out: JobOutput) -> ExecResult {
    let state =
        serde_json::to_value(out.job.state).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
    // Bytes the stream has that this answer does not hold.
    let missing = |offset: u64, next: u64, end: u64| end.saturating_sub(next.saturating_sub(offset));
    ExecResult {
        state,
        exit_code: out.job.exit_code,
        timed_out: out.job.state == JobState::TimedOut,
        stdout_omitted: missing(out.stdout_offset, out.stdout_next, out.stdout_end),
        stderr_omitted: missing(out.stderr_offset, out.stderr_next, out.stderr_end),
        stdout_next: out.stdout_next,
        stderr_next: out.stderr_next,
        stdout: out.stdout,
        stderr: out.stderr,
        job: Some(out.job.id),
    }
}

/// Sends MCP progress notifications for a call whose client asked for them.
#[derive(Clone)]
struct Progress {
    peer: rmcp::Peer<RoleServer>,
    token: Option<rmcp::model::ProgressToken>,
    step: Arc<std::sync::atomic::AtomicU32>,
}

impl Progress {
    fn new(context: &RequestContext<RoleServer>) -> Self {
        Self { peer: context.peer.clone(), token: context.meta.get_progress_token(), step: Arc::default() }
    }

    fn send(&self, message: &str) {
        let Some(token) = self.token.clone() else { return };
        let n = self.step.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let param = ProgressNotificationParam::new(token, f64::from(n)).with_message(message);
        let peer = self.peer.clone();
        tokio::spawn(async move {
            let _ = peer.notify_progress(param).await;
        });
    }
}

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
