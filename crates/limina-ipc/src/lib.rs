//! JSON-line control protocol shared by the daemon, CLI, and bridge.

#![forbid(unsafe_code)]

use limina_proto::{LayoutAnnounce, OutputAnnounce, Side, TopologyAnnounce};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Resolve the daemon control socket. A root-owned system daemon uses
/// `/run/limina/control.sock`; a per-user development daemon falls back to
/// `$XDG_RUNTIME_DIR/limina/control.sock`.
pub fn default_control_socket() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LIMINA_CONTROL_SOCKET") {
        return Some(PathBuf::from(path));
    }
    let system = PathBuf::from("/run/limina/control.sock");
    // The packaged system unit may not have created its socket yet (for
    // example the tray autostarts before the first-run setup). Prefer the
    // system path whenever the packaged unit is installed, otherwise a
    // graphical bootstrap would get stuck on the per-user development path.
    let system_unit = Path::new("/etc/systemd/system/limina-system.service");
    if system.exists() || system_unit.exists() {
        return Some(system);
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|runtime| PathBuf::from(runtime).join("limina/control.sock"))
}

/// Commands accepted on the daemon's Unix control socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Status,
    /// Create a new network. It becomes active only when none is active.
    NetworkCreate {
        name: Option<String>,
    },
    /// Make a stored network active. Capture stays suspended until Resume.
    NetworkActivate {
        id: String,
    },
    /// Leave a network and delete its local memberships. The id must still be
    /// the active network when the daemon processes the request.
    NetworkLeave {
        network: String,
    },
    /// Dissolve a network for every member (tombstoned).
    NetworkClose {
        network: String,
    },
    /// Replace the active network's topology. The daemon stamps the author.
    SetTopology {
        topology: TopologyAnnounce,
    },
    /// Current monitor topology reported by the compositor.
    ReportOutputs {
        outputs: Vec<OutputAnnounce>,
    },
    /// Cursor is within the approach zone of an outer edge. The daemon may
    /// open local device handles, but must not grab or forward input yet.
    EdgePrepare,
    /// Cursor hint from the KWin bridge. Coordinates are relative to the
    /// active output.
    Edge {
        #[serde(default)]
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Controlled side: generate a one-time code and wait for one controller.
    PairStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listen: Option<String>,
    },
    /// Replace the local N-machine layout graph.
    Layout {
        announce: LayoutAnnounce,
    },
    /// Controller side: connect to a peer's pairing listener and enter its code.
    PairConnect {
        connect: String,
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Cancel a pending pairing listener.
    PairCancel,
    /// Claim focus on this node and broadcast the new generation.
    TakeFocus,
    /// Drop all mesh sessions and let the reconnect loop dial again.
    Reconnect,
    /// Stop local capture and forwarding; release the helper's grabs.
    Suspend,
    /// Re-enable local capture and forwarding.
    Resume,
    /// Stop helper capture and exit the daemon and helper cleanly.
    Shutdown,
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

    pub fn output(&self) -> u16 {
        match self {
            Self::Edge { output, .. } => *output,
            _ => 0,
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
                ..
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyCode {
    CommandTooLarge,
    InvalidCommand,
    OutputsRejected,
    LayoutNotPersisted,
    LayoutRejected,
    DaemonStopped,
    InvalidEdgeHint,
    PairingInvalidAddress,
    PairingListenFailed,
    PairingAddressFailed,
    NetworkSetupFailed,
    PairingCodeFailed,
    PairingCodeInvalid,
    PairingConnectFailed,
    PairingConnectTimeout,
    PairingReservedNetwork,
    PeerStoreFailed,
    NetworkJoinFailed,
    PairingFailed,
    PairingHandshakeTimeout,
    CaptureSuspended,
    EntryEdgeSuppressed,
    FocusNotLocal,
    NoPeerOnEdge,
    EdgePeerDisconnected,
    NetworkNotActive,
    NoActiveNetwork,
    TopologyMembersMismatch,
    TopologyRejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ReplyCode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

impl Reply {
    pub fn ok(message: impl Into<String>, status: Option<Status>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            code: None,
            params: BTreeMap::new(),
            status,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            code: None,
            params: BTreeMap::new(),
            status: None,
        }
    }

    pub fn coded(code: ReplyCode, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            code: Some(code),
            params: BTreeMap::new(),
            status: None,
        }
    }

    pub fn with_param(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }
}

/// Snapshot exposed by `limina status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub role: String,
    #[serde(default)]
    pub local_peer_id: String,
    pub mode: String,
    pub lock: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub epoch: u32,
    pub enabled: bool,
    pub connected: bool,
    #[serde(default)]
    pub armed: bool,
    #[serde(default)]
    pub arm_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_revision: Option<u64>,
    /// Pairing/session address this daemon was started with, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_target: Option<String>,
    /// Whether the per-boot input gate is bypassed by `--allow-unenabled`.
    #[serde(default)]
    pub auto_enable: bool,
    /// Whether this daemon permits remote unlock.
    #[serde(default)]
    pub remote_unlock: bool,
    /// Retained for older status readers; the symmetric node does not use it.
    #[serde(default)]
    pub require_arm: bool,
    #[serde(default)]
    pub seat: String,
    /// Paired peers known to the daemon, with live connection state when available.
    #[serde(default)]
    pub peers: Vec<PeerView>,
    /// Current local edge graph, when one has been loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutAnnounce>,
    /// Active network id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_network: Option<String>,
    /// Every stored network, including closed tombstones.
    #[serde(default)]
    pub networks: Vec<NetworkView>,
    /// Network-wide topology for the active network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
    /// Per-node monitor geometry, including peers, for the 2D layout canvas.
    #[serde(default)]
    pub peer_outputs: Vec<PeerOutputs>,
    #[serde(default)]
    pub pairing_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_result: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerOutputs {
    pub peer_id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub outputs: Vec<OutputAnnounce>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerView {
    pub peer_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default)]
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkView {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub closed: bool,
    pub membership_epoch: u64,
    pub members: Vec<PeerView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
}

/// A pending pairing listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingInfo {
    pub code: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_command_round_trips_and_normalizes() {
        let command = Command::Edge {
            output: 0,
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
            output: 0,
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
    fn reply_codes_round_trip_without_breaking_legacy_payloads() {
        let reply = Reply::coded(ReplyCode::NoActiveNetwork, "no active network")
            .with_param("network", "home");
        let json = serde_json::to_string(&reply).expect("encode");
        let decoded: Reply = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, reply);
        assert_eq!(decoded.code, Some(ReplyCode::NoActiveNetwork));
        assert_eq!(
            decoded.params.get("network").map(String::as_str),
            Some("home")
        );

        let legacy: Reply =
            serde_json::from_str(r#"{"ok":false,"message":"legacy","status":null}"#)
                .expect("legacy decode");
        assert_eq!(legacy.code, None);
        assert!(legacy.params.is_empty());
        assert_eq!(legacy.message, "legacy");
    }

    #[test]
    fn pairing_commands_round_trip() {
        for command in [
            Command::PairStart {
                listen: Some("0.0.0.0:7382".to_owned()),
            },
            Command::PairStart { listen: None },
            Command::PairConnect {
                connect: "peer.example:7382".to_owned(),
                code: "12345678".to_owned(),
                name: Some("laptop".to_owned()),
            },
            Command::PairCancel,
            Command::ReportOutputs {
                outputs: vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            },
            Command::TakeFocus,
            Command::Reconnect,
            Command::Suspend,
            Command::Resume,
        ] {
            let json = serde_json::to_string(&command).expect("encode");
            let decoded: Command = serde_json::from_str(&json).expect("decode");
            assert_eq!(decoded, command);
        }
    }

    #[test]
    fn layout_command_round_trips() {
        let command = Command::Layout {
            announce: limina_proto::LayoutAnnounce {
                revision: 4,
                outputs: vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
                edges: vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: limina_proto::PeerId([3; 16]),
                    to_output: 0,
                }],
            },
        };
        let json = serde_json::to_string(&command).expect("encode");
        let decoded: Command = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, command);
    }

    #[test]
    fn status_round_trips() {
        let reply = Reply::ok(
            "running",
            Some(Status {
                role: "node".to_owned(),
                local_peer_id: "01010101010101010101010101010101".to_owned(),
                mode: "Focus: self".to_owned(),
                lock: "Unlocked".to_owned(),
                peer: Some("01010101010101010101010101010101".to_owned()),
                epoch: 3,
                enabled: true,
                connected: true,
                armed: false,
                arm_required: true,
                layout_revision: Some(3),
                session_target: Some("192.0.2.20:7381".to_owned()),
                auto_enable: true,
                remote_unlock: true,
                require_arm: true,
                seat: "seat0".to_owned(),
                peers: vec![PeerView {
                    peer_id: "01010101010101010101010101010101".to_owned(),
                    name: "desk".to_owned(),
                    address: Some("192.0.2.20:7381".to_owned()),
                    connected: true,
                }],
                layout: None,
                active_network: Some("01010101010101010101010101010101".to_owned()),
                networks: Vec::new(),
                topology: None,
                peer_outputs: Vec::new(),
                pairing_active: true,
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "127.0.0.1:7382".to_owned(),
                    network_id: None,
                    network_name: None,
                }),
                pairing_error: None,
                pairing_result: None,
            }),
        );
        let json = serde_json::to_string(&reply).expect("encode");
        let decoded: Reply = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, reply);
    }
}
