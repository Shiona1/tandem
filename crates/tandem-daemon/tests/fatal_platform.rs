//! Regression test for the fatal platform path (REPAIR-PLAN 1.2 / 7).
//!
//! When the input backend reports `PlatformEvent::Fatal`, the session must end,
//! local input must be restored (suppression off, cursor visible, clip clear)
//! and the peer must receive `ReleaseAll` so no key or button stays held.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, PlatformEvent};
use tandem_proto::input::InputEvent;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fatal_platform_event_ends_session_and_restores_input() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_996;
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
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = listen;
    tandem_daemon::pair(&secondary_cfg, &secondary_paths, "127.0.0.1", listen, &code)
        .await
        .expect("pairing with a code succeeds");

    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        secondary_mock.clone(),
        None,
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

    // Cross the edge so the local desktop is actually suppressed and clipped.
    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "primary did not capture"
    );
    assert!(primary_mock.suppressed(), "local input must be suppressed");
    assert!(primary_mock.clip_rect().is_some(), "cursor must be clipped");

    primary_mock.push_event(PlatformEvent::Fatal(
        "input hook thread stopped".to_string(),
    ));

    // The fatal event must end the session and restore local input.
    assert!(
        wait_for(|| !primary.state().read().captured, Duration::from_secs(3)).await,
        "capture stayed active after a fatal platform event"
    );
    let error = primary.state().read().last_error.clone();
    assert!(
        error
            .as_deref()
            .unwrap_or_default()
            .contains("input hook thread stopped"),
        "the fatal reason was not recorded for the user: {error:?}"
    );
    assert!(!primary_mock.suppressed(), "local input stayed suppressed");
    assert!(!primary_mock.hidden(), "local cursor stayed hidden");
    assert!(
        primary_mock.clip_rect().is_none(),
        "local cursor stayed clipped"
    );
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_millis(400)
        )
        .await,
        "the session peer was not cleared after a fatal event"
    );

    // The peer must drop anything it still believes is held.
    assert!(
        wait_for(
            || secondary_mock
                .injected()
                .iter()
                .any(|event| matches!(event, InputEvent::ReleaseAll)),
            Duration::from_secs(2)
        )
        .await,
        "the peer did not receive ReleaseAll after a fatal event"
    );

    secondary.stop().await;
    primary.stop().await;
}
