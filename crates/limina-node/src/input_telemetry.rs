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
    /// Highest mesh session generation currently accepted; events from older
    /// sessions are stale and ignored.
    pub(crate) mesh_generation: u64,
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
}

impl InputTelemetry {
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
    fn high_res_timer_follows_outbound_lifetime() {
        let mut telemetry = InputTelemetry::default();
        telemetry.sync_high_res_timer(true);
        assert!(telemetry.high_res_timer.is_some());
        telemetry.sync_high_res_timer(false);
        assert!(telemetry.high_res_timer.is_none());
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
