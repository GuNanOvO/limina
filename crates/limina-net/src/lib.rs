//! Async framed transport and handshake for Limina.

#![forbid(unsafe_code)]

use std::fmt;
use std::io::ErrorKind;

use limina_proto::{
    Capabilities, FrameError, HEADER_LEN, Hello, HelloAck, MAGIC, MAX_FRAME, Message,
    PROTOCOL_VERSION, PeerId, Role, decode_frame, encode_frame,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug)]
pub enum NetError {
    Io(std::io::Error),
    Protocol(FrameError),
    VersionMismatch { expected: u16, got: u16 },
    RoleMismatch { expected: Role, got: Role },
    UnexpectedMessage(&'static str),
    CapabilityNotSubset,
    Closed,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Protocol(err) => write!(f, "protocol error: {err}"),
            Self::VersionMismatch { expected, got } => {
                write!(
                    f,
                    "protocol version mismatch: expected {expected}, got {got}"
                )
            }
            Self::RoleMismatch { expected, got } => {
                write!(f, "role mismatch: expected {expected:?}, got {got:?}")
            }
            Self::UnexpectedMessage(expected) => {
                write!(f, "unexpected message; expected {expected}")
            }
            Self::CapabilityNotSubset => write!(f, "peer selected unsupported capabilities"),
            Self::Closed => write!(f, "connection closed"),
        }
    }
}

impl std::error::Error for NetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Protocol(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for NetError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<FrameError> for NetError {
    fn from(value: FrameError) -> Self {
        Self::Protocol(value)
    }
}

pub async fn write_frame<W>(writer: &mut W, message: &Message) -> Result<(), NetError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = encode_frame(message).map_err(NetError::Protocol)?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R>(reader: &mut R) -> Result<Message, NetError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Err(NetError::Closed),
        Err(err) => return Err(NetError::Io(err)),
    }

    if header[0] != MAGIC[0] || header[1] != MAGIC[1] {
        return Err(NetError::Protocol(FrameError::BadMagic));
    }
    let version = u16::from_be_bytes([header[2], header[3]]);
    if version != PROTOCOL_VERSION {
        return Err(NetError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: version,
        });
    }
    let body_len = u16::from_be_bytes([header[6], header[7]]) as usize;
    if body_len > MAX_FRAME {
        return Err(NetError::Protocol(FrameError::TooLarge));
    }

    let mut body = vec![0u8; body_len];
    match reader.read_exact(&mut body).await {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Err(NetError::Closed),
        Err(err) => return Err(NetError::Io(err)),
    }

    let mut frame = Vec::with_capacity(HEADER_LEN + body_len);
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&body);
    let (message, consumed) = decode_frame(&frame)?;
    if consumed != frame.len() {
        return Err(NetError::Protocol(FrameError::TrailingBytes));
    }
    Ok(message)
}

/// Result of a successful handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerSession {
    pub peer: PeerId,
    pub common_caps: Capabilities,
    pub epoch: u32,
}

/// Controller side: send `Hello`, require `HelloAck` before any input.
pub async fn controller_handshake<S>(stream: &mut S, hello: Hello) -> Result<PeerSession, NetError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(NetError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: hello.protocol_version,
        });
    }
    if hello.role != Role::Controlling {
        return Err(NetError::RoleMismatch {
            expected: Role::Controlling,
            got: hello.role,
        });
    }

    write_frame(stream, &Message::Hello(hello)).await?;
    match read_frame(stream).await? {
        Message::HelloAck(ack) => {
            if ack.protocol_version != PROTOCOL_VERSION {
                return Err(NetError::VersionMismatch {
                    expected: PROTOCOL_VERSION,
                    got: ack.protocol_version,
                });
            }
            if !hello.capabilities.contains(ack.common_caps) {
                return Err(NetError::CapabilityNotSubset);
            }
            Ok(PeerSession {
                peer: ack.peer_id,
                common_caps: ack.common_caps,
                epoch: ack.epoch,
            })
        }
        _ => Err(NetError::UnexpectedMessage("HelloAck")),
    }
}

/// Controlled side: read `Hello`, select common capabilities, send `HelloAck`.
pub async fn controlled_handshake<S>(
    stream: &mut S,
    hello: Hello,
    epoch: u32,
) -> Result<PeerSession, NetError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(NetError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: hello.protocol_version,
        });
    }
    if hello.role != Role::Controlled {
        return Err(NetError::RoleMismatch {
            expected: Role::Controlled,
            got: hello.role,
        });
    }

    let remote = match read_frame(stream).await? {
        Message::Hello(remote) => remote,
        _ => return Err(NetError::UnexpectedMessage("Hello")),
    };
    if remote.protocol_version != PROTOCOL_VERSION {
        return Err(NetError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: remote.protocol_version,
        });
    }
    if remote.role != Role::Controlling {
        return Err(NetError::RoleMismatch {
            expected: Role::Controlling,
            got: remote.role,
        });
    }

    let common_caps = hello.capabilities.intersection(remote.capabilities);
    let ack = HelloAck {
        protocol_version: PROTOCOL_VERSION,
        peer_id: hello.peer_id,
        common_caps,
        epoch,
    };
    write_frame(stream, &Message::HelloAck(ack)).await?;
    Ok(PeerSession {
        peer: remote.peer_id,
        common_caps,
        epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{Bounds, DeviceClass, Side};
    use tokio::io::duplex;

    fn hello(role: Role, peer: u8, caps: Capabilities) -> Hello {
        Hello {
            protocol_version: PROTOCOL_VERSION,
            role,
            peer_id: PeerId([peer; 16]),
            nonce: [1; 16],
            bounds: Bounds::default(),
            scale_milli: 1000,
            capabilities: caps,
            device_class: DeviceClass::RelativePointer,
        }
    }

    #[tokio::test]
    async fn frame_round_trips_over_duplex() {
        let (mut writer, mut reader) = duplex(4096);
        let message = Message::EdgeCrossed(limina_proto::EdgeCrossed {
            peer: PeerId([3; 16]),
            side: Side::Left,
            along: 500,
            epoch: 4,
            seq: 7,
        });
        write_frame(&mut writer, &message).await.expect("write");
        let decoded = read_frame(&mut reader).await.expect("read");
        assert_eq!(decoded, message);
    }

    #[tokio::test]
    async fn clean_eof_is_closed() {
        let (writer, mut reader) = duplex(16);
        drop(writer);
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(NetError::Closed)
        ));
    }

    #[tokio::test]
    async fn bad_magic_is_rejected() {
        let (mut writer, mut reader) = duplex(16);
        let mut header = [0u8; HEADER_LEN];
        header[0] = b'X';
        header[1] = b'M';
        header[2..4].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        writer.write_all(&header).await.expect("write");
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(NetError::Protocol(FrameError::BadMagic))
        ));
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_allocation() {
        let (mut writer, mut reader) = duplex(16);
        let mut header = [0u8; HEADER_LEN];
        header[0..2].copy_from_slice(&MAGIC);
        header[2..4].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        header[6..8].copy_from_slice(&(MAX_FRAME as u16 + 1).to_be_bytes());
        writer.write_all(&header).await.expect("write");
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(NetError::Protocol(FrameError::TooLarge))
        ));
    }

    #[tokio::test]
    async fn handshake_succeeds() {
        let (mut controller, mut controlled) = duplex(4096);
        let controller_hello = hello(Role::Controlling, 1, Capabilities::EDGE_SWITCH);
        let controlled_hello = hello(
            Role::Controlled,
            2,
            Capabilities::EDGE_SWITCH.union(Capabilities::REMOTE_UNLOCK),
        );

        let controlled_task = tokio::spawn(async move {
            controlled_handshake(&mut controlled, controlled_hello, 7).await
        });

        let controller_session = controller_handshake(&mut controller, controller_hello)
            .await
            .expect("controller handshake");
        let controlled_session = controlled_task
            .await
            .expect("task join")
            .expect("controlled handshake");

        assert_eq!(controller_session.peer, PeerId([2; 16]));
        assert_eq!(controlled_session.peer, PeerId([1; 16]));
        assert_eq!(controller_session.common_caps, Capabilities::EDGE_SWITCH);
        assert_eq!(controller_session.epoch, 7);
        assert_eq!(controlled_session.epoch, 7);
        assert_eq!(
            controller_session.common_caps,
            controlled_session.common_caps
        );
    }

    #[tokio::test]
    async fn controller_rejects_wrong_role() {
        let (mut controller, _controlled) = duplex(4096);
        let err = controller_handshake(
            &mut controller,
            hello(Role::Controlled, 1, Capabilities::empty()),
        )
        .await
        .expect_err("role must be rejected");
        assert!(matches!(err, NetError::RoleMismatch { .. }));
    }

    #[tokio::test]
    async fn controlled_rejects_wrong_role() {
        let (mut controller, mut controlled) = duplex(4096);
        let bad = hello(Role::Controlled, 1, Capabilities::empty());
        let controlled_task = tokio::spawn(async move {
            controlled_handshake(
                &mut controlled,
                hello(Role::Controlled, 2, Capabilities::empty()),
                1,
            )
            .await
        });
        write_frame(&mut controller, &Message::Hello(bad))
            .await
            .expect("write");
        let err = controlled_task
            .await
            .expect("join")
            .expect_err("role must be rejected");
        assert!(matches!(err, NetError::RoleMismatch { .. }));
    }

    #[tokio::test]
    async fn version_mismatch_is_rejected() {
        let (mut controller, _controlled) = duplex(4096);
        let mut bad = hello(Role::Controlling, 1, Capabilities::empty());
        bad.protocol_version = PROTOCOL_VERSION + 1;
        let err = controller_handshake(&mut controller, bad)
            .await
            .expect_err("version must be rejected");
        assert!(matches!(err, NetError::VersionMismatch { .. }));
    }
}
