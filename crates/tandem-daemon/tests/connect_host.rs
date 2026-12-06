//! `connect {device_id, host, port}` must dial the address from the request
//! (repair plan 1.5).
//!
//! Regression: the address was read only in the code-pairing branch, so a
//! `connect` by device id fell back to `[client] host` — `127.0.0.1` by default
//! — and the secondary opened a session with itself. Here the configured host
//! is a TEST-NET address that can never answer, so the test only passes if the
//! requested host is actually used.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "HOST-PRIMARY".to_string();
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
    config.device_name = "HOST-SECONDARY".to_string();
    config.role = Role::Secondary;
    config.control.port = 0;
    config.discovery.enabled = false;
    // TEST-NET-1: guaranteed not to route anywhere, so a config fallback can
    // never satisfy this test.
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

fn device_id(paths: &Paths) -> String {
    let text = std::fs::read_to_string(paths.device_file()).expect("device file");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["id"].as_str().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_dials_the_requested_host() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_cfg = primary_config();
    let mut saved = primary_cfg.clone();
    saved.network.port = 24_952;
    saved.save(&primary_paths.config_file()).unwrap();
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        Arc::new(MockPlatform::new()),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let primary_id = device_id(&primary_paths);
    let primary_port = primary.listen_port();

    let client_cfg = secondary_config();
    let mut saved_client = client_cfg.clone();
    saved_client.network.port = 24_953;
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
    let secondary_id = device_id(&secondary_paths);
    let secondary_token = daemon_token(&secondary_paths);

    // Ask for the primary by id and hand over the real address.
    let response = control(
        secondary.control_port(),
        &secondary_token,
        serde_json::json!({
            "cmd": "connect",
            "device_id": primary_id,
            "host": "127.0.0.1",
            "port": primary_port,
        }),
    )
    .await;
    assert_eq!(response["ok"], true, "connect refused: {response}");

    // The approval request only exists if the requested host was dialled; the
    // configured 192.0.2.1 would still be in a connect timeout.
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
        "the primary saw no pairing request: the configured host was dialled instead \
         (secondary status: {:?}, error: {:?})",
        secondary.state().read().status,
        secondary.state().read().last_error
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
    let peer = secondary
        .state()
        .read()
        .peer
        .clone()
        .expect("connected peer");
    assert!(
        peer.addr.starts_with("127.0.0.1:"),
        "the session must use the requested address, got {}",
        peer.addr
    );
    assert_eq!(peer.device_id, primary_id);

    // Connecting to ourselves is refused up front instead of pairing with our
    // own listener.
    let self_connect = control(
        secondary.control_port(),
        &secondary_token,
        serde_json::json!({
            "cmd": "connect",
            "device_id": secondary_id,
            "host": "127.0.0.1",
            "port": primary_port,
        }),
    )
    .await;
    assert_eq!(self_connect["ok"], false, "{self_connect}");
    assert!(
        self_connect["error"]
            .as_str()
            .unwrap()
            .contains("cannot connect to this device"),
        "{self_connect}"
    );
    // ...and the live session is untouched by the refused request.
    assert!(secondary.state().read().peer.is_some());

    // An empty host or an out-of-range port is rejected before dialling.
    let empty_host = control(
        secondary.control_port(),
        &secondary_token,
        serde_json::json!({
            "cmd": "connect",
            "device_id": primary_id,
            "host": "   ",
            "port": primary_port,
        }),
    )
    .await;
    assert_eq!(empty_host["ok"], false, "{empty_host}");
    assert!(empty_host["error"].as_str().unwrap().contains("host"));

    let bad_port = control(
        secondary.control_port(),
        &secondary_token,
        serde_json::json!({
            "cmd": "connect",
            "device_id": primary_id,
            "host": "127.0.0.1",
            "port": 70000,
        }),
    )
    .await;
    assert_eq!(bad_port["ok"], false, "{bad_port}");
    assert!(bad_port["error"].as_str().unwrap().contains("port"));

    secondary.stop().await;
    primary.stop().await;
}
