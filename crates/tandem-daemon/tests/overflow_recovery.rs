//! Regression tests for REPAIR-PLAN 3.3 and 3.4: a capture must always be
//! recoverable.
//!
//! 1. A lost key/button event (the hook queue overflowed) used to leave the
//!    daemon's `held_buttons` set non-empty forever, and `start_capture` refuses
//!    to cross while any button is "held": the edge silently stopped working.
//! 2. A release by the hotkey was followed by a 300 ms cooldown, after which the
//!    first pixel of jitter on the edge captured again. The pointer now has to
//!    leave the band, and the configured hotkey (not a hardcoded ScrollLock)
//!    decides which key releases the screen.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, PlatformEvent};
use tandem_proto::input::{InputEvent, MouseButton};

/// ScrollLock (set 1), the default hotkey.
const SCANCODE_SCROLL_LOCK: u16 = 0x46;
/// Pause: `E1 45`, not extended. NumLock is `E0 45`.
const SCANCODE_PAUSE: u16 = 0x45;

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-RECOVERY".to_string();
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
    config.device_name = "SECONDARY-RECOVERY".to_string();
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

struct Testbed {
    primary: tandem_daemon::Daemon,
    secondary: tandem_daemon::Daemon,
    primary_mock: Arc<MockPlatform>,
    secondary_mock: Arc<MockPlatform>,
    _dir: tempfile::TempDir,
    _other: tempfile::TempDir,
}

async fn start_pair(mut secondary_cfg: Config) -> Testbed {
    let dir = tempfile::tempdir().expect("primary temp dir");
    let other = tempfile::tempdir().expect("secondary temp dir");
    let primary_paths = Paths::with_root(dir.path()).expect("primary paths");
    let secondary_paths = Paths::with_root(other.path()).expect("secondary paths");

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

    Testbed {
        primary,
        secondary,
        primary_mock,
        secondary_mock,
        _dir: dir,
        _other: other,
    }
}

/// Cross the right edge and wait until both sides agree the peer drives.
async fn capture(bed: &Testbed) {
    bed.primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(
            || bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "primary did not capture: {:?}",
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
}

/// Leave the handoff band far enough for another capture.
fn move_away(bed: &Testbed) {
    bed.primary_mock.push_local_mouse(1700, 540);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overflow_clears_held_buttons_and_the_edge_captures_again() {
    let bed = start_pair(secondary_config()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    bed.secondary_mock.clear_recordings();

    // A press arrives, its release is dropped by the full hook queue. The
    // daemon used to believe the button was still held and refused to cross
    // forever.
    bed.primary_mock.push_event(PlatformEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
        injected: false,
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Sanity: while the daemon believes the button is held, crossing is
    // refused on purpose (a drag must not switch screens).
    bed.primary_mock.push_local_mouse(1919, 540);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !bed.primary.state().read().captured,
        "capture started in the middle of a drag"
    );

    // The queue overflowed: the release is gone, so the local set has to be
    // forgotten and the peer told to release everything.
    bed.primary_mock.push_input_lost();
    assert!(
        wait_for(
            || bed
                .primary
                .state()
                .read()
                .last_error
                .as_deref()
                .map(|error| error.contains("overflow"))
                .unwrap_or(false),
            Duration::from_secs(3)
        )
        .await,
        "the overflow was not reported: {:?}",
        bed.primary.state().read().last_error
    );
    assert!(
        wait_for(
            || count_release_all(&bed.secondary_mock.injected()) >= 1,
            Duration::from_secs(3)
        )
        .await,
        "the overflow did not reach the peer as ReleaseAll"
    );

    // With the stale "held" state cleared, the edge works again.
    move_away(&bed);
    tokio::time::sleep(Duration::from_millis(50)).await;
    bed.primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(
            || bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "the edge stayed dead after an overflow: held_buttons was not cleared"
    );

    bed.secondary.stop().await;
    bed.primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hotkey_release_needs_a_real_move_away_and_is_not_forwarded() {
    // The secondary uses a non-default hotkey: ScrollLock must stop acting as
    // the escape hatch there, which also proves the config is honoured.
    let mut secondary_cfg = secondary_config();
    secondary_cfg.input.hotkey = "Pause".to_string();
    let bed = start_pair(secondary_cfg).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    capture(&bed).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    bed.secondary_mock.clear_recordings();
    let releases = count_release_all(&bed.secondary_mock.injected());

    // One press releases the screen exactly once.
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
    assert!(!bed.primary_mock.suppressed(), "input stayed suppressed");
    assert!(
        bed.primary_mock.clip_rect().is_none(),
        "cursor stayed clipped"
    );
    // The peer sees the primary's `ReleaseAll` and then its own local release
    // when it leaves remote mode: two records for one release, never more.
    let after_press = releases + 2;
    assert_eq!(
        count_release_all(&bed.secondary_mock.injected()),
        after_press,
        "one press must release exactly once"
    );

    // The paired key-up must not reach the peer.
    bed.primary_mock.push_key(SCANCODE_SCROLL_LOCK, false, true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !bed.secondary_mock.injected().iter().any(|event| matches!(
            event,
            InputEvent::Key {
                scancode: SCANCODE_SCROLL_LOCK,
                ..
            }
        )),
        "the hotkey reached the peer"
    );

    // The old code re-armed after `CAPTURE_COOLDOWN` and captured on the first
    // pixel of jitter. Now the pointer has to leave the band first.
    bed.primary_mock.push_local_mouse(1919, 541);
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        !bed.primary.state().read().captured,
        "a 1 px tremor on the edge captured again after the hotkey"
    );

    // A second press while nothing is captured is a no-op: no release, no
    // capture, and the key never reaches the peer.
    bed.primary_mock
        .push_key(SCANCODE_SCROLL_LOCK, false, false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !bed.primary.state().read().captured,
        "a second press captured"
    );
    assert_eq!(
        count_release_all(&bed.secondary_mock.injected()),
        after_press,
        "a second press sent another ReleaseAll"
    );
    bed.primary_mock.push_key(SCANCODE_SCROLL_LOCK, false, true);

    // A deliberate move away and back restores the handoff.
    move_away(&bed);
    tokio::time::sleep(Duration::from_millis(60)).await;
    bed.primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(
            || bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "the edge did not work again after moving away"
    );

    // The secondary is configured for `Pause`: ScrollLock is just a key there
    // and must not release anything.
    bed.secondary_mock
        .push_key(SCANCODE_SCROLL_LOCK, false, false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        bed.secondary.state().read().captured,
        "ScrollLock still released the capture although the hotkey is Pause"
    );
    bed.secondary_mock.push_key(SCANCODE_PAUSE, false, false);
    assert!(
        wait_for(
            || !bed.secondary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "the configured Pause hotkey did not release the remote screen"
    );
    assert!(
        wait_for(
            || !bed.primary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "the primary kept the capture after the secondary released it"
    );

    bed.secondary.stop().await;
    bed.primary.stop().await;
}
