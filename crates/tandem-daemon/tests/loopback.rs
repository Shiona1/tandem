//! Tests.
#![allow(clippy::field_reassign_with_default)]

//! End-to-end test on the mock platform: pairing, handoff, clipboard, files.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_core::clipboard::{ClipboardKind, ClipboardSnapshot};
use tandem_core::config::{Config, Role};
use tandem_core::geometry::{Edge, Rect};
use tandem_core::paths::Paths;
use tandem_platform::{display, MockPlatform, Platform, PlatformEvent};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_handoff_clipboard_and_file() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_999;
    std::fs::write(
        primary_paths.config_file(),
        toml::to_string(&saved_cfg).expect("serialize primary config"),
    )
    .expect("write primary config");
    let port = primary_cfg.network.port;
    assert_eq!(port, 0);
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
    assert_eq!(code.len(), 9);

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

    // The client persists credentials after authenticating; the write is
    // detached from the session task, so wait for it instead of racing it.
    assert!(
        wait_for(
            || secondary_paths.client_file().exists(),
            Duration::from_secs(5)
        )
        .await,
        "secondary did not persist the paired credential"
    );

    // Hold Ctrl before crossing. It must be synchronised to the secondary on
    // capture, otherwise the first shortcut would lose its modifier.
    primary_mock.push_key(0x1D, false, false);
    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "primary did not capture"
    );
    assert!(primary_mock.suppressed(), "local input must be suppressed");
    assert!(primary_mock.hidden(), "local cursor must be hidden");
    assert!(primary_mock.clip_rect().is_some(), "cursor must be clipped");

    // The secondary must have entered remote mode at its left edge.
    assert!(
        wait_for(|| secondary.state().read().captured, Duration::from_secs(2)).await,
        "secondary did not enter remote mode"
    );
    assert!(
        secondary_mock
            .warps()
            .iter()
            .any(|point| point.x == 0 && point.y == 540),
        "secondary cursor was not warped to the entry edge: {:?}",
        secondary_mock.warps()
    );
    assert!(
        secondary_mock.injected().iter().any(|event| matches!(
            event,
            tandem_proto::input::InputEvent::Key {
                scancode: 0x1D,
                extended: false,
                up: false
            }
        )),
        "held Ctrl was not synchronised at capture"
    );

    // Relative motion on the primary must move the secondary cursor.
    primary_mock.push_delta(80, 10);
    assert!(
        wait_for(
            || secondary_mock.cursor_position().x > 10,
            Duration::from_secs(2)
        )
        .await,
        "secondary cursor did not move"
    );

    // The peer returns across the near edge (left, next to the primary), but
    // only after moving away from the entry point first.
    secondary_mock.push_event(PlatformEvent::MouseMove {
        x: 120,
        y: secondary_mock.cursor_position().y,
        injected: true,
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    secondary_mock.push_event(PlatformEvent::MouseMove {
        x: 0,
        y: secondary_mock.cursor_position().y,
        injected: true,
    });
    assert!(
        wait_for(|| !primary.state().read().captured, Duration::from_secs(3)).await,
        "capture was not released"
    );
    assert!(
        wait_for(|| !primary_mock.suppressed(), Duration::from_secs(2)).await,
        "local input stayed suppressed"
    );
    assert!(!primary_mock.hidden(), "local cursor stayed hidden");

    // The release must disarm the edge: without moving away, it must not
    // immediately re-capture.
    primary_mock.push_key(0x1D, false, true);
    // Negative assertion: give the session loop room under parallel test load
    // (the suite runs several binaries at once, and the mock has no event
    // acknowledgement to wait for).
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !primary.state().read().captured,
        "cursor re-captured while still on the edge"
    );

    // Dragging must not switch screens. Hold the left button, touch the edge,
    // and verify capture stays off.
    primary_mock.push_event(PlatformEvent::MouseButton {
        button: tandem_proto::input::MouseButton::Left,
        pressed: true,
        injected: false,
    });
    primary_mock.push_local_mouse(1919, 600);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !primary.state().read().captured,
        "capture started in the middle of a drag"
    );
    primary_mock.push_event(PlatformEvent::MouseButton {
        button: tandem_proto::input::MouseButton::Left,
        pressed: false,
        injected: false,
    });
    primary_mock.push_local_mouse(1500, 600);

    // Clipboard: text copied on the primary appears on the secondary.
    primary_mock.push_clipboard(ClipboardSnapshot::text("tandem-e2e"));
    assert!(
        wait_for(
            || secondary_mock
                .read_clipboard()
                .and_then(|s| s.as_text().map(str::to_string))
                .as_deref()
                == Some("tandem-e2e"),
            Duration::from_secs(5)
        )
        .await,
        "clipboard did not synchronise"
    );

    // Copying a file in Explorer: the engine transfers it and sets CF_HDROP
    // on the secondary.
    let copy_file = primary_dir.path().join("copy-me.txt");
    std::fs::write(&copy_file, b"clipboard file").unwrap();
    primary_mock.push_clipboard(ClipboardSnapshot::from_bytes(
        ClipboardKind::Files,
        copy_file.to_string_lossy().as_bytes().to_vec(),
    ));
    assert!(
        wait_for(
            || secondary_mock
                .read_clipboard()
                .and_then(|snapshot| {
                    if snapshot.kind != ClipboardKind::Files {
                        return None;
                    }
                    Some(String::from_utf8_lossy(&snapshot.data).to_string())
                })
                .map(|paths| paths.contains("copy-me.txt"))
                .unwrap_or(false),
            Duration::from_secs(10)
        )
        .await,
        "file clipboard did not arrive"
    );

    // File transfer through the local control API.
    let payload = primary_dir.path().join("payload.txt");
    std::fs::write(&payload, b"hello from tandem").unwrap();
    let response = control(
        primary.control_port(),
        &std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap(),
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(
        response.get("ok").and_then(|v| v.as_bool()),
        Some(true),
        "control send failed: {response}"
    );
    assert!(
        wait_for(
            || find_file(&secondary_paths.transfers_dir(), "payload.txt"),
            Duration::from_secs(10)
        )
        .await,
        "file did not arrive"
    );

    // Drag-and-drop bridge: a file drag entering the configured edge shows the
    // overlay on the secondary, follows the delta and drops the saved files.
    let dragged = primary_dir.path().join("dragged.txt");
    std::fs::write(&dragged, b"dragged payload").unwrap();
    primary_mock.push_event(PlatformEvent::DragEntered {
        paths: vec![dragged.clone()],
        edge: Edge::Right,
    });
    assert!(
        wait_for(
            || secondary_mock.drop_overlay().is_some(),
            Duration::from_secs(5)
        )
        .await,
        "drop overlay did not appear"
    );
    let before = secondary_mock.drop_overlay().unwrap().point;
    primary_mock.push_event(PlatformEvent::DragMoved { dx: 25, dy: 7 });
    assert!(
        wait_for(
            || secondary_mock
                .drop_overlay()
                .map(|overlay| overlay.point != before)
                .unwrap_or(false),
            Duration::from_secs(5)
        )
        .await,
        "drop overlay did not follow the drag"
    );
    primary_mock.push_event(PlatformEvent::DragEnded { dropped: true });
    assert!(
        wait_for(
            || {
                secondary_mock
                    .drops()
                    .iter()
                    .any(|drop| drop.paths.iter().any(|path| path.ends_with("dragged.txt")))
            },
            Duration::from_secs(10)
        )
        .await,
        "dragged file was not dropped on the secondary"
    );
    assert_eq!(secondary_mock.drop_overlay(), None);

    // A live layout change reaches the peer without reconnecting.
    let response = control(
        primary.control_port(),
        &std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap(),
        serde_json::json!({"cmd": "layout", "side": "left"}),
    )
    .await;
    assert_eq!(response["ok"], true, "layout failed: {response}");
    assert!(
        wait_for(
            || secondary.state().read().layout_side == "left",
            Duration::from_secs(5)
        )
        .await,
        "layout change did not reach the secondary"
    );

    secondary.stop().await;
    primary.stop().await;
}

/// The primary monitor is 2560 px wide, with a second 1920 px monitor to its
/// right and a 40 px taskbar at the bottom.
fn two_monitor_primary() -> MockPlatform {
    let platform = MockPlatform::with_displays(vec![
        display(1, Rect::new(0, 0, 2560, 1440), true, 96),
        display(2, Rect::new(2560, 0, 1920, 1080), false, 96),
    ]);
    platform.set_taskbar(40, Edge::Bottom);
    platform
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layout_edge_uses_the_primary_monitor_and_follows_set_layout() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(two_monitor_primary());
    let secondary_mock = Arc::new(MockPlatform::new());

    let mut primary_cfg = primary_config();
    // Bottom handoff: the peer screen is below the primary PC.
    primary_cfg.layout.side = Edge::Bottom;
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_999;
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
    assert!(
        wait_for(
            || primary_mock.drag_edge() == Some(Edge::Bottom),
            Duration::from_secs(3)
        )
        .await,
        "bottom drag edge was not registered: {:?}",
        primary_mock.drag_edge()
    );

    // Flip straight to the physical bottom of the screen. The last 40 px are
    // covered by the taskbar, i.e. outside the visible edge the primary
    // advertises, so this only works when hit-testing also reaches the screen
    // border.
    primary_mock.push_local_mouse(1280, 1439);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "bottom handoff from the taskbar row did not fire"
    );
    assert!(
        wait_for(|| secondary.state().read().captured, Duration::from_secs(3)).await,
        "secondary did not enter remote mode"
    );

    // The entry x is mapped against the primary monitor (2560 px), not the
    // 4480 px virtual desktop: 1280/2559 of 1920 is 959, not 547. This proves
    // the primary sent a non-empty `Layout.edge` and the secondary stored it.
    let entry = secondary_mock
        .warps()
        .into_iter()
        .find(|point| point.y == 0)
        .expect("secondary did not warp to its top edge");
    assert!(
        (940..=980).contains(&entry.x),
        "entry used the wrong edge width: {entry:?}"
    );

    // Live layout change: a fresh Layout must reach the peer and the drag edge
    // must be re-registered for the new side.
    let response = control(
        primary.control_port(),
        &std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap(),
        serde_json::json!({"cmd": "layout", "side": "right"}),
    )
    .await;
    assert_eq!(response["ok"], true, "layout failed: {response}");
    // `SetLayout` ends the active capture asynchronously. Wait for it so the
    // second `wait_for(captured)` below cannot pass on the state left by the
    // bottom phase.
    assert!(
        wait_for(|| !primary.state().read().captured, Duration::from_secs(3)).await,
        "capture stayed active after SetLayout"
    );
    assert!(
        wait_for(
            || !secondary.state().read().captured,
            Duration::from_secs(3)
        )
        .await,
        "secondary stayed in remote mode after SetLayout"
    );
    assert!(
        wait_for(
            || primary_mock.drag_edge() == Some(Edge::Right),
            Duration::from_secs(3)
        )
        .await,
        "drag edge was not re-registered: {:?}",
        primary_mock.drag_edge()
    );
    assert!(
        wait_for(
            || secondary.state().read().layout_side == "right",
            Duration::from_secs(3)
        )
        .await,
        "fresh Layout did not reach the secondary"
    );

    // Capture ends with a 300 ms cooldown; move away to rearm, then cross the
    // outer right edge (y = 700 is inside the second monitor's 1080 px).
    tokio::time::sleep(Duration::from_millis(400)).await;
    primary_mock.push_local_mouse(1000, 700);
    primary_mock.push_local_mouse(4479, 700);
    assert!(
        wait_for(|| primary.state().read().captured, Duration::from_secs(3)).await,
        "right handoff after SetLayout did not fire"
    );
    assert!(
        wait_for(|| secondary.state().read().captured, Duration::from_secs(3)).await,
        "secondary did not re-enter after SetLayout"
    );
    let entry = secondary_mock
        .warps()
        .into_iter()
        .find(|point| point.x == 0)
        .expect("secondary did not warp to its left edge");
    assert!(
        (515..=535).contains(&entry.y),
        "right entry mapped y against the wrong edge: {entry:?}"
    );

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_offer_sends_no_chunks() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_998;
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
    // The receiver participates but refuses every offer.
    secondary_cfg.files.auto_accept = false;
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

    // A sparse 2 GiB file: if the sender ignored FileAccept it would try to
    // stream all of it. It must not send a single chunk.
    let payload = primary_dir.path().join("huge.bin");
    std::fs::File::create(&payload)
        .unwrap()
        .set_len(2 * 1024 * 1024 * 1024)
        .unwrap();
    let response = control(
        primary.control_port(),
        &std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap(),
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");

    assert!(
        wait_for(
            || {
                let state = primary.state();
                let state = state.read();
                state.transfers.iter().any(|transfer| {
                    transfer.direction == "send"
                        && transfer.status == "failed"
                        && transfer.transferred == 0
                })
            },
            Duration::from_secs(10)
        )
        .await,
        "a rejected offer must fail with zero bytes sent: {:?}",
        primary.state().read().transfers
    );
    assert!(
        secondary.state().read().transfers.is_empty(),
        "the receiver must not create a transfer for a rejected offer"
    );
    assert!(!find_file(&secondary_paths.transfers_dir(), "huge.bin"));

    secondary.stop().await;
    primary.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_is_not_starved_by_a_large_transfer() {
    let primary_dir = tempfile::tempdir().unwrap();
    let secondary_dir = tempfile::tempdir().unwrap();
    let primary_paths = Paths::with_root(primary_dir.path()).unwrap();
    let secondary_paths = Paths::with_root(secondary_dir.path()).unwrap();

    let primary_mock = Arc::new(MockPlatform::new());
    let secondary_mock = Arc::new(MockPlatform::new());

    let primary_cfg = primary_config();
    let mut saved_cfg = primary_cfg.clone();
    saved_cfg.network.port = 24_795;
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

    // 64 MiB of sparse data: plenty of FileChunks to saturate the bulk path.
    let payload = primary_dir.path().join("bulk.bin");
    std::fs::File::create(&payload)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let response = control(
        primary.control_port(),
        &std::fs::read_to_string(primary_paths.daemon_token_file()).unwrap(),
        serde_json::json!({"cmd": "send", "paths": [payload.to_string_lossy()]}),
    )
    .await;
    assert_eq!(response["ok"], true, "send failed: {response}");
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .transfers
                .iter()
                .any(|transfer| transfer.transferred > 4 * 1024 * 1024),
            Duration::from_secs(20)
        )
        .await,
        "the bulk stream did not start"
    );

    // Cross the edge while the transfer is streaming. Input must be written
    // within the next few frames, not after the remaining ~60 MiB.
    let started = Instant::now();
    primary_mock.push_local_mouse(1919, 540);
    assert!(
        wait_for(|| secondary.state().read().captured, Duration::from_secs(3)).await,
        "input was starved behind the bulk stream"
    );
    let capture_latency = started.elapsed();
    assert!(
        capture_latency < Duration::from_millis(500),
        "input latency {capture_latency:?} is too high"
    );
    assert!(
        wait_for(
            || primary
                .state()
                .read()
                .transfers
                .iter()
                .any(|transfer| transfer.status == "done"),
            Duration::from_secs(60)
        )
        .await,
        "the transfer did not finish"
    );
    let total = started.elapsed();
    assert!(
        capture_latency < total / 2,
        "input waited for the whole transfer ({capture_latency:?} of {total:?})"
    );

    secondary.stop().await;
    primary.stop().await;
}
