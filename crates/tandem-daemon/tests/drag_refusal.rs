//! Regression tests for REPAIR-PLAN 3.1: a refused drag must release the
//! cursor.
//!
//! The Windows drop zone answers `DROPEFFECT_COPY` and clips the pointer to a
//! narrow strip *before* the daemon sees `DragEntered`. When the daemon then
//! refused the drag (files disabled, no transfer slot, wrong edge, unreadable
//! files, or the receiving side saying no) it used to just `return Ok(())` and
//! the cursor stayed trapped in that strip with the button logically held.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::config::{Config, Role};
use tandem_core::geometry::Edge;
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, PlatformEvent};

fn primary_config() -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-DRAG".to_string();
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
    config.device_name = "SECONDARY-DRAG".to_string();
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
struct Testbed {
    primary: tandem_daemon::Daemon,
    secondary: tandem_daemon::Daemon,
    primary_mock: Arc<MockPlatform>,
    secondary_mock: Arc<MockPlatform>,
    dir: tempfile::TempDir,
    _other: tempfile::TempDir,
}

async fn start_pair(primary_cfg: Config, secondary_cfg: Config) -> Testbed {
    let dir = tempfile::tempdir().expect("primary temp dir");
    let other = tempfile::tempdir().expect("secondary temp dir");
    let primary_paths = Paths::with_root(dir.path()).expect("primary paths");
    let secondary_paths = Paths::with_root(other.path()).expect("secondary paths");

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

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

    let mut secondary_cfg = secondary_cfg;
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
        dir,
        _other: other,
    }
}

/// A real file to drag; `collect_files` must succeed for the bridged case.
fn dragged_file(bed: &Testbed) -> std::path::PathBuf {
    let path = bed.dir.path().join("dragged.txt");
    std::fs::write(&path, b"dragged payload").expect("write dragged file");
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drag_is_refused_and_the_cursor_released_when_files_are_disabled() {
    let mut primary_cfg = primary_config();
    primary_cfg.files.enabled = false;
    let bed = start_pair(primary_cfg, secondary_config()).await;
    let path = dragged_file(&bed);

    bed.primary_mock.push_event(PlatformEvent::DragEntered {
        paths: vec![path],
        edge: Edge::Right,
    });

    assert!(
        wait_for(
            || bed.primary_mock.drag_cancels() >= 1,
            Duration::from_secs(3)
        )
        .await,
        "a refused drag was not cancelled on the platform: the cursor stays clipped"
    );
    // Local input must never be suppressed or clipped for a drag that was not
    // accepted, and the pointer must not be captured either.
    assert!(!bed.primary_mock.suppressed(), "input stayed suppressed");
    assert!(
        bed.primary_mock.clip_rect().is_none(),
        "cursor stayed clipped: {:?}",
        bed.primary_mock.clip_rect()
    );
    assert!(
        !bed.primary.state().read().captured,
        "a refused drag captured the pointer"
    );
    assert!(
        bed.primary.state().read().drag.is_none(),
        "a refused drag left a drag card behind"
    );
    assert_eq!(bed.primary_mock.drag_edge(), None);
    // The peer must not see a ghost of a drag that never started.
    assert_eq!(bed.secondary_mock.drop_overlay(), None);

    bed.secondary.stop().await;
    bed.primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drag_on_the_wrong_edge_is_refused_and_released() {
    let bed = start_pair(primary_config(), secondary_config()).await;
    let path = dragged_file(&bed);

    // The configured side is `Right`; a drag on any other edge cannot be
    // bridged, so it has to be cancelled instead of clipped.
    bed.primary_mock.push_event(PlatformEvent::DragEntered {
        paths: vec![path],
        edge: Edge::Left,
    });
    assert!(
        wait_for(
            || bed.primary_mock.drag_cancels() >= 1,
            Duration::from_secs(3)
        )
        .await,
        "a drag on the wrong edge was not cancelled"
    );
    assert!(bed.primary.state().read().drag.is_none());
    assert!(bed.primary_mock.clip_rect().is_none());

    bed.secondary.stop().await;
    bed.primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_accepted_drag_is_not_cancelled() {
    let bed = start_pair(primary_config(), secondary_config()).await;
    let path = dragged_file(&bed);

    bed.primary_mock.push_event(PlatformEvent::DragEntered {
        paths: vec![path],
        edge: Edge::Right,
    });
    assert!(
        wait_for(
            || bed.secondary_mock.drop_overlay().is_some(),
            Duration::from_secs(5)
        )
        .await,
        "the drop overlay did not appear on the peer"
    );
    assert_eq!(
        bed.primary_mock.drag_cancels(),
        0,
        "an accepted drag must not be cancelled"
    );
    assert!(
        bed.primary.state().read().drag.is_some(),
        "the drag card is missing"
    );

    // A normal end still cleans up and must not turn into a cancel.
    bed.primary_mock
        .push_event(PlatformEvent::DragEnded { dropped: false });
    assert!(
        wait_for(
            || bed.secondary_mock.drop_overlay().is_none(),
            Duration::from_secs(3)
        )
        .await,
        "the overlay stayed after the drag ended"
    );
    assert_eq!(bed.primary_mock.drag_cancels(), 0);
    assert!(bed.primary.state().read().drag.is_none());

    bed.secondary.stop().await;
    bed.primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_receiving_side_can_refuse_and_the_primary_releases_the_cursor() {
    // The primary may bridge; the secondary refuses because it does not accept
    // files. The refusal has to travel back, otherwise only the primary's own
    // copy of the drag is cancelled and the platform drag stays clipped.
    let mut secondary_cfg = secondary_config();
    secondary_cfg.files.enabled = false;
    let bed = start_pair(primary_config(), secondary_cfg).await;
    let path = dragged_file(&bed);

    bed.primary_mock.push_event(PlatformEvent::DragEntered {
        paths: vec![path],
        edge: Edge::Right,
    });

    assert!(
        wait_for(
            || bed.primary_mock.drag_cancels() >= 1,
            Duration::from_secs(5)
        )
        .await,
        "the primary kept its platform drag after the peer refused it"
    );
    assert!(
        wait_for(
            || bed.primary.state().read().drag.is_none(),
            Duration::from_secs(3)
        )
        .await,
        "the refused drag stayed on the primary's card"
    );
    assert_eq!(bed.secondary_mock.drop_overlay(), None);
    assert!(bed.secondary_mock.drag_cancels() >= 1);
    assert!(bed.primary_mock.clip_rect().is_none());

    bed.secondary.stop().await;
    bed.primary.stop().await;
}
