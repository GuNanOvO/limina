//! Shared action-hotkey bindings used by settings, IPC, node, and agent.

use serde::{Deserialize, Serialize};

/// Maximum number of user-configured action hotkeys persisted and accepted.
pub const MAX_ACTION_HOTKEYS: usize = 16;

/// A local action triggered by a physical shortcut or mouse side button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HotkeyAction {
    JumpPeer { peer_id: String },
    NextPeer,
    ReturnHome,
    ToggleEdgeSuppress,
    ToggleCapture,
    ToggleGameMode,
}

impl HotkeyAction {
    /// Stable action name for diagnostics and duplicate detection.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::JumpPeer { .. } => "jump_peer",
            Self::NextPeer => "next_peer",
            Self::ReturnHome => "return_home",
            Self::ToggleEdgeSuppress => "toggle_edge_suppress",
            Self::ToggleCapture => "toggle_capture",
            Self::ToggleGameMode => "toggle_game_mode",
        }
    }

    /// Whether two entries target the same action (same peer for jumps).
    pub fn same_action(&self, other: &Self) -> bool {
        if let (Self::JumpPeer { peer_id: left }, Self::JumpPeer { peer_id: right }) = (self, other)
        {
            return left.eq_ignore_ascii_case(right);
        }
        if matches!(self, Self::JumpPeer { .. }) || matches!(other, Self::JumpPeer { .. }) {
            return false;
        }
        self.kind() == other.kind()
    }
}

/// One configured shortcut bound to a local action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionHotkeyBinding {
    pub shortcut: String,
    pub action: HotkeyAction,
}
