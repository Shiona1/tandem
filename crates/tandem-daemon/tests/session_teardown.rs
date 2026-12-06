//! Regression test for REPAIR-PLAN 2.4 (minimal form).
//!
//! The slot is released during teardown, so a secondary can reconnect while
//! the previous `ActiveGuard::drop` is still running. Teardown must be limited
//! to the session that still owns the slot: the new session's `peer`,
//! `captured` state, suppression and control channel must survive.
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
    config.device_name = "PRIMARY-TEST".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config.input.mouse_batch_ms = 4;
    config.input.hide_local_cursor = true;
    config.input.clip_cursor = true;
    config
}

fn secondary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "SECONDARY-TEST".to_string();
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
        tokio::time::sleep(Duration::from_millis(10)).await;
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

/// Poll `release` until the session-control channel answers or the deadline
/// passes. A live control slot is the proof that teardown of the previous
/// session did not clear the new one.
async fn wait_release_ok(port: u16, token: &str, timeout: Duration) -> serde_json::Value {
    let start = Instant::now();
    let mut last = serde_json::json!({"ok": false, "error": "not attempted"});
    while start.elapsed() < timeout {
        last = control(port, token, serde_json::json!({"cmd": "release"})).await;
        if last.get("ok").and_then(|value| value.as_bool()) == Some(true) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    last
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_reconnect_keeps_the_new_session_state() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_994;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved_cfg).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        primary_mock.clone(),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let listen = primary.listen_port();
    let control_port = primary.control_port();
    assert_ne!(control_port, 0, "control API must be published");
    let token = std::fs::read_to_string(primary_paths.daemon_token_file())
        .expect("daemon token")
        .trim()
        .to_string();
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = listen;
    tandem_daemon::pair(&secondary_cfg, &secondary_paths, "127.0.0.1", listen, &code)
        .await
        .expect("pairing with a code succeeds");

    // --- Cycle 1: capture on the first session, then drop it. ---
    let first = tandem_daemon::start_secondary(
        secondary_cfg.clone(),
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("first secondary starts");
    assert!(
        wait_for(
            || primary.state().read().peer.is_some(),
            Duration::from_secs(8)
        )
        .await,
        "first secondary did not connect"
    );
    let first_addr = primary
        .state()
        .read()
        .peer
        .as_ref()
        .map(|peer| peer.addr.clone())
        .expect("first peer");
    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(
            || primary.state().read().captured && primary_mock.suppressed(),
            Duration::from_secs(3)
        )
        .await,
        "first session did not capture"
    );
    first.stop().await;

    // --- Cycle 2 starts immediately, without waiting for teardown. ---
    let second = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        Arc::new(MockPlatform::new()),
        None,
        false,
        secondary_paths.config_file(),
    )
    .await
    .expect("second secondary starts");

    // A fresh TCP connection gets a fresh source port; this distinguishes the
    // second session even though both come from the same device.
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .peer
                .as_ref()
                .map(|peer| !peer.name.is_empty() && peer.addr != first_addr)
                .unwrap_or(false),
            Duration::from_secs(8)
        )
        .await,
        "second session did not own the state: {:?}",
        primary.state().read().peer
    );
    let second_addr = primary
        .state()
        .read()
        .peer
        .as_ref()
        .map(|peer| peer.addr.clone())
        .expect("second peer");

    // The control channel is created after `state.peer`, so retry briefly.
    let release = wait_release_ok(control_port, &token, Duration::from_secs(3)).await;
    assert_eq!(
        release["ok"], true,
        "stale teardown removed the new session's control channel: {release}"
    );

    let status = control(control_port, &token, serde_json::json!({"cmd": "status"})).await;
    assert_eq!(status["ok"], true, "status failed: {status}");
    assert_eq!(
        status["state"]["peer"]["addr"], second_addr,
        "status lost the second peer: {status}"
    );

    // Capture in the second session and make sure the old teardown cannot
    // clear it: `captured`, suppression and `peer` must stay put over time.
    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "second session did not capture"
    );
    assert!(
        primary_mock.suppressed(),
        "second session is not suppressed"
    );
    let state_handle = primary.state();
    for _ in 0..30 {
        {
            let state = state_handle.read();
            assert!(state.captured, "capture disappeared after the reconnect");
            assert_eq!(
                state.peer.as_ref().map(|peer| peer.addr.as_str()),
                Some(second_addr.as_str()),
                "peer was cleared after the reconnect"
            );
        }
        assert!(
            primary_mock.suppressed(),
            "local suppression blinked off after the reconnect"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The control command still drives the second session: release ends its
    // capture (not the dead one from cycle 1).
    let release = control(control_port, &token, serde_json::json!({"cmd": "release"})).await;
    assert_eq!(release["ok"], true, "release failed: {release}");
    assert!(
        wait_for(|| !primary.state().read().captured, Duration::from_secs(3)).await,
        "the control command did not release the second session's capture"
    );
    assert!(
        wait_for(|| !primary_mock.suppressed(), Duration::from_secs(3)).await,
        "suppression stayed on after release"
    );
    assert_eq!(
        primary.state().read().peer.as_ref().map(|p| p.addr.clone()),
        Some(second_addr),
        "the session disappeared after release"
    );

    second.stop().await;
    primary.stop().await;
}
