//! Golden wire vectors.
//!
//! These pin the exact bytes produced by `bincode` for a few stable messages.
//! A failure here is a protocol change: update `docs/PROTOCOL.md`, bump
//! `PROTOCOL_VERSION` if needed, and only then update these vectors.

use tandem_core::geometry::{Edge, Rect};
use tandem_proto::frame::{encode_frame, FrameKind};
use tandem_proto::input::{decode_input_events, encode_input_events, InputEvent};
use tandem_proto::message::{
    decode_message, encode_message, feature, DisplayInfo, ErrorCode, FileOffer, Hello, HelloAck,
    Message, Role, PROTOCOL_VERSION,
};

fn hex(bytes: &[u8]) -> String {
    tandem_core::clipboard::hex(bytes)
}

#[test]
fn golden_bye() {
    let bytes = encode_message(&Message::Bye {
        reason: "done".to_string(),
    })
    .unwrap();
    assert_eq!(hex(&bytes), "160000000400000000000000646f6e65");
}

#[test]
fn golden_ping() {
    let bytes = encode_message(&Message::Ping {
        id: 1,
        sent_ms: 1234,
    })
    .unwrap();
    assert_eq!(hex(&bytes), "130000000100000000000000d204000000000000");
}

#[test]
fn golden_clipboard_request() {
    let bytes = encode_message(&Message::ClipboardRequest { seq: 7 }).unwrap();
    assert_eq!(hex(&bytes), "080000000700000000000000");
}

#[test]
fn golden_error() {
    let bytes = encode_message(&Message::Error {
        code: ErrorCode::Busy,
        message: "x".to_string(),
    })
    .unwrap();
    assert_eq!(hex(&bytes), "1500000005010000000000000078");
}

#[test]
fn golden_hello() {
    // Field order is part of the contract: version, device id, name, role,
    // features, nonce. A reorder silently breaks interop and fails here.
    let message = Message::Hello(Hello::new(
        "0b6f5a3e-8a1e-4d4b-9f0e-2f5c1d9b7a11",
        "WORKSTATION",
        Role::Secondary,
        feature::LOCAL,
        vec![1, 2, 3, 4],
    ));
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "000000000500240000000000000030623666356133652d386131652d346434622d396630652d3266356331643962376131310b00000000000000574f524b53544154494f4e026900000000000000040000000000000001020304"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn constructors_pin_the_wire_version() {
    let hello = Hello::new("d", "n", Role::Primary, 1, vec![7]);
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    let ack = HelloAck::new("d", "n", 1, false, "SHA256:00", vec![7]);
    assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
    let offer = FileOffer::new(3, vec![], 0, true, None);
    assert_eq!(offer.transfer_id, 3);
    assert!(offer.set_clipboard);
}

#[test]
fn golden_hello_ack() {
    let message = Message::HelloAck(HelloAck::new(
        "a1b2c3d4-0000-4000-8000-000000000001",
        "PRIMARY",
        feature::LOCAL,
        true,
        "SHA256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        vec![9; 16],
    ));
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "010000000500240000000000000061316232633364342d303030302d343030302d383030302d30303030303030303030303107000000000000005052494d41525969000000000000000147000000000000005348413235363a30303131323233333434353536363737383839396161626263636464656566663030313132323333343435353636373738383939616162626363646465656666100000000000000009090909090909090909090909090909"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn golden_auth_result_success() {
    // `ok=true`, exactly one token (`Option<String>` tag 1), no reason and no
    // failure code (both tag 0).
    let message = Message::AuthResult {
        ok: true,
        token: Some("ab".repeat(32)),
        reason: None,
        code: None,
    };
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "0300000001014000000000000000616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261626162616261620000"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn golden_auth_result_failure() {
    let message = Message::AuthResult {
        ok: false,
        token: None,
        reason: Some("bad code".to_string()),
        code: Some(ErrorCode::NotAuthenticated),
    };
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "03000000000001080000000000000062616420636f64650102"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn golden_input_frame_header() {
    let bytes = encode_frame(FrameKind::Input, 0, &[1, 2, 3]).unwrap();
    assert_eq!(hex(&bytes), "000000030300010203");
}

#[test]
fn input_bytes_are_unchanged_by_the_receive_event_limit() {
    // The receive-side limit (4096 events) does not touch the wire format, so
    // the daemon's 128-event batch must keep its exact bytes and version 4.
    let events: Vec<InputEvent> = (0..128)
        .map(|i| InputEvent::MouseAbs { x: i, y: -i })
        .collect();
    let payload = encode_input_events(&events).unwrap();
    assert_eq!(payload.len(), 128 * 9);
    let frame = encode_frame(FrameKind::Input, 0, &payload).unwrap();
    // 1152 = 0x00000480 payload length, kind 3, flags 0, first tag 0x01.
    assert_eq!(&frame[..7], &[0x00, 0x00, 0x04, 0x80, 0x03, 0x00, 0x01]);
    assert_eq!(decode_input_events(&payload).unwrap(), events);
    assert_eq!(PROTOCOL_VERSION, 5);
}

#[test]
fn length_bomb_is_rejected_without_allocating() {
    // Message::PairRequest (variant 4) starts with a String; a Vec-like u64
    // length of u64::MAX must be rejected before allocating.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&u64::MAX.to_le_bytes());
    let error = decode_message(&bytes).unwrap_err();
    let _ = error;
}

#[test]
fn protocol_version_is_five() {
    assert_eq!(tandem_proto::PROTOCOL_VERSION, 5);
}

#[test]
fn golden_layout_with_visible_edge() {
    // v4 keeps the display list and `side` from v3 and appends the visible
    // edge as `Option<Rect>`. These bytes are the contract: a change here is a
    // protocol change, see docs/PROTOCOL.md §7.
    let message = Message::Layout {
        displays: vec![DisplayInfo {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            dpi: 96,
        }],
        side: Edge::Right,
        edge: Some(Rect::new(0, 0, 1920, 1040)),
    };
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "06000000010000000000000001000000000000000000000080070000380400000160000000010000000100000000000000008007000010040000"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn golden_layout_without_edge() {
    // `edge: None` is tag 0 after `side`; the trailing bytes pin the option.
    let message = Message::Layout {
        displays: vec![DisplayInfo {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            primary: false,
            dpi: 144,
        }],
        side: Edge::Left,
        edge: None,
    };
    let bytes = encode_message(&message).unwrap();
    assert_eq!(
        hex(&bytes),
        "0600000001000000000000000200000080f8ffff00000000800700003804000000900000000000000000"
    );
    assert_eq!(decode_message(&bytes).unwrap(), message);
}

#[test]
fn layout_edge_is_optional_and_v3_encoding_is_rejected() {
    let message = Message::Layout {
        displays: vec![DisplayInfo {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            primary: false,
            dpi: 144,
        }],
        side: Edge::Left,
        edge: None,
    };
    let bytes = encode_message(&message).unwrap();
    assert_eq!(decode_message(&bytes).unwrap(), message);

    // v3's `Layout` ended right after `side`: the trailing option tag is the
    // only difference. bincode cannot skip a field, so v4 must reject v3
    // bytes instead of misreading them (the version gate in Hello does the
    // same for older peers).
    assert!(decode_message(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn pairing_and_drag_messages_use_the_right_frame_kind() {
    let pair = Message::PairRequest {
        device_id: "id".to_string(),
        device_name: "name".to_string(),
        fingerprint: "SHA256:00".to_string(),
    };
    assert_eq!(pair.frame_kind(), FrameKind::Handshake);
    let decision = Message::PairDecision {
        accepted: false,
        token: None,
        reason: None,
    };
    assert_eq!(decision.frame_kind(), FrameKind::Handshake);
    let point = Message::DragPoint {
        drag_id: 1,
        x: 0,
        y: 0,
    };
    assert_eq!(point.frame_kind(), FrameKind::Control);
}
