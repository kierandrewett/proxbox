//! TLS client settings with certificate pinning.
//!
//! Proxmox nodes usually serve a certificate signed by their own cluster CA,
//! which no client trusts by default. proxbox pins the SHA-256 fingerprint of
//! the node's leaf certificate instead, the same way an operator accepts the
//! certificate of the Proxmox web UI once.

use std::sync::{Arc, Mutex};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

/// The crypto provider every proxbox TLS connection uses.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// SHA-256 fingerprint of a DER certificate as colon-separated upper-case hex,
/// the format Proxmox shows in its web UI.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Normalises a fingerprint typed by a person: upper-case, colons between bytes.
pub fn normalise_fingerprint(input: &str) -> Option<String> {
    let hex: String = input.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 64 || input.chars().any(|c| !(c.is_ascii_hexdigit() || c == ':')) {
        return None;
    }
    let upper = hex.to_ascii_uppercase();
    let pairs: Vec<&str> = (0..32).map(|i| &upper[i * 2..i * 2 + 2]).collect();
    Some(pairs.join(":"))
}

/// Accepts a server when its leaf certificate matches the pinned fingerprint,
/// or, when web PKI is enabled, when the certificate chains to a public root.
#[derive(Debug)]
struct PinnedVerifier {
    fingerprint: Option<String>,
    webpki: Option<Arc<WebPkiServerVerifier>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.fingerprint
            && fingerprint(end_entity.as_ref()) == *expected
        {
            return Ok(ServerCertVerified::assertion());
        }
        match &self.webpki {
            Some(webpki) => webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now),
            None => Err(rustls::Error::General(format!(
                "server certificate {} does not match the pinned fingerprint",
                fingerprint(end_entity.as_ref())
            ))),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Client settings that trust only the pinned certificate.
pub fn pinned_config(fingerprint: &str) -> Result<ClientConfig, rustls::Error> {
    build(Some(fingerprint.to_owned()), false)
}

/// Client settings that trust the pinned certificate or any certificate that
/// chains to a public root, so a node that later moves to a public
/// certificate keeps working.
pub fn pinned_or_public_config(fingerprint: Option<&str>) -> Result<ClientConfig, rustls::Error> {
    build(fingerprint.map(str::to_owned), true)
}

fn build(fingerprint: Option<String>, use_webpki: bool) -> Result<ClientConfig, rustls::Error> {
    let provider = provider();
    let webpki = if use_webpki {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Some(verifier)
    } else {
        None
    };
    let verifier = PinnedVerifier { fingerprint, webpki, provider: provider.clone() };
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

/// Records the server's leaf certificate and whether it chains to a public
/// root, then accepts it. Used only by `proxbox login` to show the
/// fingerprint before anything is sent.
#[derive(Debug)]
pub struct CaptureVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    seen: Mutex<Option<(Vec<u8>, bool)>>,
}

impl CaptureVerifier {
    pub fn new() -> Result<Arc<Self>, rustls::Error> {
        let provider = provider();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(Arc::new(Self { webpki, provider, seen: Mutex::new(None) }))
    }

    /// Client settings that use this verifier.
    pub fn config(self: &Arc<Self>) -> Result<ClientConfig, rustls::Error> {
        Ok(ClientConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(self.clone())
            .with_no_client_auth())
    }

    /// The leaf certificate seen in the handshake and whether it is publicly
    /// trusted.
    pub fn seen(&self) -> Option<(Vec<u8>, bool)> {
        self.seen.lock().expect("lock is never poisoned").clone()
    }
}

impl ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let public = self.webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now).is_ok();
        *self.seen.lock().expect("lock is never poisoned") = Some((end_entity.as_ref().to_vec(), public));
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    //! Ways fingerprint input could be mishandled, written before these tests:
    //! 1. lower-case or colon-free input must match the stored form;
    //! 2. wrong length must be rejected, not truncated;
    //! 3. stray characters must be rejected, not silently dropped.

    use super::*;

    const FP: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";

    #[test]
    fn accepts_common_spellings() {
        assert_eq!(normalise_fingerprint(FP).as_deref(), Some(FP));
        assert_eq!(normalise_fingerprint(&FP.to_lowercase()).as_deref(), Some(FP));
        assert_eq!(normalise_fingerprint(&FP.replace(':', "")).as_deref(), Some(FP));
    }

    #[test]
    fn rejects_wrong_length_and_stray_characters() {
        assert_eq!(normalise_fingerprint(&FP[3..]), None);
        assert_eq!(normalise_fingerprint(&format!("{FP} ")), None);
        assert_eq!(normalise_fingerprint(&FP.replace(':', "-")), None);
    }
}
