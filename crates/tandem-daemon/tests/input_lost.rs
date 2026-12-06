//! A stale `input_lost` from before a session must not raise a false
//! "input queue overflow"; a real loss during the session still must.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::MockPlatform;
use tandem_proto::input::InputEvent;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-INPUT-LOST".to_string();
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
    config.device_name = "SECONDARY-INPUT-LOST".to_string();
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

fn has_release_all(events: &[InputEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, InputEvent::ReleaseAll))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_lost_before_a_session_starts_is_ignored() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let mut saved = primary_config();
    saved.network.port = 25_003;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        primary_config(),
        primary_paths.clone(),
        primary_mock.clone(),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let code = primary.pairing_code().expect("pairing code");

    // No session exists yet: the platform channel is not drained and the
    // backend records that key events had to be dropped, exactly like a full
    // hook queue while the peer is away.
    primary_mock.push_local_mouse(1_919, 540);
    primary_mock.push_key(0x1E, false, false);
    primary_mock.push_input_lost();
    secondary_mock.push_local_mouse(10, 10);
    secondary_mock.push_input_lost();

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = primary.listen_port();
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
            Duration::from_secs(10)
        )
        .await,
        "secondary did not connect"
    );

    // Let the start-of-session `ReleaseAll` resync arrive, then judge only what
    // the tick produces afterwards.
    tokio::time::sleep(Duration::from_millis(300)).await;
    secondary_mock.clear_recordings();
    tokio::time::sleep(Duration::from_millis(500)).await;

    {
        let state = primary.state();
        let state = state.read();
        assert!(
            state.last_error.is_none(),
            "a loss recorded before the session surfaced as an error: {:?}",
            state.last_error
        );
    }
    {
        let state = secondary.state();
        let state = state.read();
        assert!(
            state.last_error.is_none(),
            "a loss recorded before the session surfaced as an error: {:?}",
            state.last_error
        );
    }
    let injected = secondary_mock.injected();
    assert!(
        !has_release_all(&injected),
        "a stale input_lost queued a spurious ReleaseAll: {injected:?}"
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_lost_during_a_session_releases_remote_keys() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let mut saved = primary_config();
    saved.network.port = 25_004;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        primary_config(),
        primary_paths.clone(),
        primary_mock.clone(),
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_config();
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = primary.listen_port();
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
            Duration::from_secs(10)
        )
        .await,
        "secondary did not connect"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    secondary_mock.clear_recordings();

    // A loss while the session is live must still release everything on the
    // peer: a dropped key-up would otherwise leave a modifier stuck.
    primary_mock.push_input_lost();
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .last_error
                .as_deref()
                .map(|error| error.contains("overflow"))
                .unwrap_or(false),
            Duration::from_secs(3)
        )
        .await,
        "the live session ignored a real input loss: {:?}",
        primary.state().read().last_error
    );
    assert!(
        wait_for(
            || has_release_all(&secondary_mock.injected()),
            Duration::from_secs(3)
        )
        .await,
        "the loss did not reach the peer as ReleaseAll: {:?}",
        secondary_mock.injected()
    );

    secondary.stop().await;
    primary.stop().await;
}
