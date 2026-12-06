//! Manual desktop tests for the Win32 backend.
//!
//! These touch the real cursor and install global hooks. They are ignored by
//! default so CI never runs them. Run locally with:
//!
//! ```powershell
//! cargo test -p tandem-platform-windows --test desktop -- --ignored --nocapture
//! ```

#![cfg(windows)]

use tandem_core::geometry::Rect;
use tandem_platform::{Platform, PlatformEvent};
use tandem_platform_windows::{cursor_visible, Win32Platform};
use tandem_proto::input::InputEvent;

#[test]
#[ignore = "moves the real cursor and installs global hooks"]
fn cursor_hide_clip_and_absolute_injection() {
    let platform = Win32Platform::start().expect("platform starts");
    let bounds = platform.virtual_bounds();
    assert!(bounds.is_non_empty(), "virtual desktop is empty");

    // Some remote/headless sessions keep the cursor hidden until physical
    // movement. Do not fail the test for that; still exercise clip + injection.
    let visibility_testable = cursor_visible();
    if !visibility_testable {
        eprintln!("note: the desktop reports a hidden cursor; visibility assertions are skipped");
    } else {
        // Hide and restore. The overlay is applied to the next hit-test, so
        // allow one frame for Windows to recompute the window under the cursor.
        platform.set_cursor_hidden(true).expect("hide cursor");
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(!cursor_visible(), "cursor did not hide");
        platform.set_cursor_hidden(false).expect("show cursor");
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(cursor_visible(), "cursor did not reappear");
    }

    // Suppress physical input for the rest of the test. The hook still lets
    // injected events through, so the real pointer cannot race our assertions.
    platform.set_suppressed(true);

    // Clip to a small rectangle and verify warps are clamped.
    let clip = Rect::new(bounds.center().x - 20, bounds.center().y - 20, 40, 40);
    platform.clip_cursor(Some(clip)).expect("clip cursor");
    platform
        .warp_cursor(tandem_core::geometry::Point::new(
            bounds.left(),
            bounds.top(),
        ))
        .expect("warp inside clip");
    let after_clip = platform.cursor_position();
    assert!(
        after_clip.x >= clip.left() && after_clip.x < clip.right(),
        "cursor escaped the clip: {after_clip:?} vs {clip:?}"
    );
    platform.clip_cursor(None).expect("release clip");

    // Absolute injection: move to the centre of the virtual desktop.
    // The desktop may be busy; retry a couple of times before asserting.
    let target = bounds.center();
    let mut landed = target;
    for _ in 0..3 {
        platform
            .inject(&[InputEvent::MouseAbs {
                x: target.x,
                y: target.y,
            }])
            .expect("inject absolute move");
        std::thread::sleep(std::time::Duration::from_millis(80));
        landed = platform.cursor_position();
        if (landed.x - target.x).abs() <= 2 && (landed.y - target.y).abs() <= 2 {
            break;
        }
    }
    let dx = (landed.x - target.x).abs();
    let dy = (landed.y - target.y).abs();
    assert!(
        dx <= 2 && dy <= 2,
        "absolute injection landed at {landed:?}, expected {target:?}"
    );

    // Ensure the event stream is alive and reports our injected move.
    let mut events = platform.take_events().expect("events available");
    platform
        .inject(&[InputEvent::MouseAbs {
            x: target.x + 5,
            y: target.y,
        }])
        .expect("inject second move");
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut saw_injected = false;
    while std::time::Instant::now() < deadline {
        match events.try_recv() {
            Ok(PlatformEvent::MouseMove { injected, .. }) if injected => {
                saw_injected = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    assert!(saw_injected, "hook did not report the injected move");

    platform.set_suppressed(false);
    platform.clip_cursor(None).ok();
}
