//! Runtime input telemetry, pointer coalescing state, and timer lifetime.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use limina_input::HighResTimerGuard;
use limina_input::coalesce::PointerCoalescer;
use limina_input::scroll::ScrollScaler;
use limina_input::windows_convert::{REL_HWHEEL, REL_WHEEL};
use limina_input::{EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES};
use limina_ipc::Status;
use limina_node::input_state::RttEstimator;
use limina_proto::{InputEvent, OutputAnnounce, PeerId, Side};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShakeMotionSource {
    CapturedFrame,
    LocalDelta,
}

#[derive(Default)]
pub(crate) struct InputTelemetry {
    pub(crate) last_applied: Option<(PeerId, u64, u64)>,
    pub(crate) latency: VecDeque<u32>,
    pub(crate) rtt: HashMap<PeerId, RttEstimator>,
    pub(crate) mesh_rtt: HashMap<PeerId, (u32, u32)>,
    pub(crate) mesh_loss: HashMap<PeerId, f64>,
    pub(crate) pointer: PointerCoalescer,
    pub(crate) pointer_owner: Option<(PeerId, u64)>,
    pub(crate) scroll_scaler: ScrollScaler,
    pub(crate) scroll_owner: Option<(PeerId, u64)>,
    pub(crate) lease_heartbeat_ms: u64,
    pub(crate) service_mode: bool,
    pub(crate) sas_armed: HashSet<PeerId>,
    pub(crate) touchpad_prefs: crate::touchpad_prefs::SharedTouchpadPrefs,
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
    pub(crate) shake_detector: limina_input::shake::ShakeDetector,
    pub(crate) shake_frame: (i32, i32),
    pub(crate) shake_last_feed: Option<(u64, i32, i32, ShakeMotionSource)>,
    pub(crate) last_local_cursor: Option<crate::locate_cursor::CursorPoint>,
    pub(crate) last_local_cursor_bounds: Option<(u16, u16)>,
    pub(crate) last_locate_at_ms: Option<u64>,
}

impl InputTelemetry {
    pub(crate) const IDLE_ACTIVITY_WINDOW_MS: u64 = 120_000;

    pub(crate) fn mark_activity(&mut self, now_ms: u64) {
        self.last_lease_activity_ms = Some(now_ms);
    }

    pub(crate) fn reset_shake(&mut self) {
        self.shake_detector.reset();
        self.shake_frame = (0, 0);
        self.shake_last_feed = None;
        self.last_locate_at_ms = None;
    }

    pub(crate) fn clear_local_cursor(&mut self) {
        self.last_local_cursor = None;
        self.last_local_cursor_bounds = None;
    }

    pub(crate) fn claim_locate_request(&mut self, now_ms: u64) -> bool {
        const MIN_INTERVAL_MS: u64 = 250;
        if self
            .last_locate_at_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < MIN_INTERVAL_MS)
        {
            return false;
        }
        self.last_locate_at_ms = Some(now_ms);
        true
    }

    pub(crate) fn record_local_cursor(
        &mut self,
        output: u16,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
    ) {
        self.last_local_cursor = Some(crate::locate_cursor::CursorPoint { output, x, y });
        self.last_local_cursor_bounds = (width > 0 && height > 0).then_some((width, height));
    }

    pub(crate) fn record_resolved_cursor(
        &mut self,
        outputs: &[OutputAnnounce],
        point: crate::locate_cursor::CursorPoint,
    ) {
        let Some(output) = outputs.iter().find(|output| output.id == point.output) else {
            return;
        };
        self.record_local_cursor(point.output, point.x, point.y, output.width, output.height);
    }

    pub(crate) fn record_edge_cursor(
        &mut self,
        outputs: &[OutputAnnounce],
        output_id: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    ) {
        let Some(output) = outputs.iter().find(|output| output.id == output_id) else {
            return;
        };
        if output.width == 0 || output.height == 0 {
            return;
        }
        let width = i32::from(output.width);
        let height = i32::from(output.height);
        let extent = match side {
            Side::Left | Side::Right => height,
            Side::Top | Side::Bottom => width,
        };
        let max = extent.saturating_sub(1);
        let coordinate = position
            .map(|value| value.clamp(0, max))
            .unwrap_or_else(|| (i32::from(along.min(1000)) * extent / 1000).clamp(0, max));
        let (x, y) = match side {
            Side::Left => (0, coordinate),
            Side::Right => (width.saturating_sub(1), coordinate),
            Side::Top => (coordinate, 0),
            Side::Bottom => (coordinate, height.saturating_sub(1)),
        };
        self.record_local_cursor(output_id, x, y, output.width, output.height);
    }

    fn move_local_cursor(&mut self, dx: i32, dy: i32) {
        let (Some(cursor), Some((width, height))) =
            (&mut self.last_local_cursor, self.last_local_cursor_bounds)
        else {
            return;
        };
        let max_x = i32::from(width).saturating_sub(1);
        let max_y = i32::from(height).saturating_sub(1);
        cursor.x = cursor.x.saturating_add(dx).clamp(0, max_x);
        cursor.y = cursor.y.saturating_add(dy).clamp(0, max_y);
    }

    pub(crate) fn observe_shake_event(&mut self, event: &InputEvent, now_ms: u64) -> bool {
        if event.kind == EV_REL {
            match event.code {
                0 => self.shake_frame.0 = self.shake_frame.0.saturating_add(event.value),
                1 => self.shake_frame.1 = self.shake_frame.1.saturating_add(event.value),
                _ => {}
            }
            return false;
        }
        if event.kind == 0 && event.code == 0 {
            let (dx, dy) = std::mem::take(&mut self.shake_frame);
            return self.push_shake_motion(now_ms, dx, dy, ShakeMotionSource::CapturedFrame);
        }
        false
    }

    pub(crate) fn observe_local_pointer_delta(&mut self, now_ms: u64, dx: i32, dy: i32) -> bool {
        self.push_shake_motion(now_ms, dx, dy, ShakeMotionSource::LocalDelta)
    }

    fn push_shake_motion(
        &mut self,
        now_ms: u64,
        dx: i32,
        dy: i32,
        source: ShakeMotionSource,
    ) -> bool {
        if dx == 0 && dy == 0 {
            return false;
        }
        if let Some((last_ms, last_dx, last_dy, last_source)) = self.shake_last_feed
            && last_source != source
            && now_ms.saturating_sub(last_ms) <= 2
            && last_dx == dx
            && last_dy == dy
        {
            return false;
        }
        self.shake_last_feed = Some((now_ms, dx, dy, source));
        self.move_local_cursor(dx, dy);
        self.shake_detector.push(now_ms, dx, dy)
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

    pub(crate) fn reset_scroll_scaler(&mut self) {
        self.scroll_scaler.reset();
        self.scroll_owner = None;
    }

    pub(crate) fn apply_outbound_scroll(
        &mut self,
        target: PeerId,
        epoch: u64,
        scale_milli: u16,
        invert: bool,
        events: &mut Vec<InputEvent>,
    ) {
        if self.scroll_owner != Some((target, epoch)) {
            self.scroll_scaler.reset();
            self.scroll_owner = Some((target, epoch));
        }
        if !contains_scroll_events(events) {
            return;
        }
        let scale_milli = scale_milli.clamp(200, 5000);
        let scaled = self
            .scroll_scaler
            .apply(events.as_slice(), scale_milli, invert);
        *events = scaled;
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

pub(crate) fn contains_scroll_events(events: &[InputEvent]) -> bool {
    events.iter().any(|event| {
        event.kind == EV_REL
            && matches!(
                event.code,
                REL_WHEEL | REL_HWHEEL | REL_WHEEL_HI_RES | REL_HWHEEL_HI_RES
            )
    })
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
    fn shake_frames_and_local_deltas_trigger_once() {
        let mut telemetry = InputTelemetry::default();
        let rel_x = |value| InputEvent {
            kind: EV_REL,
            code: 0,
            value,
        };
        let sys = || InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let mut triggered = false;
        for (index, dx) in [40, -40, 40, -40, 40].into_iter().enumerate() {
            let now = u64::try_from(index).unwrap_or(0) * 100;
            assert!(!telemetry.observe_shake_event(&rel_x(dx), now));
            triggered |= telemetry.observe_shake_event(&sys(), now);
        }
        assert!(triggered);

        telemetry.reset_shake();
        let mut local = false;
        for (index, dx) in [40, -40, 40, -40, 40].into_iter().enumerate() {
            let now = 2_000 + u64::try_from(index).unwrap_or(0) * 100;
            local |= telemetry.observe_local_pointer_delta(now, dx, 0);
        }
        assert!(local);
    }

    #[test]
    fn duplicate_captured_and_local_observations_do_not_double_trigger() {
        let mut telemetry = InputTelemetry::default();
        let mut triggered = false;
        for (index, dx) in [40, -40, 40, -40].into_iter().enumerate() {
            let now = u64::try_from(index).unwrap_or(0) * 100;
            triggered |= telemetry.observe_local_pointer_delta(now, dx, 0);
            triggered |= telemetry.observe_shake_event(
                &InputEvent {
                    kind: EV_REL,
                    code: 0,
                    value: dx,
                },
                now,
            );
            triggered |= telemetry.observe_shake_event(
                &InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
                now,
            );
        }
        assert!(!triggered);
        triggered |= telemetry.observe_local_pointer_delta(500, 40, 0);
        assert!(triggered);
    }

    #[test]
    fn local_motion_tracks_and_clamps_cached_cursor() {
        let mut telemetry = InputTelemetry::default();
        let outputs = [OutputAnnounce {
            id: 2,
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        telemetry.record_edge_cursor(&outputs, 2, Side::Left, 500, Some(300));
        let point = telemetry.last_local_cursor.expect("seeded cursor");
        assert_eq!((point.output, point.x, point.y), (2, 0, 300));
        assert!(!telemetry.observe_local_pointer_delta(0, 100, 25));
        let point = telemetry.last_local_cursor.expect("moved cursor");
        assert_eq!((point.x, point.y), (100, 325));
        let _ = telemetry.observe_local_pointer_delta(100, 5000, 5000);
        let point = telemetry.last_local_cursor.expect("clamped cursor");
        assert_eq!((point.x, point.y), (799, 599));
        telemetry.record_edge_cursor(&outputs, 2, Side::Top, 250, Some(200));
        let point = telemetry.last_local_cursor.expect("top edge cursor");
        assert_eq!((point.output, point.x, point.y), (2, 200, 0));
    }

    #[test]
    fn locate_requests_are_rate_limited() {
        let mut telemetry = InputTelemetry::default();
        assert!(telemetry.claim_locate_request(1_000));
        assert!(!telemetry.claim_locate_request(1_100));
        assert!(!telemetry.claim_locate_request(1_249));
        assert!(telemetry.claim_locate_request(1_250));
    }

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

    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EV_REL,
            code,
            value,
        }
    }

    fn event_values(events: &[InputEvent]) -> Vec<(u16, u16, i32)> {
        events
            .iter()
            .map(|event| (event.kind, event.code, event.value))
            .collect()
    }

    #[test]
    fn contains_scroll_events_detects_only_wheel_axes() {
        assert!(!contains_scroll_events(&[]));
        for code in [REL_WHEEL, REL_HWHEEL, REL_WHEEL_HI_RES, REL_HWHEEL_HI_RES] {
            assert!(contains_scroll_events(&[rel(code, 1)]));
        }
        assert!(!contains_scroll_events(&[rel(0, 1), rel(1, -1)]));
        assert!(!contains_scroll_events(&[rel(7, 1)]));
        assert!(!contains_scroll_events(&[InputEvent {
            kind: 1,
            code: REL_WHEEL,
            value: 1,
        }]));
    }

    #[test]
    fn outbound_scroll_fast_path_keeps_events_and_tracks_owner() {
        let target_a = PeerId([0xa1; 16]);
        let target_b = PeerId([0xb2; 16]);
        let mut telemetry = InputTelemetry::default();
        let mut events = vec![rel(0, 5), rel(1, -2)];
        let original = events.clone();
        telemetry.apply_outbound_scroll(target_a, 1, 500, true, &mut events);
        assert_eq!(events, original);
        assert_eq!(telemetry.scroll_owner, Some((target_a, 1)));

        telemetry.apply_outbound_scroll(target_b, 2, 500, true, &mut events);
        assert_eq!(events, original);
        assert_eq!(telemetry.scroll_owner, Some((target_b, 2)));
    }

    #[test]
    fn outbound_scroll_scales_inverts_and_accumulates_residual() {
        let target = PeerId([0xc3; 16]);
        let mut telemetry = InputTelemetry::default();

        let mut first = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target, 7, 1500, false, &mut first);
        assert_eq!(event_values(&first), vec![(EV_REL, REL_WHEEL_HI_RES, 1)]);
        let mut second = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target, 7, 1500, false, &mut second);
        assert_eq!(event_values(&second), vec![(EV_REL, REL_WHEEL_HI_RES, 2)]);

        let mut sub_notch = vec![rel(REL_WHEEL_HI_RES, 120)];
        let mut half_telemetry = InputTelemetry::default();
        half_telemetry.apply_outbound_scroll(target, 7, 500, false, &mut sub_notch);
        assert_eq!(
            event_values(&sub_notch),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60)]
        );
        let mut second_notch = vec![rel(REL_WHEEL_HI_RES, 120)];
        half_telemetry.apply_outbound_scroll(target, 7, 500, false, &mut second_notch);
        assert_eq!(
            event_values(&second_notch),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60), (EV_REL, REL_WHEEL, 1),]
        );

        let mut inverted = vec![rel(REL_WHEEL_HI_RES, 120)];
        let mut inverted_telemetry = InputTelemetry::default();
        inverted_telemetry.apply_outbound_scroll(target, 7, 2000, true, &mut inverted);
        assert_eq!(
            event_values(&inverted),
            vec![(EV_REL, REL_WHEEL_HI_RES, -240), (EV_REL, REL_WHEEL, -2),]
        );
    }

    #[test]
    fn outbound_scroll_resets_on_target_epoch_switch_and_manual_reset() {
        let target_a = PeerId([0xd4; 16]);
        let target_b = PeerId([0xe5; 16]);
        let mut telemetry = InputTelemetry::default();

        let mut first = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target_a, 1, 1500, false, &mut first);
        assert_eq!(event_values(&first), vec![(EV_REL, REL_WHEEL_HI_RES, 1)]);

        let mut switched_target = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target_b, 2, 1500, false, &mut switched_target);
        assert_eq!(
            event_values(&switched_target),
            vec![(EV_REL, REL_WHEEL_HI_RES, 1)]
        );
        assert_eq!(telemetry.scroll_owner, Some((target_b, 2)));

        let mut switched_epoch = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target_b, 3, 1500, false, &mut switched_epoch);
        assert_eq!(
            event_values(&switched_epoch),
            vec![(EV_REL, REL_WHEEL_HI_RES, 1)]
        );

        let mut accumulated = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target_b, 3, 1500, false, &mut accumulated);
        assert_eq!(
            event_values(&accumulated),
            vec![(EV_REL, REL_WHEEL_HI_RES, 2)]
        );

        telemetry.reset_scroll_scaler();
        assert_eq!(telemetry.scroll_owner, None);
        let mut after_reset = vec![rel(REL_WHEEL_HI_RES, 1)];
        telemetry.apply_outbound_scroll(target_b, 3, 1500, false, &mut after_reset);
        assert_eq!(
            event_values(&after_reset),
            vec![(EV_REL, REL_WHEEL_HI_RES, 1)]
        );
    }
}
