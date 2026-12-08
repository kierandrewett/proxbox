//! The network-facing half of `proxbox serve`. It runs as the `proxbox`
//! user, checks each caller's Proxmox API token, reads with the caller's own
//! token, and asks the worker for every change.

use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;

use anyhow::{Context, bail};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use proxbox_api::pve::{Pve, Resource, segment};
use proxbox_api::types::{API_VERSION, BoxInfo, CreateRequest, ErrorBody, POOL, SweepFailure, SweepResult, WhoAmI};
use serde_json::json;

use super::fdpass::FdSender;
use super::forward::{self, PeerAcceptor, PeerCert, Peers};
use super::ipc::{self, ErrorKind, FrontInit, WorkerClient, WorkerOp, WorkerReply};
use super::worker::{box_info, meta_of};
use super::{FRONT_FD, FRONT_FDS_FD, stream};
use crate::paths;

/// Privileges on `/pool/proxbox` that every box command needs. They make up
/// the `ProxboxUser` role that `proxbox init` creates.
const USER_PRIVILEGES: [&str; 3] = ["VM.Audit", "VM.Console", "Pool.Audit"];

#[derive(Clone)]
struct AppState {
    worker: WorkerClient,
    pve: Pve,
    node: String,
    peers: Arc<Peers>,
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
    let state = AppState { worker, pve, node: init.node, peers: Arc::new(peers) };
    let mcp = Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), require_token));
    let app = Router::new()
        .route("/api/v1/version", get(version))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/boxes", get(list).post(create))
        .route("/api/v1/boxes/{key}", axum::routing::delete(delete))
        .route("/api/v1/sweep", post(sweep))
        .route("/api/v1/boxes/{key}/exec", get(exec))
        .route("/api/v1/boxes/{key}/push", get(push))
        .route("/api/v1/boxes/{key}/pull", get(pull))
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
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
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
            ErrorKind::Quota => StatusCode::FORBIDDEN,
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
    Ok(Caller { token_id: token_id.to_owned(), pve, privileges })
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

/// The caller's boxes, read with the caller's own token. The resource list
/// finds them; name and status come from each container, because the list is
/// a cache that lags behind starts and stops.
async fn owned_boxes(caller: &Caller) -> Result<Vec<BoxInfo>, ApiError> {
    let mut boxes = Vec::new();
    for resource in caller.pve.guests().await?.into_iter().filter(Resource::is_box) {
        let (Some(node), Some(vmid)) = (&resource.node, resource.vmid) else { continue };
        let read = async {
            let config = caller.pve.lxc_config(node, vmid).await?;
            let status = caller.pve.lxc_status(node, vmid).await?;
            Ok::<_, proxbox_api::pve::PveError>((config, status))
        };
        let (config, status) = match read.await {
            Ok(found) => found,
            // The box went away or the caller may not read it: not theirs to list.
            Err(e) if matches!(e.status(), Some(403 | 404 | 500)) => continue,
            Err(e) => return Err(e.into()),
        };
        if let Some(m) = meta_of(&config)
            && m.owner == caller.token_id
        {
            boxes.push(box_info(&m, vmid, node, &config, status));
        }
    }
    boxes.sort_by_key(|b| b.created);
    Ok(boxes)
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Vec<BoxInfo>>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    Ok(Json(owned_boxes(&caller).await?))
}

/// Creates a box on the node `--node` names, else on the online node with
/// the most free memory. Another node's create goes to that node.
async fn create(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerCert>,
    headers: HeaderMap,
    Json(mut request): Json<CreateRequest>,
) -> Result<Response, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let forwarded = state.peers.forwarded(&headers, &peer).await?;
    let node = match request.node.take() {
        Some(node) => node,
        None => match state.worker.call(WorkerOp::Place).await? {
            WorkerReply::Placed { node } => node,
            other => return Err(unexpected(&other)),
        },
    };
    request.node = Some(node.clone());
    if node != state.node {
        if forwarded {
            return Err(not_here(&state, &node));
        }
        let body = serde_json::to_value(&request).map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?;
        return state.peers.json(&node, Method::POST, "/api/v1/boxes", &headers, Some(&body)).await;
    }
    match state.worker.call(WorkerOp::Create { owner: caller.token_id, request }).await? {
        WorkerReply::Created(info) => Ok((StatusCode::CREATED, Json(info)).into_response()),
        other => Err(unexpected(&other)),
    }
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

/// Deletes every box the caller owns, and nothing else. Boxes on other
/// nodes are deleted by those nodes.
async fn sweep(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<SweepResult>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let boxes = owned_boxes(&caller).await?;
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

/// The caller's box named `key` (ID or name).
async fn owned_box(caller: &Caller, key: &str) -> Result<BoxInfo, ApiError> {
    let mut matches: Vec<BoxInfo> =
        owned_boxes(caller).await?.into_iter().filter(|b| b.id == key || b.name == key).collect();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(ApiError(StatusCode::NOT_FOUND, format!("no box {key}"))),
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
