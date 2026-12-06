//! Client side of code pairing (repair plan 1.4).
//!
//! After `AuthResult { ok: true, token }` the client says `Bye` and half-closes.
//! That is success: it must not surface as a retry, must not log an error, the
//! token must be on disk, and the next start must reuse it. A server that
//! answers `Error` instead of `AuthResult` must have its code and message
//! reported, not "expected AuthResult, got Error".
#![allow(clippy::field_reassign_with_default)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::geometry::{DisplayInfo, Edge};
use tandem_core::paths::Paths;
use tandem_daemon::{TrustedPeer, TrustedStore};
use tandem_net::{build_server_config, Identity, Session};
use tandem_platform::MockPlatform;
use tandem_proto::{ErrorCode, HelloAck, Message};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PAIR-PRIMARY".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config(primary_port: u16) -> Config {
    let mut config = Config::default();
    config.device_name = "PAIR-SECONDARY".to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.client.host = "127.0.0.1".to_string();
    config.client.port = primary_port;
    config
}

async fn wait_for<F>(mut predicate: F, timeout: Duration) -> bool
where
    F: FnMut() -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    predicate()
}

async fn control(port: u16, token: &str, request: serde_json::Value) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut request = request;
    if let Some(object) = request.as_object_mut() {
        object.insert(
            "token".to_string(),
            serde_json::Value::String(token.to_string()),
        );
    }
    let mut payload = serde_json::to_vec(&request).unwrap();
    payload.push(b'\n');
    stream.write_all(&payload).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    serde_json::from_str(text.lines().next().unwrap()).unwrap()
}

fn daemon_token(paths: &Paths) -> String {
    std::fs::read_to_string(paths.daemon_token_file())
        .expect("daemon token file")
        .trim()
        .to_string()
}

/// Start a primary that only answers `Hello` and then refuses the credential.
async fn spawn_refusing_primary(message: &'static str) -> u16 {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let identity = Identity::load_or_create(&paths).expect("mock identity");
    let fingerprint = identity.fingerprint_hex();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(build_server_config(&identity).expect("server config"));
    tokio::spawn(async move {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let Ok(tls) = acceptor.accept(socket).await else {
            return;
        };
        let mut session = Session::new(tls);
        let _ = session.recv_message().await; // Hello
        let _ = session
            .send_message(&Message::HelloAck(HelloAck::new(
                "mock-primary",
                "MOCK-PRIMARY",
                tandem_proto::message::feature::LOCAL,
                true,
                fingerprint,
                vec![0u8; 16],
            )))
            .await;
        let _ = session.recv_message().await; // Authenticate { PairCode }
        let _ = session
            .send_message(&Message::Error {
                code: ErrorCode::RateLimited,
                message: message.to_string(),
            })
            .await;
        let _ = session.shutdown().await;
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn code_pairing_is_clean_and_the_saved_token_is_reused() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    let mut saved = primary_cfg.clone();
    saved.network.port = 24_950;
    saved.save(&primary_paths.config_file()).unwrap();
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let code = primary.pairing_code().expect("a pairing code is generated");

    let client_cfg = secondary_config(primary.listen_port());
    let mut saved_client = client_cfg.clone();
    saved_client.network.port = 24_951;
    saved_client.save(&secondary_paths.config_file()).unwrap();
    let secondary = tandem_daemon::start_secondary(
        client_cfg.clone(),
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        Some(code.clone()),
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");

    assert!(
        wait_for(
            || secondary.state().read().peer.is_some(),
            Duration::from_secs(30)
        )
        .await,
        "code pairing did not connect (status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    assert!(
        secondary.state().read().last_error.is_none(),
        "a successful pairing must not leave an error: {:?}",
        secondary.state().read().last_error
    );

    // The issued token is persisted, and only as a token: no pairing code and
    // no plaintext server-side hash ever lands in the client store.
    let text = std::fs::read_to_string(secondary_paths.client_file()).expect("client.json");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let peers = value["peers"].as_array().expect("peers array");
    assert_eq!(peers.len(), 1, "exactly one primary is trusted: {value}");
    let token = peers[0]["token"].as_str().expect("token");
    assert_eq!(token.len(), 64, "a token is 256 bits of hex");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(peers[0]["fingerprint"]
        .as_str()
        .unwrap()
        .starts_with("SHA256:"));
    assert!(
        !text.contains(&code),
        "the one-time pairing code must never be stored"
    );

    // A second start with no code must reconnect from the saved token.
    secondary.stop().await;
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(15)
        )
        .await,
        "the primary still believes a peer is connected"
    );

    let restarted = tandem_daemon::start_secondary(
        client_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary restarts");
    assert!(
        wait_for(
            || restarted.state().read().peer.is_some() && primary.state().read().peer.is_some(),
            Duration::from_secs(30)
        )
        .await,
        "the saved token was not reused (status: {:?}, error: {:?})",
        restarted.state().read().status,
        restarted.state().read().last_error
    );

    let status = control(
        restarted.control_port(),
        &daemon_token(&secondary_paths),
        serde_json::json!({"cmd": "status"}),
    )
    .await;
    assert_eq!(status["ok"], true);
    assert!(
        status["state"]["last_error"].is_null(),
        "a token reconnect must not report an error: {status}"
    );

    restarted.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_error_is_reported_with_its_code() {
    let port = spawn_refusing_primary("too many attempts; generate a new code").await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let config = secondary_config(port);

    let error = tandem_daemon::pair_once(&config, &paths, "127.0.0.1", port, "AAAA-AAAA")
        .await
        .expect_err("the server refused the pairing");
    let text = format!("{error:#}");
    assert!(text.contains("RateLimited"), "{text}");
    assert!(text.contains("too many attempts"), "{text}");
    assert!(
        !text.contains("expected AuthResult"),
        "a server Error must not be reported as an unexpected message: {text}"
    );
    assert!(
        !paths.client_file().exists(),
        "a refused pairing must not persist a token"
    );
}

// ---------------------------------------------------------------------------
// Peer text on the client side is untrusted input too.
// ---------------------------------------------------------------------------

/// A reason the primary could really send: a newline, a carriage return, a
/// terminal escape and non-ASCII text.
const HOSTILE_REASON: &str = "line1\nline2\r\x1b[31mпривет";

/// Pure ASCII and still hostile: `is_ascii()` alone is not a filter, because a
/// newline or an escape in ASCII text forges a log line just as well.
const HOSTILE_ASCII: &str = "line1\nline2\r\x1b[31mBOOM";

/// Minimal subscriber that keeps the rendered event fields as strings.
///
/// `%field` values are rendered through `Display`, so a raw newline stays a raw
/// newline in the collected line instead of becoming an escape sequence.
#[derive(Clone, Default)]
struct Collector {
    events: Arc<Mutex<Vec<String>>>,
}

impl Subscriber for Collector {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let line = format!(
            "{} {} {}",
            event.metadata().level(),
            event.metadata().target(),
            fields.fields.join(" ")
        );
        if let Ok(mut events) = self.events.lock() {
            events.push(line);
        }
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

#[derive(Default)]
struct Fields {
    fields: Vec<String>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields.push(format!("{}={:?}", field.name(), value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields.push(format!("{}={:?}", field.name(), value));
    }
}

/// Every character of a log line must be printable ASCII.
fn assert_log_line_is_safe(line: &str) {
    for character in line.chars() {
        assert!(
            !character.is_control(),
            "control character {character:?} in the log: {line:?}"
        );
        assert!(
            character.is_ascii(),
            "non-ASCII character {character:?} in the log: {line:?}"
        );
    }
}

/// Next decoded message, skipping input frames and answering pings.
async fn next_message<S>(session: &mut Session<S>) -> Option<Message>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let frame = session.recv_frame().await.ok()?;
        if frame.kind == tandem_proto::frame::FrameKind::Input {
            continue;
        }
        let message = tandem_proto::decode_frame(&frame).ok()?;
        match message {
            Message::Ping { id, sent_ms } => {
                session
                    .send_message(&Message::Pong {
                        id,
                        sent_ms,
                        peer_ms: 0,
                    })
                    .await
                    .ok()?;
            }
            other => return Some(other),
        }
    }
}

/// A raw primary that accepts the saved token, then plays hostile peer text.
///
/// The daemon's own primary never sends a newline or an escape in a
/// `FileReject`/`FileResult`/`Error` reason, so the only way to check that the
/// client filters such text is to speak the protocol by hand.
async fn spawn_hostile_primary(
    listener: TcpListener,
    identity: Identity,
    fingerprint: String,
) -> tokio::task::JoinHandle<()> {
    let acceptor = TlsAcceptor::from(build_server_config(&identity).expect("server config"));
    tokio::spawn(async move {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let Ok(tls) = acceptor.accept(socket).await else {
            return;
        };
        let mut session = Session::new(tls);

        // Hello → HelloAck.
        if !matches!(next_message(&mut session).await, Some(Message::Hello(_))) {
            return;
        }
        if session
            .send_message(&Message::HelloAck(HelloAck::new(
                "mock-primary",
                "MOCK-PRIMARY",
                tandem_proto::message::feature::LOCAL,
                false,
                fingerprint,
                vec![0u8; 16],
            )))
            .await
            .is_err()
        {
            return;
        }
        // Authenticate → AuthResult. The token itself is not checked: this peer
        // exists to send text, not to authenticate.
        if !matches!(
            next_message(&mut session).await,
            Some(Message::Authenticate { .. })
        ) {
            return;
        }
        if session
            .send_message(&Message::AuthResult {
                ok: true,
                token: None,
                reason: None,
                code: None,
            })
            .await
            .is_err()
        {
            return;
        }
        let layout = Message::Layout {
            displays: vec![DisplayInfo {
                id: 1,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
                dpi: 96,
            }],
            side: Edge::Right,
            edge: None,
        };
        if session.send_message(&layout).await.is_err() {
            return;
        }
        // The client answers with its own layout; skip anything else.
        loop {
            match next_message(&mut session).await {
                Some(Message::Layout { .. }) => break,
                Some(_) => {}
                None => return,
            }
        }

        // 1. Reject the first send with hostile text.
        let rejected_id = match wait_for_offer(&mut session).await {
            Some(transfer_id) => transfer_id,
            None => return,
        };
        if session
            .send_message(&Message::FileReject {
                transfer_id: rejected_id,
                reason: HOSTILE_REASON.to_string(),
            })
            .await
            .is_err()
        {
            return;
        }

        // 2. Accept the second, take the bytes, then refuse the write.
        let refused_id = match wait_for_offer(&mut session).await {
            Some(transfer_id) => transfer_id,
            None => return,
        };
        if session
            .send_message(&Message::FileAccept {
                transfer_id: refused_id,
            })
            .await
            .is_err()
        {
            return;
        }
        loop {
            match next_message(&mut session).await {
                Some(Message::FileChunk { .. }) => {}
                Some(Message::FileDone { .. }) => break,
                Some(_) => {}
                None => return,
            }
        }
        if session
            .send_message(&Message::FileResult {
                transfer_id: refused_id,
                ok: false,
                message: HOSTILE_REASON.to_string(),
            })
            .await
            .is_err()
        {
            return;
        }

        // 3. A protocol error that ends the session.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = session
            .send_message(&Message::Error {
                code: ErrorCode::Internal,
                message: HOSTILE_ASCII.to_string(),
            })
            .await;
        let _ = session.shutdown().await;
    })
}

/// Wait for the next `FileOffer` and return its id.
async fn wait_for_offer<S>(session: &mut Session<S>) -> Option<u64>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        if let Message::FileOffer(offer) = next_message(session).await? {
            return Some(offer.transfer_id);
        }
    }
}

/// Send cards whose detail contains `needle`, as `(id, detail)`.
fn send_cards(daemon: &tandem_daemon::Daemon, needle: &str) -> Vec<(u64, String)> {
    let state = daemon.state();
    let state = state.read();
    state
        .transfers
        .iter()
        .filter(|transfer| transfer.direction == "send" && transfer.detail.contains(needle))
        .map(|transfer| (transfer.id, transfer.detail.clone()))
        .collect()
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// Peer text must be filtered in the client's log and cleaned for the user.
///
/// Covers the three session messages that carry peer text: `FileReject`,
/// `FileResult { ok: false }` and the protocol `Error` that ends the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_keeps_peer_text_out_of_the_log() {
    let collected = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Collector {
        events: Arc::clone(&collected),
    })
    .expect("no other global subscriber in this test binary");

    let raw_dir = tempfile::tempdir().unwrap();
    let raw_paths = Paths::with_root(raw_dir.path()).unwrap();
    let identity = Identity::load_or_create(&raw_paths).expect("raw identity");
    let fingerprint = identity.fingerprint_hex();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hostile = spawn_hostile_primary(listener, identity, fingerprint.clone()).await;

    // Seed the trusted peer directly: the client only needs a token and a
    // pinned fingerprint, not a real pairing exchange.
    let secondary_dir = tempfile::tempdir().unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();
    let mut store = TrustedStore::empty(secondary_paths.client_file());
    store.upsert(TrustedPeer {
        device_id: "mock-primary".to_string(),
        name: "MOCK-PRIMARY".to_string(),
        host: "127.0.0.1".to_string(),
        port,
        token: "ab".repeat(32),
        fingerprint,
        last_seen_ms: 0,
    });
    store.save().expect("seed the trusted store");

    let client_cfg = secondary_config(port);
    let mut saved_client = client_cfg.clone();
    saved_client.network.port = 24_952;
    saved_client.save(&secondary_paths.config_file()).unwrap();
    let secondary = tandem_daemon::start_secondary(
        client_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    assert!(
        wait_for(
            || secondary.state().read().peer.is_some(),
            Duration::from_secs(15)
        )
        .await,
        "the raw primary did not complete the handshake: {:?}",
        secondary.state().read().last_error
    );
    let token = daemon_token(&secondary_paths);

    // --- 1. A rejection of a live send. ------------------------------------
    let first = secondary_dir.path().join("first.txt");
    std::fs::write(&first, b"first payload").unwrap();
    let response = control(
        secondary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [first.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");
    assert!(
        wait_for(
            || !send_cards(&secondary, "line1line2").is_empty(),
            Duration::from_secs(10)
        )
        .await,
        "the rejected send never failed: {:?}",
        secondary.state().read().transfers
    );
    let (rejected_id, detail) = send_cards(&secondary, "line1line2")
        .into_iter()
        .next()
        .expect("checked above");
    assert!(
        detail.contains("привет"),
        "the user keeps the peer's reason: {detail:?}"
    );
    assert!(
        !has_control(&detail),
        "the card must not carry control characters: {detail:?}"
    );

    // --- 2. A mid-transfer `FileResult { ok: false }`. ---------------------
    let second = secondary_dir.path().join("second.txt");
    std::fs::write(&second, b"second payload").unwrap();
    let response = control(
        secondary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [second.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "second send failed: {response}");
    assert!(
        wait_for(
            || send_cards(&secondary, "line1line2").len() >= 2,
            Duration::from_secs(10)
        )
        .await,
        "the refused send never failed: {:?}",
        secondary.state().read().transfers
    );
    let cards = send_cards(&secondary, "line1line2");
    let refused = cards
        .iter()
        .find(|(id, _)| *id != rejected_id)
        .expect("a second failed send");
    assert!(
        refused.1.contains("привет") && refused.1.contains("[31m"),
        "the receiver's reason must survive, only the escape byte is dropped: {:?}",
        refused.1
    );
    assert!(
        !has_control(&refused.1),
        "the card must not carry control characters: {:?}",
        refused.1
    );

    // --- 3. The protocol `Error` that ends the session. --------------------
    assert!(
        wait_for(
            || secondary
                .state()
                .read()
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("peer error Internal")),
            Duration::from_secs(10)
        )
        .await,
        "the peer error must reach the user: {:?}",
        secondary.state().read().last_error
    );
    let last_error = secondary.state().read().last_error.clone().unwrap();
    assert!(
        last_error.contains("line1line2") && last_error.contains("BOOM"),
        "the user keeps the cleaned peer text: {last_error:?}"
    );
    assert!(
        !has_control(&last_error),
        "last_error must not carry control characters: {last_error:?}"
    );

    // --- The log side. -----------------------------------------------------
    let events = collected.lock().unwrap().clone();
    for event in &events {
        assert!(
            !event.contains('\n') && !event.contains('\r') && !event.contains('\t'),
            "a log line contains a line break or tab: {event:?}"
        );
        assert!(
            !event.contains('\x1b'),
            "a log line contains an escape sequence: {event:?}"
        );
        assert!(
            !event.contains("привет"),
            "peer text reached the log unfiltered: {event:?}"
        );
    }

    let rejected = events
        .iter()
        .find(|event| event.contains("peer rejected transfer"))
        .unwrap_or_else(|| panic!("no rejection line in {events:#?}"));
    assert_log_line_is_safe(rejected);

    // The success path is not covered here (the peer refuses), but the result
    // line must still be free of the peer's text.
    let finished = events
        .iter()
        .find(|event| event.contains("transfer finished"))
        .unwrap_or_else(|| panic!("no result line in {events:#?}"));
    assert_log_line_is_safe(finished);

    let ended = events
        .iter()
        .find(|event| {
            event.contains("secondary session ended; retrying") && event.contains("phase=\"read\"")
        })
        .unwrap_or_else(|| panic!("no session end line in {events:#?}"));
    assert_log_line_is_safe(ended);
    assert!(
        ended.contains("reason=\"session_failed\""),
        "the session line must carry the machine code: {ended:?}"
    );

    hostile.abort();
    secondary.stop().await;
}
