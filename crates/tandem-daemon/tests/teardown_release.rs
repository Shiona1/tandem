//! Regression tests for REPAIR-PLAN 8.1.3 / Q2: input captured when a peer
//! disappears must never stay captured.
//!
//! Two failure modes are covered:
//!
//! 1. The peer stops (socket EOF) while the user holds Ctrl and the left mouse
//!    button on the remote screen. The primary must clear `peer`/`captured`,
//!    restore suppression, cursor visibility and the clip rectangle, and the
//!    secondary must release everything it injected locally.
//! 2. The ScrollLock escape hatch must be idempotent: one press releases the
//!    capture once, and the matching key-up plus a second press are not
//!    forwarded to a peer that no longer has control.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, PlatformEvent};
use tandem_proto::input::{InputEvent, MouseButton};

/// Scan code of ScrollLock (set 1).
const SCANCODE_SCROLL_LOCK: u16 = 0x46;
/// Scan code of the left Ctrl key (set 1).
const SCANCODE_LEFT_CTRL: u16 = 0x1D;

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

/// A paired primary/secondary pair on the mock platform.
///
/// Both daemons listen on ephemeral ports, so the test never depends on a
/// fixed port being free. The `TempDir` fields keep each side's data directory
/// alive for as long as the daemons run.
struct Testbed {
    primary: tandem_daemon::Daemon,
    secondary: tandem_daemon::Daemon,
    primary_mock: Arc<MockPlatform>,
    secondary_mock: Arc<MockPlatform>,
    _primary_dir: tempfile::TempDir,
    _secondary_dir: tempfile::TempDir,
}

async fn start_pair() -> Testbed {
    let primary_dir = tempfile::tempdir().expect("primary temp dir");
    let secondary_dir = tempfile::tempdir().expect("secondary temp dir");
    let primary_paths = Paths::with_root(primary_dir.path()).expect("primary paths");
    let secondary_paths = Paths::with_root(secondary_dir.path()).expect("secondary paths");

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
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

    Testbed {
        primary,
        secondary,
        primary_mock,
        secondary_mock,
        _primary_dir: primary_dir,
        _secondary_dir: secondary_dir,
    }
}

/// Cross the right edge while Ctrl is held, i.e. the state the plan calls
/// "capture with a modifier pressed".
async fn capture_with_ctrl(bed: &Testbed) {
    bed.primary_mock.push_key(SCANCODE_LEFT_CTRL, false, false);
    bed.primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(
            || bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "primary did not capture: status={:?}",
        bed.primary.state().read().status
    );
    assert!(
        wait_for(
            || bed.secondary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "secondary did not enter remote mode"
    );
    // The modifier must have been synchronised, otherwise the release test
    // would pass on a session that never held anything.
    assert!(
        bed.secondary_mock.injected().iter().any(|event| matches!(
            event,
            InputEvent::Key {
                scancode: SCANCODE_LEFT_CTRL,
                up: false,
                ..
            }
        )),
        "Ctrl was not synchronised to the peer at capture"
    );
}

fn count_release_all(mock: &MockPlatform) -> usize {
    mock.injected()
        .iter()
        .filter(|event| matches!(event, InputEvent::ReleaseAll))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_disconnect_mid_drag_releases_everything() {
    let bed = start_pair().await;
    capture_with_ctrl(&bed).await;

    // Drag state: the left button is pressed while the remote screen has the
    // pointer. It must reach the peer (otherwise the test proves nothing about
    // releasing a held button).
    bed.primary_mock.push_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
        injected: false,
    });
    assert!(
        wait_for(
            || bed.secondary_mock.injected().iter().any(|event| matches!(
                event,
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true
                }
            )),
            Duration::from_secs(3)
        )
        .await,
        "the held left button never reached the peer"
    );

    assert!(bed.primary_mock.suppressed(), "sanity: input is suppressed");
    assert!(bed.primary_mock.hidden(), "sanity: cursor is hidden");
    assert!(
        bed.primary_mock.clip_rect().is_some(),
        "sanity: cursor is clipped"
    );

    let releases_before = count_release_all(&bed.secondary_mock);

    // The peer disappears without a Bye: stop closes the socket under the
    // session, exactly like a crash or a pulled cable.
    bed.secondary.stop().await;

    assert!(
        wait_for(
            || {
                let state = bed.primary.state();
                let state = state.read();
                state.peer.is_none() && !state.captured
            },
            Duration::from_secs(8)
        )
        .await,
        "primary kept the session state after the peer left: peer={:?} captured={}",
        bed.primary.state().read().peer.is_some(),
        bed.primary.state().read().captured
    );

    // Local input must be usable immediately, not after another event.
    assert!(
        !bed.primary_mock.suppressed(),
        "local input stayed suppressed"
    );
    assert!(!bed.primary_mock.hidden(), "the local cursor stayed hidden");
    assert!(
        bed.primary_mock.clip_rect().is_none(),
        "the cursor stayed clipped to the edge: {:?}",
        bed.primary_mock.clip_rect()
    );

    // Nothing may flip back on: a stale teardown that runs late must not
    // re-capture or re-hide the cursor.
    for _ in 0..20 {
        {
            let state = bed.primary.state();
            let state = state.read();
            assert!(!state.captured, "capture came back after teardown");
            assert!(state.peer.is_none(), "peer came back after teardown");
        }
        assert!(!bed.primary_mock.suppressed());
        assert!(!bed.primary_mock.hidden());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The secondary must drop the keys and buttons it injected locally; a dead
    // primary must never leave a modifier held on the remote desktop.
    assert!(
        wait_for(
            || count_release_all(&bed.secondary_mock) > releases_before,
            Duration::from_secs(3)
        )
        .await,
        "the secondary did not release injected input on teardown"
    );

    bed.primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_lock_release_is_idempotent() {
    let bed = start_pair().await;
    capture_with_ctrl(&bed).await;

    let releases_before = count_release_all(&bed.secondary_mock);

    // One press of the escape hatch ends the capture.
    bed.primary_mock
        .push_key(SCANCODE_SCROLL_LOCK, false, false);
    assert!(
        wait_for(
            || !bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "ScrollLock did not release the capture"
    );
    assert!(
        wait_for(
            || !bed.secondary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "the secondary stayed in remote mode after ScrollLock"
    );
    assert!(
        wait_for(
            || count_release_all(&bed.secondary_mock) > releases_before,
            Duration::from_secs(3)
        )
        .await,
        "the peer was not told to release the held Ctrl"
    );
    assert!(!bed.primary_mock.suppressed(), "input stayed suppressed");
    assert!(!bed.primary_mock.hidden(), "the cursor stayed hidden");
    assert!(
        bed.primary_mock.clip_rect().is_none(),
        "the cursor stayed clipped"
    );

    // Let the release settle before measuring the idle baseline: the peer
    // processes ReleaseAll and CaptureState as separate events.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let releases = count_release_all(&bed.secondary_mock);
    let injected = bed.secondary_mock.injected().len();

    // The key-up that always follows the press, twice: neither may be
    // forwarded, because nothing is captured any more.
    bed.primary_mock.push_key(SCANCODE_SCROLL_LOCK, false, true);
    bed.primary_mock.push_key(SCANCODE_SCROLL_LOCK, false, true);
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        count_release_all(&bed.secondary_mock),
        releases,
        "the key-up sent another ReleaseAll to the peer"
    );
    assert_eq!(
        bed.secondary_mock.injected().len(),
        injected,
        "idle key-up events were forwarded to the peer: {:?}",
        &bed.secondary_mock.injected()[injected..]
    );

    // A second press while nothing is captured is a no-op: no new release, no
    // capture, and the key never reaches the peer.
    bed.primary_mock
        .push_key(SCANCODE_SCROLL_LOCK, false, false);
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        !bed.primary.state().read().captured,
        "a second press re-captured"
    );
    assert_eq!(
        count_release_all(&bed.secondary_mock),
        releases,
        "a second press sent another ReleaseAll"
    );
    assert_eq!(
        bed.secondary_mock.injected().len(),
        injected,
        "a second press was forwarded to the peer"
    );
    assert!(
        !bed.secondary_mock.injected().iter().any(|event| matches!(
            event,
            InputEvent::Key {
                scancode: SCANCODE_SCROLL_LOCK,
                ..
            }
        )),
        "ScrollLock itself must never be forwarded to the peer"
    );

    bed.secondary.stop().await;
    bed.primary.stop().await;
}
