//! End-to-end TLS tests: pinning, wrong pins, protocol version and a message
//! roundtrip.

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tandem_core::paths::Paths;
use tandem_net::{build_server_config, Identity, NetError, PinnedClient, Session};
use tandem_proto::Message;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Verifier that accepts any certificate; used only to build the adversarial
/// TLS 1.2-only client below, so the failure is provably about protocol
/// version and not about pinning.
#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let provider = rustls::crypto::ring::default_provider();
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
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

async fn spawn_server(identity: Identity) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(build_server_config(&identity).unwrap());
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(socket).await.unwrap();
        // Echo one Bye message back.
        let mut session = Session::new(&mut tls);
        let _ = session.recv_message().await;
        let _ = session
            .send_message(&Message::Bye {
                reason: "ok".to_string(),
            })
            .await;
    });
    port
}

async fn connect(port: u16, client: &PinnedClient) -> Result<TlsStream<TcpStream>, NetError> {
    let tcp = tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| NetError::Timeout("tcp connect"))??;
    let connector = TlsConnector::from(client.config());
    let name = "tandem.local".try_into().unwrap();
    let stream = tokio::time::timeout(Duration::from_secs(2), connector.connect(name, tcp))
        .await
        .map_err(|_| NetError::Timeout("tls handshake"))??;
    Ok(stream)
}

#[tokio::test]
async fn pinned_client_connects_and_receives() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let identity = Identity::load_or_create(&paths).unwrap();
    let expected = identity.fingerprint;
    let port = spawn_server(identity).await;

    let client = PinnedClient::new(Some(expected));
    let stream = connect(port, &client).await.unwrap();
    let mut session = Session::new(stream);
    session
        .send_message(&Message::Bye {
            reason: "hello".to_string(),
        })
        .await
        .unwrap();
    match session.recv_message().await.unwrap() {
        Message::Bye { reason } => assert_eq!(reason, "ok"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(client.seen_fingerprint(), Some(expected));
}

#[tokio::test]
async fn wrong_pin_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let identity = Identity::load_or_create(&paths).unwrap();
    let port = spawn_server(identity).await;

    let client = PinnedClient::new(Some([0u8; 32]));
    let result = connect(port, &client).await;
    assert!(result.is_err(), "handshake must fail with a wrong pin");
}

#[tokio::test]
async fn first_pairing_learns_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let identity = Identity::load_or_create(&paths).unwrap();
    let expected = identity.fingerprint;
    let port = spawn_server(identity).await;

    let client = PinnedClient::new(None);
    let stream = connect(port, &client).await.unwrap();
    drop(stream);
    assert_eq!(client.seen_fingerprint(), Some(expected));
}

#[tokio::test]
async fn tls12_only_client_is_refused_while_tls13_connects() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let identity = Identity::load_or_create(&paths).unwrap();
    let expected = identity.fingerprint;

    // Server for the adversarial attempt. Its TLS config is the production one.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(build_server_config(&identity).unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        acceptor.accept(socket).await
    });

    let legacy = Arc::new(
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
            .with_no_client_auth(),
    );
    let tcp = tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .unwrap()
    .unwrap();
    let name = "tandem.local".try_into().unwrap();
    let client_result = tokio::time::timeout(
        Duration::from_secs(2),
        TlsConnector::from(legacy).connect(name, tcp),
    )
    .await;
    assert!(
        matches!(client_result, Ok(Err(_))),
        "a TLS 1.2-only client must be refused, got {client_result:?}"
    );
    let server_result = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("server handshake must not hang")
        .expect("server task must not panic");
    assert!(
        server_result.is_err(),
        "server must refuse the TLS 1.2 handshake"
    );

    // TLS 1.3 still connects against the same production config.
    let port = spawn_server(identity).await;
    let client = PinnedClient::new(Some(expected));
    let stream = connect(port, &client).await.unwrap();
    assert_eq!(
        stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3),
        "negotiated version must be TLS 1.3"
    );
}
