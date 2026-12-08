//! Forwarding between nodes, front side. A request for a box on another
//! node goes to that node's front over mutual TLS:
//!
//! - this front trusts only the certificates the cluster filesystem lists
//!   for the peer (its cluster-CA certificate and its custom one);
//! - it presents its own cluster-CA certificate, and marks the request with
//!   the `proxbox-forwarded-by` header;
//! - the peer accepts that header only on a connection whose client
//!   certificate is one of the cluster's node certificates, and never
//!   forwards such a request again;
//! - the caller's own token travels with the request, and the peer checks
//!   it with its own Proxmox API, as for any request.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Extension;
use axum::Router;
use axum::extract::ws::{Message as ClientMessage, WebSocket};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum_server::accept::Accept;
use axum_server::tls_rustls::RustlsAcceptor;
use futures_util::{SinkExt, StreamExt};
use proxbox_api::tls;
use proxbox_api::types::ErrorBody;
use rustls::DigitallySignedStruct;
use rustls::DistinguishedName;
use rustls::SignatureScheme;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as PeerMessage;

use super::cluster::Member;
use super::front::ApiError;
use super::ipc::{WorkerClient, WorkerOp, WorkerReply};
use crate::cli::Socket;

/// Header on a forwarded request, naming the node that sent it.
pub const FORWARDED_BY: &str = "proxbox-forwarded-by";

/// How long the member list is used before it is read again.
const MEMBERS_FRESH: Duration = Duration::from_secs(30);
/// An unknown node or certificate rereads the list, at most this often.
const MEMBERS_RETRY: Duration = Duration::from_secs(3);

/// Fingerprint of the client certificate on this connection, if any.
#[derive(Clone)]
pub struct PeerCert(pub Option<String>);

/// Accepts TLS connections and tags each request with the client
/// certificate the connection presented.
#[derive(Clone)]
pub struct PeerAcceptor(pub RustlsAcceptor);

impl Accept<TcpStream, Router> for PeerAcceptor {
    type Stream = tokio_rustls::server::TlsStream<TcpStream>;
    type Service = Router;
    type Future = Pin<Box<dyn Future<Output = io::Result<(Self::Stream, Router)>> + Send>>;

    fn accept(&self, stream: TcpStream, service: Router) -> Self::Future {
        let handshake = self.0.accept(stream, service);
        Box::pin(async move {
            let (stream, router) = handshake.await?;
            let fingerprint =
                stream.get_ref().1.peer_certificates().and_then(|chain| chain.first()).map(|c| tls::fingerprint(c));
            Ok((stream, router.layer(Extension(PeerCert(fingerprint)))))
        })
    }
}

/// Server settings: the node certificate, and an optional client
/// certificate. Which client certificates count is decided per request
/// against the cluster's node certificates, not by a CA here: Proxmox node
/// certificates are issued for server use only, so a standard client
/// certificate check would refuse them, and the list in `/etc/pve` is
/// narrower than the CA anyway.
pub fn server_config(cert_pem: &str, key_pem: &str) -> anyhow::Result<rustls::ServerConfig> {
    let provider = tls::provider();
    let (certs, key) = identity(cert_pem, key_pem)?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(AnyClientCert(provider)))
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// Accepts any client certificate whose key signed the handshake; the
/// fingerprint is checked later. Clients without one are accepted too.
#[derive(Debug)]
struct AnyClientCert(Arc<CryptoProvider>);

impl ClientCertVerifier for AnyClientCert {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn identity(cert_pem: &str, key_pem: &str) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())?;
    Ok((certs, key))
}

/// The other nodes of the cluster, and this node's identity towards them.
pub struct Peers {
    worker: WorkerClient,
    local: String,
    port: u16,
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    members: Mutex<Option<(Instant, Arc<Vec<Member>>)>>,
}

impl Peers {
    pub fn new(worker: WorkerClient, local: String, port: u16, cert_pem: &str, key_pem: &str) -> anyhow::Result<Self> {
        let (cert_chain, key) = identity(cert_pem, key_pem)?;
        Ok(Self { worker, local, port, cert_chain, key, members: Mutex::new(None) })
    }

    /// The member list: cached, reread when stale, or when `reread` is set
    /// and the last read is older than `MEMBERS_RETRY`.
    async fn members(&self, reread: bool) -> Result<Arc<Vec<Member>>, ApiError> {
        let mut cached = self.members.lock().await;
        if let Some((read_at, list)) = cached.as_ref() {
            let age = read_at.elapsed();
            if age < MEMBERS_FRESH && !(reread && age >= MEMBERS_RETRY) {
                return Ok(list.clone());
            }
        }
        let list = match self.worker.call(WorkerOp::Members).await? {
            WorkerReply::Members(list) => Arc::new(list),
            other => return Err(unexpected(&other)),
        };
        *cached = Some((Instant::now(), list.clone()));
        Ok(list)
    }

    /// The member named `node`.
    pub async fn member(&self, node: &str) -> Result<Member, ApiError> {
        for reread in [false, true] {
            if let Some(member) = self.members(reread).await?.iter().find(|m| m.name == node) {
                return Ok(member.clone());
            }
        }
        Err(ApiError(StatusCode::BAD_REQUEST, format!("node {node} is not in this cluster")))
    }

    /// Whether this request came from another node: it carries the
    /// forwarding header, on a connection with a cluster node's
    /// certificate. The header without such a certificate is refused.
    pub async fn forwarded(&self, headers: &HeaderMap, peer: &PeerCert) -> Result<bool, ApiError> {
        let Some(from) = headers.get(FORWARDED_BY) else { return Ok(false) };
        let refused =
            || ApiError(StatusCode::FORBIDDEN, "forwarded requests are accepted only from cluster nodes".to_owned());
        let fingerprint = peer.0.as_ref().ok_or_else(refused)?;
        for reread in [false, true] {
            if self.members(reread).await?.iter().any(|m| m.fingerprints.contains(fingerprint)) {
                eprintln!("[forward] request from {}", from.to_str().unwrap_or("?"));
                return Ok(true);
            }
        }
        Err(refused())
    }

    /// Base URL and TLS settings for calls to `node`.
    async fn target(&self, node: &str) -> Result<(String, rustls::ClientConfig), ApiError> {
        let member = self.member(node).await?;
        let address = member.address.as_deref().ok_or_else(|| {
            ApiError(StatusCode::BAD_GATEWAY, format!("the cluster lists no address for node {node}"))
        })?;
        if !member.online {
            return Err(ApiError(StatusCode::BAD_GATEWAY, format!("node {node} is offline")));
        }
        let host = if address.contains(':') { format!("[{address}]") } else { address.to_owned() };
        let config = tls::peer_config(member.fingerprints, self.cert_chain.clone(), self.key.clone_key())
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("TLS setup for node {node}: {e}")))?;
        Ok((format!("https://{host}:{}", self.port), config))
    }

    /// Sends one JSON request to `node` and returns its answer as is.
    pub async fn json(
        &self,
        node: &str,
        method: Method,
        path: &str,
        headers: &HeaderMap,
        body: Option<&serde_json::Value>,
    ) -> Result<Response, ApiError> {
        let (status, bytes) = self.call(node, method, path, headers, body).await?;
        Ok((status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response())
    }

    /// Sends one JSON request to `node` with the caller's token. Returns the
    /// status and body; only a node that cannot be reached is an error.
    pub async fn call(
        &self,
        node: &str,
        method: Method,
        path: &str,
        headers: &HeaderMap,
        body: Option<&serde_json::Value>,
    ) -> Result<(StatusCode, axum::body::Bytes), ApiError> {
        let (base, config) = self.target(node).await?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(config)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("HTTP client: {e}")))?;
        let method = reqwest::Method::from_bytes(method.as_str().as_bytes()).expect("HTTP methods convert");
        let mut request = http.request(method, format!("{base}{path}")).header(FORWARDED_BY, &self.local);
        if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            request = request.header(header::AUTHORIZATION.as_str(), auth);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| unreachable_node(node, &e))?;
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let bytes = response.bytes().await.map_err(|e| unreachable_node(node, &e))?;
        Ok((status, bytes))
    }

    /// Opens the same WebSocket on `node`. An HTTP refusal from the peer
    /// becomes this request's answer.
    pub async fn websocket(&self, node: &str, path: &str, headers: &HeaderMap) -> Result<Socket, ApiError> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let (base, mut config) = self.target(node).await?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = crate::cli::connect_tls(&base, Arc::new(config)).await.map_err(|e| unreachable_node(node, &e))?;
        let authority = base.trim_start_matches("https://");
        let mut request = format!("wss://{authority}{path}")
            .into_client_request()
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let extra = request.headers_mut();
        extra.insert(FORWARDED_BY, self.local.parse().map_err(|_| unexpected(&"node name"))?);
        if let Some(auth) = headers.get(header::AUTHORIZATION) {
            extra.insert(header::AUTHORIZATION.as_str(), auth.as_bytes().try_into().map_err(|_| unexpected(&"token"))?);
        }
        match tokio_tungstenite::client_async(request, tls).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                let status = StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                let body = response.body().as_deref().unwrap_or_default();
                let message = serde_json::from_slice::<ErrorBody>(body)
                    .map(|e| e.error)
                    .unwrap_or_else(|_| String::from_utf8_lossy(body).trim().to_owned());
                Err(ApiError(status, message))
            }
            Err(e) => Err(unreachable_node(node, &e)),
        }
    }
}

/// Moves messages between the client and the peer until either side ends,
/// then closes both. A client that leaves closes the peer connection, so
/// the peer stops the command as it would for a direct client.
pub async fn relay(client: WebSocket, peer: Socket) {
    let (mut client_tx, mut client_rx) = client.split();
    let (mut peer_tx, mut peer_rx) = peer.split();
    let up = async {
        while let Some(Ok(message)) = client_rx.next().await {
            let message = match message {
                ClientMessage::Text(text) => PeerMessage::Text(text.as_str().into()),
                ClientMessage::Binary(data) => PeerMessage::Binary(data),
                ClientMessage::Close(_) => break,
                ClientMessage::Ping(_) | ClientMessage::Pong(_) => continue,
            };
            if peer_tx.send(message).await.is_err() {
                break;
            }
        }
    };
    let down = async {
        while let Some(Ok(message)) = peer_rx.next().await {
            let message = match message {
                PeerMessage::Text(text) => ClientMessage::Text(text.as_str().into()),
                PeerMessage::Binary(data) => ClientMessage::Binary(data),
                PeerMessage::Close(_) => break,
                PeerMessage::Ping(_) | PeerMessage::Pong(_) | PeerMessage::Frame(_) => continue,
            };
            if client_tx.send(message).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = up => {}
        () = down => {}
    }
    let _ = peer_tx.close().await;
    let _ = client_tx.close().await;
}

fn unreachable_node(node: &str, e: &dyn std::fmt::Display) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, format!("cannot reach node {node}: {e}"))
}

fn unexpected(what: &dyn std::fmt::Debug) -> ApiError {
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("unexpected {what:?}"))
}
