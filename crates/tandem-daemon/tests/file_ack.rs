//! File-transfer acknowledgements and id scoping (REPAIR-PLAN 2.11).
//!
//! Three properties are checked against the real engine:
//!
//! * data for a transfer id this side does not own is answered with
//!   `FileResult { ok: false }` instead of being swallowed;
//! * a sender marks a transfer "done" only after the receiver's `FileResult`,
//!   and "failed" when that verdict never comes;
//! * the two directions number their transfers independently, so an outgoing
//!   id 1 and an incoming id 1 are two cards and never overwrite each other.
#![allow(clippy::field_reassign_with_default)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::device::DeviceIdentity;
use tandem_core::geometry::{DisplayInfo, Edge};
use tandem_core::paths::Paths;
use tandem_net::{PinnedClient, Session};
use tandem_platform::MockPlatform;
use tandem_proto::message::{Credential, ErrorCode, FileEntry, FileOffer, Hello, Message};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

fn primary_config(name: &str) -> Config {
    let mut config = Config::default();
    config.device_name = name.to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config(name: &str) -> Config {
    let mut config = Config::default();
    config.device_name = name.to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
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
        .unwrap()
        .trim()
        .to_string()
}

/// First path under `root` whose file name is `name`.
fn find_path(root: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_path(&path, name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
    }
    None
}

/// A separate address on the loopback adapter, for a client that must not be
/// mistaken for another connection of the same host.
async fn loopback_stream(port: u16) -> TcpStream {
    let socket = TcpSocket::new_v4().expect("IPv4 socket");
    socket
        .bind(std::net::SocketAddr::from(([127, 0, 0, 2], 0)))
        .expect("bind a distinct loopback source address");
    socket
        .connect(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("connect")
}

/// An authenticated secondary spoken to directly over the wire.
///
/// The daemon's secondary always answers `FileResult`, so the paths that must
/// stay silent or lie about the verdict can only be exercised from a peer that
/// implements the protocol by hand.
struct RawPeer {
    session: Session<TlsStream<TcpStream>>,
}

impl RawPeer {
    /// Receive the next non-heartbeat control/bulk message within `wait`,
    /// answering pings. Input frames (the primary resynchronises held keys at
    /// session start) are skipped, as is anything this peer does not care
    /// about.
    async fn recv_within(&mut self, wait: Duration) -> Option<Message> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let frame = match tokio::time::timeout(left, self.session.recv_frame()).await {
                Ok(Ok(frame)) => frame,
                _ => return None,
            };
            if frame.kind == tandem_proto::frame::FrameKind::Input {
                continue;
            }
            let message = match tandem_proto::decode_frame(&frame) {
                Ok(message) => message,
                Err(_) => return None,
            };
            match message {
                Message::Ping { id, sent_ms } => {
                    self.session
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

    async fn recv(&mut self) -> Message {
        self.recv_within(Duration::from_secs(10))
            .await
            .expect("timed out waiting for the primary")
    }

    /// Receive messages until `predicate` matches.
    async fn recv_matching<F>(&mut self, mut predicate: F) -> Message
    where
        F: FnMut(&Message) -> bool,
    {
        loop {
            let message = self.recv().await;
            if predicate(&message) {
                return message;
            }
        }
    }

    async fn send(&mut self, message: &Message) {
        self.session
            .send_message(message)
            .await
            .unwrap_or_else(|error| panic!("cannot send {}: {error}", message.name()));
    }
}

/// Pair a throwaway client with a one-time code and return everything needed to
/// reconnect to the primary as that client.
struct PairedClient {
    config: Config,
    device: DeviceIdentity,
    token: String,
    fingerprint: [u8; 32],
    port: u16,
}

async fn pair_client(
    primary: &tandem_daemon::Daemon,
    client_dir: &tempfile::TempDir,
) -> PairedClient {
    let paths = Paths::with_root(client_dir.path()).expect("client paths");
    let mut config = secondary_config("RAW-PEER");
    config.client.host = "127.0.0.1".to_string();
    config.client.port = primary.listen_port();
    let port = primary.listen_port();
    let code = primary.pairing_code().expect("pairing code");
    let probe = tandem_daemon::pair_probe(&config, &paths, "127.0.0.1", port)
        .await
        .expect("hello exchange");
    let fingerprint =
        tandem_daemon::parse_fingerprint(&probe.fingerprint()).expect("server fingerprint");
    probe
        .confirm(&paths, "127.0.0.1", port, &code)
        .await
        .expect("pairing with the code");
    let store = tandem_daemon::TrustedStore::load(&paths).expect("saved credentials");
    let token = store
        .peers()
        .first()
        .expect("the paired primary")
        .token
        .clone();
    let device = DeviceIdentity::load_or_create(&paths, config.device_name.clone())
        .expect("client device identity");
    PairedClient {
        config,
        device,
        token,
        fingerprint,
        port,
    }
}

impl PairedClient {
    /// Open an authenticated session, including the layout exchange the primary
    /// waits for before it starts the session loop.
    async fn connect(&self) -> RawPeer {
        let tcp = loopback_stream(self.port).await;
        tcp.set_nodelay(true).ok();
        let pinned = PinnedClient::new(Some(self.fingerprint));
        let connector = TlsConnector::from(pinned.config());
        let name = "tandem.local".try_into().expect("valid server name");
        let tls = tokio::time::timeout(Duration::from_secs(10), connector.connect(name, tcp))
            .await
            .expect("TLS handshake timed out")
            .expect("TLS handshake");
        let mut session = Session::new(tls);

        session
            .send_message(&Message::Hello(Hello::new(
                self.device.id.clone(),
                self.config.device_name.clone(),
                tandem_proto::message::Role::Secondary,
                tandem_proto::message::feature::LOCAL,
                vec![0u8; 16],
            )))
            .await
            .expect("send Hello");
        match session.recv_message().await.expect("read HelloAck") {
            Message::HelloAck(_) => {}
            other => panic!("expected HelloAck, got {}", other.name()),
        }

        session
            .send_message(&Message::Authenticate {
                credential: Credential::Token(self.token.clone()),
            })
            .await
            .expect("send Authenticate");
        match session.recv_message().await.expect("read AuthResult") {
            Message::AuthResult { ok, .. } => assert!(ok, "the paired token must authenticate"),
            other => panic!("expected AuthResult, got {}", other.name()),
        }

        session
            .send_message(&Message::Layout {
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
            })
            .await
            .expect("send Layout");
        match session
            .recv_message()
            .await
            .expect("read the primary layout")
        {
            Message::Layout { .. } => {}
            other => panic!("expected Layout, got {}", other.name()),
        }
        RawPeer { session }
    }
}

/// Does the primary hold a card for `(direction, id)` with `status`?
fn card_is(primary: &tandem_daemon::Daemon, direction: &str, id: u64, status: &str) -> bool {
    let state = primary.state();
    let state = state.read();
    state.transfers.iter().any(|transfer| {
        transfer.id == id && transfer.direction == direction && transfer.status == status
    })
}

fn transfer_detail(primary: &tandem_daemon::Daemon, direction: &str, id: u64) -> String {
    let state = primary.state();
    let state = state.read();
    state
        .transfers
        .iter()
        .find(|transfer| transfer.id == id && transfer.direction == direction)
        .map(|transfer| transfer.detail.clone())
        .unwrap_or_default()
}

fn transfer_total(primary: &tandem_daemon::Daemon, direction: &str, id: u64) -> Option<u64> {
    let state = primary.state();
    let state = state.read();
    state
        .transfers
        .iter()
        .find(|transfer| transfer.id == id && transfer.direction == direction)
        .map(|transfer| transfer.total_bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_done_without_chunks_is_refused_and_unknown_ids_are_answered() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let config = primary_config("PRIMARY-FILE-ACK");
    let mut saved = config.clone();
    saved.network.port = 25_020;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    // A finish for a transfer this side never offered is answered, not ignored:
    // otherwise the sender waits forever or, worse, believes it succeeded.
    peer.send(&Message::FileDone { transfer_id: 4_242 }).await;
    match peer
        .recv_matching(|message| matches!(message, Message::FileResult { .. }))
        .await
    {
        Message::FileResult {
            transfer_id,
            ok,
            message,
        } => {
            assert_eq!(transfer_id, 4_242);
            assert!(!ok, "an unknown transfer must not be reported as saved");
            assert!(
                message.contains("unknown transfer"),
                "unexpected reason: {message}"
            );
        }
        other => panic!("expected FileResult, got {}", other.name()),
    }

    // A chunk for a transfer this side never offered is refused the same way;
    // silence here was how a sender kept streaming into nothing.
    peer.send(&Message::FileChunk {
        transfer_id: 4_243,
        file_index: 0,
        offset: 0,
        data: vec![1, 2, 3],
    })
    .await;
    match peer
        .recv_matching(|message| matches!(message, Message::FileResult { .. }))
        .await
    {
        Message::FileResult {
            transfer_id,
            ok,
            message,
        } => {
            assert_eq!(transfer_id, 4_243);
            assert!(!ok, "a chunk for an unknown transfer must be refused");
            assert!(
                message.contains("unknown transfer"),
                "unexpected reason: {message}"
            );
        }
        other => panic!("expected FileResult, got {}", other.name()),
    }

    // A finish without a single chunk: the receiver accepted the offer, has
    // nothing to verify and must say so instead of leaving both cards "active".
    peer.send(&Message::FileOffer(FileOffer::new(
        7,
        vec![FileEntry {
            relative_path: "half.txt".to_string(),
            size: 12,
        }],
        12,
        false,
        None,
    )))
    .await;
    match peer
        .recv_matching(|message| {
            matches!(
                message,
                Message::FileAccept { .. } | Message::FileReject { .. }
            )
        })
        .await
    {
        Message::FileAccept { transfer_id } => assert_eq!(transfer_id, 7),
        other => panic!("the offer was not accepted: {}", other.name()),
    }
    peer.send(&Message::FileDone { transfer_id: 7 }).await;
    match peer
        .recv_matching(|message| matches!(message, Message::FileResult { .. }))
        .await
    {
        Message::FileResult {
            transfer_id,
            ok,
            message,
        } => {
            assert_eq!(transfer_id, 7);
            assert!(!ok, "an incomplete transfer must be refused");
            assert!(
                message.contains("incomplete"),
                "the reason must name the problem: {message}"
            );
        }
        other => panic!("expected FileResult, got {}", other.name()),
    }
    assert!(
        wait_for(
            || card_is(&primary, "receive", 7, "failed"),
            Duration::from_secs(5)
        )
        .await,
        "the receiver's card must not stay active: {:?}",
        primary.state().read().transfers
    );
    assert!(
        !transfer_detail(&primary, "receive", 7).is_empty(),
        "the card must explain why the transfer failed"
    );
    assert!(
        find_path(&primary_paths.transfers_dir(), "half.txt").is_none(),
        "a transfer without chunks must not leave a file behind"
    );

    // No sender card exists on this side: nothing may have been created for the
    // incoming ids under the `send` direction.
    assert!(
        !card_is(&primary, "send", 7, "failed"),
        "a receive-only failure must not create a send card"
    );

    drop(peer);
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_is_done_only_after_the_receiver_confirms_and_fails_without_it() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let config = primary_config("PRIMARY-FILE-RESULT");
    let mut saved = config.clone();
    saved.network.port = 25_021;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let token = daemon_token(&primary_paths);
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    // --- The receiver answers: "done" appears only after the verdict. -------
    let payload = primary_dir.path().join("payload.txt");
    std::fs::write(&payload, b"hello from tandem").unwrap();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");

    let offered = peer
        .recv_matching(|message| matches!(message, Message::FileOffer(_)))
        .await;
    let (transfer_id, total) = match offered {
        Message::FileOffer(offer) => (offer.transfer_id, offer.total_bytes),
        other => panic!("expected FileOffer, got {}", other.name()),
    };
    assert_eq!(total, 17);
    peer.send(&Message::FileAccept { transfer_id }).await;

    let mut received = 0u64;
    loop {
        match peer
            .recv_matching(|message| {
                matches!(
                    message,
                    Message::FileChunk { .. } | Message::FileDone { .. }
                )
            })
            .await
        {
            Message::FileChunk {
                transfer_id: id,
                offset,
                data,
                ..
            } => {
                assert_eq!(id, transfer_id);
                assert_eq!(offset, received, "chunks must arrive in order");
                received += data.len() as u64;
            }
            Message::FileDone { transfer_id: id } => {
                assert_eq!(id, transfer_id);
                break;
            }
            other => panic!("unexpected {}", other.name()),
        }
    }
    assert_eq!(received, total, "the peer read the whole file");

    // The bytes are out, but nobody confirmed the write: the card must still be
    // active, not green.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !card_is(&primary, "send", transfer_id, "done"),
        "the sender reported success before the receiver confirmed: {:?}",
        primary.state().read().transfers
    );
    assert!(
        card_is(&primary, "send", transfer_id, "active"),
        "the sender should still be streaming/awaiting the verdict: {:?}",
        primary.state().read().transfers
    );

    peer.send(&Message::FileResult {
        transfer_id,
        ok: true,
        message: "ок".to_string(),
    })
    .await;
    assert!(
        wait_for(
            || card_is(&primary, "send", transfer_id, "done"),
            Duration::from_secs(5)
        )
        .await,
        "an ok FileResult must finish the transfer: {:?}",
        primary.state().read().transfers
    );

    // --- The receiver says nothing: the card must fail with a reason. ------
    let second = primary_dir.path().join("silent.txt");
    std::fs::write(&second, b"not confirmed").unwrap();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [second.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "second send failed: {response}");

    let offered = peer
        .recv_matching(|message| matches!(message, Message::FileOffer(_)))
        .await;
    let second_id = match offered {
        Message::FileOffer(offer) => offer.transfer_id,
        other => panic!("expected FileOffer, got {}", other.name()),
    };
    assert_ne!(second_id, transfer_id, "send ids are unique per session");
    peer.send(&Message::FileAccept {
        transfer_id: second_id,
    })
    .await;
    loop {
        match peer
            .recv_matching(|message| {
                matches!(
                    message,
                    Message::FileChunk { .. } | Message::FileDone { .. }
                )
            })
            .await
        {
            Message::FileChunk { .. } => {}
            Message::FileDone { .. } => break,
            other => panic!("unexpected {}", other.name()),
        }
    }

    // Keep the session alive (answer pings) while the sender waits for the
    // verdict it will never get. The heartbeat must not kill the peer first:
    // the card has to fail because of the missing `FileResult`.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !card_is(&primary, "send", second_id, "failed") {
        let _ = peer.recv_within(Duration::from_millis(250)).await;
    }
    assert!(
        card_is(&primary, "send", second_id, "failed"),
        "a sender that never gets FileResult must fail: {:?}",
        primary.state().read().transfers
    );
    assert!(
        !card_is(&primary, "send", second_id, "done"),
        "a timeout must never be reported as success"
    );
    assert!(
        transfer_detail(&primary, "send", second_id).contains("не подтвердил"),
        "the reason must be actionable: {:?}",
        transfer_detail(&primary, "send", second_id)
    );

    drop(peer);
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_directions_number_their_transfers_independently() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let config = primary_config("PRIMARY-IDS");
    let mut saved = config.clone();
    saved.network.port = 25_022;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");

    let mut secondary_cfg = secondary_config("SECONDARY-IDS");
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = primary.listen_port();
    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary.pairing_code(),
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    assert!(
        wait_for(
            || primary.state().read().peer.is_some() && secondary.state().read().peer.is_some(),
            Duration::from_secs(15)
        )
        .await,
        "the pair did not connect: {:?}",
        secondary.state().read().last_error
    );

    // Both engines start their transfer ids at 1. Make the sizes different so a
    // shared card cannot hide behind equal numbers.
    let from_primary = primary_dir.path().join("from-primary.bin");
    let from_secondary = secondary_dir.path().join("from-secondary.bin");
    std::fs::write(&from_primary, vec![0x11u8; 300 * 1024]).unwrap();
    std::fs::write(&from_secondary, vec![0x22u8; 50 * 1024]).unwrap();

    let primary_token = daemon_token(&primary_paths);
    let secondary_token = daemon_token(&secondary_paths);
    let (first, second) = tokio::join!(
        control(
            primary.control_port(),
            &primary_token,
            serde_json::json!({"cmd": "send", "paths": [from_primary.to_string_lossy()]}),
        ),
        control(
            secondary.control_port(),
            &secondary_token,
            serde_json::json!({"cmd": "send", "paths": [from_secondary.to_string_lossy()]}),
        )
    );
    assert_eq!(first["ok"], true, "primary send failed: {first}");
    assert_eq!(second["ok"], true, "secondary send failed: {second}");

    // Both files cross in opposite directions and both cards finish.
    assert!(
        wait_for(
            || {
                find_path(&secondary_paths.transfers_dir(), "from-primary.bin")
                    .map(|path| {
                        std::fs::metadata(&path)
                            .map(|meta| meta.len() == 300 * 1024)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            },
            Duration::from_secs(20)
        )
        .await,
        "the primary's file did not arrive intact"
    );
    assert!(
        wait_for(
            || {
                find_path(&primary_paths.transfers_dir(), "from-secondary.bin")
                    .map(|path| {
                        std::fs::metadata(&path)
                            .map(|meta| meta.len() == 50 * 1024)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            },
            Duration::from_secs(20)
        )
        .await,
        "the secondary's file did not arrive intact"
    );

    assert!(
        wait_for(
            || card_is(&primary, "send", 1, "done") && card_is(&primary, "receive", 1, "done"),
            Duration::from_secs(10)
        )
        .await,
        "the primary must show two finished cards with id 1: {:?}",
        primary.state().read().transfers
    );
    let cards = primary.state().read().transfers.clone();
    assert_eq!(
        cards.iter().filter(|transfer| transfer.id == 1).count(),
        2,
        "an outgoing and an incoming transfer may share the numeric id: {cards:?}"
    );
    assert_eq!(
        transfer_total(&primary, "send", 1),
        Some(300 * 1024),
        "the send card's size was overwritten by the receive"
    );
    assert_eq!(
        transfer_total(&primary, "receive", 1),
        Some(50 * 1024),
        "the receive card's size was overwritten by the send"
    );

    // The same on the other side: it sent 50 KiB and received 300 KiB.
    assert!(
        wait_for(
            || card_is(&secondary, "send", 1, "done") && card_is(&secondary, "receive", 1, "done"),
            Duration::from_secs(10)
        )
        .await,
        "the secondary must show two finished cards with id 1: {:?}",
        secondary.state().read().transfers
    );
    assert_eq!(
        transfer_total(&secondary, "send", 1),
        Some(50 * 1024),
        "the secondary's send card was overwritten"
    );
    assert_eq!(
        transfer_total(&secondary, "receive", 1),
        Some(300 * 1024),
        "the secondary's receive card was overwritten"
    );

    secondary.stop().await;
    primary.stop().await;
}

/// The receiving card must not keep spinning when the sender disappears.
///
/// A `FileOffer` is accepted, one chunk arrives, and the peer drops the socket
/// before `FileDone`. Nothing can finish that transfer, so the app has to show
/// it as failed with a reason instead of an `active` progress that never moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_receive_fails_instead_of_staying_active() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let config = primary_config("PRIMARY-CUT");
    let mut saved = config.clone();
    saved.network.port = 25_023;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    peer.send(&Message::FileOffer(FileOffer::new(
        11,
        vec![FileEntry {
            relative_path: "cut-short.bin".to_string(),
            size: 4096,
        }],
        4096,
        false,
        None,
    )))
    .await;
    match peer
        .recv_matching(|message| {
            matches!(
                message,
                Message::FileAccept { .. } | Message::FileReject { .. }
            )
        })
        .await
    {
        Message::FileAccept { transfer_id } => assert_eq!(transfer_id, 11),
        other => panic!("the offer was not accepted: {}", other.name()),
    }
    // One chunk lands, then the sender vanishes without `FileDone`.
    peer.send(&Message::FileChunk {
        transfer_id: 11,
        file_index: 0,
        offset: 0,
        data: vec![0xAB; 1024],
    })
    .await;
    assert!(
        wait_for(
            || card_is(&primary, "receive", 11, "active"),
            Duration::from_secs(5)
        )
        .await,
        "the receiver never showed the transfer: {:?}",
        primary.state().read().transfers
    );
    drop(peer);

    assert!(
        wait_for(
            || card_is(&primary, "receive", 11, "failed"),
            Duration::from_secs(10)
        )
        .await,
        "an interrupted receive must not stay active: {:?}",
        primary.state().read().transfers
    );
    let detail = transfer_detail(&primary, "receive", 11);
    assert!(
        !detail.is_empty() && detail.contains("прерван"),
        "the card must explain why the transfer failed: {detail:?}"
    );

    primary.stop().await;
}

/// A transfer that receives no chunk for the stale timeout fails its own card.
///
/// The production timeout is 30 s, so this test waits for it while answering
/// the heartbeat: the session stays alive and the failure must come from the
/// transfer watchdog, not from a dead peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_receive_fails_its_card() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let config = primary_config("PRIMARY-STALE");
    let mut saved = config.clone();
    saved.network.port = 25_024;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    peer.send(&Message::FileOffer(FileOffer::new(
        12,
        vec![FileEntry {
            relative_path: "stale.bin".to_string(),
            size: 4096,
        }],
        4096,
        false,
        None,
    )))
    .await;
    match peer
        .recv_matching(|message| {
            matches!(
                message,
                Message::FileAccept { .. } | Message::FileReject { .. }
            )
        })
        .await
    {
        Message::FileAccept { transfer_id } => assert_eq!(transfer_id, 12),
        other => panic!("the offer was not accepted: {}", other.name()),
    }
    // No chunk at all from here on; keep the session alive until the watchdog
    // gives up on the transfer.
    let deadline = Instant::now() + Duration::from_secs(50);
    while Instant::now() < deadline && !card_is(&primary, "receive", 12, "failed") {
        let _ = peer.recv_within(Duration::from_millis(250)).await;
    }
    assert!(
        card_is(&primary, "receive", 12, "failed"),
        "a stale receive must be failed, not active: {:?}",
        primary.state().read().transfers
    );
    let detail = transfer_detail(&primary, "receive", 12);
    assert!(
        detail.contains("не поступали"),
        "the card must name the timeout: {detail:?}"
    );
    assert!(
        find_path(&primary_paths.transfers_dir(), "stale.bin").is_none(),
        "the partial file must be removed with the card"
    );

    drop(peer);
    primary.stop().await;
}

// ---------------------------------------------------------------------------
// Peer-supplied text is untrusted input.
// ---------------------------------------------------------------------------

/// A reason the peer could really send: a newline, a carriage return, a
/// terminal escape and non-ASCII text. None of it may reach a log line; the
/// user still gets the cleaned text on the card / in `last_error`.
const HOSTILE_REASON: &str = "line1\nline2\r\x1b[31mпривет";

/// Minimal subscriber that keeps the rendered event fields as strings.
///
/// `%field` values are rendered through `Display`, so a raw newline stays a
/// raw newline in the collected line instead of becoming an escape sequence —
/// that is what makes "no newline in the log" testable at all.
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

/// Start a primary with a fixed saved port (the config file keeps the port the
/// control token was written for) and return the temp dir that owns the paths.
async fn start_test_primary(
    name: &str,
    port: u16,
) -> (tandem_daemon::Daemon, Paths, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let config = primary_config(name);
    let mut saved = config.clone();
    saved.network.port = port;
    std::fs::write(
        paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");
    let primary = tandem_daemon::start_primary(
        config,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        paths.config_file(),
    )
    .await
    .expect("primary starts");
    (primary, paths, dir)
}

/// Wait for the next `FileOffer` and return its id and total size.
async fn next_offer(peer: &mut RawPeer) -> (u64, u64) {
    match peer
        .recv_matching(|message| matches!(message, Message::FileOffer(_)))
        .await
    {
        Message::FileOffer(offer) => (offer.transfer_id, offer.total_bytes),
        other => panic!("expected FileOffer, got {}", other.name()),
    }
}

/// Answer the offer with `FileAccept` and swallow the stream up to `FileDone`.
async fn accept_and_drain(peer: &mut RawPeer, transfer_id: u64) {
    peer.send(&Message::FileAccept { transfer_id }).await;
    loop {
        match peer
            .recv_matching(|message| {
                matches!(
                    message,
                    Message::FileChunk { .. } | Message::FileDone { .. }
                )
            })
            .await
        {
            Message::FileChunk { .. } => {}
            Message::FileDone { .. } => return,
            other => panic!("unexpected {}", other.name()),
        }
    }
}

/// Every character of a log line must be printable ASCII: no newline, no tab,
/// no escape and nothing outside ASCII.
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

/// Peer text must be filtered in logs and cleaned (not dropped) for the user.
///
/// Today a `FileReject`/`FileResult`/`Error` reason is interpolated into
/// WARN/INFO lines verbatim, so a peer can forge log lines and inject terminal
/// escapes. The machine id stays in the log, the text belongs to `state`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_text_is_filtered_in_logs_and_kept_clean_for_the_user() {
    let collected = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Collector {
        events: Arc::clone(&collected),
    })
    .expect("no other global subscriber in this test binary");

    let (primary, primary_paths, primary_dir) = start_test_primary("PRIMARY-TEXT", 25_025).await;
    let token = daemon_token(&primary_paths);
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    // --- 1. A rejection of a live send. ------------------------------------
    let payload = primary_dir.path().join("rejected.txt");
    std::fs::write(&payload, b"rejected payload").unwrap();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");

    let (rejected_id, _total) = next_offer(&mut peer).await;
    peer.send(&Message::FileReject {
        transfer_id: rejected_id,
        reason: HOSTILE_REASON.to_string(),
    })
    .await;
    assert!(
        wait_for(
            || card_is(&primary, "send", rejected_id, "failed"),
            Duration::from_secs(5)
        )
        .await,
        "a rejected send must fail: {:?}",
        primary.state().read().transfers
    );
    let detail = transfer_detail(&primary, "send", rejected_id);
    assert!(
        detail.contains("line1line2") && detail.contains("привет"),
        "the peer's reason must be kept for the user: {detail:?}"
    );
    assert!(
        !detail.chars().any(char::is_control),
        "the card detail must not carry control characters: {detail:?}"
    );

    // --- 2. A mid-transfer `FileResult { ok: false }`. ---------------------
    let second = primary_dir.path().join("refused.txt");
    std::fs::write(&second, b"refused payload").unwrap();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [second.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "second send failed: {response}");
    let (refused_id, _total) = next_offer(&mut peer).await;
    assert_ne!(refused_id, rejected_id, "send ids are unique per session");
    accept_and_drain(&mut peer, refused_id).await;
    peer.send(&Message::FileResult {
        transfer_id: refused_id,
        ok: false,
        message: HOSTILE_REASON.to_string(),
    })
    .await;
    assert!(
        wait_for(
            || card_is(&primary, "send", refused_id, "failed"),
            Duration::from_secs(5)
        )
        .await,
        "a refused send must fail: {:?}",
        primary.state().read().transfers
    );
    let detail = transfer_detail(&primary, "send", refused_id);
    assert!(
        detail.contains("line1line2") && detail.contains("привет") && detail.contains("[31m"),
        "the receiver's reason must survive, only the escape byte is dropped: {detail:?}"
    );
    assert!(
        !detail.chars().any(char::is_control),
        "the card detail must not carry control characters: {detail:?}"
    );

    // --- 3. A protocol `Error` that ends the session. ----------------------
    peer.send(&Message::Error {
        code: ErrorCode::Internal,
        message: HOSTILE_REASON.to_string(),
    })
    .await;
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("peer error Internal")),
            Duration::from_secs(5)
        )
        .await,
        "the peer error must reach the user: {:?}",
        primary.state().read().last_error
    );
    let last_error = primary.state().read().last_error.clone().unwrap();
    assert!(
        last_error.contains("line1line2") && last_error.contains("привет"),
        "the user keeps the cleaned peer text: {last_error:?}"
    );
    assert!(
        !last_error.chars().any(char::is_control),
        "last_error must not carry control characters: {last_error:?}"
    );

    // --- The log side. -----------------------------------------------------
    let events = collected.lock().unwrap().clone();

    // Nothing anywhere may contain a line break, a tab or a terminal escape.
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

    // The three lines fed by peer text are present and are pure ASCII.
    let rejected = events
        .iter()
        .find(|event| {
            event.contains("peer rejected transfer")
                && event.contains(&format!("transfer_id={rejected_id}"))
        })
        .unwrap_or_else(|| panic!("no rejection line in {events:#?}"));
    assert_log_line_is_safe(rejected);

    let finished = events
        .iter()
        .find(|event| {
            event.contains("transfer finished")
                && event.contains(&format!("transfer_id={refused_id}"))
        })
        .unwrap_or_else(|| panic!("no result line in {events:#?}"));
    assert_log_line_is_safe(finished);

    let ended = events
        .iter()
        .find(|event| event.contains("primary session ended") && event.contains("peer error"))
        .unwrap_or_else(|| panic!("no end line in {events:#?}"));
    assert_log_line_is_safe(ended);
    assert!(
        ended.contains("peer error Internal"),
        "the log line must carry the machine code: {ended:?}"
    );

    drop(peer);
    primary.stop().await;
}

/// A late `FileReject` must not repaint a transfer the peer already confirmed.
///
/// `FileResult { ok: true }` is the only producer of `done`; a duplicate or
/// delayed rejection afterwards is stale protocol noise and must be ignored
/// instead of turning a green card red.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_duplicate_reject_does_not_repaint_a_finished_send() {
    let (primary, primary_paths, primary_dir) = start_test_primary("PRIMARY-LATE", 25_026).await;
    let token = daemon_token(&primary_paths);
    let client_dir = tempfile::tempdir().unwrap();
    let client = pair_client(&primary, &client_dir).await;
    let mut peer = client.connect().await;

    let payload = primary_dir.path().join("late.txt");
    std::fs::write(&payload, b"late rejection").unwrap();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");

    let (transfer_id, _total) = next_offer(&mut peer).await;
    accept_and_drain(&mut peer, transfer_id).await;
    peer.send(&Message::FileResult {
        transfer_id,
        ok: true,
        message: "принято".to_string(),
    })
    .await;
    assert!(
        wait_for(
            || card_is(&primary, "send", transfer_id, "done"),
            Duration::from_secs(5)
        )
        .await,
        "an ok FileResult must finish the transfer: {:?}",
        primary.state().read().transfers
    );
    let detail = transfer_detail(&primary, "send", transfer_id);

    // The same id, now rejected: nothing may change.
    peer.send(&Message::FileReject {
        transfer_id,
        reason: "too late".to_string(),
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        card_is(&primary, "send", transfer_id, "done"),
        "a stale reject repainted a finished transfer: {:?}",
        primary.state().read().transfers
    );
    assert_eq!(
        transfer_detail(&primary, "send", transfer_id),
        detail,
        "a stale reject rewrote the detail of a finished transfer"
    );

    drop(peer);
    primary.stop().await;
}
