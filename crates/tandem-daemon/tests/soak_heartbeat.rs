//! Soak test for the idle session (REPAIR-PLAN 8.2.1 / Q1).
//!
//! A session with no user input must stay healthy for fifteen minutes with the
//! default heartbeat settings (`heartbeat_ms = 2000`, `dead_after_ms = 6000`):
//! both peers keep their `peer`, neither records a `last_error`, and nothing
//! starts capturing on its own.
//!
//! This is deliberately ignored: it is a soak test, not a PR gate. Run it
//! manually:
//!
//! ```text
//! cargo test -p tandem-daemon --test soak_heartbeat -- --ignored --nocapture
//! ```
//!
//! The final step proves the channel is *usable*, not merely "not dead": a
//! clipboard change and a file transfer both have to go through at the end of
//! the soak.
#![allow(clippy::field_reassign_with_default)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::clipboard::ClipboardSnapshot;
use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, Platform};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How long the session must stay up.
const SOAK: Duration = Duration::from_secs(15 * 60);
/// Interval between health checks inside the soak.
const POLL: Duration = Duration::from_secs(30);

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-SOAK".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    // Ephemeral: the test must not depend on a fixed port being free.
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config.input.mouse_batch_ms = 4;
    config
}

fn secondary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "SECONDARY-SOAK".to_string();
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

fn find_file(root: &Path, name: &str) -> bool {
    if !root.exists() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && find_file(&path, name) {
            return true;
        }
        if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return true;
        }
    }
    false
}

/// Assert one side is healthy and idle. `elapsed` is only used in the message.
fn assert_healthy(side: &str, state: &tandem_daemon::state::SharedState, elapsed: Duration) {
    let state = state.read();
    assert!(
        state.peer.is_some(),
        "{side} lost the peer after {elapsed:?}: status={}",
        state.status
    );
    assert!(
        state.last_error.is_none(),
        "{side} recorded an error after {elapsed:?}: {:?}",
        state.last_error
    );
    assert!(
        !state.captured,
        "{side} started capturing without local input after {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "soak: 15 minutes"]
async fn idle_session_survives_fifteen_minutes_and_stays_usable() {
    // The soak must use the shipped defaults, not test-only timings: the point
    // is to catch a heartbeat that is too aggressive on a quiet link.
    let defaults = Config::default();
    assert_eq!(
        defaults.network.heartbeat_ms, 2_000,
        "the soak assumes the shipped heartbeat interval"
    );
    assert_eq!(
        defaults.network.dead_after_ms, 6_000,
        "the soak assumes the shipped dead timeout"
    );

    let primary_dir = tempfile::tempdir().expect("primary temp dir");
    let secondary_dir = tempfile::tempdir().expect("secondary temp dir");
    let primary_paths = Paths::with_root(primary_dir.path()).expect("primary paths");
    let secondary_paths = Paths::with_root(secondary_dir.path()).expect("secondary paths");

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
    // The daemon binds an ephemeral port itself; the config file is only used
    // by `layout`, so it needs no port at all.
    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        primary_mock.clone(),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let listen = primary.listen_port();
    assert_ne!(listen, 0, "the primary must listen on an ephemeral port");
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = listen;
    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        secondary_mock.clone(),
        Some(code),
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

    // The heartbeat is also visible in the state: RTT comes from Pong frames.
    assert!(
        wait_for(
            || primary.state().read().rtt_ms.is_some(),
            Duration::from_secs(10)
        )
        .await,
        "no heartbeat round trip was measured before the soak started"
    );

    let started = Instant::now();
    let deadline = started + SOAK;
    let mut checks = 0u32;
    while Instant::now() < deadline {
        let elapsed = started.elapsed();
        assert_healthy("primary", &primary.state(), elapsed);
        assert_healthy("secondary", &secondary.state(), elapsed);
        assert!(
            secondary.state().read().peer.is_some(),
            "secondary lost the peer after {elapsed:?}"
        );
        assert!(
            !primary_mock.suppressed(),
            "the primary suppressed local input without a capture"
        );
        checks += 1;
        eprintln!(
            "[soak] {elapsed:?}: alive (check {checks}), rtt={:?} ms",
            primary.state().read().rtt_ms
        );
        tokio::time::sleep(POLL).await;
    }
    eprintln!("[soak] {checks} health checks over {:?}", started.elapsed());

    // The channel must still carry real work, not just heartbeats.
    primary_mock.push_clipboard(ClipboardSnapshot::text("soak-clipboard-ok"));
    assert!(
        wait_for(
            || secondary_mock
                .read_clipboard()
                .and_then(|snapshot| snapshot.as_text().map(str::to_string))
                .as_deref()
                == Some("soak-clipboard-ok"),
            Duration::from_secs(10)
        )
        .await,
        "the idempotent clipboard no longer works after the soak"
    );

    let payload = primary_dir.path().join("soak-payload.txt");
    std::fs::write(&payload, b"still alive after fifteen minutes").expect("write payload");
    let token = std::fs::read_to_string(primary_paths.daemon_token_file())
        .expect("daemon token")
        .trim()
        .to_string();
    let response = control(
        primary.control_port(),
        &token,
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "control send failed: {response}");
    assert!(
        wait_for(
            || find_file(&secondary_paths.transfers_dir(), "soak-payload.txt"),
            Duration::from_secs(15)
        )
        .await,
        "a file transfer does not work any more after the soak"
    );

    // And no state was damaged by the activity at the end.
    assert_healthy("primary", &primary.state(), started.elapsed());
    assert_healthy("secondary", &secondary.state(), started.elapsed());

    secondary.stop().await;
    primary.stop().await;
}
