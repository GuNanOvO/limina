//! JSON-line control protocol shared by the daemon, CLI, and bridge.

#![forbid(unsafe_code)]

use limina_proto::Side;
use serde::{Deserialize, Serialize};

/// Commands accepted on the daemon's Unix control socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    Enable,
    Disable,
    /// Cursor hint from the KWin bridge. Coordinates are relative to the
    /// active output.
    Edge {
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
}

impl Command {
    pub fn side(&self) -> Option<Side> {
        match self {
            Self::Edge { side, .. } => match side.as_str() {
                "left" => Some(Side::Left),
                "right" => Some(Side::Right),
                "top" => Some(Side::Top),
                "bottom" => Some(Side::Bottom),
                _ => None,
            },
            _ => None,
        }
    }

    /// Normalize the along-edge position to 0..=1000.
    pub fn along(&self) -> Option<u16> {
        match self {
            Self::Edge {
                side,
                x,
                y,
                width,
                height,
            } => {
                let (position, extent) = match side.as_str() {
                    "left" | "right" => (*y, *height),
                    "top" | "bottom" => (*x, *width),
                    _ => return None,
                };
                if extent <= 0 {
                    return None;
                }
                let clamped = position.clamp(0, extent);
                Some(((clamped as i64 * 1000) / extent as i64) as u16)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

impl Reply {
    pub fn ok(message: impl Into<String>, status: Option<Status>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            status,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            status: None,
        }
    }
}

/// Snapshot exposed by `limina status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub role: String,
    pub mode: String,
    pub lock: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub epoch: u32,
    pub enabled: bool,
    pub connected: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_command_round_trips_and_normalizes() {
        let command = Command::Edge {
            side: "right".to_owned(),
            x: 1920,
            y: 540,
            width: 1920,
            height: 1080,
        };
        assert_eq!(command.side(), Some(Side::Right));
        assert_eq!(command.along(), Some(500));
        let json = serde_json::to_string(&command).expect("encode");
        let decoded: Command = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, command);
    }

    #[test]
    fn invalid_side_and_extent_are_rejected() {
        let command = Command::Edge {
            side: "diagonal".to_owned(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        assert_eq!(command.side(), None);
        assert_eq!(command.along(), None);
    }

    #[test]
    fn status_round_trips() {
        let reply = Reply::ok(
            "running",
            Some(Status {
                role: "controlling".to_owned(),
                mode: "Held".to_owned(),
                lock: "Unlocked".to_owned(),
                peer: Some("01010101010101010101010101010101".to_owned()),
                epoch: 3,
                enabled: true,
                connected: true,
            }),
        );
        let json = serde_json::to_string(&reply).expect("encode");
        let decoded: Reply = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, reply);
    }
}
