//! Runtime input telemetry, pointer coalescing state, and timer lifetime.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use limina_input::HighResTimerGuard;
use limina_input::coalesce::PointerCoalescer;
use limina_ipc::Status;
use limina_node::input_state::RttEstimator;
use limina_proto::{InputEvent, PeerId};

#[derive(Default)]
pub(crate) struct InputTelemetry {
    pub(crate) last_applied: Option<(PeerId, u64, u64)>,
    pub(crate) latency: VecDeque<u32>,
    pub(crate) rtt: HashMap<PeerId, RttEstimator>,
    pub(crate) mesh_rtt: HashMap<PeerId, (u32, u32)>,
    pub(crate) mesh_loss: HashMap<PeerId, f64>,
    pub(crate) pointer: PointerCoalescer,
    pub(crate) pointer_owner: Option<(PeerId, u64)>,
    pub(crate) lease_heartbeat_ms: u64,
    pub(crate) service_mode: bool,
    pub(crate) sas_armed: HashSet<PeerId>,
    pub(crate) lock_armed: HashSet<PeerId>,
    /// Highest accepted session generation per peer; stale old-session events
    /// are dropped after deterministic replacement.
    pub(crate) peer_generations: HashMap<PeerId, u64>,
    /// Local helper batches never share the mesh sequence namespace.
    pub(crate) local_seq: u64,
    /// Lease epoch that owns `Runtime::seq` (discrete Lane 1 sequences).
    pub(crate) outbound_seq_epoch: Option<u64>,
    /// Independent Lane 0 pointer sequence and its lease epoch.
    pub(crate) pointer_seq: u64,
    pub(crate) pointer_seq_epoch: Option<u64>,
    pub(crate) high_res_timer: Option<HighResTimerGuard>,
    pub(crate) last_lease_activity_ms: Option<u64>,
    pub(crate) rdp_session_active: bool,
    pub(crate) input_conflict_warning: Option<String>,
    pub(crate) action_hotkeys: crate::action_hotkeys::ActionHotkeyDetector,
    pub(crate) game_mode: crate::game_mode::GameModeState,
}

impl InputTelemetry {
    pub(crate) const IDLE_ACTIVITY_WINDOW_MS: u64 = 120_000;

    pub(crate) fn mark_activity(&mut self, now_ms: u64) {
        self.last_lease_activity_ms = Some(now_ms);
    }

    pub(crate) fn note_activity(&mut self, event: &InputEvent, now_ms: u64) {
        if event.kind != 0 {
            self.last_lease_activity_ms = Some(now_ms);
        }
    }

    pub(crate) fn note_events(&mut self, events: &[InputEvent], now_ms: u64) {
        if events.iter().any(|event| event.kind != 0) {
            self.last_lease_activity_ms = Some(now_ms);
        }
    }

    pub(crate) fn clear_lease_activity(&mut self) {
        self.last_lease_activity_ms = None;
    }

    pub(crate) fn inhibit_idle_desired(
        &self,
        enabled: bool,
        active_lease: bool,
        gate_open: bool,
        now_ms: u64,
    ) -> bool {
        enabled
            && active_lease
            && gate_open
            && self
                .last_lease_activity_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < Self::IDLE_ACTIVITY_WINDOW_MS)
    }

    pub(crate) fn sync_high_res_timer(&mut self, active: bool) {
        HighResTimerGuard::sync(&mut self.high_res_timer, active);
    }

    pub(crate) fn queue_pointer(&mut self, target: PeerId, epoch: u64, events: &[InputEvent]) {
        if self
            .pointer_owner
            .is_some_and(|(owner_target, owner_epoch)| {
                owner_target != target || owner_epoch != epoch
            })
        {
            self.pointer.clear();
        }
        let rttvar_ms = self
            .rtt
            .get(&target)
            .and_then(|estimator| estimator.rttvar_ms())
            .unwrap_or(0.0);
        let loss_hint = self.mesh_loss.get(&target).copied().unwrap_or(0.0);
        self.pointer.set_link_stats(rttvar_ms, loss_hint);
        self.pointer.push(events, Instant::now());
        self.pointer_owner = Some((target, epoch));
    }

    pub(crate) fn update_mesh_rtt(&mut self, peer: PeerId, srtt_ms: f64, rttvar_ms: f64) -> bool {
        let srtt = srtt_ms.round().clamp(0.0, f64::from(u32::MAX)) as u32;
        let rttvar = rttvar_ms.round().clamp(0.0, f64::from(u32::MAX)) as u32;
        let Some((old_srtt, old_rttvar)) = self.mesh_rtt.get(&peer).copied() else {
            self.mesh_rtt.insert(peer, (srtt, rttvar));
            return true;
        };
        let next_srtt = significant_rtt_change(old_srtt, srtt).then_some(srtt);
        let next_rttvar = significant_rtt_change(old_rttvar, rttvar).then_some(rttvar);
        if next_srtt.is_none() && next_rttvar.is_none() {
            return false;
        }
        self.mesh_rtt.insert(
            peer,
            (
                next_srtt.unwrap_or(old_srtt),
                next_rttvar.unwrap_or(old_rttvar),
            ),
        );
        true
    }

    pub(crate) fn write_pointer_pacing(&self, status: &mut Status) {
        let window_us = (self.pointer.window_ms() * 1000.0)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        let rate_pps = self
            .pointer
            .rate_pps()
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32;
        status.pointer_window_us = Some(window_us);
        status.pointer_rate_pps = Some(rate_pps);
    }
}

fn significant_rtt_change(previous: u32, current: u32) -> bool {
    let delta = previous.abs_diff(current);
    delta >= 2 || (previous == 0 && current > 0) || delta.saturating_mul(5) >= previous
}

pub(crate) fn percentile(sorted: &[u32], percentile: u32) -> Option<u32> {
    if sorted.is_empty() {
        return None;
    }
    let index = (sorted.len().saturating_sub(1) as u64 * u64::from(percentile) / 100) as usize;
    sorted.get(index).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_inhibit_requires_recent_input_and_open_gate() {
        let mut telemetry = InputTelemetry::default();
        let key = InputEvent {
            kind: 1,
            code: 29,
            value: 1,
        };
        assert_eq!(InputTelemetry::IDLE_ACTIVITY_WINDOW_MS, 120_000);
        assert!(!telemetry.inhibit_idle_desired(true, true, true, 1_000));
        telemetry.note_activity(&key, 1_000);
        assert!(telemetry.inhibit_idle_desired(true, true, true, 1_000));
        assert!(telemetry.inhibit_idle_desired(true, true, true, 120_999));
        assert!(!telemetry.inhibit_idle_desired(true, true, true, 121_000));
        assert!(!telemetry.inhibit_idle_desired(false, true, true, 1_000));
        assert!(!telemetry.inhibit_idle_desired(true, false, true, 1_000));
        assert!(!telemetry.inhibit_idle_desired(true, true, false, 1_000));
        telemetry.clear_lease_activity();
        assert!(!telemetry.inhibit_idle_desired(true, true, true, 1_000));
    }

    #[test]
    fn high_res_timer_follows_outbound_lifetime() {
        let mut telemetry = InputTelemetry::default();
        telemetry.sync_high_res_timer(true);
        assert!(telemetry.high_res_timer.is_some());
        telemetry.sync_high_res_timer(false);
        assert!(telemetry.high_res_timer.is_none());
    }

    #[test]
    fn mesh_rtt_updates_respect_deadband_and_quantize_changes() {
        let mut telemetry = InputTelemetry::default();
        let peer = PeerId([1; 16]);
        assert!(telemetry.update_mesh_rtt(peer, 20.4, 4.4));
        assert_eq!(telemetry.mesh_rtt.get(&peer), Some(&(20, 4)));
        assert!(!telemetry.update_mesh_rtt(peer, 21.4, 4.4));
        assert_eq!(telemetry.mesh_rtt.get(&peer), Some(&(20, 4)));
        assert!(telemetry.update_mesh_rtt(peer, 22.0, 4.0));
        assert_eq!(telemetry.mesh_rtt.get(&peer), Some(&(22, 4)));
        assert!(!telemetry.update_mesh_rtt(peer, 23.0, 4.0));
        assert_eq!(telemetry.mesh_rtt.get(&peer), Some(&(22, 4)));
        assert!(telemetry.update_mesh_rtt(peer, 24.0, 4.0));
        assert_eq!(telemetry.mesh_rtt.get(&peer), Some(&(24, 4)));
        assert!(significant_rtt_change(4, 5));
        assert!(!significant_rtt_change(20, 21));
    }

    #[test]
    fn pointer_pacing_reports_integer_microseconds_and_rate() {
        let telemetry = InputTelemetry::default();
        let mut status = Status::default();
        telemetry.write_pointer_pacing(&mut status);
        assert_eq!(status.pointer_window_us, Some(1000));
        assert_eq!(status.pointer_rate_pps, Some(1000));
    }
}
