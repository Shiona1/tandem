//! `SendInput` injection with absolute positioning and scan-code keys.

use std::mem::size_of;
use std::sync::atomic::Ordering;

use crate::display;
use crate::util::now_ms;
use crate::{Pressed, Shared};
use tandem_core::geometry::Rect;
use tandem_core::version::INJECT_TAG;
use tandem_platform::{PlatformError, Result};
use tandem_proto::input::{InputEvent, MouseButton};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT,
};

/// A bookkeeping change that is applied only after `SendInput` reports how many
/// events were actually inserted.
#[derive(Debug, Clone, Copy)]
enum Change {
    KeyDown(u16, bool),
    KeyUp(u16, bool),
    ButtonDown(MouseButton),
    ButtonUp(MouseButton),
}

/// Inject a batch of events. Order is preserved; all events are delivered in a
/// single `SendInput` call when possible so real input cannot interleave.
pub(crate) fn inject(shared: &Shared, events: &[InputEvent]) -> Result<()> {
    let mut pressed = shared.pressed.lock();
    let mut inputs: Vec<INPUT> = Vec::with_capacity(events.len());
    let mut changes: Vec<Option<Change>> = Vec::with_capacity(events.len());

    for event in events {
        match event {
            InputEvent::MouseAbs { x, y } => {
                let bounds = display::virtual_rect();
                let (nx, ny) = normalize(*x, *y, bounds);
                inputs.push(mouse_input(
                    MOUSEEVENTF_MOVE
                        | MOUSEEVENTF_ABSOLUTE
                        | MOUSEEVENTF_VIRTUALDESK
                        | MOUSEEVENTF_MOVE_NOCOALESCE,
                    nx,
                    ny,
                    0,
                ));
                changes.push(None);
            }
            InputEvent::MouseButton {
                button,
                pressed: down,
            } => {
                let (flags, data) = button_flags(*button, *down);
                inputs.push(mouse_input(flags, 0, 0, data));
                changes.push(Some(if *down {
                    Change::ButtonDown(*button)
                } else {
                    Change::ButtonUp(*button)
                }));
            }
            InputEvent::Wheel {
                vertical,
                horizontal,
            } => {
                if *vertical != 0 {
                    inputs.push(mouse_input(
                        MOUSEEVENTF_WHEEL,
                        0,
                        0,
                        *vertical as i32 as u32,
                    ));
                    changes.push(None);
                }
                if *horizontal != 0 {
                    inputs.push(mouse_input(
                        MOUSEEVENTF_HWHEEL,
                        0,
                        0,
                        *horizontal as i32 as u32,
                    ));
                    changes.push(None);
                }
            }
            InputEvent::Key {
                scancode,
                extended,
                up,
            } => {
                inputs.push(key_input(*scancode, *extended, *up));
                changes.push(Some(if *up {
                    Change::KeyUp(*scancode, *extended)
                } else {
                    Change::KeyDown(*scancode, *extended)
                }));
            }
            InputEvent::Text(text) => {
                for unit in text.encode_utf16() {
                    inputs.push(unicode_input(unit, false));
                    changes.push(None);
                    inputs.push(unicode_input(unit, true));
                    changes.push(None);
                }
            }
            InputEvent::ReleaseAll => {
                // Build releases from the current set but apply the removals
                // only for the events SendInput confirms.
                for (scancode, extended) in pressed.keys.iter().copied() {
                    inputs.push(key_input(scancode, extended, true));
                    changes.push(Some(Change::KeyUp(scancode, extended)));
                }
                for button in pressed.buttons.iter().copied() {
                    let (flags, data) = button_flags(button, false);
                    inputs.push(mouse_input(flags, 0, 0, data));
                    changes.push(Some(Change::ButtonUp(button)));
                }
            }
            InputEvent::EnterRemote { .. }
            | InputEvent::LeaveRemote { .. }
            | InputEvent::CaptureState { .. } => {}
        }
    }

    let sent = send_count(&inputs)?;
    apply_changes(&mut pressed, &changes, sent);
    if sent != inputs.len() {
        return Err(injection_error(sent, inputs.len()));
    }
    Ok(())
}

/// Result of one hook liveness probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeResult {
    /// `SendInput` inserted the event, so a live hook must have seen it.
    pub delivered: bool,
    /// Win32 error captured immediately after a refused probe, for the log.
    pub error: u32,
}

/// Inject a pointer-probe event for the hook liveness watchdog.
///
/// A relative `MOUSEEVENTF_MOVE` with `dx = dy = 0` never reaches a low-level
/// hook: the input stack discards a movement that changes nothing (measured on
/// Windows 11). The probe is therefore an *absolute* move to the pixel the
/// pointer already occupies, which the hook does observe. The pointer is
/// sampled first and restored afterwards if the OS rounded the normalized
/// coordinate, so the probe never leaves the cursor displaced.
///
/// The event carries [`INJECT_TAG`], so the daemon classifies it as Tandem's
/// own and never forwards it to the peer.
///
/// A refused `SendInput` (locked workstation, secure desktop, `BlockInput`)
/// proves nothing about the hook, so the caller must not treat the following
/// silence as a dead hook. [`ProbeResult::delivered`] is that signal.
pub(crate) fn send_canary(shared: &Shared) -> ProbeResult {
    // Arm the one-sample skip with its own timestamp: if no raw echo arrives,
    // the flag must not swallow a real sample minutes later. Consumed once by
    // `hooks::absolute_delta`, and only inside `CANARY_SKIP_MS`.
    shared.canary_skip_at.store(now_ms(), Ordering::Relaxed);
    shared.canary_absolute_skip.store(1, Ordering::Release);
    let current = display::cursor_position();
    let bounds = display::virtual_rect();
    if !bounds.is_non_empty() {
        shared.canary_absolute_skip.store(0, Ordering::Release);
        return ProbeResult {
            delivered: false,
            error: 0,
        };
    }
    let (nx, ny) = normalize(current.x, current.y, bounds);
    let input = mouse_input(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        nx,
        ny,
        0,
    );
    // SAFETY: one fully initialised INPUT; SendInput copies it before
    // returning and does not retain the pointer.
    let sent = unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    if sent != 1 {
        let error = crate::util::last_error();
        // Nothing was inserted, so no raw sample can follow either.
        shared.canary_absolute_skip.store(0, Ordering::Release);
        return ProbeResult {
            delivered: false,
            error,
        };
    }
    if display::cursor_position() != current {
        // A one-pixel rounding difference would drift the local pointer while
        // capture is active, so put it back. `warp` respects any live clip.
        let _ = display::warp(current);
    }
    ProbeResult {
        delivered: true,
        error: 0,
    }
}

/// Release every key and button Tandem injected and believes is held.
pub(crate) fn release_all(shared: &Shared) -> Result<()> {
    let mut pressed = shared.pressed.lock();
    let mut inputs = Vec::with_capacity(pressed.keys.len() + pressed.buttons.len());
    let mut changes = Vec::with_capacity(inputs.capacity());
    for (scancode, extended) in pressed.keys.iter().copied() {
        inputs.push(key_input(scancode, extended, true));
        changes.push(Some(Change::KeyUp(scancode, extended)));
    }
    for button in pressed.buttons.iter().copied() {
        let (flags, data) = button_flags(button, false);
        inputs.push(mouse_input(flags, 0, 0, data));
        changes.push(Some(Change::ButtonUp(button)));
    }
    let sent = send_count(&inputs)?;
    apply_changes(&mut pressed, &changes, sent);
    if sent != inputs.len() {
        return Err(injection_error(sent, inputs.len()));
    }
    Ok(())
}

fn apply_changes(pressed: &mut Pressed, changes: &[Option<Change>], sent: usize) {
    for change in changes.iter().take(sent).flatten() {
        match *change {
            Change::KeyDown(scancode, extended) => {
                pressed.keys.insert((scancode, extended));
            }
            Change::KeyUp(scancode, extended) => {
                pressed.keys.remove(&(scancode, extended));
            }
            Change::ButtonDown(button) => {
                pressed.buttons.insert(button);
            }
            Change::ButtonUp(button) => {
                pressed.buttons.remove(&button);
            }
        }
    }
}

fn send_count(inputs: &[INPUT]) -> Result<usize> {
    if inputs.is_empty() {
        return Ok(0);
    }
    // SAFETY: `inputs` is a valid contiguous array of INPUT and the size is
    // exactly what SendInput expects. `SendInput` copies the whole array
    // before returning and does not retain the pointer.
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    } as usize;
    if sent == 0 {
        // Read the error immediately: nothing else may run between the call
        // and `GetLastError`. A batch that inserted nothing is a `Blocked`
        // boundary, not a broken session, so the daemon must see the
        // difference — the peer is alive and nothing was applied locally.
        return Err(classify_inject_error(crate::util::last_error()));
    }
    Ok(sent)
}

/// Classify a `SendInput` call that inserted nothing as [`PlatformError::Blocked`].
///
/// Windows documents that `SendInput` can report a short or zero count for a
/// UIPI boundary without setting a distinguishing error; the return value and
/// `GetLastError` do not reliably identify UIPI. A focused elevated window, the
/// secure desktop and `BlockInput` can therefore all surface as `0` with code
/// `0` or any unrelated code. Since nothing was inserted, the peer is fine and
/// no local state was applied — releasing held keys here would be wrong — so
/// every zero-count result is `Blocked` regardless of the code.
///
/// The code is logged for diagnosis (the `Blocked` variant has no message
/// field). A *partial* insertion (`0 < sent < total`) is different: the OS
/// applied part of the batch, so it stays [`PlatformError::Os`] with the counts
/// in [`injection_error`].
fn classify_inject_error(code: u32) -> PlatformError {
    tracing::debug!(
        win32_error = code,
        "SendInput inserted no events; classifying the batch as blocked"
    );
    PlatformError::Blocked {
        operation: "SendInput",
    }
}

fn injection_error(sent: usize, total: usize) -> PlatformError {
    // A partial insertion: part of the batch reached the input stack, so this
    // is a real backend failure rather than a UIPI refusal. Keep the counts for
    // the log; `sent` is at least one here (`send_count` maps zero to Blocked).
    PlatformError::Os {
        operation: "SendInput",
        message: format!("only {sent}/{total} events were inserted (the rest was refused)"),
    }
}

fn normalize(x: i32, y: i32, bounds: Rect) -> (i32, i32) {
    if bounds.width <= 1 || bounds.height <= 1 {
        return (0, 0);
    }
    let x = x.clamp(bounds.left(), bounds.right_inclusive());
    let y = y.clamp(bounds.top(), bounds.bottom_inclusive());
    let nx = ((x as i64 - bounds.left() as i64) * 65_535 / (bounds.width as i64 - 1)) as i32;
    let ny = ((y as i64 - bounds.top() as i64) * 65_535 / (bounds.height as i64 - 1)) as i32;
    (nx, ny)
}

fn button_flags(button: MouseButton, down: bool) -> (u32, u32) {
    match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
    }
}

fn mouse_input(flags: u32, dx: i32, dy: i32, data: u32) -> INPUT {
    // SAFETY: `INPUT` is a plain old-data union; all-zero is a valid starting
    // point and every field that matters is overwritten below.
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.r#type = INPUT_MOUSE;
    input.Anonymous.mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: data,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: INJECT_TAG,
    };
    input
}

fn key_input(scancode: u16, extended: bool, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    // SAFETY: `INPUT` is plain old data; all-zero is a valid starting point and
    // `r#type` plus the keyboard member are fully initialised below.
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki = KEYBDINPUT {
        wVk: 0,
        wScan: scancode,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: INJECT_TAG,
    };
    input
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    // SAFETY: `INPUT` is plain old data; all-zero is a valid starting point and
    // `r#type` plus the unicode keyboard member are fully initialised below.
    let mut input: INPUT = unsafe { std::mem::zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki = KEYBDINPUT {
        wVk: 0,
        wScan: unit,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: INJECT_TAG,
    };
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_count_is_blocked_for_every_win32_code() {
        // MSDN: `SendInput` may return a zero count for a UIPI boundary without
        // setting a distinguishing error. `GetLastError` cannot be trusted to
        // tell UIPI from anything else, so the zero count itself is the
        // contract: nothing was inserted, the peer is alive, nothing local was
        // applied. Releasing held keys in that state would drop the user's
        // modifiers on the peer.
        for code in [0u32, 5, 87, 1008, 1460, u32::MAX] {
            match classify_inject_error(code) {
                PlatformError::Blocked { operation } => assert_eq!(operation, "SendInput"),
                other => panic!("zero inserted with code {code} must be Blocked, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_partial_insertion_stays_os_with_counts() {
        // Part of the batch reached the input stack, so the OS did not refuse
        // the call as a whole; this is a real backend failure, not a UIPI
        // boundary. `send_count` maps zero to `Blocked`, so `sent >= 1` here.
        match injection_error(1, 3) {
            PlatformError::Os { operation, message } => {
                assert_eq!(operation, "SendInput");
                assert!(message.contains("1/3"), "counts must survive: {message}");
            }
            other => panic!("a partial insertion must stay Os, got {other:?}"),
        }
    }
}
