//! The network-facing half of `proxbox serve`. It runs as the `proxbox`
//! user, checks each caller's Proxmox API token, reads with the caller's own
//! token, and asks the worker for every change.

use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd};

use anyhow::{Context, bail};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_server::tls_rustls::RustlsConfig;
use proxbox_api::pve::{Pve, Resource};
use proxbox_api::types::{API_VERSION, BoxInfo, CreateRequest, ErrorBody, POOL, SweepFailure, SweepResult, WhoAmI};
use serde_json::json;

use super::fdpass::FdSender;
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
    let tls = RustlsConfig::from_pem(init.tls_cert_pem.into_bytes(), init.tls_key_pem.into_bytes())
        .await
        .context("cannot load the node certificate")?;

    let state = AppState { worker, pve, node: init.node };
    let app = Router::new()
        .route("/api/v1/version", get(version))
        .route("/api/v1/whoami", get(whoami))
        .route("/api/v1/boxes", get(list).post(create))
        .route("/api/v1/boxes/{key}", axum::routing::delete(delete))
        .route("/api/v1/sweep", post(sweep))
        .route("/api/v1/boxes/{key}/exec", get(exec))
        .route("/api/v1/boxes/{key}/push", get(push))
        .route("/api/v1/boxes/{key}/pull", get(pull))
        .with_state(state);

    eprintln!("[front] listening on {addr}");
    axum_server::bind_rustls(addr, tls).serve(app.into_make_service()).await.context("the HTTPS listener failed")?;
    Ok(())
}

/// An error with the HTTP status the client sees.
struct ApiError(StatusCode, String);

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

async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateRequest>,
) -> Result<(StatusCode, Json<BoxInfo>), ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    match state.worker.call(WorkerOp::Create { owner: caller.token_id, request }).await? {
        WorkerReply::Created(info) => Ok((StatusCode::CREATED, Json(info))),
        other => Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected worker reply {other:?}"))),
    }
}

async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<StatusCode, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let target = owned_box(&caller, &key).await?;
    state.worker.call(WorkerOp::Delete { vmid: target.vmid }).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes every box the caller owns, and nothing else.
async fn sweep(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<SweepResult>, ApiError> {
    let caller = authenticate(&state, &headers).await?;
    caller.require_user_role()?;
    let boxes = owned_boxes(&caller).await?;
    eprintln!("[sweep] {} asked to delete {} boxes", caller.token_id, boxes.len());
    let deletes = boxes.into_iter().map(|target| {
        let worker = state.worker.clone();
        let here = state.node.clone();
        async move {
            if target.node != here {
                return Err(SweepFailure {
                    id: target.id,
                    error: format!("on node {}; run sweep against that node", target.node),
                });
            }
            match worker.call(WorkerOp::Delete { vmid: target.vmid }).await {
                Ok(_) => Ok(target.id),
                Err(e) => Err(SweepFailure { id: target.id, error: e.message }),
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

/// The VMID of the caller's running box `key` on this node, after checking
/// that the caller holds `VM.Console` on that container.
async fn attachable_box(state: &AppState, headers: &HeaderMap, key: &str) -> Result<u32, ApiError> {
    let caller = authenticate(state, headers).await?;
    caller.require_user_role()?;
    let target = owned_box(&caller, key).await?;
    if target.node != state.node {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("box {key} is on node {}; connect to that node", target.node),
        ));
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
    Ok(target.vmid)
}

async fn exec(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let vmid = attachable_box(&state, &headers, &key).await?;
    Ok(upgrade.on_upgrade(move |socket| stream::exec(state.worker, vmid, socket)))
}

async fn push(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let vmid = attachable_box(&state, &headers, &key).await?;
    Ok(upgrade.on_upgrade(move |socket| stream::push(state.worker, vmid, socket)))
}

async fn pull(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let vmid = attachable_box(&state, &headers, &key).await?;
    Ok(upgrade.on_upgrade(move |socket| stream::pull(state.worker, vmid, socket)))
}
