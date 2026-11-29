//! Versioned wire messages for Limina.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;

/// Features a peer is willing to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub edge_switch: bool,
    pub remote_unlock: bool,
    pub clipboard: bool,
}

/// First message exchanged after the transport is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub capabilities: Capabilities,
}

/// Screen side on which the pointer left a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// Application-level messages. Input events are added by the platform layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    Hello(Hello),
    EdgeCrossed { side: Side },
    Heartbeat(u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_round_trips() {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            capabilities: Capabilities {
                edge_switch: true,
                remote_unlock: true,
                clipboard: false,
            },
        };
        let encoded = postcard::to_allocvec(&hello).expect("encode");
        let decoded: Hello = postcard::from_bytes(&encoded).expect("decode");
        assert_eq!(hello, decoded);
    }

    #[test]
    fn message_round_trips() {
        let message = Message::EdgeCrossed { side: Side::Left };
        let encoded = postcard::to_allocvec(&message).expect("encode");
        let decoded: Message = postcard::from_bytes(&encoded).expect("decode");
        assert_eq!(message, decoded);
    }
}
