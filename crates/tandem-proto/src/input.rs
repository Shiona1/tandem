//! Compact encoding for high-frequency input events.
//!
//! A single `Input` frame carries a sequence of events. The encoding is
//! deliberately fixed-width and allocation-light: tags are one byte, integers
//! are little-endian, and text is length-prefixed UTF-8.

use serde::{Deserialize, Serialize};
use tandem_core::geometry::Edge;

use crate::ProtoError;

/// Mouse button identifiers used on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum MouseButton {
    /// Primary button.
    Left = 1,
    /// Secondary button.
    Right = 2,
    /// Middle button (wheel click).
    Middle = 3,
    /// First extra button.
    X1 = 4,
    /// Second extra button.
    X2 = 5,
}

impl MouseButton {
    /// Convert from wire value.
    pub fn from_u8(value: u8) -> Result<Self, ProtoError> {
        match value {
            1 => Ok(MouseButton::Left),
            2 => Ok(MouseButton::Right),
            3 => Ok(MouseButton::Middle),
            4 => Ok(MouseButton::X1),
            5 => Ok(MouseButton::X2),
            other => Err(ProtoError::Input(format!("unknown mouse button {other}"))),
        }
    }
}

/// One input event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute cursor position in the receiver's virtual desktop.
    MouseAbs {
        /// Horizontal coordinate.
        x: i32,
        /// Vertical coordinate.
        y: i32,
    },
    /// Button press or release.
    MouseButton {
        /// Which button.
        button: MouseButton,
        /// `true` for press, `false` for release.
        pressed: bool,
    },
    /// Wheel movement in multiples of 120 (the Windows `WHEEL_DELTA`).
    Wheel {
        /// Vertical delta; positive is away from the user.
        vertical: i16,
        /// Horizontal delta; positive is to the right.
        horizontal: i16,
    },
    /// Keyboard event identified by scan code.
    Key {
        /// Hardware scan code.
        scancode: u16,
        /// True for E0-prefixed keys.
        extended: bool,
        /// True for key-up.
        up: bool,
    },
    /// UTF-8 text fallback for paths that cannot use scan codes.
    Text(String),
    /// Release every key and button currently held.
    ReleaseAll,
    /// The cursor entered this machine.
    EnterRemote {
        /// Edge that was crossed.
        edge: Edge,
        /// Coordinate along the edge.
        coord: i32,
    },
    /// The cursor left this machine.
    LeaveRemote {
        /// Edge that was crossed.
        edge: Edge,
        /// Coordinate along the edge.
        coord: i32,
    },
    /// Capture ownership changed.
    CaptureState {
        /// True when the remote peer now controls this machine's cursor.
        active: bool,
    },
}

/// Maximum number of events in one `Input` frame, in either direction.
///
/// The daemon batches at most 128 events per frame when sending, so this is a
/// 32× ceiling: it accepts any realistic burst while still bounding the work a
/// frame can cause on the *receive* side. That bound matters because every
/// decoded event becomes a platform call: a 64 KiB frame of one-byte
/// `ReleaseAll` tags is 65 536 events, and the receiver would spend the next
/// heartbeat interval injecting them instead of answering `Pong`, which makes
/// the session look dead.
///
/// The number is also kept consistent with the frame limit: 4096 events of the
/// widest fixed-size kind (`MouseAbs`, 9 bytes) occupy 36 KiB, comfortably
/// inside the 64 KiB `Input` payload budget. `Text` events are variable width
/// but the payload limit already caps their total; this constant caps the
/// *count*, which is what the 1-byte tags can inflate.
pub const MAX_INPUT_EVENTS_PER_FRAME: usize = 4096;

const TAG_MOUSE_ABS: u8 = 0x01;
const TAG_MOUSE_BUTTON: u8 = 0x02;
const TAG_WHEEL: u8 = 0x03;
const TAG_KEY: u8 = 0x04;
const TAG_TEXT: u8 = 0x05;
const TAG_RELEASE_ALL: u8 = 0x06;
const TAG_ENTER_REMOTE: u8 = 0x07;
const TAG_LEAVE_REMOTE: u8 = 0x08;
const TAG_CAPTURE_STATE: u8 = 0x09;

fn edge_to_u8(edge: Edge) -> u8 {
    match edge {
        Edge::Left => 0,
        Edge::Right => 1,
        Edge::Top => 2,
        Edge::Bottom => 3,
    }
}

fn edge_from_u8(value: u8) -> Result<Edge, ProtoError> {
    match value {
        0 => Ok(Edge::Left),
        1 => Ok(Edge::Right),
        2 => Ok(Edge::Top),
        3 => Ok(Edge::Bottom),
        other => Err(ProtoError::Input(format!("unknown edge {other}"))),
    }
}

/// Encode a batch of events. The total must fit in an `Input` frame.
///
/// Rejects batches above [`MAX_INPUT_EVENTS_PER_FRAME`] so we never emit a
/// frame that a conforming peer must reject; the daemon's own batches are far
/// smaller (128).
pub fn encode_input_events(events: &[InputEvent]) -> Result<Vec<u8>, ProtoError> {
    if events.len() > MAX_INPUT_EVENTS_PER_FRAME {
        return Err(ProtoError::Input(format!(
            "input batch has {} events (limit {MAX_INPUT_EVENTS_PER_FRAME})",
            events.len()
        )));
    }
    let mut out = Vec::with_capacity(events.len() * 6);
    for event in events {
        match event {
            InputEvent::MouseAbs { x, y } => {
                out.push(TAG_MOUSE_ABS);
                out.extend_from_slice(&x.to_le_bytes());
                out.extend_from_slice(&y.to_le_bytes());
            }
            InputEvent::MouseButton { button, pressed } => {
                out.push(TAG_MOUSE_BUTTON);
                out.push(*button as u8);
                out.push(u8::from(*pressed));
            }
            InputEvent::Wheel {
                vertical,
                horizontal,
            } => {
                out.push(TAG_WHEEL);
                out.extend_from_slice(&vertical.to_le_bytes());
                out.extend_from_slice(&horizontal.to_le_bytes());
            }
            InputEvent::Key {
                scancode,
                extended,
                up,
            } => {
                out.push(TAG_KEY);
                out.extend_from_slice(&scancode.to_le_bytes());
                out.push(u8::from(*extended) | (u8::from(*up) << 1));
                out.push(0);
            }
            InputEvent::Text(text) => {
                let bytes = text.as_bytes();
                let len = u16::try_from(bytes.len())
                    .map_err(|_| ProtoError::Input("text event too long".to_string()))?;
                out.push(TAG_TEXT);
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            InputEvent::ReleaseAll => out.push(TAG_RELEASE_ALL),
            InputEvent::EnterRemote { edge, coord } => {
                out.push(TAG_ENTER_REMOTE);
                out.push(edge_to_u8(*edge));
                out.extend_from_slice(&coord.to_le_bytes());
            }
            InputEvent::LeaveRemote { edge, coord } => {
                out.push(TAG_LEAVE_REMOTE);
                out.push(edge_to_u8(*edge));
                out.extend_from_slice(&coord.to_le_bytes());
            }
            InputEvent::CaptureState { active } => {
                out.push(TAG_CAPTURE_STATE);
                out.push(u8::from(*active));
            }
        }
    }
    if out.len() > crate::FrameKind::Input.max_payload() {
        return Err(ProtoError::Input("input batch too large".to_string()));
    }
    Ok(out)
}

/// Decode a batch of events. Rejects unknown tags and truncated input.
///
/// Frames carrying more than [`MAX_INPUT_EVENTS_PER_FRAME`] events are a
/// protocol error. The check happens at the top of the loop, before the 4097th
/// event is parsed: the returned `Vec` never grows past the limit, so a 64 KiB
/// frame of one-byte tags cannot make the receiver allocate (and then replay)
/// 65 536 events.
pub fn decode_input_events(mut bytes: &[u8]) -> Result<Vec<InputEvent>, ProtoError> {
    let mut events = Vec::new();
    while !bytes.is_empty() {
        if events.len() >= MAX_INPUT_EVENTS_PER_FRAME {
            return Err(ProtoError::Input(format!(
                "input frame carries more than {MAX_INPUT_EVENTS_PER_FRAME} events"
            )));
        }
        let tag = bytes[0];
        bytes = &bytes[1..];
        let event = match tag {
            TAG_MOUSE_ABS => {
                let (x, rest) = read_i32(bytes)?;
                let (y, rest) = read_i32(rest)?;
                bytes = rest;
                InputEvent::MouseAbs { x, y }
            }
            TAG_MOUSE_BUTTON => {
                let (button, rest) = read_u8(bytes)?;
                let (pressed, rest) = read_u8(rest)?;
                bytes = rest;
                InputEvent::MouseButton {
                    button: MouseButton::from_u8(button)?,
                    pressed: pressed != 0,
                }
            }
            TAG_WHEEL => {
                let (vertical, rest) = read_i16(bytes)?;
                let (horizontal, rest) = read_i16(rest)?;
                bytes = rest;
                InputEvent::Wheel {
                    vertical,
                    horizontal,
                }
            }
            TAG_KEY => {
                let (scancode, rest) = read_u16(bytes)?;
                let (flags, rest) = read_u8(rest)?;
                let (_reserved, rest) = read_u8(rest)?;
                bytes = rest;
                InputEvent::Key {
                    scancode,
                    extended: flags & 0x01 != 0,
                    up: flags & 0x02 != 0,
                }
            }
            TAG_TEXT => {
                let (len, rest) = read_u16(bytes)?;
                let len = len as usize;
                if rest.len() < len {
                    return Err(ProtoError::Input("truncated text".to_string()));
                }
                let (text, rest) = rest.split_at(len);
                let text = std::str::from_utf8(text)
                    .map_err(|e| ProtoError::Input(format!("invalid utf-8: {e}")))?;
                bytes = rest;
                InputEvent::Text(text.to_string())
            }
            TAG_RELEASE_ALL => InputEvent::ReleaseAll,
            TAG_ENTER_REMOTE | TAG_LEAVE_REMOTE => {
                let (edge, rest) = read_u8(bytes)?;
                let (coord, rest) = read_i32(rest)?;
                bytes = rest;
                let edge = edge_from_u8(edge)?;
                if tag == TAG_ENTER_REMOTE {
                    InputEvent::EnterRemote { edge, coord }
                } else {
                    InputEvent::LeaveRemote { edge, coord }
                }
            }
            TAG_CAPTURE_STATE => {
                let (active, rest) = read_u8(bytes)?;
                bytes = rest;
                InputEvent::CaptureState {
                    active: active != 0,
                }
            }
            other => {
                return Err(ProtoError::Input(format!(
                    "unknown input event tag 0x{other:02X}"
                )))
            }
        };
        events.push(event);
    }
    Ok(events)
}

fn read_u8(bytes: &[u8]) -> Result<(u8, &[u8]), ProtoError> {
    bytes
        .split_first()
        .map(|(value, rest)| (*value, rest))
        .ok_or_else(|| ProtoError::Input("truncated event".to_string()))
}

fn read_u16(bytes: &[u8]) -> Result<(u16, &[u8]), ProtoError> {
    if bytes.len() < 2 {
        return Err(ProtoError::Input("truncated u16".to_string()));
    }
    Ok((u16::from_le_bytes([bytes[0], bytes[1]]), &bytes[2..]))
}

fn read_i16(bytes: &[u8]) -> Result<(i16, &[u8]), ProtoError> {
    read_u16(bytes).map(|(v, rest)| (v as i16, rest))
}

fn read_i32(bytes: &[u8]) -> Result<(i32, &[u8]), ProtoError> {
    if bytes.len() < 4 {
        return Err(ProtoError::Input("truncated i32".to_string()));
    }
    Ok((
        i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        &bytes[4..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_abs_exact_bytes() {
        let bytes = encode_input_events(&[InputEvent::MouseAbs { x: 5, y: 10 }]).unwrap();
        assert_eq!(
            bytes,
            vec![0x01, 0x05, 0x00, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn key_exact_bytes() {
        let bytes = encode_input_events(&[InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            up: false,
        }])
        .unwrap();
        assert_eq!(bytes, vec![0x04, 0x1E, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn roundtrip_all_events() {
        let events = vec![
            InputEvent::MouseAbs { x: -100, y: 2000 },
            InputEvent::MouseButton {
                button: MouseButton::X2,
                pressed: true,
            },
            InputEvent::Wheel {
                vertical: -120,
                horizontal: 240,
            },
            InputEvent::Key {
                scancode: 0x4B,
                extended: true,
                up: true,
            },
            InputEvent::Text("Привет 👋".to_string()),
            InputEvent::ReleaseAll,
            InputEvent::EnterRemote {
                edge: Edge::Left,
                coord: 540,
            },
            InputEvent::LeaveRemote {
                edge: Edge::Bottom,
                coord: 12,
            },
            InputEvent::CaptureState { active: true },
        ];
        let bytes = encode_input_events(&events).unwrap();
        let decoded = decode_input_events(&bytes).unwrap();
        assert_eq!(decoded, events);
    }

    #[test]
    fn truncated_input_is_rejected() {
        assert!(decode_input_events(&[0x01, 1, 2]).is_err());
        assert!(decode_input_events(&[0x04, 0x1E]).is_err());
        assert!(decode_input_events(&[0x05, 0x05, 0x00, b'a']).is_err());
    }

    #[test]
    fn unknown_tag_is_rejected() {
        assert!(decode_input_events(&[0x7F]).is_err());
        assert!(decode_input_events(&[0x02, 0x09, 0x01]).is_err());
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        assert!(decode_input_events(&[0x05, 0x01, 0x00, 0xFF]).is_err());
    }

    #[test]
    fn empty_batch_is_valid() {
        assert_eq!(encode_input_events(&[]).unwrap(), Vec::<u8>::new());
        assert_eq!(decode_input_events(&[]).unwrap(), Vec::<InputEvent>::new());
    }

    #[test]
    fn event_count_limit_is_exact() {
        let at_limit = vec![InputEvent::ReleaseAll; MAX_INPUT_EVENTS_PER_FRAME];
        let bytes = encode_input_events(&at_limit).unwrap();
        assert_eq!(bytes.len(), MAX_INPUT_EVENTS_PER_FRAME);
        assert_eq!(decode_input_events(&bytes).unwrap(), at_limit);

        let over_limit = vec![InputEvent::ReleaseAll; MAX_INPUT_EVENTS_PER_FRAME + 1];
        assert!(encode_input_events(&over_limit).is_err());
        let raw = vec![TAG_RELEASE_ALL; MAX_INPUT_EVENTS_PER_FRAME + 1];
        assert!(matches!(
            decode_input_events(&raw),
            Err(ProtoError::Input(message)) if message.contains("events")
        ));
    }

    #[test]
    fn one_byte_tag_bomb_is_rejected_promptly() {
        // Regression for the receive-side DoS: 64 KiB of `ReleaseAll` tags is
        // 65 536 events, and every one of them used to become a platform call
        // before the next `Pong` could be answered. Decoding must stop at the
        // limit, not walk the whole payload.
        let bomb = vec![TAG_RELEASE_ALL; 64 * 1024];
        let started = std::time::Instant::now();
        let error = decode_input_events(&bomb).unwrap_err();
        assert!(matches!(error, ProtoError::Input(_)));
        // Scanning at most 4097 events takes microseconds; one second is a
        // loose upper bound that only fails if the limit is removed again.
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn daemon_sized_batches_still_decode() {
        // The daemon sends at most 128 events per frame; the receive-side
        // limit must leave that unchanged (no protocol version bump).
        const { assert!(MAX_INPUT_EVENTS_PER_FRAME >= 128) };
        let mouse: Vec<InputEvent> = (0..128)
            .map(|i| InputEvent::MouseAbs { x: 1000 + i, y: -i })
            .collect();
        let bytes = encode_input_events(&mouse).unwrap();
        assert_eq!(bytes.len(), 128 * 9);
        assert_eq!(decode_input_events(&bytes).unwrap(), mouse);

        let keys: Vec<InputEvent> = (0..128)
            .map(|i| InputEvent::Key {
                scancode: 0x10 + i as u16,
                extended: i % 2 == 0,
                up: i % 3 == 0,
            })
            .collect();
        let bytes = encode_input_events(&keys).unwrap();
        assert_eq!(bytes.len(), 128 * 5);
        assert_eq!(decode_input_events(&bytes).unwrap(), keys);
    }

    /// Deterministic xorshift-style generator; the crate has no `rand`
    /// dependency and a property test does not need cryptographic quality.
    struct Lcg(u64);

    impl Lcg {
        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }

        fn below(&mut self, n: u32) -> u32 {
            self.next_u32() % n
        }
    }

    fn random_edge(rng: &mut Lcg) -> Edge {
        match rng.below(4) {
            0 => Edge::Left,
            1 => Edge::Right,
            2 => Edge::Top,
            _ => Edge::Bottom,
        }
    }

    fn random_event(rng: &mut Lcg) -> InputEvent {
        match rng.below(9) {
            0 => InputEvent::MouseAbs {
                x: rng.next_u32() as i32,
                y: rng.next_u32() as i32,
            },
            1 => InputEvent::MouseButton {
                button: MouseButton::from_u8((rng.below(5) + 1) as u8).unwrap(),
                pressed: rng.below(2) == 1,
            },
            2 => InputEvent::Wheel {
                vertical: rng.next_u32() as i16,
                horizontal: rng.next_u32() as i16,
            },
            3 => InputEvent::Key {
                scancode: rng.next_u32() as u16,
                extended: rng.below(2) == 1,
                up: rng.below(2) == 1,
            },
            4 => {
                let len = rng.below(9) as usize;
                let text: String = (0..len)
                    .map(|_| char::from(b'a' + rng.below(26) as u8))
                    .collect();
                InputEvent::Text(text)
            }
            5 => InputEvent::ReleaseAll,
            6 => InputEvent::EnterRemote {
                edge: random_edge(rng),
                coord: rng.next_u32() as i32,
            },
            7 => InputEvent::LeaveRemote {
                edge: random_edge(rng),
                coord: rng.next_u32() as i32,
            },
            _ => InputEvent::CaptureState {
                active: rng.below(2) == 1,
            },
        }
    }

    #[test]
    fn random_batches_within_limit_roundtrip() {
        let mut rng = Lcg(0x5EED_1234_ABCD_0001);
        for _ in 0..64 {
            let count = rng.below(512) as usize;
            let events: Vec<InputEvent> = (0..count).map(|_| random_event(&mut rng)).collect();
            let bytes = encode_input_events(&events).unwrap();
            assert_eq!(decode_input_events(&bytes).unwrap(), events);
        }
    }
}
