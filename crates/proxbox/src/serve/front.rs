//! The network-facing half of `proxbox serve`. It runs as the `proxbox`
//! user, checks each caller's Proxmox API token, reads with the caller's own
//! token, and asks the worker for every change.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use futures_util::StreamExt;
use proxbox_api::pve::{Pve, Resource, segment};
use proxbox_api::types::{
    API_VERSION, BoxInfo, CloneRequest, CreateEvent, CreateRequest, ErrorBody, Info, JobOutput, JobRequest, NDJSON,
    POOL, ResizeRequest, SnapshotInfo, SnapshotRequest, SweepFailure, SweepRequest, SweepResult, Usage, WhoAmI,
};
use serde_json::{Value, json};

use super::fdpass::FdSender;
use super::forward::{self, PeerAcceptor, PeerCert, Peers};
use super::ipc::{self, ErrorKind, FrontInit, SnapshotAction, WorkerClient, WorkerOp, WorkerReply};
use super::jobs::Jobs;
use super::worker::{box_info, meta_of, validate_labels};
use super::{FRONT_FD, FRONT_FDS_FD, stream};
use crate::paths;
use crate::settings::Settings;

/// Privileges on `/pool/proxbox` that every box command needs. They make up
/// the `ProxboxUser` role that `proxbox init` creates.
const USER_PRIVILEGES: [&str; 3] = ["VM.Audit", "VM.Console", "Pool.Audit"];

/// What boxes cannot do, as `/api/v1/info` tells agents planning work.
const LIMITS: [&str; 5] = [
    "Boxes are unprivileged LXC containers: no kernel modules, no loop or block devices, no nested VMs.",
    "perf and other kernel profiling are not available (the host keeps perf_event_paranoid high).",
    "Boxes reach the internet but not the Proxmox nodes, other boxes or private networks.",
    "Background jobs and their output live on the box's node: a service restart ends the output (the command may go on).",
    "Images are plain OCI images, often without curl, ip or procps: install what a task needs first.",
];

#[derive(Clone)]
struct AppState {
    worker: WorkerClient,
    pve: Pve,
    node: String,
    peers: Arc<Peers>,
    settings: Arc<Settings>,
    jobs: Arc<Jobs>,
}

pub async fn run() -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        bail!("the front must not run as root; start `proxbox serve` instead");
    }
    // SAFETY: the worker starts the front with its sockets on FRONT_FD and
    // FRONT_FDS_FD and nothing else in this process owns those descriptors.
    let (socket, fds) =
        unsafe { (std::os::unix::net::UnixStream::from_raw_fd(FRONT_FD), OwnedFd::from_raw_fd(FRONT_FDS_FD)) };
    socket.set_nonblocking(true)?;
    let (mut reader, writer) = ipc::split(tokio::net::UnixStream::from_std(socket)?);
    let init: FrontInit = ipc::read_line(&mut reader).await?.context("the worker sent no settings")?;
    // The worker made the descriptor socket non-blocking; the flag came with it.
    let worker = WorkerClient::start(reader, writer, FdSender::new(fds)?);

    let _ = (*proxbox_api::tls::provider()).clone().install_default();
    let pve = Pve::connect(paths::PVE_API, &init.pve_fingerprint, String::new())?;
    let addr: SocketAddr = init
        .settings
        .listen
        .parse()
        .with_context(|| format!("listen address {:?} is not valid", init.settings.listen))?;
    let tls =
        forward::server_config(&init.tls_cert_pem, &init.tls_key_pem).context("cannot load the node certificate")?;
    let acceptor = PeerAcceptor(RustlsAcceptor::new(RustlsConfig::from_config(Arc::new(tls))));
    // Every node listens on the same port: the settings are cluster-wide.
    let peers = Peers::new(worker.clone(), init.node.clone(), addr.port(), &init.peer_cert_pem, &init.peer_key_pem)
        .context("cannot load the node's cluster certificate")?;

    // Each MCP call goes back to this node's own API with the caller's token,
    // so the tools see exactly what the REST API allows that token.
    let mcp_service = super::mcp_http::service(addr, &init.node, &init.pve_fingerprint, &init.settings);
    let state = AppState {
        worker,
        pve,
        node: init.node,
        peers: Arc::new(peers),
        settings: Arc::new(init.settings),
        jobs: Arc::default(),
    };
    let mcp = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), require_token));
    let app = Router::new()
        .route("/api/v1/version", get(version))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/info", get(info))
        .route("/api/v1/boxes", get(list).post(create))
        .route("/api/v1/boxes/{key}", axum::routing::delete(delete))
        .route("/api/v1/sweep", post(sweep))
        .route("/api/v1/boxes/{key}/exec", get(exec))
        .route("/api/v1/boxes/{key}/push", get(push))
        .route("/api/v1/boxes/{key}/pull", get(pull))
        .route("/api/v1/boxes/{key}/resize", post(resize))
        .route("/api/v1/boxes/{key}/clone", post(clone_box))
        .route("/api/v1/boxes/{key}/snapshots", get(snapshots).post(snapshot_create))
        .route("/api/v1/boxes/{key}/snapshots/{name}", axum::routing::delete(snapshot_delete))
        .route("/api/v1/boxes/{key}/snapshots/{name}/rollback", post(snapshot_rollback))
        .route("/api/v1/boxes/{key}/jobs", get(jobs_list).post(job_start))
        .route("/api/v1/boxes/{key}/jobs/{job}", get(job_read))
        .route("/api/v1/boxes/{key}/jobs/{job}/kill", post(job_kill))
        .merge(mcp)
        .with_state(state);

    eprintln!("[front] listening on {addr}");
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(app.into_make_service())
        .await
        .context("the HTTPS listener failed")?;
    Ok(())
}

/// Refuses `/mcp` requests without a valid token with the `ProxboxUser`
/// privileges, before the MCP layer sees them, so clients get a plain 401
/// or 403.
async fn require_token(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // A copy: the request body is not Sync, so a borrow of the request
    // cannot be held across the check.
    let headers = request.headers().clone();
    let checked = async { authenticate(&state, &headers).await?.require_user_role() }.await;
    match checked {
        Ok(()) => next.run(request).await,
        Err(e) => e.into_response(),
    }
}

/// An error with the HTTP status the client sees.
pub struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1, code: Some(code_of(self.0).to_owned()) })).into_response()
    }
}

impl From<proxbox_api::pve::PveError> for ApiError {
    fn from(e: proxbox_api::pve::PveError) -> Self {
        Self(StatusCode::BAD_GATEWAY, e.to_string())
    }
}

impl From<ipc::WorkerError> for ApiError {
    fn from(e: ipc::WorkerError) -> Self {
        let status = match e.kind {
            ErrorKind::Invalid => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::NoSpace => StatusCode::INSUFFICIENT_STORAGE,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::Failed => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(status, e.message)
    }
}

/// A caller whose token Proxmox accepted.
struct Caller {
    token_id: String,
    pve: Pve,
    privileges: Vec<String>,
    /// The cluster's maximum box age, for the boxes this caller reads.
    max_age_secs: u64,
}

impl Caller {
    fn require_user_role(&self) -> Result<(), ApiError> {
        let missing: Vec<&str> =
            USER_PRIVILEGES.into_iter().filter(|p| !self.privileges.iter().any(|have| have == p)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(ApiError(
            StatusCode::FORBIDDEN,
            format!(
                "token {} lacks {} on /pool/{POOL}; grant it the ProxboxUser role there",
                self.token_id,
                missing.join(", ")
            ),
        ))
    }
}

/// Checks the caller's Proxmox API token by asking the local Proxmox API for
/// the token's own privileges.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<Caller, ApiError> {
    let unauthorised = |m: &str| ApiError(StatusCode::UNAUTHORIZED, m.to_owned());
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| unauthorised("send a Proxmox API token: Authorization: PVEAPIToken=USER@REALM!NAME=SECRET"))?;
    let token =
        header.strip_prefix("PVEAPIToken=").ok_or_else(|| unauthorised("only Proxmox API tokens are accepted"))?;
    let (token_id, secret) = token.rsplit_once('=').ok_or_else(|| unauthorised("malformed API token"))?;
    let well_formed = token_id.contains('@')
        && token_id.contains('!')
        && !secret.is_empty()
        && !token.chars().any(|c| c.is_whitespace() || c.is_control());
    if !well_formed {
        return Err(unauthorised("malformed API token"));
    }
    let pve = state.pve.with_authorization(header.to_owned());
    let privileges = match pve.privileges(&format!("/pool/{POOL}")).await {
        Ok(privileges) => privileges,
        Err(e) if e.status() == Some(401) => return Err(unauthorised("Proxmox rejected the API token")),
        Err(e) => return Err(e.into()),
    };
    Ok(Caller { token_id: token_id.to_owned(), pve, privileges, max_age_secs: state.settings.max_age_secs })
}

async fn version(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "api": API_VERSION, "version": env!("CARGO_PKG_VERSION"), "node": state.node }))
}

async fn whoami(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<WhoAmI>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    let can_create = caller.require_user_role().is_ok();
    Ok(Json(WhoAmI {
        token_id: caller.token_id,
        node: state.node,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        can_create,
    }))
}

/// The Proxmox user of a token ID: `kieran@pve` for `kieran@pve!laptop`.
fn user_of(token_id: &str) -> &str {
    token_id.split_once('!').map_or(token_id, |(user, _)| user)
}

/// The boxes of every token of the caller's Proxmox user, read with the
/// caller's own token. The resource list finds them; name and status come
/// from each container, because the list is a cache that lags behind starts
/// and stops.
async fn user_boxes(caller: &Caller) -> Result<Vec<BoxInfo>, ApiError> {
    let resources = caller.pve.guests().await?.into_iter().filter(Resource::is_box);
    read_boxes(caller, resources).await
}

/// How many container reads `read_boxes` keeps in flight. Reading them one
/// after another made every request take two Proxmox API calls per box.
const PARALLEL_READS: usize = 8;

/// The caller's user's boxes among `resources`, each read from its own
/// config and status, sorted by creation time.
async fn read_boxes(caller: &Caller, resources: impl Iterator<Item = Resource>) -> Result<Vec<BoxInfo>, ApiError> {
    let user = user_of(&caller.token_id);
    let reads = resources.filter_map(|resource| {
        let (Some(node), Some(vmid)) = (resource.node, resource.vmid) else { return None };
        Some(async move {
            let config = caller.pve.lxc_config(&node, vmid).await?;
            let status = caller.pve.lxc_status(&node, vmid).await?;
            Ok::<_, proxbox_api::pve::PveError>((node, vmid, config, status))
        })
    });
    let results: Vec<_> = futures_util::stream::iter(reads).buffer_unordered(PARALLEL_READS).collect().await;
    let mut boxes = Vec::new();
    for result in results {
        let (node, vmid, config, status) = match result {
            Ok(found) => found,
            // The box went away or the caller may not read it: not theirs to list.
            Err(e) if matches!(e.status(), Some(403 | 404 | 500)) => continue,
            Err(e) => return Err(e.into()),
        };
        if let Some(m) = meta_of(&config)
            && user_of(&m.owner) == user
        {
            boxes.push(box_info(&m, vmid, &node, &config, status, caller.max_age_secs));
        }
    }
    boxes.sort_by_key(|b| b.created);
    Ok(boxes)
}

/// The caller's own boxes: those its token made.
async fn owned_boxes(caller: &Caller) -> Result<Vec<BoxInfo>, ApiError> {
    Ok(user_boxes(caller).await?.into_iter().filter(|b| b.owner == caller.token_id).collect())
}

/// Who the caller is, what its boxes use, the cluster's nodes and what
/// boxes cannot do.
async fn info(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Info>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    let can_create = caller.require_user_role().is_ok();
    let boxes = if can_create { owned_boxes(&caller).await? } else { Vec::new() };
    let nodes = match state.worker.call(WorkerOp::Nodes).await? {
        WorkerReply::Nodes(nodes) => nodes,
        other => return Err(unexpected(&other)),
    };
    let s = &state.settings;
    Ok(Json(Info {
        token_id: caller.token_id,
        node: state.node.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        can_create,
        usage: Usage {
            boxes: u32::try_from(boxes.len()).unwrap_or(u32::MAX),
            cpu: boxes.iter().fold(0, |sum, b| sum.saturating_add(b.cpu)),
            mem_gb: boxes.iter().fold(0, |sum, b| sum.saturating_add(b.mem_gb)),
            disk_gb: boxes.iter().fold(0, |sum, b| sum.saturating_add(b.disk_gb)),
        },
        default_image: s.default_image.clone(),
        default_ttl_secs: s.default_ttl_secs,
        max_age_secs: s.max_age_secs,
        nodes,
        limits: LIMITS
            .into_iter()
            .map(str::to_owned)
            .chain([format!(
                "A box is deleted {} after it is made, however much it is used: make a new box for each task.",
                crate::cli::duration_text(s.max_age_secs),
            )])
            .collect(),
    }))
}

/// `label=key=value` pairs from a query string, URL-decoded.
fn labels_in(query: Option<&str>) -> Result<BTreeMap<String, String>, ApiError> {
    let mut labels = BTreeMap::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if name != "label" {
            continue;
        }
        let (key, wanted) = value
            .split_once('=')
            .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, format!("label {value:?} must be key=value")))?;
        if labels.insert(key.to_owned(), wanted.to_owned()).is_some() {
            return Err(ApiError(StatusCode::BAD_REQUEST, format!("label {key} is given twice")));
        }
    }
    Ok(labels)
}

/// The boxes of every token of the caller's user, each with its owner;
/// `?label=key=value` (repeatable) keeps those with every label.
async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Json<Vec<BoxInfo>>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let wanted = labels_in(query.as_deref())?;
    Ok(Json(user_boxes(&caller).await?.into_iter().filter(|b| b.has_labels(&wanted)).collect()))
}

/// Creates a box on the node `--node` names, else on the online node with
/// the most free memory and least CPU load. Another node's create goes to
/// that node. With `Accept: application/x-ndjson` it answers with one JSON
/// line per step, then the box: pulling an image can take minutes.
async fn create(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Json(mut request): Json<CreateRequest>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    validate_labels(&request.labels).map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    let forwarded = state.peers.forwarded(&headers, &peer).await?;
    let node = match request.node.take() {
        Some(node) => node,
        None => match state.worker.call(WorkerOp::Place).await? {
            WorkerReply::Placed { node } => node,
            other => return Err(unexpected(&other)),
        },
    };
    request.node = Some(node.clone());
    let steps = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains(NDJSON));
    if node != state.node {
        if forwarded {
            return Err(not_here(&state, &node));
        }
        let body = serde_json::to_value(&request).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
        if !steps {
            return state.peers.json(&node, Method::POST, "/api/v1/boxes", &headers, Some(&body)).await;
        }
        // The other node answers in one piece; report that one step here.
        let peers = state.peers.clone();
        return Ok(create_events(move |tx| async move {
            let message = format!("creating the box on node {node}");
            let _ = tx.send(CreateEvent::Progress { step: "create".into(), message }).await;
            match peers.call(&node, Method::POST, "/api/v1/boxes", &headers, Some(&body)).await {
                Ok((status, bytes)) if status.is_success() => match serde_json::from_slice::<BoxInfo>(&bytes) {
                    Ok(info) => CreateEvent::Created { info },
                    Err(e) => {
                        CreateEvent::Error { error: format!("node {node} sent {e}"), code: Some("failed".into()) }
                    }
                },
                Ok((_, bytes)) => match serde_json::from_slice::<ErrorBody>(&bytes) {
                    Ok(body) => CreateEvent::Error { error: body.error, code: body.code },
                    Err(_) => CreateEvent::Error { error: format!("node {node} failed"), code: Some("failed".into()) },
                },
                Err(ApiError(_, error)) => CreateEvent::Error { error, code: Some("failed".into()) },
            }
        }));
    }
    let owner = caller.token_id;
    if !steps {
        return match state.worker.call(WorkerOp::Create { owner, request }).await? {
            WorkerReply::Created(info) => Ok((StatusCode::CREATED, Json(info)).into_response()),
            other => Err(unexpected(&other)),
        };
    }
    let worker = state.worker.clone();
    Ok(create_events(move |tx| async move {
        let image = request.image.clone().unwrap_or_else(|| "the default image".into());
        let _ = tx.send(CreateEvent::Progress { step: "image".into(), message: format!("preparing {image}") }).await;
        if let Err(e) = worker.call(WorkerOp::Image { image: request.image.clone() }).await {
            let e = ApiError::from(e);
            return CreateEvent::Error { error: e.1, code: Some(code_of(e.0).into()) };
        }
        let _ = tx
            .send(CreateEvent::Progress { step: "create".into(), message: "creating and starting the box".into() })
            .await;
        match worker.call(WorkerOp::Create { owner, request }).await {
            Ok(WorkerReply::Created(info)) => CreateEvent::Created { info },
            Ok(other) => {
                CreateEvent::Error { error: format!("unexpected worker reply {other:?}"), code: Some("failed".into()) }
            }
            Err(e) => {
                let e = ApiError::from(e);
                CreateEvent::Error { error: e.1, code: Some(code_of(e.0).into()) }
            }
        }
    }))
}

/// An NDJSON answer: `work` sends steps on the channel it gets and returns
/// the last event. The work goes on if the client leaves, so a retry with
/// the same request ID finds the box.
fn create_events<F, Fut>(work: F) -> Response
where
    F: FnOnce(tokio::sync::mpsc::Sender<CreateEvent>) -> Fut + Send + 'static,
    Fut: Future<Output = CreateEvent> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<CreateEvent>(8);
    tokio::spawn(async move {
        let last = work(tx.clone()).await;
        let _ = tx.send(last).await;
    });
    let lines = futures_util::stream::unfold(rx, |mut rx| async move {
        let event = rx.recv().await?;
        let mut line = serde_json::to_vec(&event).unwrap_or_default();
        line.push(b'\n');
        Some((Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(line)), rx))
    });
    (StatusCode::OK, [(header::CONTENT_TYPE, NDJSON)], axum::body::Body::from_stream(lines)).into_response()
}

/// The `code` of an error body for an HTTP status.
fn code_of(status: StatusCode) -> &'static str {
    proxbox_api::types::error_code(status.as_u16())
}

async fn delete(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let forwarded = state.peers.forwarded(&headers, &peer).await?;
    let target = owned_box(&caller, &key).await?;
    if target.node != state.node {
        if forwarded {
            return Err(not_here(&state, &target.node));
        }
        return state.peers.json(&target.node, Method::DELETE, &box_path(&target.id, ""), &headers, None).await;
    }
    state.worker.call(WorkerOp::Delete { vmid: target.vmid }).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Deletes every box the caller owns, and nothing else; with labels in the
/// body, only boxes that have all of them. Boxes on other nodes are
/// deleted by those nodes.
async fn sweep(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<SweepResult>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let request: SweepRequest = if body.is_empty() {
        SweepRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("bad request: {e}")))?
    };
    let boxes: Vec<BoxInfo> =
        owned_boxes(&caller).await?.into_iter().filter(|b| b.has_labels(&request.labels)).collect();
    eprintln!("[sweep] {} asked to delete {} boxes", caller.token_id, boxes.len());
    let deletes = boxes.into_iter().map(|target| {
        let state = &state;
        let headers = &headers;
        async move {
            let failed = |error: String| SweepFailure { id: target.id.clone(), error };
            if target.node == state.node {
                return match state.worker.call(WorkerOp::Delete { vmid: target.vmid }).await {
                    Ok(_) => Ok(target.id.clone()),
                    Err(e) => Err(failed(e.message)),
                };
            }
            let path = box_path(&target.id, "");
            match state.peers.call(&target.node, Method::DELETE, &path, headers, None).await {
                Ok((status, _)) if status.is_success() => Ok(target.id.clone()),
                Ok((status, body)) => Err(failed(format!(
                    "node {}: {} (HTTP {})",
                    target.node,
                    serde_json::from_slice::<ErrorBody>(&body).map(|e| e.error).unwrap_or_default(),
                    status.as_u16()
                ))),
                Err(ApiError(_, message)) => Err(failed(message)),
            }
        }
    });
    let mut result = SweepResult::default();
    for outcome in futures_util::future::join_all(deletes).await {
        match outcome {
            Ok(id) => result.deleted.push(id),
            Err(failure) => result.failed.push(failure),
        }
    }
    Ok(Json(result))
}

/// The caller's box named `key` (ID or name). A box of another token of the
/// same user is listed but refused here, with its owner in the message.
async fn owned_box(caller: &Caller, key: &str) -> Result<BoxInfo, ApiError> {
    // A key that cannot be a box ID can only be a name, and the resource list
    // carries each container's hostname: read only the containers it names.
    // A container the list shows without a name is read too.
    let by_name_only = !proxbox_api::meta::valid_id(key);
    let candidates = caller
        .pve
        .guests()
        .await?
        .into_iter()
        .filter(|r| r.is_box() && (!by_name_only || r.name.as_deref().is_none_or(|name| name == key)));
    let (mut mine, theirs): (Vec<BoxInfo>, Vec<BoxInfo>) = read_boxes(caller, candidates)
        .await?
        .into_iter()
        .filter(|b| b.id == key || b.name == key)
        .partition(|b| b.owner == caller.token_id);
    match (mine.len(), theirs.first()) {
        (1, _) => Ok(mine.remove(0)),
        (0, Some(other)) => Err(ApiError(
            StatusCode::FORBIDDEN,
            format!(
                "box {key} belongs to token {}; other tokens of the same user can list it but not use it",
                other.owner
            ),
        )),
        (0, None) => Err(ApiError(StatusCode::NOT_FOUND, format!("no box {key}"))),
        _ => Err(ApiError(StatusCode::CONFLICT, format!("{key} names more than one box; use the ID"))),
    }
}

/// Where a stream for a box runs.
enum Attach {
    /// The box is on this node: its VMID.
    Local(u32),
    /// The box is on another node: that node, and the box ID.
    Remote { node: String, id: String },
}

/// Finds the caller's box `key`. On this node it must be running and the
/// caller must hold `VM.Console` on it; a box on another node is checked
/// there.
async fn attachable_box(state: &AppState, headers: &HeaderMap, peer: &PeerCert, key: &str) -> Result<Attach, ApiError> {
    let caller = authenticate(state, headers).await?;
    caller.require_user_role()?;
    let forwarded = state.peers.forwarded(headers, peer).await?;
    let target = owned_box(&caller, key).await?;
    if target.node != state.node {
        if forwarded {
            return Err(not_here(state, &target.node));
        }
        return Ok(Attach::Remote { node: target.node, id: target.id });
    }
    if target.status != "running" {
        return Err(ApiError(StatusCode::CONFLICT, format!("box {key} is {}, not running", target.status)));
    }
    let privileges = caller.pve.privileges(&format!("/vms/{}", target.vmid)).await?;
    if !privileges.iter().any(|p| p == "VM.Console") {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            format!("token {} lacks VM.Console on box {key}", caller.token_id),
        ));
    }
    Ok(Attach::Local(target.vmid))
}

/// Relays the client's stream to the node that holds the box.
async fn remote_stream(
    state: &AppState,
    headers: &HeaderMap,
    upgrade: WebSocketUpgrade,
    (node, id): (&str, &str),
    action: &str,
) -> Result<Response, ApiError> {
    let peer = state.peers.websocket(node, &box_path(id, action), headers).await?;
    Ok(upgrade.on_upgrade(move |client| forward::relay(client, peer)))
}

async fn exec(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    match attachable_box(&state, &headers, &peer, &key).await? {
        Attach::Local(vmid) => Ok(upgrade.on_upgrade(move |socket| stream::exec(state.worker, vmid, socket))),
        Attach::Remote { node, id } => remote_stream(&state, &headers, upgrade, (&node, &id), "exec").await,
    }
}

async fn push(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    match attachable_box(&state, &headers, &peer, &key).await? {
        Attach::Local(vmid) => Ok(upgrade.on_upgrade(move |socket| stream::push(state.worker, vmid, socket))),
        Attach::Remote { node, id } => remote_stream(&state, &headers, upgrade, (&node, &id), "push").await,
    }
}

async fn pull(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    match attachable_box(&state, &headers, &peer, &key).await? {
        Attach::Local(vmid) => Ok(upgrade.on_upgrade(move |socket| stream::pull(state.worker, vmid, socket))),
        Attach::Remote { node, id } => remote_stream(&state, &headers, upgrade, (&node, &id), "pull").await,
    }
}

/// Where a box-scoped request runs: here, with the caller and its box, or
/// already answered by the box's node.
#[allow(clippy::large_enum_variant)] // one per request, moved out at once
enum Here {
    Local { caller: Caller, target: BoxInfo },
    Forwarded(Response),
}

/// Finds the caller's box `key`. A box on another node gets the request
/// forwarded there, once, with `action` and `query` as the path.
#[allow(clippy::too_many_arguments)] // each part of the request, as axum hands them over
async fn here_or_forward(
    state: &AppState,
    headers: &HeaderMap,
    peer: &PeerCert,
    key: &str,
    method: Method,
    action: &str,
    query: Option<&str>,
    body: Option<&Value>,
) -> Result<Here, ApiError> {
    let caller = authenticate(state, headers).await?;
    caller.require_user_role()?;
    let forwarded = state.peers.forwarded(headers, peer).await?;
    let target = owned_box(&caller, key).await?;
    if target.node != state.node {
        if forwarded {
            return Err(not_here(state, &target.node));
        }
        let mut path = box_path(&target.id, action);
        if let Some(query) = query.filter(|q| !q.is_empty()) {
            path.push('?');
            path.push_str(query);
        }
        return Ok(Here::Forwarded(state.peers.json(&target.node, method, &path, headers, body).await?));
    }
    Ok(Here::Local { caller, target })
}

/// Running a command in a box needs it running and `VM.Console` on it.
async fn require_console(caller: &Caller, target: &BoxInfo) -> Result<(), ApiError> {
    if target.status != "running" {
        return Err(ApiError(StatusCode::CONFLICT, format!("box {} is {}, not running", target.id, target.status)));
    }
    let privileges = caller.pve.privileges(&format!("/vms/{}", target.vmid)).await?;
    if !privileges.iter().any(|p| p == "VM.Console") {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            format!("token {} lacks VM.Console on box {}", caller.token_id, target.id),
        ));
    }
    Ok(())
}

fn body_of(value: &impl serde::Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))
}

/// Changes CPU and memory, and grows the disk, of a box.
async fn resize(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(request): Json<ResizeRequest>,
) -> Result<Response, ApiError> {
    let body = body_of(&request)?;
    let target = match here_or_forward(&state, &headers, &peer, &key, Method::POST, "resize", None, Some(&body)).await?
    {
        Here::Forwarded(response) => return Ok(response),
        Here::Local { target, .. } => target,
    };
    match state.worker.call(WorkerOp::Resize { vmid: target.vmid, request }).await? {
        WorkerReply::Created(info) => Ok(Json(info).into_response()),
        other => Err(unexpected(&other)),
    }
}

/// A new box with a copy of this box's disk, on the same node.
async fn clone_box(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(request): Json<CloneRequest>,
) -> Result<Response, ApiError> {
    if let Some(labels) = &request.labels {
        validate_labels(labels).map_err(|m| ApiError(StatusCode::BAD_REQUEST, m))?;
    }
    let body = body_of(&request)?;
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::POST, "clone", None, Some(&body)).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    match state.worker.call(WorkerOp::Clone { owner: caller.token_id, vmid: target.vmid, request }).await? {
        WorkerReply::Created(info) => Ok((StatusCode::CREATED, Json(info)).into_response()),
        other => Err(unexpected(&other)),
    }
}

/// The box's snapshots, oldest first, read with the caller's token.
async fn snapshots(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::GET, "snapshots", None, None).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    let path = format!("/nodes/{}/lxc/{}/snapshot", segment(&target.node), target.vmid);
    let raw: Vec<Value> = caller.pve.get(&path, &[]).await?;
    let mut list: Vec<SnapshotInfo> = raw
        .iter()
        .filter_map(|s| {
            let name = s.get("name")?.as_str()?;
            (name != "current").then(|| SnapshotInfo {
                name: name.to_owned(),
                description: s.get("description").and_then(Value::as_str).unwrap_or_default().trim().to_owned(),
                taken: s.get("snaptime").and_then(Value::as_i64),
            })
        })
        .collect();
    list.sort_by_key(|s| s.taken);
    Ok(Json(list).into_response())
}

async fn snapshot_create(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(request): Json<SnapshotRequest>,
) -> Result<Response, ApiError> {
    let body = body_of(&request)?;
    let target =
        match here_or_forward(&state, &headers, &peer, &key, Method::POST, "snapshots", None, Some(&body)).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { target, .. } => target,
        };
    let action = SnapshotAction::Create { name: request.name.clone(), description: request.description.clone() };
    state.worker.call(WorkerOp::Snapshot { vmid: target.vmid, action }).await?;
    let created =
        SnapshotInfo { name: request.name, description: request.description, taken: Some(super::jobs::unix_now()) };
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

async fn snapshot_delete(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path((key, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let action = format!("snapshots/{}", segment(&name));
    let target = match here_or_forward(&state, &headers, &peer, &key, Method::DELETE, &action, None, None).await? {
        Here::Forwarded(response) => return Ok(response),
        Here::Local { target, .. } => target,
    };
    state.worker.call(WorkerOp::Snapshot { vmid: target.vmid, action: SnapshotAction::Delete { name } }).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Puts the box back to a snapshot and starts it again. Answers with the
/// box as it is then.
async fn snapshot_rollback(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path((key, name)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let action = format!("snapshots/{}/rollback", segment(&name));
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::POST, &action, None, None).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    state.worker.call(WorkerOp::Snapshot { vmid: target.vmid, action: SnapshotAction::Rollback { name } }).await?;
    Ok(Json(owned_box(&caller, &target.id).await?).into_response())
}

/// The caller's jobs in the box, oldest first.
async fn jobs_list(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let (caller, target) = match here_or_forward(&state, &headers, &peer, &key, Method::GET, "jobs", None, None).await?
    {
        Here::Forwarded(response) => return Ok(response),
        Here::Local { caller, target } => (caller, target),
    };
    Ok(Json(state.jobs.of_box(&caller.token_id, &target.id)).into_response())
}

/// Starts a command that keeps running after this request returns.
async fn job_start(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Json(request): Json<JobRequest>,
) -> Result<Response, ApiError> {
    if request.exec.tty.is_some() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "a job has no terminal; leave out tty".into()));
    }
    super::attach::validate(&request.exec).map_err(ApiError::from)?;
    let body = body_of(&request)?;
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::POST, "jobs", None, Some(&body)).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    require_console(&caller, &target).await?;
    let (worker, jobs) = (state.worker.clone(), state.jobs.clone());
    let info = stream::start_job(worker, jobs, target.vmid, target.id, caller.token_id, request).await.map_err(
        |e| match e {
            stream::StartJobError::Full(message) => ApiError(StatusCode::TOO_MANY_REQUESTS, message),
            stream::StartJobError::Failed(message) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, message),
        },
    )?;
    eprintln!("[job] {} started in box {} by {}", info.id, info.box_id, info.owner);
    Ok((StatusCode::CREATED, Json(info)).into_response())
}

/// The caller's job in the box, if it is one.
fn owned_job(
    state: &AppState,
    caller: &Caller,
    target: &BoxInfo,
    job: &str,
) -> Result<Arc<super::jobs::Job>, ApiError> {
    state
        .jobs
        .get(job)
        .filter(|j| {
            let info = j.info();
            info.owner == caller.token_id && info.box_id == target.id
        })
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no job {job} in box {}", target.id)))
}

/// A job and its output from `stdout_offset` and `stderr_offset`. With
/// `wait` (seconds, at most 30) the answer waits for new output or the end.
async fn job_read(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path((key, job)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let action = format!("jobs/{}", segment(&job));
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::GET, &action, query.as_deref(), None).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    let found = owned_job(&state, &caller, &target, &job)?;
    let (mut stdout_offset, mut stderr_offset, mut wait) = (0, 0, 0);
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let number =
            || value.parse::<u64>().map_err(|_| ApiError(StatusCode::BAD_REQUEST, format!("{name} must be a number")));
        match name.as_ref() {
            "stdout_offset" => stdout_offset = number()?,
            "stderr_offset" => stderr_offset = number()?,
            "wait" => wait = number()?,
            _ => {}
        }
    }
    let output: JobOutput = found.read(stdout_offset, stderr_offset, Duration::from_secs(wait)).await;
    Ok(Json(output).into_response())
}

/// Stops a job's command: SIGTERM to its process group, SIGKILL 2 seconds
/// later.
async fn job_kill(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Path((key, job)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let action = format!("jobs/{}/kill", segment(&job));
    let (caller, target) =
        match here_or_forward(&state, &headers, &peer, &key, Method::POST, &action, None, None).await? {
            Here::Forwarded(response) => return Ok(response),
            Here::Local { caller, target } => (caller, target),
        };
    let found = owned_job(&state, &caller, &target, &job)?;
    if found.running() {
        state.worker.call(WorkerOp::Cancel { id: found.call }).await?;
    }
    Ok(Json(found.info()).into_response())
}

/// `/api/v1/boxes/ID` or `/api/v1/boxes/ID/ACTION`.
fn box_path(id: &str, action: &str) -> String {
    let base = format!("/api/v1/boxes/{}", segment(id));
    if action.is_empty() { base } else { format!("{base}/{action}") }
}

/// A forwarded request for a box that is not on this node either. Nodes
/// forward once, so a stale member list cannot make a loop.
fn not_here(state: &AppState, node: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, format!("this node is {}, not {node}, and does not forward again", state.node))
}

fn unexpected(reply: &WorkerReply) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected worker reply {reply:?}"))
}
