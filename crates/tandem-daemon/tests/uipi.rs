//! Regression test for REPAIR-PLAN 3.2: a UIPI boundary must not look like a
//! broken session.
//!
//! When the focused window is elevated (or the secure desktop is up) `SendInput`
//! is refused with `PlatformError::Blocked`. The old code answered every such
//! event with a full `ReleaseAll` (dropping keys the user still held in a normal
//! window) and repainted `last_error` per sample. The event must be dropped
//! quietly, reported once per transition into the blocked state, and delivery
//! must resume as soon as the OS accepts input again.
#![allow(clippy::field_reassign_with_default)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, Platform};
use tandem_proto::input::InputEvent;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// The exact operator-facing text; it must not change per event.
const BLOCKED_ERROR: &str = "ввод не доходит: активное окно запущено с повышенными правами";

/// Counts WARN events so the test can prove a blocked injection is not
/// re-reported for every sample.
#[derive(Clone, Default)]
struct WarnCounter(Arc<AtomicUsize>);

impl Subscriber for WarnCounter {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() == Level::WARN {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-UIPI".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config.input.mouse_batch_ms = 4;
    config
}

fn secondary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "SECONDARY-UIPI".to_string();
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

fn count_release_all(events: &[InputEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, InputEvent::ReleaseAll))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_injection_does_not_release_or_spam() {
    // Only this test installs a subscriber, so the global slot is free.
    let warns = WarnCounter::default();
    tracing::subscriber::set_global_default(warns.clone()).expect("install the warn counter");

    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary = tandem_daemon::start_primary(
        primary_config(),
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
            Duration::from_secs(10)
        )
        .await,
        "secondary did not connect"
    );
    // Let the start-of-session `ReleaseAll` resync arrive before measuring.
    tokio::time::sleep(Duration::from_millis(300)).await;

    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "primary did not capture"
    );
    assert!(
        wait_for(|| secondary.state().read().captured, Duration::from_secs(3)).await,
        "secondary did not enter remote mode"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    secondary_mock.clear_recordings();
    let cursor_before = secondary_mock.cursor_position();

    // The focused window on the secondary is elevated from now on.
    secondary_mock.set_inject_blocked(true);
    let baseline_warns = warns.0.load(Ordering::SeqCst);

    for index in 0..20u16 {
        primary_mock.push_key(0x1E + index % 4, false, index % 2 == 0);
        primary_mock.push_delta(3, 2);
        if index % 5 == 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    assert!(
        wait_for(
            || secondary.state().read().last_error.as_deref() == Some(BLOCKED_ERROR),
            Duration::from_secs(3)
        )
        .await,
        "the UIPI reason never reached the app: {:?}",
        secondary.state().read().last_error
    );
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Nothing was delivered, so nothing may be released: `ReleaseAll` here
    // would drop the keys the user holds in a *normal* window.
    let injected = secondary_mock.injected();
    assert_eq!(
        count_release_all(&injected),
        0,
        "a blocked injection released the user's keys: {injected:?}"
    );
    assert!(
        !injected
            .iter()
            .any(|event| matches!(event, InputEvent::Key { .. } | InputEvent::MouseAbs { .. })),
        "a blocked event was recorded as delivered: {injected:?}"
    );
    assert_eq!(
        secondary_mock.cursor_position(),
        cursor_before,
        "a blocked pointer sample moved the cursor"
    );

    // One notice, not one per event (the burst spans roughly 200 ms).
    let notices = warns.0.load(Ordering::SeqCst) - baseline_warns;
    assert!(
        (1..=2).contains(&notices),
        "a blocked injection was reported {notices} times in 200 ms"
    );
    assert_eq!(
        secondary.state().read().last_error.as_deref(),
        Some(BLOCKED_ERROR),
        "the error text changed between blocked events"
    );

    // The session itself is healthy: the peer is still connected.
    assert!(secondary.state().read().peer.is_some());
    assert!(primary.state().read().peer.is_some());

    // Lowering the boundary restores delivery without a reconnect.
    secondary_mock.set_inject_blocked(false);
    primary_mock.push_key(0x1E, false, false);
    assert!(
        wait_for(
            || secondary_mock.injected().iter().any(|event| matches!(
                event,
                InputEvent::Key {
                    scancode: 0x1E,
                    up: false,
                    ..
                }
            )),
            Duration::from_secs(3)
        )
        .await,
        "input did not resume after the OS accepted it again"
    );
    primary_mock.push_delta(40, 0);
    assert!(
        wait_for(
            || secondary_mock.cursor_position().x > cursor_before.x,
            Duration::from_secs(3)
        )
        .await,
        "the pointer did not move after the boundary was lifted"
    );

    // Crossing into the boundary again is a new transition: exactly one fresh
    // notice, still not one per sample.
    let before_second = warns.0.load(Ordering::SeqCst);
    secondary_mock.set_inject_blocked(true);
    for index in 0..10u16 {
        primary_mock.push_key(0x1E + index % 4, false, index % 2 == 0);
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let second = warns.0.load(Ordering::SeqCst) - before_second;
    assert!(
        (1..=2).contains(&second),
        "a second blocked transition was reported {second} times"
    );

    secondary.stop().await;
    primary.stop().await;
}
