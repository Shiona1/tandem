//! Pre-authentication connection limits (REPAIR-PLAN 2.7).
//!
//! The accept loop must bound the connections that have not said anything yet,
//! log when it refuses one instead of dropping it silently, share the pool per
//! peer address so one host cannot lock everybody out, and release the slot as
//! soon as a connection is authenticated (here: as soon as it closes).
#![allow(clippy::field_reassign_with_default)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// One test in this binary holds the global subscriber, so everything runs in
/// a single test function.
const SLOTS: usize = 16;
const SLOTS_PER_IP: usize = 4;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-ACCEPT-LIMITS".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    // Pairing is irrelevant here and would only add a code to the picture.
    config.security.allow_pairing = false;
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

/// Dial the listener from `127.0.0.<last_octet>`.
///
/// Windows routes the whole 127/8 block to the loopback adapter, so the test
/// can present several distinct peer addresses — which is exactly what the
/// per-address limit is about.
async fn connect_from(last_octet: u8, port: u16) -> TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().expect("IPv4 socket");
    socket
        .bind(std::net::SocketAddr::from(([127, 0, 0, last_octet], 0)))
        .unwrap_or_else(|error| panic!("cannot bind source 127.0.0.{last_octet}: {error}"));
    socket
        .connect(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .unwrap_or_else(|error| panic!("cannot connect from 127.0.0.{last_octet}: {error}"))
}

/// Whether the listener refused (closed) the connection.
async fn is_refused(stream: &mut TcpStream) -> bool {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte)).await {
        // EOF or a reset: the engine dropped it without a word.
        Ok(Ok(0)) | Ok(Err(_)) => true,
        // Data (never expected before we send ClientHello) or a live but
        // silent connection: it was accepted.
        Ok(Ok(_)) | Err(_) => false,
    }
}

/// Whether the listener accepted the connection and is waiting for us.
async fn is_accepted(stream: &TcpStream) -> bool {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_millis(200), stream.peek(&mut byte)).await {
        Ok(Ok(0)) => false,
        Ok(Ok(_)) => true,
        Ok(Err(_)) => false,
        // Nothing to read and no close: the TLS acceptor is waiting.
        Err(_) => true,
    }
}

/// Minimal subscriber that keeps the rendered event fields as strings.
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

fn log_contains(collected: &Arc<Mutex<Vec<String>>>, needle: &str) -> bool {
    collected
        .lock()
        .map(|events| events.iter().any(|event| event.contains(needle)))
        .unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handshake_slots_are_bounded_shared_and_released() {
    let collected = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Collector {
        events: Arc::clone(&collected),
    })
    .expect("no other global subscriber in this test binary");

    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let config = primary_config();
    let mut saved = config.clone();
    saved.network.port = 25_019;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        config.clone(),
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let port = primary.listen_port();

    // (a) Fill the whole pool: four connections from each of four addresses.
    // Each one is accepted and then hangs in the TLS handshake.
    let mut hung = Vec::new();
    let sources: [u8; 4] = [2, 3, 4, 5];
    for source in sources {
        for index in 0..SLOTS_PER_IP {
            let stream = connect_from(source, port).await;
            assert!(
                is_accepted(&stream).await,
                "connection {index} from 127.0.0.{source} was refused while slots were free"
            );
            hung.push(stream);
        }
    }
    assert_eq!(hung.len(), SLOTS);

    // The 17th connection comes from an address that still has its own share
    // free, so only the global pool can refuse it.
    let mut refused = connect_from(200, port).await;
    assert!(
        is_refused(&mut refused).await,
        "the 17th pre-authentication connection must be refused"
    );
    assert!(
        wait_for(
            || log_contains(&collected, "handshake slot busy"),
            Duration::from_secs(2)
        )
        .await,
        "a refused connection must be logged: {:?}",
        collected.lock().unwrap()
    );
    assert!(
        log_contains(&collected, "limit=\"global\""),
        "the reason (global pool) must be in the log: {:?}",
        collected.lock().unwrap()
    );

    // (b) Close the hung connections: the pool must become usable again without
    // a restart or a timeout.
    drop(hung);
    let probe_dir = tempfile::tempdir().unwrap();
    let probe_paths = Paths::with_root(probe_dir.path()).unwrap();
    let probe_config = {
        let mut config = Config::default();
        config.device_name = "PROBE".to_string();
        config.role = Role::Secondary;
        config.discovery.enabled = false;
        config
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let probe = loop {
        match tandem_daemon::pair_probe(&probe_config, &probe_paths, "127.0.0.1", port).await {
            Ok(probe) => break probe,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "the handshake slot was not released after the peers closed: {error}"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    };
    assert_eq!(probe.server_name(), "PRIMARY-ACCEPT-LIMITS");
    drop(probe);

    // (c) One address cannot take more than its share even when the pool is
    // otherwise empty, and that refusal is logged with its own reason.
    let mut single_host = Vec::new();
    for _ in 0..SLOTS_PER_IP {
        let stream = connect_from(9, port).await;
        assert!(is_accepted(&stream).await, "a per-address slot must work");
        single_host.push(stream);
    }
    let mut over_share = connect_from(9, port).await;
    assert!(
        is_refused(&mut over_share).await,
        "one address must not hold more than {SLOTS_PER_IP} handshakes"
    );
    assert!(
        wait_for(
            || log_contains(&collected, "limit=\"per_ip\""),
            Duration::from_secs(2)
        )
        .await,
        "the per-address refusal must be logged: {:?}",
        collected.lock().unwrap()
    );

    // A different address still fits while the share of `127.0.0.9` is used
    // up: the refusal above must not have consumed a global slot.
    let other = connect_from(10, port).await;
    assert!(
        is_accepted(&other).await,
        "another address was refused while the pool had free slots"
    );

    drop(single_host);
    drop(other);
    primary.stop().await;
}

fn secondary_config(name: &str, primary_port: u16) -> Config {
    let mut config = Config::default();
    config.device_name = name.to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.client.host = "127.0.0.1".to_string();
    config.client.port = primary_port;
    config
}

async fn control(port: u16, token: &str, request: serde_json::Value) -> serde_json::Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

fn device_id(paths: &Paths) -> String {
    let text = std::fs::read_to_string(paths.device_file()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pairing_request_waiting_for_a_human_does_not_take_the_session_slot() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let mut config = primary_config();
    config.security.allow_pairing = true;
    let mut saved = config.clone();
    saved.network.port = 25_018;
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
    let port = primary.listen_port();
    let primary_id = device_id(&primary_paths);

    // A trusted peer pairs with a code and connects...
    let trusted_dir = tempfile::tempdir().unwrap();
    let trusted_paths = Paths::with_root(trusted_dir.path()).unwrap();
    let trusted_cfg = secondary_config("TRUSTED-SECONDARY", port);
    let trusted = tandem_daemon::start_secondary(
        trusted_cfg.clone(),
        trusted_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary.pairing_code(),
        false,
        trusted_paths.config_file(),
    )
    .await
    .expect("trusted secondary starts");
    assert!(
        wait_for(
            || primary.state().read().peer.is_some(),
            Duration::from_secs(10)
        )
        .await,
        "the trusted peer did not connect"
    );
    trusted.stop().await;
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(10)
        )
        .await,
        "the session slot was not released when the trusted peer left"
    );

    // ...then a stranger asks for approval and waits for a human.
    let stranger_dir = tempfile::tempdir().unwrap();
    let stranger_paths = Paths::with_root(stranger_dir.path()).unwrap();
    let stranger = tandem_daemon::start_secondary(
        secondary_config("STRANGER-SECONDARY", port),
        stranger_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        stranger_paths.config_file(),
    )
    .await
    .expect("stranger secondary starts");
    let queued = control(
        stranger.control_port(),
        &daemon_token(&stranger_paths),
        serde_json::json!({"cmd": "connect", "device_id": primary_id}),
    )
    .await;
    assert_eq!(queued["ok"], true, "connect failed: {queued}");
    assert!(
        wait_for(
            || primary.state().read().pending_pairing.is_some(),
            Duration::from_secs(10)
        )
        .await,
        "the primary did not record the pending request"
    );

    // The trusted peer comes back with its token. In the old order the pending
    // request owned the only slot, so this reconnect was refused as Busy and
    // retried with backoff.
    let restarted = tandem_daemon::start_secondary(
        trusted_cfg,
        trusted_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        trusted_paths.config_file(),
    )
    .await
    .expect("trusted secondary restarts");
    assert!(
        wait_for(
            || primary.state().read().peer.is_some(),
            Duration::from_secs(8)
        )
        .await,
        "a pending pairing request blocked the trusted reconnect (error: {:?})",
        restarted.state().read().last_error
    );
    assert!(
        wait_for(
            || restarted.state().read().peer.is_some(),
            Duration::from_secs(8)
        )
        .await,
        "the trusted secondary did not finish its session"
    );
    assert!(
        restarted.state().read().last_error.is_none(),
        "the reconnect reported an error: {:?}",
        restarted.state().read().last_error
    );
    // The stranger is still waiting: the session neither cancelled the request
    // nor was refused because of it.
    assert!(
        primary.state().read().pending_pairing.is_some(),
        "the pending request disappeared when a trusted session started"
    );

    stranger.stop().await;
    restarted.stop().await;
    primary.stop().await;
}
