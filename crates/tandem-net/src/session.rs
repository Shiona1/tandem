//! Framed, typed session over any async byte stream.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::debug;

use tandem_proto::frame::{encode_frame, Frame, FrameDecoder, FrameKind};
use tandem_proto::input::{decode_input_events, encode_input_events, InputEvent};
use tandem_proto::{decode_frame, encode_message, ErrorCode, Message, ProtoError};

use crate::{describe_io, NetError, Result};

const READ_CHUNK: usize = 16 * 1024;

/// Idle time before the kernel starts probing a silent TCP peer.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(5);

/// Interval between probes once keepalive has started.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// A stream that can expose the TCP socket underneath it.
///
/// [`Session::new`] uses this to enable TCP keepalive at construction time.
/// The application heartbeat still owns liveness decisions; keepalive is the
/// transport-level backstop for a peer that vanishes without sending a FIN
/// (Wi-Fi drop, sleep, cable pull) and would otherwise leave a read pending
/// forever.
///
/// Setting the option is best effort: a failure is logged at `debug` and never
/// fails the session.
pub trait TcpKeepalive {
    /// The underlying TCP stream, or `None` for in-memory test streams.
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream>;
}

impl TcpKeepalive for tokio::net::TcpStream {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        Some(self)
    }
}

impl<T: TcpKeepalive + ?Sized> TcpKeepalive for &T {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        (**self).tcp_socket()
    }
}

impl<T: TcpKeepalive + ?Sized> TcpKeepalive for &mut T {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        (**self).tcp_socket()
    }
}

impl<S: TcpKeepalive> TcpKeepalive for tokio_rustls::client::TlsStream<S> {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        self.get_ref().0.tcp_socket()
    }
}

impl<S: TcpKeepalive> TcpKeepalive for tokio_rustls::server::TlsStream<S> {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        self.get_ref().0.tcp_socket()
    }
}

impl<S: TcpKeepalive> TcpKeepalive for tokio_rustls::TlsStream<S> {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        self.get_ref().0.tcp_socket()
    }
}

// In-memory streams (tests, loopback harnesses) have no socket to tune.
impl TcpKeepalive for tokio::io::DuplexStream {
    fn tcp_socket(&self) -> Option<&tokio::net::TcpStream> {
        None
    }
}

fn set_tcp_keepalive(socket: &tokio::net::TcpStream) {
    let options = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    if let Err(error) = socket2::SockRef::from(socket).set_tcp_keepalive(&options) {
        debug!(
            error = %describe_io("enabling TCP keepalive", &error),
            "cannot enable TCP keepalive; the session still works"
        );
    }
}

/// True for the message that completes authentication.
fn is_auth_success(message: &Message) -> bool {
    matches!(message, Message::AuthResult { ok: true, .. })
}

/// True for the messages that start an authentication exchange.
fn is_auth_request(message: &Message) -> bool {
    matches!(
        message,
        Message::Authenticate { .. } | Message::PairRequest { .. }
    )
}

/// Decode the payload of an already-received input frame.
pub fn decode_input_frame(frame: &Frame) -> Result<Vec<InputEvent>> {
    if frame.kind != FrameKind::Input {
        return Err(NetError::Unexpected(
            "message where an input frame was expected",
        ));
    }
    let events = decode_input_events(&frame.payload)?;
    Ok(events)
}

/// A bidirectional Tandem session.
///
/// The same type is used for the TLS stream in production and for in-memory
/// duplex streams in tests.
#[derive(Debug)]
pub struct Session<S> {
    stream: S,
    decoder: FrameDecoder,
    read_buf: Box<[u8; READ_CHUNK]>,
    write_timeout: std::time::Duration,
    /// The peer has completed authentication; pre-auth frame limits no longer
    /// apply to inbound frames.
    authenticated: bool,
    /// We sent `Authenticate`/`PairRequest`, so an inbound `AuthResult` is a
    /// response to us and not an unsolicited claim.
    sent_auth_request: bool,
}

impl<S: TcpKeepalive> Session<S> {
    /// Wrap a connected stream and enable TCP keepalive on its socket.
    ///
    /// Works for a raw [`tokio::net::TcpStream`], a TLS stream over one, or a
    /// mutable reference to either. In-memory streams are left untouched. A
    /// keepalive failure is logged at `debug` and does not fail the session.
    pub fn new(stream: S) -> Self {
        if let Some(socket) = stream.tcp_socket() {
            set_tcp_keepalive(socket);
        }
        Self::from_stream(stream)
    }
}

impl<S> Session<S> {
    /// Wrap a connected stream without touching transport socket options.
    ///
    /// Prefer [`Session::new`]; this exists for callers that already applied
    /// keepalive themselves and for streams with no socket behind them.
    pub fn from_stream(stream: S) -> Self {
        Self {
            stream,
            decoder: FrameDecoder::new(),
            read_buf: Box::new([0u8; READ_CHUNK]),
            write_timeout: std::time::Duration::from_secs(3),
            authenticated: false,
            sent_auth_request: false,
        }
    }

    /// Whether the peer has completed authentication.
    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// Record that the peer has passed authentication.
    ///
    /// [`Session`] does this itself when it sends `AuthResult { ok: true }`
    /// (the authenticating side) or receives one after sending
    /// `Authenticate`/`PairRequest` (the authenticated side). Exposed so a
    /// caller that authenticates out of band can lift the pre-auth frame limit
    /// explicitly.
    pub fn mark_authenticated(&mut self) {
        if !self.authenticated {
            self.authenticated = true;
            debug!("session authenticated; pre-auth frame limits lifted");
        }
    }

    /// Reject an inbound frame that exceeds the pre-auth limit.
    fn check_pre_auth_limit(&self, frame: &Frame) -> Result<()> {
        if self.authenticated {
            return Ok(());
        }
        let limit = frame.kind.pre_auth_max_payload();
        if frame.payload.len() > limit {
            return Err(NetError::Protocol(ProtoError::FrameTooLarge {
                actual: frame.payload.len(),
                limit,
                kind: frame.kind,
            }));
        }
        Ok(())
    }

    /// Learn from an inbound frame whether authentication has completed.
    ///
    /// Only an `AuthResult { ok: true }` that answers our own `Authenticate`
    /// or `PairRequest` counts. An unsolicited success from the peer must not
    /// lift the limit: an unauthenticated client could otherwise send
    /// `AuthResult` and then a 1 MiB `Control` frame.
    fn observe_inbound(&mut self, frame: &Frame) {
        if self.authenticated || frame.kind != FrameKind::Handshake {
            return;
        }
        let Ok(message) = decode_frame(frame) else {
            return;
        };
        if is_auth_success(&message) && self.sent_auth_request {
            self.mark_authenticated();
        }
    }

    /// Learn from an outbound message whether authentication has completed.
    fn observe_outbound(&mut self, message: &Message) {
        if is_auth_success(message) {
            // We are the authenticating side (primary): we decided the peer is
            // trusted, so its subsequent frames may use the full kind limits.
            self.mark_authenticated();
        } else if is_auth_request(message) {
            self.sent_auth_request = true;
        }
    }

    /// Access the underlying stream.
    pub fn inner(&self) -> &S {
        &self.stream
    }

    /// Mutable access to the underlying stream.
    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.stream
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    /// Send a raw frame.
    pub async fn send_frame(&mut self, kind: FrameKind, payload: &[u8]) -> Result<()> {
        let bytes = encode_frame(kind, 0, payload)?;
        tokio::time::timeout(self.write_timeout, self.stream.write_all(&bytes))
            .await
            .map_err(|_| NetError::Timeout("frame write"))?
            .map_err(|error| NetError::io("frame write", error))?;
        Ok(())
    }

    /// Send a control/handshake/bulk message.
    pub async fn send_message(&mut self, message: &Message) -> Result<()> {
        let payload = encode_message(message)?;
        self.send_frame(message.frame_kind(), &payload).await?;
        self.observe_outbound(message);
        Ok(())
    }

    /// Receive the next frame, waiting for more bytes as needed.
    ///
    /// Before authentication a frame larger than
    /// [`FrameKind::pre_auth_max_payload`] is a protocol error, so an
    /// unauthenticated peer cannot make the session buffer a 1 MiB payload.
    /// Once authentication completes (see [`Session::is_authenticated`]) the
    /// regular per-kind limits apply.
    pub async fn recv_frame(&mut self) -> Result<Frame> {
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                self.check_pre_auth_limit(&frame)?;
                self.observe_inbound(&frame);
                return Ok(frame);
            }
            let read = self
                .stream
                .read(&mut self.read_buf[..])
                .await
                .map_err(|error| NetError::io("frame read", error))?;
            if read == 0 {
                return Err(NetError::Closed);
            }
            self.decoder.push(&self.read_buf[..read])?;
        }
    }

    /// Like [`Session::recv_frame`], but tells the peer why a malformed frame
    /// ended the session.
    ///
    /// The reply is best effort: the peer may already be gone, and the
    /// connection is closed either way. When it does arrive, the other side
    /// logs a machine-readable code instead of reporting a bare reset.
    pub async fn recv_frame_or_report(&mut self) -> Result<Frame> {
        match self.recv_frame().await {
            Ok(frame) => Ok(frame),
            Err(NetError::Protocol(error)) => {
                self.report_protocol_error(&error).await;
                Err(NetError::Protocol(error))
            }
            Err(other) => Err(other),
        }
    }

    /// Send `Message::Error` for a protocol violation, ignoring write failures.
    ///
    /// Nothing is retried and no state changes: this is the last frame of a
    /// doomed connection. `FrameTooLarge` keeps its distinct code so the peer
    /// can log the size limit instead of a generic bad message.
    pub async fn report_protocol_error(&mut self, error: &ProtoError) {
        let code = match error {
            ProtoError::FrameTooLarge { .. } => ErrorCode::FrameTooLarge,
            _ => ErrorCode::BadMessage,
        };
        self.send_error(code, error.to_string()).await;
    }

    /// Send `Message::Error` and flush it, ignoring failures.
    pub async fn send_error(&mut self, code: ErrorCode, message: impl Into<String>) {
        let message = Message::Error {
            code,
            message: message.into(),
        };
        if self.send_message(&message).await.is_ok() {
            let _ = self.flush().await;
        }
    }

    /// Receive the next typed message.
    ///
    /// Rejects input frames, and messages whose variant does not match the
    /// frame kind they arrived in (see [`tandem_proto::decode_frame`]).
    pub async fn recv_message(&mut self) -> Result<Message> {
        let frame = self.recv_frame().await?;
        if frame.kind == FrameKind::Input {
            return Err(NetError::Unexpected(
                "input frame where a message was expected",
            ));
        }
        let message = decode_frame(&frame)?;
        Ok(message)
    }

    /// Like [`Session::recv_message`], but tells the peer why a malformed
    /// message ended the connection (see [`Session::recv_frame_or_report`]).
    pub async fn recv_message_or_report(&mut self) -> Result<Message> {
        match self.recv_message().await {
            Ok(message) => Ok(message),
            Err(NetError::Protocol(error)) => {
                self.report_protocol_error(&error).await;
                Err(NetError::Protocol(error))
            }
            Err(other) => Err(other),
        }
    }

    /// Send a batch of input events.
    pub async fn send_input(&mut self, events: &[InputEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let payload = encode_input_events(events)?;
        self.send_frame(FrameKind::Input, &payload).await
    }

    /// Flush the underlying stream.
    pub async fn flush(&mut self) -> Result<()> {
        tokio::time::timeout(self.write_timeout, self.stream.flush())
            .await
            .map_err(|_| NetError::Timeout("flush"))?
            .map_err(|error| NetError::io("stream flush", error))?;
        Ok(())
    }

    /// Finish the write half: flush and send a TLS `close_notify`.
    ///
    /// Used when the exchange is complete but the peer may still be talking
    /// (the end of code pairing). A half-close is not an error: the peer sees
    /// EOF instead of a reset, and nothing after this point matters.
    pub async fn shutdown(&mut self) -> Result<()> {
        tokio::time::timeout(self.write_timeout, self.stream.shutdown())
            .await
            .map_err(|_| NetError::Timeout("shutdown"))?
            .map_err(|error| NetError::io("stream shutdown", error))?;
        Ok(())
    }

    /// Best-effort orderly close used on handshake failure paths.
    ///
    /// Dropping a TLS stream without `shutdown` can turn into a TCP reset on
    /// Windows, which the peer reports as `os error 10054` instead of a clean
    /// EOF. The session is over either way, so both steps ignore errors.
    pub async fn close(&mut self) {
        let _ = self.flush().await;
        let _ = self.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::input::MouseButton;
    use tandem_proto::{ClipboardKind, ClipboardOffer, Credential};

    #[tokio::test]
    async fn messages_roundtrip_over_duplex() {
        let (a, b) = tokio::io::duplex(8 * 1024);
        let mut client = Session::new(a);
        let mut server = Session::new(b);

        let message = Message::ClipboardOffer(ClipboardOffer {
            seq: 3,
            kind: ClipboardKind::Text,
            sha256: "00".repeat(32),
            len: 5,
        });
        let send = tokio::spawn(async move {
            client.send_message(&message).await.unwrap();
            client
                .send_input(&[InputEvent::MouseAbs { x: 1, y: 2 }])
                .await
                .unwrap();
        });
        send.await.unwrap();

        let received = server.recv_message().await.unwrap();
        assert!(matches!(received, Message::ClipboardOffer(_)));
        let frame = server.recv_frame().await.unwrap();
        let events = decode_input_frame(&frame).unwrap();
        assert_eq!(events, vec![InputEvent::MouseAbs { x: 1, y: 2 }]);
    }

    #[tokio::test]
    async fn input_roundtrip_preserves_order() {
        let (a, b) = tokio::io::duplex(8 * 1024);
        let mut client = Session::new(a);
        let mut server = Session::new(b);
        let events = vec![
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                up: false,
            },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            InputEvent::Text("ok".to_string()),
        ];
        let expected = events.clone();
        tokio::spawn(async move {
            client.send_input(&events).await.unwrap();
        });
        let frame = server.recv_frame().await.unwrap();
        assert_eq!(decode_input_frame(&frame).unwrap(), expected);
    }

    #[tokio::test]
    async fn closed_peer_is_reported() {
        let (a, b) = tokio::io::duplex(64);
        drop(b);
        let mut client = Session::new(a);
        assert!(matches!(client.recv_frame().await, Err(NetError::Closed)));
    }

    #[tokio::test]
    async fn message_in_wrong_frame_kind_is_rejected() {
        let (a, b) = tokio::io::duplex(8 * 1024);
        let mut client = Session::new(a);
        let mut server = Session::new(b);

        // A handshake message and a bulk message, both crammed into Control
        // frames: the kind check must reject them before the daemon sees them.
        let handshake = encode_message(&Message::PairDecision {
            accepted: false,
            token: None,
            reason: None,
        })
        .unwrap();
        let bulk = encode_message(&Message::ClipboardChunk {
            seq: 1,
            offset: 0,
            data: vec![1, 2, 3],
        })
        .unwrap();
        tokio::spawn(async move {
            client
                .send_frame(FrameKind::Control, &handshake)
                .await
                .unwrap();
            client.send_frame(FrameKind::Control, &bulk).await.unwrap();
        });

        for _ in 0..2 {
            match server.recv_message().await {
                Err(NetError::Protocol(tandem_proto::ProtoError::FrameKindMismatch {
                    expected,
                    actual,
                })) => {
                    assert_eq!(actual, FrameKind::Control);
                    assert!(expected != FrameKind::Control);
                }
                other => panic!("expected frame-kind mismatch, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn an_unknown_frame_kind_is_reported_before_close() {
        let (a, b) = tokio::io::duplex(4 * 1024);
        let mut client = Session::new(a);
        let mut server = Session::new(b);
        // Length 0, unknown kind 9, flags 0.
        client
            .inner_mut()
            .write_all(&[0, 0, 0, 0, 9, 0])
            .await
            .unwrap();
        let error = server.recv_frame_or_report().await.unwrap_err();
        assert!(matches!(
            error,
            NetError::Protocol(ProtoError::UnknownFrameKind(9))
        ));
        match client.recv_message().await.unwrap() {
            Message::Error { code, .. } => assert_eq!(code, ErrorCode::BadMessage),
            other => panic!("expected Error, got {}", other.name()),
        }
    }

    #[tokio::test]
    async fn a_pre_auth_oversize_frame_is_reported_as_too_large() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut client = Session::new(a);
        let mut server = Session::new(b);
        let payload = vec![0u8; 20 * 1024];
        let send = tokio::spawn(async move {
            client
                .send_frame(FrameKind::Control, &payload)
                .await
                .unwrap();
            client
        });
        let error = server.recv_frame_or_report().await.unwrap_err();
        assert!(matches!(
            error,
            NetError::Protocol(ProtoError::FrameTooLarge { .. })
        ));
        let mut client = send.await.unwrap();
        match client.recv_message().await.unwrap() {
            Message::Error { code, .. } => assert_eq!(code, ErrorCode::FrameTooLarge),
            other => panic!("expected Error, got {}", other.name()),
        }
    }

    #[tokio::test]
    async fn control_frame_payload_is_capped_at_one_mib() {
        let (a, _b) = tokio::io::duplex(2 * 1024 * 1024);
        let mut session = Session::new(a);
        let too_big = vec![0u8; FrameKind::Control.max_payload() + 1];
        let error = session
            .send_frame(FrameKind::Control, &too_big)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NetError::Protocol(tandem_proto::ProtoError::FrameTooLarge { .. })
        ));
        assert!(session
            .send_frame(
                FrameKind::Control,
                &vec![0u8; FrameKind::Control.max_payload()]
            )
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn tcp_session_enables_keepalive_on_both_ends() {
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client.unwrap();
        let (server, _) = accepted.unwrap();

        for session in [Session::new(client), Session::new(server)] {
            let socket = socket2::SockRef::from(session.inner());
            assert!(
                socket.keepalive().unwrap(),
                "SO_KEEPALIVE must be enabled on a session's TCP socket"
            );
        }
    }

    #[tokio::test]
    async fn pre_auth_control_frame_over_the_limit_is_rejected() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let mut sender = Session::new(a);
        let mut receiver = Session::new(b);
        let payload = vec![0u8; 64 * 1024];
        let send =
            tokio::spawn(async move { sender.send_frame(FrameKind::Control, &payload).await });

        let error = receiver.recv_frame().await.unwrap_err();
        send.await.unwrap().unwrap();
        match error {
            NetError::Protocol(ProtoError::FrameTooLarge {
                actual,
                limit,
                kind,
            }) => {
                assert_eq!(actual, 64 * 1024);
                assert_eq!(limit, tandem_proto::frame::MAX_PREAUTH_PAYLOAD);
                assert_eq!(kind, FrameKind::Control);
            }
            other => panic!("expected a pre-auth size rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pre_auth_handshake_within_the_limit_passes() {
        let (a, b) = tokio::io::duplex(8 * 1024);
        let mut sender = Session::new(a);
        let mut receiver = Session::new(b);
        let payload = vec![7u8; 4 * 1024];
        sender
            .send_frame(FrameKind::Handshake, &payload)
            .await
            .unwrap();

        let frame = receiver.recv_frame().await.unwrap();
        assert_eq!(frame.kind, FrameKind::Handshake);
        assert_eq!(frame.payload.len(), payload.len());
        assert!(!receiver.is_authenticated());
    }

    #[tokio::test]
    async fn full_limits_apply_after_authentication_in_both_directions() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let mut secondary = Session::new(a);
        let mut primary = Session::new(b);

        secondary
            .send_message(&Message::Authenticate {
                credential: Credential::Token("00".repeat(32)),
            })
            .await
            .unwrap();
        assert!(matches!(
            primary.recv_message().await.unwrap(),
            Message::Authenticate { .. }
        ));

        primary
            .send_message(&Message::AuthResult {
                ok: true,
                token: None,
                reason: None,
                code: None,
            })
            .await
            .unwrap();
        assert!(primary.is_authenticated());
        assert!(matches!(
            secondary.recv_message().await.unwrap(),
            Message::AuthResult { ok: true, .. }
        ));
        assert!(secondary.is_authenticated());

        let payload = vec![1u8; 64 * 1024];
        secondary
            .send_frame(FrameKind::Control, &payload)
            .await
            .unwrap();
        assert_eq!(
            primary.recv_frame().await.unwrap().payload.len(),
            payload.len()
        );

        primary
            .send_frame(FrameKind::Control, &payload)
            .await
            .unwrap();
        assert_eq!(
            secondary.recv_frame().await.unwrap().payload.len(),
            payload.len()
        );
    }

    #[tokio::test]
    async fn unsolicited_auth_result_does_not_lift_the_pre_auth_limit() {
        let (a, b) = tokio::io::duplex(256 * 1024);
        let mut rogue = Session::new(a);
        let mut primary = Session::new(b);

        // A client that never authenticated must not be able to declare
        // itself trusted and then send a large control frame.
        rogue
            .send_message(&Message::AuthResult {
                ok: true,
                token: None,
                reason: None,
                code: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            primary.recv_message().await.unwrap(),
            Message::AuthResult { ok: true, .. }
        ));
        assert!(!primary.is_authenticated());

        rogue
            .send_frame(FrameKind::Control, &vec![0u8; 64 * 1024])
            .await
            .unwrap();
        assert!(matches!(
            primary.recv_frame().await,
            Err(NetError::Protocol(ProtoError::FrameTooLarge { .. }))
        ));
    }
}
