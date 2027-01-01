//! The client commands: `login`, `create`, `list`, `delete`, `sweep`.
//! `exec`, `push` and `pull` are in `remote`.
//!
//! Data goes to stdout (box IDs, tables, JSON); progress and messages go to
//! stderr through `ui`, so scripts can capture output cleanly.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use proxbox_api::pve::segment;
use proxbox_api::tls;
use proxbox_api::types::{
    BOXES_SINCE, BoxInfo, CloneRequest, CreateEvent, CreateRequest, DEFAULT_PORT, ErrorBody, Info, JobInfo, JobOutput,
    JobRequest, NDJSON, ResizeRequest, SnapshotInfo, SnapshotRequest, SweepRequest, SweepResult, WhoAmI,
};
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::ui::{self, Cell, Tone};

/// `~/.config/proxbox/config.toml`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct ClientConfig {
    current: Option<String>,
    #[serde(default)]
    contexts: BTreeMap<String, Saved>,
}

/// One cluster the CLI can talk to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    pub url: String,
    /// Proxmox API token as `USER@REALM!NAME=SECRET`.
    pub token: String,
    /// Pinned SHA-256 fingerprint of the node certificate.
    pub fingerprint: Option<String>,
}

impl ClientConfig {
    fn load() -> anyhow::Result<Self> {
        let path = paths::client_config()?;
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("{} is not valid", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Writes the config readable only by the user, replacing the old file
    /// in one rename so a crash never leaves half a file.
    fn save(&self) -> anyhow::Result<()> {
        let path = paths::client_config()?;
        let dir = path.parent().context("config path has no directory")?;
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let tmp = dir.join(".config.toml.tmp");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        file.write_all(toml::to_string_pretty(self)?.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path).with_context(|| format!("cannot replace {}", path.display()))?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
}

/// Picks the context: `PROXBOX_URL` and `PROXBOX_TOKEN` override everything,
/// then `--context`, then the current context.
pub fn resolve_context(name: Option<&str>) -> anyhow::Result<Saved> {
    if let (Ok(url), Ok(token)) = (std::env::var("PROXBOX_URL"), std::env::var("PROXBOX_TOKEN")) {
        return Ok(Saved { url: normalise_url(&url)?, token, fingerprint: env_fingerprint()? });
    }
    let config = ClientConfig::load()?;
    let name = name.map(str::to_owned).or(config.current.clone()).context("not logged in; run `proxbox login URL`")?;
    config.contexts.get(&name).cloned().with_context(|| format!("no context named {name}; run `proxbox login`"))
}

/// The node URL and pinned fingerprint, without a token: `PROXBOX_URL` (and
/// `PROXBOX_FINGERPRINT`) when set, else the selected context. For
/// `proxbox mcp --listen`, where every caller sends its own token.
pub fn resolve_node(name: Option<&str>) -> anyhow::Result<(String, Option<String>)> {
    if let Ok(url) = std::env::var("PROXBOX_URL") {
        return Ok((normalise_url(&url)?, env_fingerprint()?));
    }
    let saved = resolve_context(name)?;
    Ok((saved.url, saved.fingerprint))
}

fn env_fingerprint() -> anyhow::Result<Option<String>> {
    std::env::var("PROXBOX_FINGERPRINT").ok().map(|f| normalise_fingerprint_arg(&f)).transpose()
}

/// A node's answer with an error status, kept typed so a caller can pass the
/// status on. `message` is the node's own error text, or names the status
/// when the answer had none (a proxy or a crash in between).
#[derive(Debug)]
pub struct HttpStatus {
    pub status: u16,
    pub message: String,
}

impl HttpStatus {
    /// The error in a failed answer's `body`.
    fn from_body(status: u16, body: &[u8]) -> Self {
        let message = match serde_json::from_slice::<ErrorBody>(body) {
            Ok(e) => e.error,
            Err(_) => match String::from_utf8_lossy(body).trim() {
                "" => format!("the node answered HTTP {status} without an error message"),
                text => format!("the node answered HTTP {status}: {text}"),
            },
        };
        Self { status, message }
    }
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpStatus {}

/// HTTP client for one proxbox node.
pub struct Api {
    http: reqwest::Client,
    /// TLS settings for WebSocket connections: the same trust, HTTP/1.1 only,
    /// because the upgrade to WebSocket is an HTTP/1.1 feature.
    websocket_tls: Arc<rustls::ClientConfig>,
    base: String,
    authorization: String,
}

/// A WebSocket to a node.
pub type Socket = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;

impl Api {
    pub fn new(context: &Saved) -> anyhow::Result<Self> {
        let config = tls::pinned_or_public_config(context.fingerprint.as_deref())?;
        let mut websocket_tls = config.clone();
        websocket_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(config)
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            websocket_tls: Arc::new(websocket_tls),
            base: context.url.clone(),
            authorization: format!("PVEAPIToken={}", context.token),
        })
    }

    /// Opens a WebSocket to `path` with the caller's token.
    pub async fn websocket(&self, path: &str) -> anyhow::Result<Socket> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let url = Url::parse(&self.base)?;
        let tls = connect_tls(&self.base, self.websocket_tls.clone()).await?;
        let mut request = format!("wss://{}{path}", url.authority()).into_client_request()?;
        request.headers_mut().insert("Authorization", self.authorization.parse()?);
        match tokio_tungstenite::client_async(request, tls).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                let body = response.body().as_deref().unwrap_or_default();
                Err(HttpStatus::from_body(response.status().as_u16(), body).into())
            }
            Err(e) => Err(e).with_context(|| format!("WebSocket to {}{path} failed", self.base)),
        }
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> anyhow::Result<T> {
        let url = format!("{}{path}", self.base);
        let mut request = self.http.request(method, &url).header("Authorization", &self.authorization);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.with_context(|| format!("cannot reach {}", self.base))?;
        Self::answer(response, &url).await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        self.send(Method::GET, path, None::<&()>).await
    }

    /// Creates a box. `on_step` gets each step a node from 0.7 reports;
    /// older nodes answer at the end only.
    pub async fn create(&self, request: &CreateRequest, on_step: impl Fn(&str)) -> anyhow::Result<BoxInfo> {
        let url = format!("{}/api/v1/boxes", self.base);
        let response = self
            .http
            .post(&url)
            .header("Authorization", &self.authorization)
            .header("Accept", format!("{NDJSON}, application/json"))
            .json(request)
            .send()
            .await
            .with_context(|| format!("cannot reach {}", self.base))?;
        let streamed = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with(NDJSON));
        if !streamed {
            return Self::answer(response, &url).await;
        }
        let mut response = response;
        let mut pending = Vec::new();
        while let Some(chunk) = response.chunk().await.context("the node stopped answering")? {
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                match serde_json::from_slice::<CreateEvent>(&line)? {
                    CreateEvent::Progress { message, .. } => on_step(&message),
                    CreateEvent::Created { info } => return Ok(info),
                    CreateEvent::Error { error, code } => {
                        let status = code.as_deref().map_or(500, proxbox_api::types::error_status);
                        return Err(HttpStatus { status, message: error }.into());
                    }
                }
            }
        }
        bail!("the node ended the create without an answer; list your boxes, it may exist")
    }

    /// The boxes with every label in `labels`.
    pub async fn list(&self, labels: &BTreeMap<String, String>) -> anyhow::Result<Vec<BoxInfo>> {
        let query = {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in labels {
                query.append_pair("label", &format!("{key}={value}"));
            }
            query.finish()
        };
        self.get(&if query.is_empty() { "/api/v1/boxes".to_owned() } else { format!("/api/v1/boxes?{query}") }).await
    }

    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.send::<serde_json::Value>(Method::DELETE, &box_path(key, ""), None::<&()>).await.map(drop)
    }

    /// Deletes every box of the token, or with labels only those with all
    /// of them.
    pub async fn sweep(&self, labels: &BTreeMap<String, String>) -> anyhow::Result<SweepResult> {
        let request = SweepRequest { labels: labels.clone() };
        self.send(Method::POST, "/api/v1/sweep", Some(&request)).await
    }

    pub async fn info(&self) -> anyhow::Result<Info> {
        self.get("/api/v1/info").await
    }

    pub async fn resize(&self, key: &str, request: &ResizeRequest) -> anyhow::Result<BoxInfo> {
        self.send(Method::POST, &box_path(key, "resize"), Some(request)).await
    }

    pub async fn clone_box(&self, key: &str, request: &CloneRequest) -> anyhow::Result<BoxInfo> {
        self.send(Method::POST, &box_path(key, "clone"), Some(request)).await
    }

    pub async fn snapshots(&self, key: &str) -> anyhow::Result<Vec<SnapshotInfo>> {
        self.get(&box_path(key, "snapshots")).await
    }

    pub async fn snapshot(&self, key: &str, request: &SnapshotRequest) -> anyhow::Result<SnapshotInfo> {
        self.send(Method::POST, &box_path(key, "snapshots"), Some(request)).await
    }

    pub async fn rollback(&self, key: &str, name: &str) -> anyhow::Result<BoxInfo> {
        let action = format!("snapshots/{}/rollback", segment(name));
        self.send(Method::POST, &box_path(key, &action), None::<&()>).await
    }

    pub async fn delete_snapshot(&self, key: &str, name: &str) -> anyhow::Result<()> {
        let action = format!("snapshots/{}", segment(name));
        self.send::<serde_json::Value>(Method::DELETE, &box_path(key, &action), None::<&()>).await.map(drop)
    }

    pub async fn start_job(&self, key: &str, request: &JobRequest) -> anyhow::Result<JobInfo> {
        self.send(Method::POST, &box_path(key, "jobs"), Some(request)).await
    }

    pub async fn jobs(&self, key: &str) -> anyhow::Result<Vec<JobInfo>> {
        self.get(&box_path(key, "jobs")).await
    }

    /// A job and its output from the offsets; waits up to `wait_secs` for
    /// something new.
    pub async fn job(
        &self,
        key: &str,
        job: &str,
        stdout: u64,
        stderr: u64,
        wait_secs: u64,
    ) -> anyhow::Result<JobOutput> {
        let path = box_path(key, &format!("jobs/{}", segment(job)));
        self.get(&format!("{path}?stdout_offset={stdout}&stderr_offset={stderr}&wait={wait_secs}")).await
    }

    pub async fn kill_job(&self, key: &str, job: &str) -> anyhow::Result<JobInfo> {
        self.send(Method::POST, &box_path(key, &format!("jobs/{}/kill", segment(job))), None::<&()>).await
    }

    /// The body of a finished response as `T`, or its error.
    async fn answer<T: DeserializeOwned>(response: reqwest::Response, url: &str) -> anyhow::Result<T> {
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            return Err(HttpStatus::from_body(status.as_u16(), &bytes).into());
        }
        if bytes.is_empty() {
            return Ok(serde_json::from_value(serde_json::Value::Null)?);
        }
        serde_json::from_slice(&bytes).with_context(|| format!("unexpected response from {url}"))
    }
}

/// `/api/v1/boxes/KEY` or `/api/v1/boxes/KEY/ACTION`.
fn box_path(key: &str, action: &str) -> String {
    let base = format!("/api/v1/boxes/{}", segment(key));
    if action.is_empty() { base } else { format!("{base}/{action}") }
}

#[derive(Debug, clap::Args)]
pub struct LoginArgs {
    /// Any node of the cluster, for example https://node1.example.com:8009.
    url: String,
    /// Name for this context. Default: the host name.
    #[arg(long)]
    name: Option<String>,
    /// Proxmox API token ID, as USER@REALM!NAME. The secret is read from
    /// PROXBOX_TOKEN_SECRET or asked for.
    #[arg(long)]
    token_id: Option<String>,
    /// Expected SHA-256 fingerprint of the node certificate.
    #[arg(long)]
    fingerprint: Option<String>,
    /// Trust the certificate without asking.
    #[arg(long)]
    yes: bool,
}

pub async fn login(args: LoginArgs) -> anyhow::Result<()> {
    let base = normalise_url(&args.url)?;
    let (der, public) = fetch_certificate(&base).await?;
    let seen = tls::fingerprint(&der);
    if let Some(expected) = &args.fingerprint {
        if normalise_fingerprint_arg(expected)? != seen {
            bail!("the node certificate is {seen}, not the expected {expected}");
        }
    } else if !public {
        ui::warning("The node's certificate is not publicly trusted.");
        ui::detail("fingerprint", &seen);
        ui::hint("Compare it with Node > System > Certificates in the Proxmox web UI.");
        if !args.yes {
            if !std::io::stdin().is_terminal() {
                bail!("cannot ask for confirmation without a terminal; pass --fingerprint or --yes");
            }
            if !ui::confirm("Trust this certificate?")? {
                bail!("not trusted; nothing saved");
            }
        }
    }

    let token_id = match args.token_id {
        Some(id) => id,
        None => ui::ask("Proxmox API token ID (USER@REALM!NAME):")?,
    };
    if !token_id.contains('@') || !token_id.contains('!') {
        bail!("token ID must look like USER@REALM!NAME");
    }
    let secret = match std::env::var("PROXBOX_TOKEN_SECRET") {
        Ok(secret) => secret,
        Err(_) => ui::ask_secret("Token secret:").context("cannot read the token secret")?,
    };
    let context = Saved { url: base.clone(), token: format!("{token_id}={}", secret.trim()), fingerprint: Some(seen) };
    let who: WhoAmI = Api::new(&context)?.get("/api/v1/whoami").await?;

    let name = match args.name {
        Some(name) => name,
        None => Url::parse(&base)?.host_str().unwrap_or("default").trim_matches(['[', ']']).to_owned(),
    };
    let mut config = ClientConfig::load()?;
    config.contexts.insert(name.clone(), context);
    config.current = Some(name.clone());
    config.save()?;
    ui::success(&format!("Logged in to {} as {}", who.node, who.token_id));
    ui::detail("context", &format!("{name} (current)"));
    ui::detail("node", &format!("{} · proxbox {}", base, who.version));
    if who.can_create {
        ui::next("proxbox create");
    } else {
        ui::warning("This token cannot use boxes yet.");
        ui::hint("Grant it the ProxboxUser role on /pool/proxbox.");
    }
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct CreateArgs {
    #[arg(long)]
    name: Option<String>,
    /// CPU cores.
    #[arg(long, default_value_t = 2)]
    cpu: u32,
    /// Memory in GB.
    #[arg(long, default_value_t = 4)]
    mem: u32,
    /// Root disk in GB.
    #[arg(long, default_value_t = 12)]
    disk: u32,
    /// OCI image with a tag, for example docker.io/library/debian:trixie.
    #[arg(long)]
    image: Option<String>,
    /// Node to create the box on.
    #[arg(long)]
    node: Option<String>,
    /// Idle time before the box is deleted, from 1m to the node's maximum
    /// box age (1d by default), for example 30m or 6h. Each use of the box
    /// starts it again, but never past the maximum age.
    #[arg(long, value_parser = parse_ttl)]
    ttl: Option<u64>,
    /// Removed in 0.10; kept hidden only to explain that.
    #[arg(long, hide = true)]
    keep: bool,
    /// Label to find the box by, as key=value. Repeat for more.
    #[arg(long = "label", value_name = "KEY=VALUE", value_parser = parse_label)]
    labels: Vec<(String, String)>,
    /// User that exec, push and pull use when they name none. Default: root.
    #[arg(long)]
    user: Option<String>,
    /// Any unique string: a create retried with the same ID returns the box
    /// the first one made. Default: a random one.
    #[arg(long, value_name = "ID")]
    request_id: Option<String>,
    /// Print the box as JSON.
    #[arg(long)]
    json: bool,
}

/// `key=value`, for `--label`.
pub fn parse_label(text: &str) -> Result<(String, String), String> {
    text.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())).ok_or_else(|| format!("{text:?} is not key=value"))
}

/// `--label` pairs as a map. A repeated key is an error, not last-wins: with
/// `sweep` that would delete boxes the caller did not name.
fn label_map(labels: Vec<(String, String)>) -> anyhow::Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for (key, value) in labels {
        if map.insert(key.clone(), value).is_some() {
            anyhow::bail!("label {key} is given twice");
        }
    }
    Ok(map)
}

/// The error for `--keep`, which 0.10 removed.
const NO_KEEP: &str = "boxes cannot be kept since proxbox 0.10. A box is deleted after it is idle for its --ttl, \
                       and at the node's maximum box age (1d by default) however much it is used";

pub async fn create(context: Option<&str>, args: CreateArgs) -> anyhow::Result<()> {
    if args.keep {
        bail!(NO_KEEP);
    }
    let api = Api::new(&resolve_context(context)?)?;
    let labels = label_map(args.labels)?;
    if !labels.is_empty() || args.user.is_some() {
        crate::remote::require_node(&api, BOXES_SINCE, "--label and --user").await?;
    }
    let request = CreateRequest {
        request_id: args.request_id.unwrap_or_else(|| crate::digest::random_hex(16)),
        name: args.name,
        cpu: args.cpu,
        mem_gb: args.mem,
        disk_gb: args.disk,
        image: args.image,
        node: args.node,
        ttl_secs: args.ttl,
        keep: false,
        labels,
        user: args.user,
    };
    let what = request.name.as_deref().map_or_else(|| "a box".to_owned(), |name| format!("box {name}"));
    let where_ = request.node.as_deref().map(|node| format!(" on {node}")).unwrap_or_default();
    let activity = ui::activity(format!("Creating {what}{where_}"));
    let info = api.create(&request, |step| activity.step(step)).await?;
    if args.json {
        activity.clear();
        ui::data(&serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    activity.done(&format!("Created {} · {}", info.name, info.id));
    ui::detail("node", &format!("{} · VMID {}", info.node, info.vmid));
    ui::detail("size", &format!("{} CPU · {} GB memory · {} GB disk", request.cpu, request.mem_gb, request.disk_gb));
    if !info.labels.is_empty() {
        ui::detail("labels", &labels_text(&info.labels));
    }
    if let Some(user) = &info.user {
        ui::detail("user", user);
    }
    ui::detail("image", &info.image);
    if let Some(until) = info.lease_until {
        ui::detail("lease", &format!("deleted after {} idle", left(until - crate::serve::worker::unix_now())));
    }
    if info.max_age_secs > 0 {
        ui::detail(
            "max age",
            &format!("deleted {} after it was made, however much it is used", duration_text(info.max_age_secs)),
        );
    }
    ui::next(&format!("proxbox exec {} uname -a", info.name));
    // Scripts read the ID from stdout; at a terminal the summary shows it.
    if !ui::stdout_is_terminal() {
        ui::data(&info.id);
    }
    Ok(())
}

pub async fn list(context: Option<&str>, json: bool, labels: Vec<(String, String)>) -> anyhow::Result<()> {
    let saved = resolve_context(context)?;
    let api = Api::new(&saved)?;
    let labels = label_map(labels)?;
    // Older nodes ignore the filter; filtering here too keeps the answer right.
    let boxes: Vec<BoxInfo> = api.list(&labels).await?.into_iter().filter(|b| b.has_labels(&labels)).collect();
    if json {
        ui::data(&serde_json::to_string_pretty(&boxes)?);
        return Ok(());
    }
    let token = token_id(&saved);
    if boxes.is_empty() {
        let filter = if labels.is_empty() { String::new() } else { format!(" with {}", labels_text(&labels)) };
        ui::hint(&format!("No boxes{filter} for token {token} or its user at {}.", saved.url));
        ui::next("proxbox create");
        return Ok(());
    }
    let others = boxes.iter().filter(|b| !owned_by(b, token)).count();
    let now = crate::serve::worker::unix_now();
    let rows: Vec<Vec<Cell>> = boxes
        .iter()
        .map(|b| {
            let status = match b.status.as_str() {
                "running" => Tone::Good,
                "stopped" => Tone::Warn,
                _ => Tone::Dim,
            };
            let lease = match b.lease_until {
                None => Cell::new("kept", Tone::Dim),
                Some(until) => {
                    let remaining = until - now;
                    let tone = match remaining {
                        ..300 => Tone::Bad,
                        300..1800 => Tone::Warn,
                        _ => Tone::Plain,
                    };
                    Cell::new(left(remaining), tone)
                }
            };
            let mut row = vec![
                Cell::new(&b.id, Tone::Accent),
                Cell::new(&b.name, Tone::Plain),
                Cell::new(&b.node, Tone::Plain),
                Cell::new(format!("● {}", b.status), status),
                Cell::new(age(now - b.created), Tone::Dim),
                lease,
                Cell::new(b.image.strip_prefix("docker.io/library/").unwrap_or(&b.image), Tone::Dim),
                Cell::new(labels_text(&b.labels), Tone::Dim),
            ];
            if others > 0 {
                // Same user, so the token name alone tells them apart.
                let name = b.owner.split_once('!').map_or(b.owner.as_str(), |(_, name)| name);
                row.push(if owned_by(b, token) { Cell::new(name, Tone::Plain) } else { Cell::new(name, Tone::Dim) });
            }
            row
        })
        .collect();
    let mut headers = vec!["ID", "NAME", "NODE", "STATUS", "AGE", "LEFT", "IMAGE", "LABELS"];
    if others > 0 {
        headers.push("OWNER");
    }
    ui::table(&headers, &rows);
    let running = boxes.iter().filter(|b| b.status == "running").count();
    let plural = if boxes.len() == 1 { "box" } else { "boxes" };
    let theirs = if others > 0 { format!(" · {others} of other tokens, list only") } else { String::new() };
    ui::footer(&format!("{} {plural} · {running} running{theirs}", boxes.len()));
    Ok(())
}

/// The token ID of a saved context: the part of `id=secret` before `=`.
fn token_id(saved: &Saved) -> &str {
    saved.token.rsplit_once('=').map_or(saved.token.as_str(), |(id, _)| id)
}

/// True when `token` made the box. Older nodes send no owner and list only
/// the caller's boxes.
fn owned_by(b: &BoxInfo, token: &str) -> bool {
    b.owner.is_empty() || b.owner == token
}

pub async fn delete(context: Option<&str>, key: &str) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    let activity = ui::activity(format!("Deleting {key}"));
    api.delete(key).await?;
    activity.done(&format!("Deleted {key}"));
    Ok(())
}

/// `k=v, k2=v2`, for display.
pub fn labels_text(labels: &BTreeMap<String, String>) -> String {
    labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
}

/// Deletes every box of the current token, or with labels only boxes that
/// have all of them. Asks first when run at a terminal, unless `yes`.
pub async fn sweep(context: Option<&str>, yes: bool, json: bool, labels: Vec<(String, String)>) -> anyhow::Result<()> {
    let saved = resolve_context(context)?;
    let api = Api::new(&saved)?;
    let labels = label_map(labels)?;
    if !labels.is_empty() {
        // A node before 0.7 would ignore the labels and delete every box.
        crate::remote::require_node(&api, BOXES_SINCE, "sweep --label").await?;
    }
    if !yes && std::io::stdin().is_terminal() {
        // The list holds other tokens' boxes too; sweep deletes only these.
        let boxes: Vec<BoxInfo> = api
            .list(&labels)
            .await?
            .into_iter()
            .filter(|b| b.has_labels(&labels) && owned_by(b, token_id(&saved)))
            .collect();
        if boxes.is_empty() {
            ui::hint("No boxes to delete.");
            return Ok(());
        }
        let which = if labels.is_empty() {
            format!("all {} of your boxes", boxes.len())
        } else {
            format!("your {} boxes with {}", boxes.len(), labels_text(&labels))
        };
        ui::warning(&format!("This deletes {which}:"));
        for b in &boxes {
            ui::detail(&b.id, &format!("{} · {} · {}", b.name, b.node, b.status));
        }
        if !ui::confirm("Delete them?")? {
            ui::hint("Nothing deleted.");
            return Ok(());
        }
    }
    let activity = ui::activity("Deleting your boxes");
    let result = api.sweep(&labels).await?;
    if json {
        activity.clear();
        ui::data(&serde_json::to_string_pretty(&result)?);
    } else {
        let plural = if result.deleted.len() == 1 { "box" } else { "boxes" };
        activity.done(&format!("Deleted {} {plural}", result.deleted.len()));
        for failure in &result.failed {
            ui::failure(&format!("cannot delete {}: {}", failure.id, failure.error));
        }
        if !ui::stdout_is_terminal() {
            for id in &result.deleted {
                ui::data(id);
            }
        }
    }
    if !result.failed.is_empty() {
        bail!("{} boxes were not deleted", result.failed.len());
    }
    Ok(())
}

/// `proxbox info`: the context, the token, what its boxes use and the nodes.
pub async fn info(context: Option<&str>, json: bool) -> anyhow::Result<()> {
    let saved = resolve_context(context)?;
    let api = Api::new(&saved)?;
    crate::remote::require_node(&api, BOXES_SINCE, "info").await?;
    let info = api.info().await?;
    if json {
        ui::data(&serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    let u = &info.usage;
    ui::detail("node", &format!("{} · proxbox {} · {}", info.node, info.version, saved.url));
    ui::detail("token", &format!("{}{}", info.token_id, if info.can_create { "" } else { " (no ProxboxUser role)" }));
    ui::detail("boxes", &u.boxes.to_string());
    ui::detail("in use", &format!("{} CPU · {} GB memory · {} GB disk", u.cpu, u.mem_gb, u.disk_gb));
    ui::detail("default image", &info.default_image);
    if info.max_age_secs > 0 {
        ui::detail("max box age", &format!("{}, however much a box is used", duration_text(info.max_age_secs)));
    }
    let rows: Vec<Vec<Cell>> = info
        .nodes
        .iter()
        .map(|n| {
            vec![
                Cell::new(&n.name, Tone::Accent),
                Cell::new(
                    if n.online { "● online" } else { "● offline" },
                    if n.online { Tone::Good } else { Tone::Bad },
                ),
                Cell::new(format!("{} · {:.0}% used", n.cpus, n.cpu_load * 100.0), Tone::Plain),
                Cell::new(format!("{:.0} of {:.0} GB free", n.mem_free_gb, n.mem_gb), Tone::Plain),
            ]
        })
        .collect();
    ui::table(&["NODE", "STATUS", "CPU", "MEMORY"], &rows);
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct ResizeArgs {
    /// Box ID or name.
    id: String,
    /// CPU cores.
    #[arg(long)]
    cpu: Option<u32>,
    /// Memory in GB.
    #[arg(long)]
    mem: Option<u32>,
    /// Root disk in GB. Disks only grow.
    #[arg(long)]
    disk: Option<u32>,
}

/// `proxbox resize`: CPU and memory of a running box, and a larger disk.
pub async fn resize(context: Option<&str>, args: ResizeArgs) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    crate::remote::require_node(&api, BOXES_SINCE, "resize").await?;
    let request = ResizeRequest { cpu: args.cpu, mem_gb: args.mem, disk_gb: args.disk };
    let activity = ui::activity(format!("Resizing {}", args.id));
    let info = api.resize(&args.id, &request).await?;
    activity.done(&format!(
        "Resized {} · {} CPU · {} GB memory · {} GB disk",
        info.name, info.cpu, info.mem_gb, info.disk_gb
    ));
    Ok(())
}

#[derive(Debug, clap::Args)]
pub struct CloneArgs {
    /// Box ID or name to copy.
    id: String,
    /// Name of the new box.
    #[arg(long)]
    name: Option<String>,
    /// Copy the box as it was at this snapshot.
    #[arg(long)]
    snapshot: Option<String>,
    /// Idle time before the new box is deleted, from 1m to the node's
    /// maximum box age (1d by default), for example 30m or 6h. Each use of
    /// the box starts it again, but never past the maximum age.
    #[arg(long, value_parser = parse_ttl)]
    ttl: Option<u64>,
    /// Removed in 0.10; kept hidden only to explain that.
    #[arg(long, hide = true)]
    keep: bool,
    /// Labels of the new box, as key=value; default: the source's.
    #[arg(long = "label", value_name = "KEY=VALUE", value_parser = parse_label)]
    labels: Vec<(String, String)>,
    /// Print the new box as JSON.
    #[arg(long)]
    json: bool,
}

/// `proxbox clone`: a new box with a full copy of another's disk.
pub async fn clone(context: Option<&str>, args: CloneArgs) -> anyhow::Result<()> {
    if args.keep {
        bail!(NO_KEEP);
    }
    let api = Api::new(&resolve_context(context)?)?;
    crate::remote::require_node(&api, BOXES_SINCE, "clone").await?;
    let request = CloneRequest {
        request_id: crate::digest::random_hex(16),
        name: args.name,
        snapshot: args.snapshot,
        ttl_secs: args.ttl,
        keep: false,
        labels: (!args.labels.is_empty()).then(|| label_map(args.labels)).transpose()?,
    };
    let activity = ui::activity(format!("Cloning {}", args.id));
    let info = api.clone_box(&args.id, &request).await?;
    if args.json {
        activity.clear();
        ui::data(&serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    activity.done(&format!("Cloned {} to {} · {}", args.id, info.name, info.id));
    ui::detail("node", &format!("{} · VMID {}", info.node, info.vmid));
    if !ui::stdout_is_terminal() {
        ui::data(&info.id);
    }
    Ok(())
}

#[derive(Debug, clap::Subcommand)]
pub enum SnapshotCommand {
    /// List a box's snapshots.
    List {
        /// Box ID or name.
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Take a snapshot of a box's disk and config.
    Create {
        /// Box ID or name.
        id: String,
        /// 2 to 40 letters, digits, '-' and '_', starting with a letter.
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// Put a box back to a snapshot; the box restarts.
    Rollback { id: String, name: String },
    /// Delete a snapshot.
    Delete { id: String, name: String },
}

/// `proxbox snapshot ...`. Needs storage that can take snapshots, such as
/// LVM-thin or ZFS.
pub async fn snapshot(context: Option<&str>, command: SnapshotCommand) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    crate::remote::require_node(&api, BOXES_SINCE, "snapshot").await?;
    match command {
        SnapshotCommand::List { id, json } => {
            let list = api.snapshots(&id).await?;
            if json {
                ui::data(&serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                ui::hint(&format!("{id} has no snapshots."));
                ui::next(&format!("proxbox snapshot create {id} before-upgrade"));
            } else {
                let now = crate::serve::worker::unix_now();
                let rows: Vec<Vec<Cell>> = list
                    .iter()
                    .map(|s| {
                        vec![
                            Cell::new(&s.name, Tone::Accent),
                            Cell::new(s.taken.map_or_else(String::new, |t| format!("{} ago", age(now - t))), Tone::Dim),
                            Cell::new(&s.description, Tone::Plain),
                        ]
                    })
                    .collect();
                ui::table(&["NAME", "TAKEN", "DESCRIPTION"], &rows);
            }
        }
        SnapshotCommand::Create { id, name, description } => {
            let activity = ui::activity(format!("Taking snapshot {name} of {id}"));
            api.snapshot(&id, &SnapshotRequest { name: name.clone(), description }).await?;
            activity.done(&format!("Took snapshot {name} of {id}"));
        }
        SnapshotCommand::Rollback { id, name } => {
            let activity = ui::activity(format!("Rolling {id} back to {name}"));
            api.rollback(&id, &name).await?;
            activity.done(&format!("Rolled {id} back to {name}; it is running again"));
        }
        SnapshotCommand::Delete { id, name } => {
            let activity = ui::activity(format!("Deleting snapshot {name} of {id}"));
            api.delete_snapshot(&id, &name).await?;
            activity.done(&format!("Deleted snapshot {name} of {id}"));
        }
    }
    Ok(())
}

/// Short human form of a number of seconds: 45s, 12m, 5h, 3d.
fn age(secs: i64) -> String {
    let secs = secs.max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Time left, rounded up to the minute: 45s, 12m, 1h 59m, 2h, 2d 3h. A
/// fresh 2h lease shows 2h, not 1h.
fn left(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = (secs + 59) / 60;
    let (days, hours, mins) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    match (days, hours, mins) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// A length of time such as a ttl or the maximum box age: 30m, 6h, 1d.
pub(crate) fn duration_text(secs: u64) -> String {
    left(i64::try_from(secs).unwrap_or(i64::MAX))
}

/// Parses 90, 90s, 30m, 6h or 2d into seconds.
pub(crate) fn parse_duration(input: &str) -> Result<u64, String> {
    let input = input.trim();
    let (number, unit) = match input.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => input.split_at(i),
        None => (input, "s"),
    };
    let n: u64 = number.parse().map_err(|_| format!("{input:?} is not a duration such as 30m, 6h or 2d"))?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("{input:?} has an unknown unit; use s, m, h or d")),
    };
    n.checked_mul(scale).ok_or_else(|| format!("{input:?} is too long"))
}

/// Parses a box lease, for `--ttl` and the MCP `ttl`: a duration from 1
/// minute to 4 days, checked here so the user hears why before any work.
/// The node refuses a ttl longer than its maximum box age.
pub(crate) fn parse_ttl(input: &str) -> Result<u64, String> {
    let secs = parse_duration(input)?;
    let input = input.trim();
    if secs < proxbox_api::meta::MIN_TTL_SECS {
        return Err(format!("{input} is shorter than 1m, the shortest ttl"));
    }
    if secs > proxbox_api::meta::MAX_TTL_SECS {
        return Err(format!("{input} is longer than 4d, the longest ttl; each use of the box starts its lease again"));
    }
    Ok(secs)
}

/// Accepts `host`, `host:port` or a full URL; fills in https and port 8009.
fn normalise_url(input: &str) -> anyhow::Result<String> {
    let with_scheme = if input.contains("://") { input.to_owned() } else { format!("https://{input}") };
    let mut url = Url::parse(&with_scheme).with_context(|| format!("{input:?} is not a URL"))?;
    if url.scheme() != "https" {
        bail!("proxbox nodes only speak https");
    }
    if url.host_str().is_none() {
        bail!("{input:?} has no host");
    }
    if url.port().is_none() {
        url.set_port(Some(DEFAULT_PORT)).map_err(|()| anyhow::anyhow!("cannot set a port on {input:?}"))?;
    }
    Ok(url.origin().ascii_serialization())
}

fn normalise_fingerprint_arg(input: &str) -> anyhow::Result<String> {
    tls::normalise_fingerprint(input).with_context(|| format!("{input:?} is not a SHA-256 fingerprint"))
}

/// Connects once to read the node certificate before trusting it.
async fn fetch_certificate(base: &str) -> anyhow::Result<(Vec<u8>, bool)> {
    let verifier = tls::CertificateCapture::new()?;
    connect_tls(base, Arc::new(verifier.config()?)).await?;
    verifier.seen().context("the node sent no certificate")
}

/// Opens TCP and TLS to the node at `base` with `config`.
pub(crate) async fn connect_tls(
    base: &str,
    config: Arc<rustls::ClientConfig>,
) -> anyhow::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let url = Url::parse(base)?;
    let port = url.port_or_known_default().unwrap_or(DEFAULT_PORT);
    let (connect_host, server_name) = match url.host().context("URL has no host")? {
        url::Host::Domain(d) => (d.to_owned(), rustls::pki_types::ServerName::try_from(d.to_owned())?),
        url::Host::Ipv4(ip) => {
            (ip.to_string(), rustls::pki_types::ServerName::IpAddress(std::net::IpAddr::V4(ip).into()))
        }
        url::Host::Ipv6(ip) => {
            (ip.to_string(), rustls::pki_types::ServerName::IpAddress(std::net::IpAddr::V6(ip).into()))
        }
    };
    let tcp =
        tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect((connect_host.as_str(), port)))
            .await
            .with_context(|| format!("timed out connecting to {base}"))?
            .with_context(|| format!("cannot connect to {base}"))?;
    tcp.set_nodelay(true)?;
    let connector = tokio_rustls::TlsConnector::from(config);
    connector.connect(server_name, tcp).await.with_context(|| format!("TLS handshake with {base} failed"))
}

#[cfg(test)]
mod tests {
    //! Ways argument parsing could fail, written before these tests:
    //! 1. a bare host gets http or no port, so login talks to the wrong place;
    //! 2. a plain number or an unknown unit is misread as a duration;
    //! 3. a huge duration overflows instead of failing.

    use super::*;

    #[test]
    fn urls_get_https_and_the_default_port() {
        assert_eq!(normalise_url("node1.example.com").unwrap(), "https://node1.example.com:8009");
        assert_eq!(normalise_url("https://node1.example.com:9000/x").unwrap(), "https://node1.example.com:9000");
        assert_eq!(normalise_url("192.0.2.10").unwrap(), "https://192.0.2.10:8009");
        assert!(normalise_url("http://node1.example.com").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Ok(90));
        assert_eq!(parse_duration("30m"), Ok(1800));
        assert_eq!(parse_duration("6h"), Ok(21_600));
        assert_eq!(parse_duration("2d"), Ok(172_800));
        assert!(parse_duration("5w").is_err());
        assert!(parse_duration("h").is_err());
        assert!(parse_duration(&format!("{}d", u64::MAX)).is_err());
    }
}
