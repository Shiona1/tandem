//! Control API contract, role checks and approval-based pairing.
#![allow(clippy::field_reassign_with_default)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-TEST".to_string();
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
    config.device_name = "SECONDARY-TEST".to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.client.host = "127.0.0.1".to_string();
    config.client.port = primary_port;
    config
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

fn device_id(paths: &Paths) -> String {
    let text = std::fs::read_to_string(paths.device_file()).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["id"].as_str().unwrap().to_string()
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

fn read_credentials(path: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(path).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primary_status_shape_and_role_checks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let mut config = primary_config();
    // The GUI owns `[ui]`; a `layout` save must round-trip it untouched.
    config.ui.theme = "dark".to_string();
    let mut saved = config.clone();
    saved.network.port = 24_800;
    saved.save(&paths.config_file()).unwrap();

    let daemon = tandem_daemon::start_primary(
        config,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        paths.config_file(),
    )
    .await
    .expect("primary starts");
    let token = daemon_token(&paths);
    let port = daemon.control_port();
    assert_ne!(port, 0);

    let status = control(port, &token, serde_json::json!({"cmd": "status"})).await;
    assert_eq!(status["ok"], true, "status failed: {status}");
    let state = &status["state"];
    assert_eq!(state["role"], "primary");
    for key in [
        "device_name",
        "version",
        "platform",
        "status",
        "peer",
        "captured",
        "layout_side",
        "clipboard_events",
        "rtt_ms",
        "monitors",
        "desktop",
        "started_at_ms",
        "last_error",
        "pairing_code",
        "pairing_seconds_left",
        "transfers",
        "discovered",
        "trusted",
        "pending_pairing",
        "drag",
    ] {
        assert!(state.get(key).is_some(), "missing state.{key}");
    }
    assert!(state["discovered"].is_array());
    assert!(state["trusted"].is_array());
    assert!(state["pending_pairing"].is_null());
    assert!(state["drag"].is_null());
    assert!(state["pairing_code"].is_string(), "a code is generated");

    let code = control(port, &token, serde_json::json!({"cmd": "code"})).await;
    assert_eq!(code["ok"], true);
    assert_eq!(code["code"].as_str().unwrap().len(), 9);
    let expires = code["expires_in"].as_u64().unwrap();
    assert!((250..=300).contains(&expires), "unexpected ttl {expires}");

    let connect = control(
        port,
        &token,
        serde_json::json!({"cmd": "connect", "device_id": "x"}),
    )
    .await;
    assert_eq!(connect["ok"], false);
    assert!(connect["error"].as_str().unwrap().contains("secondary"));

    // A primary without a session has nothing to disconnect.
    let status_before = daemon.state().read().status.clone();
    let disconnect = control(port, &token, serde_json::json!({"cmd": "disconnect"})).await;
    assert_eq!(disconnect["ok"], false);
    assert!(disconnect["error"]
        .as_str()
        .unwrap()
        .contains("no peer connected"));
    assert_eq!(
        daemon.state().read().status,
        status_before,
        "a failed disconnect must not overwrite the status"
    );

    let trusted = control(port, &token, serde_json::json!({"cmd": "trusted"})).await;
    assert_eq!(trusted["ok"], true);
    assert!(trusted["peers"].as_array().unwrap().is_empty());

    let approve = control(
        port,
        &token,
        serde_json::json!({"cmd": "approve", "device_id": "nobody"}),
    )
    .await;
    assert_eq!(approve["ok"], false);
    assert!(approve["error"]
        .as_str()
        .unwrap()
        .contains("no pending pairing request"));

    let layout = control(
        port,
        &token,
        serde_json::json!({"cmd": "layout", "side": "left"}),
    )
    .await;
    assert_eq!(layout["ok"], true, "layout failed: {layout}");
    assert_eq!(layout["side"], "left");
    let saved = Config::load(&paths.config_file()).unwrap();
    assert_eq!(saved.layout.side, tandem_core::geometry::Edge::Left);
    assert_eq!(
        saved.ui.theme, "dark",
        "the layout save must preserve the GUI-owned [ui] section"
    );
    assert_eq!(
        daemon.state().read().layout_side,
        "left",
        "state must reflect the new side"
    );

    let bad_layout = control(
        port,
        &token,
        serde_json::json!({"cmd": "layout", "side": "diagonal"}),
    )
    .await;
    assert_eq!(bad_layout["ok"], false);

    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secondary_status_and_role_checks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let mut config = secondary_config(24_800);
    config.client.host = String::new();
    let mut saved = config.clone();
    saved.network.port = 24_800;
    saved.save(&paths.config_file()).unwrap();

    let daemon = tandem_daemon::start_secondary(
        config,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        paths.config_file(),
    )
    .await
    .expect("secondary starts");
    let token = daemon_token(&paths);
    let port = daemon.control_port();

    let status = control(port, &token, serde_json::json!({"cmd": "status"})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["state"]["role"], "secondary");
    assert!(status["state"]["pairing_code"].is_null());
    assert!(status["state"]["trusted"].is_array());

    let code = control(port, &token, serde_json::json!({"cmd": "code"})).await;
    assert_eq!(code["ok"], false, "secondary must not issue codes");

    let approve = control(
        port,
        &token,
        serde_json::json!({"cmd": "approve", "device_id": "x"}),
    )
    .await;
    assert_eq!(approve["ok"], false);
    assert!(approve["error"].as_str().unwrap().contains("primary"));

    let missing = control(port, &token, serde_json::json!({"cmd": "connect"})).await;
    assert_eq!(missing["ok"], false);
    assert!(missing["error"].as_str().unwrap().contains("device_id"));

    let queued = control(
        port,
        &token,
        serde_json::json!({"cmd": "connect", "device_id": "does-not-exist"}),
    )
    .await;
    assert_eq!(queued["ok"], true);
    assert!(
        wait_for(
            || daemon
                .state()
                .read()
                .last_error
                .as_deref()
                .map(|error| error.contains("не найдено"))
                .unwrap_or(false),
            Duration::from_secs(5)
        )
        .await,
        "a missing device must surface a status error"
    );

    let disconnect = control(port, &token, serde_json::json!({"cmd": "disconnect"})).await;
    assert_eq!(disconnect["ok"], true);

    let layout = control(
        port,
        &token,
        serde_json::json!({"cmd": "layout", "side": "top"}),
    )
    .await;
    assert_eq!(
        layout["ok"], false,
        "a secondary must not own the screen side: {layout}"
    );
    assert!(layout["error"].as_str().unwrap().contains("primary"));
    // Neither the live state nor config.toml may claim a side that never took
    // effect.
    assert_eq!(daemon.state().read().layout_side, "right");
    let saved = Config::load(&paths.config_file()).unwrap();
    assert_eq!(saved.layout.side, tandem_core::geometry::Edge::Right);

    let unauthorised = control(port, "wrong-token", serde_json::json!({"cmd": "status"})).await;
    assert_eq!(unauthorised["ok"], false);

    daemon.stop().await;
}

async fn start_pair(
    ttl_secs: u64,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tandem_daemon::Daemon,
    tandem_daemon::Daemon,
    Paths,
    Paths,
) {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let mut primary_cfg = primary_config();
    primary_cfg.security.pair_request_ttl_secs = ttl_secs;
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let primary_id = device_id(&primary_paths);

    let secondary_cfg = secondary_config(primary.listen_port());
    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("secondary starts");
    let secondary_id = device_id(&secondary_paths);

    let queued = control(
        secondary.control_port(),
        &daemon_token(&secondary_paths),
        serde_json::json!({"cmd": "connect", "device_id": primary_id}),
    )
    .await;
    assert_eq!(queued["ok"], true, "connect failed: {queued}");

    assert!(
        wait_for(
            || {
                primary
                    .state()
                    .read()
                    .pending_pairing
                    .as_ref()
                    .map(|pending| pending.device_id == secondary_id)
                    .unwrap_or(false)
            },
            Duration::from_secs(10)
        )
        .await,
        "the primary did not record a pending request (secondary status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
    );
    (
        primary_dir,
        secondary_dir,
        primary,
        secondary,
        primary_paths,
        secondary_paths,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approved_request_issues_a_token_and_connects() {
    let (_primary_dir, _secondary_dir, primary, secondary, primary_paths, secondary_paths) =
        start_pair(60).await;
    let primary_id = device_id(&primary_paths);
    let secondary_id = device_id(&secondary_paths);

    let response = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "approve", "device_id": secondary_id}),
    )
    .await;
    assert_eq!(response["ok"], true, "approve failed: {response}");

    // Both sides reach the connected state: the secondary first persists the
    // token, then reconnects with it.
    assert!(
        wait_for(
            || secondary.state().read().peer.is_some(),
            Duration::from_secs(15)
        )
        .await,
        "the secondary did not connect after approval: {:?}",
        secondary.state().read().last_error
    );
    assert!(
        wait_for(
            || primary.state().read().peer.is_some(),
            Duration::from_secs(10)
        )
        .await,
        "the primary did not accept the token"
    );

    let credentials = secondary_paths.client_file();
    assert!(credentials.exists());
    let value = read_credentials(&credentials);
    assert_eq!(value["version"], 2);
    assert!(value["last_device_id"].is_string());
    let peer = &value["peers"][0];
    assert_eq!(peer["device_id"], primary_id);
    assert_eq!(peer["token"].as_str().unwrap().len(), 64);
    assert!(peer["fingerprint"].as_str().unwrap().starts_with("SHA256:"));

    // The primary stores only the hash of the token it issued.
    let clients_text = std::fs::read_to_string(primary_paths.clients_file()).unwrap();
    let clients: serde_json::Value = serde_json::from_str(&clients_text).unwrap();
    let record = clients["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["device_id"] == secondary_id)
        .expect("the approved client is persisted on the primary");
    let token = peer["token"].as_str().unwrap();
    let expected_hash =
        tandem_core::clipboard::hex(&tandem_core::clipboard::sha256(token.as_bytes()));
    assert_eq!(record["token_sha256"], expected_hash);
    assert!(
        !clients_text.contains(token),
        "the plaintext token must never be stored on the primary"
    );

    // The primary exposes the new client through `trusted`.
    let trusted = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "trusted"}),
    )
    .await;
    assert_eq!(trusted["ok"], true);
    let peers = trusted["peers"].as_array().unwrap();
    assert!(
        peers
            .iter()
            .any(|peer| peer["device_id"] == secondary_id && peer["connected"] == true),
        "trusted list is missing the new client: {trusted}"
    );

    let status = control(
        secondary.control_port(),
        &daemon_token(&secondary_paths),
        serde_json::json!({"cmd": "status"}),
    )
    .await;
    assert_eq!(status["state"]["peer"]["device_id"], primary_id);
    assert!(status["state"]["pending_pairing"].is_null());

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn denied_request_does_not_persist_a_token() {
    let (_primary_dir, _secondary_dir, primary, secondary, primary_paths, secondary_paths) =
        start_pair(60).await;
    let secondary_id = device_id(&secondary_paths);

    let response = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "deny", "device_id": secondary_id}),
    )
    .await;
    assert_eq!(response["ok"], true, "deny failed: {response}");

    assert!(
        wait_for(
            || {
                secondary
                    .state()
                    .read()
                    .last_error
                    .as_deref()
                    .map(|error| error.contains("отклонено"))
                    .unwrap_or(false)
            },
            Duration::from_secs(10)
        )
        .await,
        "the denial must be visible in state.last_error"
    );
    assert!(
        secondary.state().read().peer.is_none(),
        "a denied request must not connect"
    );
    assert!(
        !secondary_paths.client_file().exists(),
        "a denied request must not store credentials"
    );
    assert!(primary.state().read().pending_pairing.is_none());

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_request_times_out() {
    let (_primary_dir, _secondary_dir, primary, secondary, _primary_paths, secondary_paths) =
        start_pair(1).await;

    assert!(
        wait_for(
            || primary.state().read().pending_pairing.is_none(),
            Duration::from_secs(10)
        )
        .await,
        "the pending request must time out"
    );
    assert!(
        wait_for(
            || {
                secondary
                    .state()
                    .read()
                    .last_error
                    .as_deref()
                    .map(|error| error.to_ascii_lowercase().contains("timed out"))
                    .unwrap_or(false)
            },
            Duration::from_secs(10)
        )
        .await,
        "the secondary must surface the timeout"
    );
    assert!(!secondary_paths.client_file().exists());

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secondary_reconnects_with_a_saved_token() {
    let (_primary_dir, _secondary_dir, primary, secondary, primary_paths, secondary_paths) =
        start_pair(60).await;
    let secondary_id = device_id(&secondary_paths);
    let response = control(
        primary.control_port(),
        &daemon_token(&primary_paths),
        serde_json::json!({"cmd": "approve", "device_id": secondary_id}),
    )
    .await;
    assert_eq!(response["ok"], true);

    assert!(
        wait_for(
            || secondary.state().read().peer.is_some() && primary.state().read().peer.is_some(),
            Duration::from_secs(15)
        )
        .await,
        "pairing did not connect"
    );

    // Restart only the secondary. It must reconnect from the saved token with
    // no code and no `connect` command.
    secondary.stop().await;
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(10)
        )
        .await,
        "the primary still believes a peer is connected"
    );

    let config = secondary_config(primary.listen_port());
    let restarted = tandem_daemon::start_secondary(
        config,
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
            Duration::from_secs(20)
        )
        .await,
        "the secondary did not reconnect from the saved token (error: {:?})",
        restarted.state().read().last_error
    );

    restarted.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_engine_cannot_rotate_the_control_token() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::with_root(dir.path()).unwrap();
    let mut config = primary_config();
    config.network.port = 0;
    config.control.port = 0;
    // The file must still be a valid config (`network.port` may not be 0);
    // the daemon is started with an ephemeral port.
    let mut saved = config.clone();
    saved.network.port = 24_800;
    saved.save(&paths.config_file()).unwrap();

    let first = tandem_daemon::start_primary(
        config,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        paths.config_file(),
    )
    .await
    .expect("first primary starts");
    let token = std::fs::read_to_string(paths.daemon_token_file())
        .expect("token file")
        .trim()
        .to_string();
    assert!(!token.is_empty());
    let port = first.control_port();
    assert_ne!(port, 0);

    // Same per-install directory and the *same* control port: this is exactly
    // what a second engine (or a GUI restarting the old one too quickly) does.
    // It must fail at the bind and leave the running engine's token alone.
    let mut second_cfg = primary_config();
    second_cfg.control.port = port;
    let second = tandem_daemon::start_primary(
        second_cfg,
        paths.clone(),
        Arc::new(MockPlatform::new()),
        paths.config_file(),
    )
    .await;
    let error = match second {
        Ok(daemon) => {
            daemon.stop().await;
            panic!("a second engine must not bind the same control port");
        }
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("control API"),
        "unexpected startup error: {error}"
    );

    let after = std::fs::read_to_string(paths.daemon_token_file())
        .expect("token file")
        .trim()
        .to_string();
    assert_eq!(after, token, "a failed start must not rotate the token");

    // The first engine still authenticates its clients with the old token.
    let status = control(port, &token, serde_json::json!({"cmd": "ping"})).await;
    assert_eq!(status["ok"], true, "the running engine was locked out");

    first.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hello_advertises_pairing_only_when_enabled() {
    for (allow_pairing, expected) in [(false, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path()).unwrap();
        let mut config = primary_config();
        config.network.port = 0;
        config.control.port = 0;
        config.security.allow_pairing = allow_pairing;
        let mut saved = config.clone();
        saved.network.port = 24_797;
        saved.save(&paths.config_file()).unwrap();

        let daemon = tandem_daemon::start_primary(
            config,
            paths.clone(),
            Arc::new(MockPlatform::new()),
            paths.config_file(),
        )
        .await
        .expect("primary starts");

        let probe_dir = tempfile::tempdir().unwrap();
        let probe_paths = Paths::with_root(probe_dir.path()).unwrap();
        let probe = tandem_daemon::pair_probe(
            &secondary_config(daemon.listen_port()),
            &probe_paths,
            "127.0.0.1",
            daemon.listen_port(),
        )
        .await
        .expect("hello exchange");
        assert_eq!(
            probe.pairing_required(),
            expected,
            "allow_pairing={allow_pairing} must be advertised honestly"
        );
        drop(probe);
        daemon.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_session_does_not_spend_the_pairing_code() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let config = primary_config();
    let mut saved = config.clone();
    saved.network.port = 24_796;
    saved.save(&primary_paths.config_file()).unwrap();
    let primary = tandem_daemon::start_primary(
        config,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let port = primary.listen_port();

    let mut secondary_cfg = secondary_config(port);
    secondary_cfg.client.host = "127.0.0.1".to_string();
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
            || primary.state().read().peer.is_some(),
            Duration::from_secs(8)
        )
        .await,
        "secondary did not connect"
    );

    let token = std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap();
    let code = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "code"}),
    )
    .await;
    let code = code["code"].as_str().expect("pairing code").to_string();
    let clients_before = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "clients"}),
    )
    .await;
    let clients_before = clients_before["clients"].as_array().unwrap().len();

    // A parallel connection with a valid code must be refused as Busy without
    // spending the code or issuing a token.
    let third_dir = tempfile::tempdir().unwrap();
    let third_paths = Paths::with_root(third_dir.path()).unwrap();
    let probe = tandem_daemon::pair_probe(&secondary_config(port), &third_paths, "127.0.0.1", port)
        .await
        .expect("hello exchange");
    let refused = probe.confirm(&third_paths, "127.0.0.1", port, &code).await;
    assert!(refused.is_err(), "the parallel session must be refused");
    assert!(
        !third_paths.client_file().exists(),
        "a refused session must not persist a token"
    );
    let clients_after = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "clients"}),
    )
    .await;
    assert_eq!(
        clients_after["clients"].as_array().unwrap().len(),
        clients_before,
        "a refused session must not issue a token"
    );

    // The code is still valid once the slot is free.
    secondary.stop().await;
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(5)
        )
        .await,
        "the active session did not end"
    );
    let probe = tandem_daemon::pair_probe(&secondary_config(port), &third_paths, "127.0.0.1", port)
        .await
        .expect("hello exchange");
    probe
        .confirm(&third_paths, "127.0.0.1", port, &code)
        .await
        .expect("the code must not have been spent by the refused session");

    primary.stop().await;
}
