//! Session liveness: a live peer must survive a slow or briefly stalled
//! session task, and a peer that went silent must still be detected.
#![allow(clippy::field_reassign_with_default)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tandem_core::clipboard::ClipboardSnapshot;
use tandem_core::config::{Config, Role};
use tandem_core::geometry::{DisplayInfo, Edge, Point, Rect};
use tandem_core::paths::Paths;
use tandem_platform::{MockPlatform, Platform, PlatformEvent};
use tandem_proto::input::InputEvent;
use tokio::sync::mpsc::Receiver;

/// Mock backend with one injectable stall on the session task.
///
/// `take_input_lost` is called from the session tick, so sleeping there is
/// exactly what a slow blocking Win32 call used to do: the session loop is not
/// polled for that long, its socket reader stops and no frame is processed.
/// The daemon must not count such a stall as several missed heartbeats.
struct SlowPlatform {
    inner: MockPlatform,
    /// Sleep once, on the next `take_input_lost` call.
    stall: Mutex<Option<Duration>>,
    /// Set when the injected stall started.
    stalled: AtomicBool,
    /// True while the injected sleep is still running.
    sleeping: AtomicBool,
}

impl SlowPlatform {
    fn new() -> Self {
        Self {
            inner: MockPlatform::new(),
            stall: Mutex::new(None),
            stalled: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
        }
    }

    fn stall_once(&self, delay: Duration) {
        *self.stall.lock() = Some(delay);
    }

    fn was_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }

    fn is_sleeping(&self) -> bool {
        self.sleeping.load(Ordering::SeqCst)
    }
}

impl Platform for SlowPlatform {
    fn name(&self) -> &'static str {
        "slow-mock"
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.inner.displays()
    }

    fn virtual_bounds(&self) -> Rect {
        self.inner.virtual_bounds()
    }

    fn cursor_position(&self) -> Point {
        self.inner.cursor_position()
    }

    fn warp_cursor(&self, point: Point) -> tandem_platform::Result<()> {
        self.inner.warp_cursor(point)
    }

    fn set_cursor_hidden(&self, hidden: bool) -> tandem_platform::Result<()> {
        self.inner.set_cursor_hidden(hidden)
    }

    fn clip_cursor(&self, rect: Option<Rect>) -> tandem_platform::Result<()> {
        self.inner.clip_cursor(rect)
    }

    fn set_drag_edge(&self, edge: Edge) -> tandem_platform::Result<()> {
        self.inner.set_drag_edge(edge)
    }

    fn clear_drag_edge(&self) -> tandem_platform::Result<()> {
        self.inner.clear_drag_edge()
    }

    fn edge_bounds(&self, edge: Edge) -> Rect {
        self.inner.edge_bounds(edge)
    }

    fn set_suppressed(&self, suppressed: bool) {
        self.inner.set_suppressed(suppressed);
    }

    fn inject(&self, events: &[InputEvent]) -> tandem_platform::Result<()> {
        self.inner.inject(events)
    }

    fn release_all(&self) -> tandem_platform::Result<()> {
        self.inner.release_all()
    }

    fn read_clipboard(&self) -> Option<ClipboardSnapshot> {
        self.inner.read_clipboard()
    }

    fn write_clipboard(&self, snapshot: &ClipboardSnapshot) -> tandem_platform::Result<()> {
        self.inner.write_clipboard(snapshot)
    }

    fn take_events(&self) -> Option<Receiver<PlatformEvent>> {
        self.inner.take_events()
    }

    fn latest_cursor(&self) -> Option<Point> {
        self.inner.latest_cursor()
    }

    fn primary_button_down(&self) -> bool {
        self.inner.primary_button_down()
    }

    fn take_input_lost(&self) -> bool {
        if let Some(delay) = self.stall.lock().take() {
            self.stalled.store(true, Ordering::SeqCst);
            self.sleeping.store(true, Ordering::SeqCst);
            std::thread::sleep(delay);
            self.sleeping.store(false, Ordering::SeqCst);
        }
        self.inner.take_input_lost()
    }
}

fn primary_config(heartbeat_ms: u64, dead_after_ms: u64) -> Config {
    let mut config = Config::default();
    config.device_name = "PRIMARY-HEARTBEAT".to_string();
    config.role = Role::Primary;
    config.network.bind = "127.0.0.1".to_string();
    config.network.port = 0;
    config.network.heartbeat_ms = heartbeat_ms;
    config.network.dead_after_ms = dead_after_ms;
    config.control.port = 0;
    config.discovery.enabled = false;
    config.security.allow_pairing = true;
    config
}

fn secondary_config(heartbeat_ms: u64, dead_after_ms: u64) -> Config {
    let mut config = Config::default();
    config.device_name = "SECONDARY-HEARTBEAT".to_string();
    config.role = Role::Secondary;
    config.network.heartbeat_ms = heartbeat_ms;
    config.network.dead_after_ms = dead_after_ms;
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

/// Start both daemons and wait until an authenticated session is running.
async fn connected_pair(
    primary_cfg: Config,
    secondary_cfg: Config,
    primary_platform: Arc<dyn Platform>,
    secondary_platform: Arc<dyn Platform>,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tandem_daemon::Daemon,
    tandem_daemon::Daemon,
) {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    // The session rereads this file during the layout exchange, so it must
    // carry the same heartbeat values. Only the file needs a concrete port;
    // the listener itself binds an ephemeral one.
    let mut saved = primary_cfg.clone();
    saved.network.port = 25_002;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved).expect("serialize primary config"),
    )
    .expect("write primary config");

    let primary = tandem_daemon::start_primary(
        primary_cfg,
        primary_paths.clone(),
        primary_platform,
        primary_paths.config_file(),
    )
    .await
    .expect("primary starts");
    let code = primary.pairing_code().expect("pairing code");

    let mut secondary_cfg = secondary_cfg;
    secondary_cfg.client.host = "127.0.0.1".to_string();
    secondary_cfg.client.port = primary.listen_port();
    let secondary = tandem_daemon::start_secondary(
        secondary_cfg,
        secondary_paths.clone(),
        secondary_platform,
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
        "secondary did not connect; last error: {:?}",
        primary.state().read().last_error
    );
    // The code exchange reconnects with the issued token: give the token
    // session a moment to settle before the test asserts on its health.
    tokio::time::sleep(Duration::from_millis(300)).await;
    (primary_dir, secondary_dir, primary, secondary)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_session_keeps_the_heartbeat_for_seconds() {
    // 100 ms heartbeat / 300 ms dead timeout: three missed pings kill a peer,
    // so a healthy idle link must tick far inside that budget for 3 s.
    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());
    let (_primary_dir, _secondary_dir, primary, secondary) = connected_pair(
        primary_config(100, 300),
        secondary_config(100, 300),
        primary_mock.clone(),
        secondary_mock.clone(),
    )
    .await;

    tokio::time::sleep(Duration::from_secs(3)).await;

    {
        let state = primary.state();
        let state = state.read();
        assert!(
            state.peer.is_some(),
            "primary lost an idle session: {:?}",
            state.last_error
        );
        assert!(
            state.last_error.is_none(),
            "idle session raised an error: {:?}",
            state.last_error
        );
    }
    {
        let state = secondary.state();
        let state = state.read();
        assert!(
            state.peer.is_some(),
            "secondary lost an idle session: {:?}",
            state.last_error
        );
        assert!(
            state.last_error.is_none(),
            "idle session raised an error: {:?}",
            state.last_error
        );
    }

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_six_second_processing_stall_keeps_the_session() {
    // The stalled side uses the production defaults (2 s heartbeat, 6 s dead
    // timeout), so 6.5 s without a tick used to read as a dead peer. The peer
    // is configured tolerant on purpose: only the stalled side's verdict is
    // under test here, and a peer one second away from its own timeout would
    // legitimately end the link first.
    let primary_mock = Arc::new(SlowPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());
    let (_primary_dir, _secondary_dir, primary, secondary) = connected_pair(
        primary_config(2_000, 6_000),
        secondary_config(2_000, 30_000),
        primary_mock.clone(),
        secondary_mock.clone(),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(500)).await;
    primary_mock.stall_once(Duration::from_millis(6_500));
    assert!(
        wait_for(|| primary_mock.was_stalled(), Duration::from_secs(2)).await,
        "the injected stall was never reached"
    );

    // The stall outlives `dead_after`: the first tick after it must forgive the
    // gap instead of bailing with "peer heartbeat timeout".
    tokio::time::sleep(Duration::from_millis(7_000)).await;
    {
        let state = primary.state();
        let state = state.read();
        assert!(
            state.peer.is_some(),
            "a 6.5 s stall killed a live session: {:?}",
            state.last_error
        );
        assert!(
            state.last_error.is_none(),
            "a processing stall was reported as an error: {:?}",
            state.last_error
        );
    }

    // Pongs resume; the session must keep running.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        primary.state().read().peer.is_some(),
        "the session did not survive after the stall"
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_ends_the_session_after_the_dead_timeout() {
    // The primary detects the silence (100 ms ping, 300 ms dead timeout); the
    // secondary is tolerant so it cannot end the session from its own side.
    // Stalling the secondary makes it completely silent: no pongs, no frames.
    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(SlowPlatform::new());
    let (_primary_dir, _secondary_dir, primary, secondary) = connected_pair(
        primary_config(100, 300),
        secondary_config(2_000, 30_000),
        primary_mock.clone(),
        secondary_mock.clone(),
    )
    .await;

    secondary_mock.stall_once(Duration::from_millis(7_000));
    assert!(
        wait_for(|| secondary_mock.was_stalled(), Duration::from_secs(2)).await,
        "the injected stall was never reached"
    );

    // Not before `dead_after`: 150 ms of silence must not be a verdict.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        primary.state().read().peer.is_some(),
        "a peer was declared dead before dead_after elapsed"
    );

    // ...but the silence is detected rather than waited on forever.
    assert!(
        wait_for(
            || primary.state().read().peer.is_none(),
            Duration::from_secs(5)
        )
        .await,
        "a fully silent peer was never detected: {:?}",
        primary.state().read().last_error
    );
    {
        let state = primary.state();
        let state = state.read();
        let error = state.last_error.clone().unwrap_or_default();
        assert!(
            error.contains("heartbeat"),
            "the session ended for the wrong reason: {error:?}"
        );
    }

    // Let the injected sleep finish so shutdown does not wait for it.
    let _ = wait_for(|| !secondary_mock.is_sleeping(), Duration::from_secs(8)).await;
    secondary.stop().await;
    primary.stop().await;
}
