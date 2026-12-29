//! Transient manual relative pointer / game mode state.
//!
//! The mode is memory-only and requires an active outbound lease. While
//! enabled, the source sends pointer scale 1000 and edge suppression to the
//! active target, and restores the normal operator policy on every exit path.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use limina_node::input_state::PointerLeasePolicy;
use limina_proto::PeerId;

/// Scale used by the target while game mode bypasses source-side scaling.
pub const GAME_POINTER_SCALE_MILLI: u16 = 1000;

/// Memory-only game mode latch bound to one outbound target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GameModeState {
    target: Option<PeerId>,
}

impl GameModeState {
    pub fn is_active(&self) -> bool {
        self.target.is_some()
    }

    pub fn is_active_for(&self, peer: PeerId) -> bool {
        self.target == Some(peer)
    }

    /// Enable for `target`. Returns true when the state changed.
    pub fn enable(&mut self, target: PeerId) -> bool {
        if self.target == Some(target) {
            return false;
        }
        self.target = Some(target);
        true
    }

    /// Disable and return whether it was active (and optionally which target).
    pub fn disable(&mut self) -> Option<PeerId> {
        self.target.take()
    }
}

/// Apply the game-mode overrides to an operator pointer policy. Exiting
/// restores the normal policy with explicit `suppress_edges = Some(false)`.
pub fn policy_for_target(mut policy: PointerLeasePolicy, active: bool) -> PointerLeasePolicy {
    if active {
        policy.pointer_scale_milli = Some(GAME_POINTER_SCALE_MILLI);
        policy.suppress_edges = Some(true);
    } else {
        policy.suppress_edges = Some(false);
    }
    policy
}

/// Whether the target edge router must ignore return/handoff edges under an
/// inbound policy. Missing field defaults to false for older peers.
pub fn edges_suppressed_for_target(policy: PointerLeasePolicy) -> bool {
    policy.suppress_edges == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(byte: u8) -> PeerId {
        PeerId([byte; 16])
    }

    #[test]
    fn state_is_bound_to_the_active_target_and_clears_on_disable() {
        let mut state = GameModeState::default();
        assert!(!state.is_active());
        assert!(state.enable(peer(2)));
        assert!(!state.enable(peer(2)));
        assert!(state.is_active_for(peer(2)));
        assert!(!state.is_active_for(peer(3)));
        assert_eq!(state.disable(), Some(peer(2)));
        assert!(!state.is_active());
        assert_eq!(state.disable(), None);
    }

    #[test]
    fn policy_overrides_scale_and_edge_suppression_then_restores() {
        let operator = PointerLeasePolicy {
            edge_push_px: Some(60),
            edge_dwell_ms: Some(120),
            corner_deadzone_px: Some(28),
            pointer_scale_milli: Some(1500),
            pause_edge_while_modifier_held: true,
            suppress_edges: None,
        };
        let active = policy_for_target(operator, true);
        assert_eq!(active.pointer_scale_milli, Some(1000));
        assert_eq!(active.suppress_edges, Some(true));
        assert!(edges_suppressed_for_target(active));
        assert_eq!(active.edge_push_px, Some(60));

        let restored = policy_for_target(operator, false);
        assert_eq!(restored.pointer_scale_milli, Some(1500));
        assert_eq!(restored.suppress_edges, Some(false));
        assert!(!edges_suppressed_for_target(restored));
    }
}
