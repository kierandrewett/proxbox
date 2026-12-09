//! The client commands: `login`, `create`, `list`, `delete`, `sweep`.
//! `exec`, `push` and `pull` are in `remote`.
//!
//! Data goes to stdout (box IDs, tables, JSON); progress and messages go to
//! stderr, so scripts can capture output cleanly.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use proxbox_api::tls;
use proxbox_api::types::{BoxInfo, CreateRequest, DEFAULT_PORT, ErrorBody, SweepResult, WhoAmI};
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::paths;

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
/// status on.
#[derive(Debug)]
pub struct HttpStatus {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {})", self.message, self.status)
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
                let message = serde_json::from_slice::<ErrorBody>(body)
                    .map(|e| e.error)
                    .unwrap_or_else(|_| String::from_utf8_lossy(body).trim().to_owned());
                bail!("{message} (HTTP {})", response.status().as_u16());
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
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            let message = serde_json::from_slice::<ErrorBody>(&bytes)
                .map(|e| e.error)
                .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).trim().to_owned());
            return Err(HttpStatus { status: status.as_u16(), message }.into());
        }
        if bytes.is_empty() {
            return Ok(serde_json::from_value(serde_json::Value::Null)?);
        }
        serde_json::from_slice(&bytes).with_context(|| format!("unexpected response from {url}"))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        self.send(Method::GET, path, None::<&()>).await
    }

    pub async fn create(&self, request: &CreateRequest) -> anyhow::Result<BoxInfo> {
        self.send(Method::POST, "/api/v1/boxes", Some(request)).await
    }

    pub async fn list(&self) -> anyhow::Result<Vec<BoxInfo>> {
        self.get("/api/v1/boxes").await
    }

    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        let path = format!("/api/v1/boxes/{}", proxbox_api::pve::segment(key));
        self.send::<serde_json::Value>(Method::DELETE, &path, None::<&()>).await.map(drop)
    }

    pub async fn sweep(&self) -> anyhow::Result<SweepResult> {
        self.send(Method::POST, "/api/v1/sweep", None::<&()>).await
    }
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
        eprintln!("The node's certificate is not publicly trusted. Its SHA-256 fingerprint is:");
        eprintln!("  {seen}");
        eprintln!("Compare it with the fingerprint under Node > System > Certificates in the Proxmox web UI.");
        if !args.yes && !confirm("Trust this certificate?")? {
            bail!("not trusted; nothing saved");
        }
    }

    let token_id = match args.token_id {
        Some(id) => id,
        None => prompt("Proxmox API token ID (USER@REALM!NAME): ")?,
    };
    if !token_id.contains('@') || !token_id.contains('!') {
        bail!("token ID must look like USER@REALM!NAME");
    }
    let secret = match std::env::var("PROXBOX_TOKEN_SECRET") {
        Ok(secret) => secret,
        Err(_) => rpassword::prompt_password("Token secret: ").context("cannot read the token secret")?,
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
    eprintln!("Logged in to node {} as {} (context {name}).", who.node, who.token_id);
    if !who.can_create {
        eprintln!("This token cannot use boxes yet: grant it the ProxboxUser role on /pool/proxbox.");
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
    /// Idle time before the box is deleted, for example 30m, 6h or 2d.
    #[arg(long, value_parser = parse_duration, conflicts_with = "keep")]
    ttl: Option<u64>,
    /// Never delete the box for being idle.
    #[arg(long)]
    keep: bool,
    /// Print the box as JSON.
    #[arg(long)]
    json: bool,
}

pub async fn create(context: Option<&str>, args: CreateArgs) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    let request = CreateRequest {
        request_id: crate::digest::random_hex(16),
        name: args.name,
        cpu: args.cpu,
        mem_gb: args.mem,
        disk_gb: args.disk,
        image: args.image,
        node: args.node,
        ttl_secs: args.ttl,
        keep: args.keep,
    };
    eprintln!("Creating box...");
    let info = api.create(&request).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        eprintln!("Created box {} ({}) on {}, VMID {}.", info.id, info.name, info.node, info.vmid);
        println!("{}", info.id);
    }
    Ok(())
}

pub async fn list(context: Option<&str>, json: bool) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    let boxes = api.list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&boxes)?);
        return Ok(());
    }
    if boxes.is_empty() {
        eprintln!("No boxes.");
        return Ok(());
    }
    let now = crate::serve::worker::unix_now();
    let rows: Vec<[String; 7]> = boxes
        .iter()
        .map(|b| {
            [
                b.id.clone(),
                b.name.clone(),
                b.node.clone(),
                b.status.clone(),
                age(now - b.created),
                b.lease_until.map_or_else(|| "kept".to_owned(), |until| age(until - now)),
                b.image.clone(),
            ]
        })
        .collect();
    print_table(["ID", "NAME", "NODE", "STATUS", "AGE", "IDLE LEFT", "IMAGE"], &rows);
    Ok(())
}

pub async fn delete(context: Option<&str>, key: &str) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    api.delete(key).await?;
    eprintln!("Deleted {key}.");
    Ok(())
}

/// Deletes every box of the current token. Asks first when run at a
/// terminal, unless `yes`.
pub async fn sweep(context: Option<&str>, yes: bool, json: bool) -> anyhow::Result<()> {
    let api = Api::new(&resolve_context(context)?)?;
    if !yes && std::io::stdin().is_terminal() {
        let boxes = api.list().await?;
        if boxes.is_empty() {
            eprintln!("No boxes.");
            return Ok(());
        }
        let names: Vec<String> = boxes.iter().map(|b| format!("{} ({})", b.id, b.name)).collect();
        eprintln!("This deletes {} boxes: {}", boxes.len(), names.join(", "));
        if !confirm("Delete them?")? {
            bail!("nothing deleted");
        }
    }
    let result = api.sweep().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        for id in &result.deleted {
            println!("{id}");
        }
        for failure in &result.failed {
            eprintln!("cannot delete {}: {}", failure.id, failure.error);
        }
        eprintln!("Deleted {} boxes.", result.deleted.len());
    }
    if !result.failed.is_empty() {
        bail!("{} boxes were not deleted", result.failed.len());
    }
    Ok(())
}

fn print_table<const N: usize>(headers: [&str; N], rows: &[[String; N]]) {
    let mut widths = headers.map(str::len);
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells.iter().zip(widths).map(|(c, w)| format!("{c:<w$}")).collect();
        println!("{}", padded.join("  ").trim_end());
    };
    line(headers.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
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

fn confirm(question: &str) -> anyhow::Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("cannot ask for confirmation without a terminal; pass --fingerprint or --yes");
    }
    let answer = prompt(&format!("{question} [y/N] "))?;
    Ok(matches!(answer.as_str(), "y" | "Y" | "yes"))
}

fn prompt(question: &str) -> anyhow::Result<String> {
    eprint!("{question}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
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
