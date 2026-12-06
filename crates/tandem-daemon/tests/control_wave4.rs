//! Wave 4 control API: `shutdown` and `connect {host, port}` without a
//! `device_id`.
//!
//! `shutdown` must answer before it stops anything (the GUI treats the reply as
//! the confirmation that the engine is going away) and must take the session,
//! the listener, discovery and `control.port` with it.
//!
//! `connect {host, port}` with no `device_id` is the fresh-install case: the
//! user knows the other PC's address but not its id. It has to become the
//! approval exchange (`PairRequest` → human → token) instead of
//! `device_id required`, and a machine must never pair with itself.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, Platform};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "WAVE4-PRIMARY".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "WAVE4-SECONDARY".to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    // TEST-NET-1: a configured-address fallback can never answer, so the test
    // only passes when the address from the request is actually dialled.
    config.client.host = "192.0.2.1".to_string();
    config.client.port = 9;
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
    try_control(port, token, request)
        .await
        .unwrap_or_else(|| panic!("the control API on 127.0.0.1:{port} did not answer"))
}

/// Like [`control`], but `None` when the listener refused the connection (the
/// engine may already be gone after a shutdown).
async fn try_control(
    port: u16,
    token: &str,
    request: serde_json::Value,
) -> Option<serde_json::Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    let mut request = request;
    if let Some(object) = request.as_object_mut() {
        object.insert(
            "token".to_string(),
            serde_json::Value::String(token.to_string()),
        );
    }
    let mut payload = serde_json::to_vec(&request).unwrap();
    payload.push(b'\n');
    stream.write_all(&payload).await.ok()?;
    stream.flush().await.ok()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.ok()?;
    let text = String::from_utf8_lossy(&response);
    serde_json::from_str(text.lines().next()?).ok()
}

fn daemon_token(paths: &Paths) -> String {
    std::fs::read_to_string(paths.daemon_token_file())
        .expect("daemon token file")
        .trim()
        .to_string()
}

/// Write a *valid* copy of `config` for the control handler's `Config::load`.
///
/// The daemon itself is started with `network.port = 0` (an ephemeral port),
/// but `Config::validate` refuses 0 on disk, and `connect` reads this file.
fn save_for_control(config: &Config, paths: &Paths, network_port: u16) {
    let mut saved = config.clone();
    saved.network.port = network_port;
    saved
        .save(&paths.config_file())
        .expect("saving a valid config");
}

fn device_id(paths: &Paths) -> String {
    let text = std::fs::read_to_string(paths.device_file()).expect("device file");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["id"].as_str().unwrap().to_string()
}

/// Drive one `shutdown` request and prove the engine is really gone.
///
/// Covers both modes: the primary's `serve` and the secondary's `connect`.
async fn assert_shutdown_stops(daemon: &mut tandem_daemon::Daemon, paths: &Paths) {
    let port = daemon.control_port();
    let token = daemon_token(paths);
    let port_file = paths.control_port_file();
    assert!(
        port_file.exists(),
        "the engine must publish control.port before it can be stopped"
    );

    let reply = control(port, &token, serde_json::json!({"cmd": "shutdown"})).await;
    assert_eq!(reply["ok"], true, "shutdown refused: {reply}");

    // A second request while the engine is stopping must not panic. Both
    // answers are allowed by the contract: another `ok` while the listener is
    // still up, or a refused connection once it is gone.
    if let Some(second) = try_control(port, &token, serde_json::json!({"cmd": "shutdown"})).await {
        assert_eq!(second["ok"], true, "repeated shutdown: {second}");
    }

    assert!(
        wait_for(|| !port_file.exists(), Duration::from_secs(5)).await,
        "control.port must be removed when the engine stops"
    );
    // The tasks must actually finish, not just the file go away.
    assert!(
        daemon.wait_stopped(Duration::from_secs(5)).await,
        "the daemon tasks did not stop after the shutdown request"
    );
    let mut closed = false;
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        closed,
        "the control API kept accepting connections after shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_stops_the_daemon_and_removes_the_port_file() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let config = primary_config();
    save_for_control(&config, &paths, 24_960);
    let mut daemon = tandem_daemon::start_primary(
        config,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        paths.config_file(),
    )
    .await
    .expect("primary starts");
    assert_shutdown_stops(&mut daemon, &paths).await;
    daemon.stop().await;

    // The same command must stop `connect` mode: the reconnect loop, the
    // control listener and its port file.
    let client_cfg = secondary_config();
    save_for_control(&client_cfg, &secondary_paths, 24_961);
    let mut secondary = tandem_daemon::start_secondary(
        client_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    assert_shutdown_stops(&mut secondary, &secondary_paths).await;
    secondary.stop().await;
}

/// `connect {host, port}` without a `device_id`, approve it on the primary and
/// wait for a live session on both sides.
/// A well-formed fingerprint that is not `fingerprint`.
///
/// Flip the last hex digit; the value still parses, so the pin check runs and
/// fails for the right reason.
fn other_fingerprint(fingerprint: &str) -> String {
    let mut chars: Vec<char> = fingerprint.chars().collect();
    let last = chars.len() - 1;
    chars[last] = if chars[last] == 'a' { 'b' } else { 'a' };
    chars.into_iter().collect()
}

/// Fingerprint the secondary sees when it probes `host:port`.
///
/// This is the value the GUI shows in the confirmation dialog; the address form
/// of `connect` now requires it so the approval request can be pinned.
async fn probe_fingerprint(
    secondary: &tandem_daemon::Daemon,
    secondary_paths: &Paths,
    port: u16,
) -> String {
    let reply = control(
        secondary.control_port(),
        &daemon_token(secondary_paths),
        serde_json::json!({"cmd": "probe", "host": "127.0.0.1", "port": port}),
    )
    .await;
    assert_eq!(reply["ok"], true, "probe failed: {reply}");
    reply["fingerprint"]
        .as_str()
        .expect("probe returned a fingerprint")
        .to_string()
}

async fn establish_session(
    primary: &tandem_daemon::Daemon,
    primary_paths: &Paths,
    secondary: &tandem_daemon::Daemon,
    secondary_paths: &Paths,
) {
    let secondary_id = device_id(secondary_paths);
    let fingerprint = probe_fingerprint(secondary, secondary_paths, primary.listen_port()).await;
    // No device_id and no code: the address and the confirmed fingerprint must
    // start the approval exchange.
    let reply = control(
        secondary.control_port(),
        &daemon_token(secondary_paths),
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
            "fingerprint": fingerprint,
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "connect refused: {reply}");
    assert_eq!(
        reply["queued"], true,
        "connect must be asynchronous: {reply}"
    );

    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .pending_pairing
                .as_ref()
                .map(|pending| pending.device_id == secondary_id)
                .unwrap_or(false),
            Duration::from_secs(15)
        )
        .await,
        "the primary saw no pairing request (secondary status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );

    let approved = control(
        primary.control_port(),
        &daemon_token(primary_paths),
        serde_json::json!({"cmd": "approve", "device_id": secondary_id}),
    )
    .await;
    assert_eq!(approved["ok"], true, "approve failed: {approved}");

    assert!(
        wait_for(
            || secondary.state().read().peer.is_some() && primary.state().read().peer.is_some(),
            Duration::from_secs(25)
        )
        .await,
        "the secondary did not connect after approval (error: {:?})",
        secondary.state().read().last_error
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_without_device_id_requests_access() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    save_for_control(&primary_cfg, &primary_paths, 24_962);
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let primary_id = device_id(&primary_paths);

    let client_cfg = secondary_config();
    save_for_control(&client_cfg, &secondary_paths, 24_963);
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
    let secondary_id = device_id(&secondary_paths);
    assert_ne!(primary_id, secondary_id);

    establish_session(&primary, &primary_paths, &secondary, &secondary_paths).await;

    let peer = secondary
        .state()
        .read()
        .peer
        .clone()
        .expect("connected peer");
    assert_eq!(peer.device_id, primary_id);
    assert!(
        peer.addr.starts_with("127.0.0.1:"),
        "the session must use the requested address, got {}",
        peer.addr
    );

    // The issued token is on disk, so a restart reconnects without approval.
    assert!(
        wait_for(
            || std::fs::read_to_string(secondary_paths.client_file())
                .map(|text| text.contains(&primary_id))
                .unwrap_or(false),
            Duration::from_secs(5)
        )
        .await,
        "the trusted peer was not saved: {:?}",
        std::fs::read_to_string(secondary_paths.client_file())
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_by_address_pins_the_confirmed_fingerprint() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    save_for_control(&primary_cfg, &primary_paths, 24_968);
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let primary_id = device_id(&primary_paths);

    let client_cfg = secondary_config();
    save_for_control(&client_cfg, &secondary_paths, 24_969);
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
    let secondary_id = device_id(&secondary_paths);
    let token = daemon_token(&secondary_paths);
    let confirmed = probe_fingerprint(&secondary, &secondary_paths, primary.listen_port()).await;

    // The user typed the right address but confirmed a different certificate:
    // the TLS pin check must fail before a `PairRequest` reaches the primary.
    let reply = control(
        secondary.control_port(),
        &token,
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
            "fingerprint": other_fingerprint(&confirmed),
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "connect refused: {reply}");
    assert_eq!(reply["queued"], true, "{reply}");
    assert!(
        wait_for(
            || secondary
                .state()
                .read()
                .last_error
                .as_deref()
                .map(|error| error.contains("отпечаток"))
                .unwrap_or(false),
            Duration::from_secs(10)
        )
        .await,
        "the pin mismatch did not reach the user (status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    assert!(
        primary.state().read().pending_pairing.is_none(),
        "an unconfirmed certificate must never show a pairing request"
    );
    assert!(
        secondary.state().read().peer.is_none(),
        "no session may be established with the wrong certificate"
    );
    assert!(
        !std::fs::read_to_string(secondary_paths.client_file())
            .unwrap_or_default()
            .contains(&primary_id),
        "the primary must not issue a token to an unconfirmed certificate"
    );

    // With the fingerprint the user confirmed, the same address pairs.
    let reply = control(
        secondary.control_port(),
        &token,
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
            "fingerprint": confirmed,
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "connect refused: {reply}");
    assert_eq!(reply["queued"], true, "{reply}");
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .pending_pairing
                .as_ref()
                .map(|pending| pending.device_id == secondary_id)
                .unwrap_or(false),
            Duration::from_secs(15)
        )
        .await,
        "the primary saw no pairing request for the confirmed certificate"
    );
    let approved = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "approve", "device_id": secondary_id}),
    )
    .await;
    assert_eq!(approved["ok"], true, "approve failed: {approved}");
    assert!(
        wait_for(
            || secondary.state().read().peer.is_some() && primary.state().read().peer.is_some(),
            Duration::from_secs(25)
        )
        .await,
        "the secondary did not connect after approval (error: {:?})",
        secondary.state().read().last_error
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_to_a_trusted_peer_without_an_endpoint_stays_idle() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    // A token exists, but the record has no address: the peer was trusted on a
    // network this install has not seen it on since.
    let mut store = tandem_daemon::TrustedStore::empty(paths.client_file());
    store.upsert(tandem_daemon::TrustedPeer {
        device_id: "ghost-primary".to_string(),
        name: "GHOST-PRIMARY".to_string(),
        host: String::new(),
        port: 0,
        token: "ab".repeat(32),
        fingerprint: format!("SHA256:{}", "cd".repeat(32)),
        last_seen_ms: 0,
    });
    store.set_last_used("ghost-primary");
    store.save().expect("seeding the trusted store");

    let cfg = secondary_config();
    save_for_control(&cfg, &paths, 24_970);
    let secondary = tandem_daemon::start_secondary(
        cfg,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        paths.config_file(),
    )
    .await
    .expect("secondary starts");
    let token = daemon_token(&paths);

    // Naming the peer explicitly must not turn the missing endpoint into a
    // dial of the empty host. The loop has to stay idle until discovery or a
    // typed address supplies one.
    let reply = control(
        secondary.control_port(),
        &token,
        serde_json::json!({"cmd": "connect", "device_id": "ghost-primary"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(
        wait_for(
            || secondary.state().read().status == "не подключено",
            Duration::from_secs(3)
        )
        .await,
        "the loop did not go idle (status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    // Give the old retry loop time to record its empty-host failure.
    tokio::time::sleep(Duration::from_millis(700)).await;
    {
        let state = secondary.state();
        let state = state.read();
        assert!(
            state.last_error.is_none(),
            "an idle target must not record a connect error: {:?}",
            state.last_error
        );
        assert!(state.peer.is_none());
    }

    secondary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_without_device_id_rejects_self_and_bad_port() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    save_for_control(&primary_cfg, &primary_paths, 24_964);
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");

    // Give the secondary the primary's device identity: `connect` names an
    // address that turns out to be this same machine, which is exactly the
    // case the id-less request cannot see up front.
    std::fs::copy(primary_paths.device_file(), secondary_paths.device_file())
        .expect("sharing the device identity");
    let client_cfg = secondary_config();
    save_for_control(&client_cfg, &secondary_paths, 24_965);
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
    assert_eq!(
        device_id(&secondary_paths),
        device_id(&primary_paths),
        "the test needs one device identity on both sides"
    );
    let token = daemon_token(&secondary_paths);
    let control_port = secondary.control_port();

    // An out-of-range or zero port is refused before anything is dialled.
    for port in [0u64, 70_000] {
        let reply = control(
            control_port,
            &token,
            serde_json::json!({"cmd": "connect", "host": "127.0.0.1", "port": port}),
        )
        .await;
        assert_eq!(reply["ok"], false, "port {port} must be refused: {reply}");
        assert!(
            reply["error"].as_str().unwrap_or_default().contains("port"),
            "port {port}: {reply}"
        );
    }
    // An empty host is refused, not replaced by the configured one.
    let empty_host = control(
        control_port,
        &token,
        serde_json::json!({"cmd": "connect", "host": "   ", "port": 24_800}),
    )
    .await;
    assert_eq!(empty_host["ok"], false, "{empty_host}");
    assert!(
        empty_host["error"]
            .as_str()
            .unwrap_or_default()
            .contains("host"),
        "{empty_host}"
    );
    // Without an address there is nothing to dial and no configured fallback.
    let no_address = control(control_port, &token, serde_json::json!({"cmd": "connect"})).await;
    assert_eq!(no_address["ok"], false, "{no_address}");
    assert!(
        no_address["error"]
            .as_str()
            .unwrap_or_default()
            .contains("host and port"),
        "{no_address}"
    );
    // An address without the fingerprint the user confirmed is refused before
    // anything leaves the machine.
    let no_fingerprint = control(
        control_port,
        &token,
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
        }),
    )
    .await;
    assert_eq!(no_fingerprint["ok"], false, "{no_fingerprint}");
    assert!(
        no_fingerprint["error"]
            .as_str()
            .unwrap_or_default()
            .contains("fingerprint required"),
        "{no_fingerprint}"
    );
    // A value that is not a SHA256 fingerprint is refused as a client bug.
    let bad_fingerprint = control(
        control_port,
        &token,
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
            "fingerprint": "SHA256:nothex",
        }),
    )
    .await;
    assert_eq!(bad_fingerprint["ok"], false, "{bad_fingerprint}");
    assert!(
        bad_fingerprint["error"]
            .as_str()
            .unwrap_or_default()
            .contains("fingerprint is invalid"),
        "{bad_fingerprint}"
    );

    // The address is accepted (the reply is immediate), then the hello reveals
    // that the primary is this very installation.
    let fingerprint = probe_fingerprint(&secondary, &secondary_paths, primary.listen_port()).await;
    let reply = control(
        control_port,
        &token,
        serde_json::json!({
            "cmd": "connect",
            "host": "127.0.0.1",
            "port": primary.listen_port(),
            "fingerprint": fingerprint,
        }),
    )
    .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["queued"], true, "{reply}");

    assert!(
        wait_for(
            || secondary
                .state()
                .read()
                .last_error
                .as_deref()
                .map(|error| error.contains("cannot connect to this device"))
                .unwrap_or(false),
            Duration::from_secs(15)
        )
        .await,
        "the self-connect was not refused (status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    assert!(
        primary.state().read().pending_pairing.is_none(),
        "the primary must never show a pairing request from itself"
    );
    assert!(
        secondary.state().read().peer.is_none(),
        "no session may be established with this device"
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_closes_the_live_session() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    save_for_control(&primary_cfg, &primary_paths, 24_966);
    let mut primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");

    let client_cfg = secondary_config();
    save_for_control(&client_cfg, &secondary_paths, 24_967);
    let secondary_platform = Arc::new(MockPlatform::new());
    let platform_for_daemon: Arc<dyn Platform> = secondary_platform.clone();
    let secondary = tandem_daemon::start_secondary(
        client_cfg,
        secondary_paths.clone(),
        platform_for_daemon,
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    establish_session(&primary, &primary_paths, &secondary, &secondary_paths).await;

    let reply = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "shutdown"}),
    )
    .await;
    assert_eq!(reply["ok"], true, "shutdown refused: {reply}");

    // `wait_stopped` must include the accepted session: the old accept loop
    // returned as soon as the listener closed, leaving a detached session for
    // the runtime to drop mid-`Bye`. When it returns here, the primary's own
    // session state must already be gone.
    assert!(
        primary.wait_stopped(Duration::from_secs(5)).await,
        "the primary tasks did not stop after the shutdown request"
    );
    assert!(
        primary.state().read().peer.is_none(),
        "the session task outlived the stopped daemon"
    );

    // The session must end through the normal teardown (`Bye`, release,
    // unsuppress), not by leaving the secondary on a dead socket with the
    // cursor still captured. The status marker is set only when the primary's
    // `Bye` was actually read; a reset leaves the generic "не подключено".
    assert!(
        wait_for(
            || secondary.state().read().peer.is_none(),
            Duration::from_secs(10)
        )
        .await,
        "the secondary kept a dead session (status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    {
        let state = secondary.state();
        let state = state.read();
        assert_eq!(
            state.status, "главный компьютер закрыл соединение",
            "the secondary did not see a planned `Bye` (error: {:?})",
            state.last_error
        );
        assert!(
            state.last_error.is_none(),
            "a planned close must not be reported as an error: {:?}",
            state.last_error
        );
        assert!(!state.captured);
    }
    assert!(
        !secondary_platform.suppressed(),
        "local input must not stay suppressed after the engine stops"
    );
    assert!(
        secondary_platform.clip_rect().is_none(),
        "the cursor must not stay trapped after the engine stops"
    );
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(5)
        )
        .await,
        "the primary kept its own dead session"
    );

    secondary.stop().await;
    primary.stop().await;
}
