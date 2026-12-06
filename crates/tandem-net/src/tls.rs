//! TLS configuration and certificate pinning.

use std::sync::Arc;

use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use tandem_core::clipboard::sha256;

use crate::identity::Identity;
use crate::{constant_time_eq, NetError, Result};

/// Install the `ring` crypto provider once per process.
pub fn install_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Format a fingerprint as `SHA256:<lower-case hex>`.
pub fn fingerprint_hex(fingerprint: &[u8; 32]) -> String {
    format!("SHA256:{}", tandem_core::clipboard::hex(fingerprint))
}

/// Client TLS configuration that pins the server certificate.
pub struct PinnedClient {
    config: Arc<ClientConfig>,
    seen: Arc<Mutex<Option<[u8; 32]>>>,
    mismatch: Arc<std::sync::atomic::AtomicBool>,
}

impl PinnedClient {
    /// Build a client config. `expected` is `None` for the first pairing, in
    /// which case the observed fingerprint must be confirmed out of band.
    pub fn new(expected: Option<[u8; 32]>) -> Self {
        install_provider();
        let seen = Arc::new(Mutex::new(None));
        let mismatch = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let verifier = Arc::new(PinVerifier {
            expected,
            seen: Arc::clone(&seen),
            mismatch: Arc::clone(&mismatch),
        });
        // TLS 1.3 only: never negotiate 1.2, even if a peer offers both.
        let config = ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        Self {
            config: Arc::new(config),
            seen,
            mismatch,
        }
    }

    /// The `Arc<ClientConfig>` passed to `tokio-rustls`.
    pub fn config(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.config)
    }

    /// Fingerprint presented by the server during the last handshake.
    pub fn seen_fingerprint(&self) -> Option<[u8; 32]> {
        *self.seen.lock()
    }

    /// True when the presented certificate did not match the pinned value.
    pub fn identity_mismatch(&self) -> bool {
        self.mismatch.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Build the server TLS config from a persisted identity.
///
/// Only TLS 1.3 is enabled; TLS 1.2 clients are refused during the handshake.
pub fn build_server_config(identity: &Identity) -> Result<Arc<ServerConfig>> {
    install_provider();
    let certs = vec![CertificateDer::from(identity.cert_der.clone())];
    let key = parse_key(identity.key_pem.as_bytes())?;
    let config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(Arc::new(config))
}

/// Build a pinning client config (convenience for callers that do not need the
/// observed fingerprint).
pub fn build_client_config(expected: Option<[u8; 32]>) -> Arc<ClientConfig> {
    PinnedClient::new(expected).config()
}

fn parse_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>> {
    let mut reader = std::io::BufReader::new(pem);
    let key = rustls_pemfile::private_key(&mut reader)
        .map_err(|e| NetError::Identity(format!("cannot parse private key: {e}")))?
        .ok_or_else(|| NetError::Identity("private key file is empty".to_string()))?;
    Ok(key)
}

#[derive(Debug)]
struct PinVerifier {
    expected: Option<[u8; 32]>,
    seen: Arc<Mutex<Option<[u8; 32]>>>,
    mismatch: Arc<std::sync::atomic::AtomicBool>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let fingerprint = sha256(end_entity.as_ref());
        if let Some(expected) = self.expected {
            if !constant_time_eq(&expected, &fingerprint) {
                self.mismatch
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return Err(rustls::Error::General(
                    "server certificate fingerprint mismatch".to_string(),
                ));
            }
        }
        *self.seen.lock() = Some(fingerprint);
        Ok(ServerCertVerified::assertion())
    }

    /// TLS 1.2 is disabled in both configs, so this must be unreachable.
    /// Fail closed instead of verifying if a version gate is ever loosened.
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "TLS 1.2 is not supported".to_string(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}
