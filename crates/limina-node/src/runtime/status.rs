//! Runtime status projection.

use super::*;

pub(super) const HOT_STATUS_REFRESH_INTERVAL: Duration = Duration::from_millis(200);

pub(super) fn refresh_network_status_for(runtime: &Runtime) {
    crate::status_view::refresh_runtime_network_status(
        &runtime.shared_status,
        &runtime.network,
        &runtime.input_telemetry,
    );
}

pub(super) fn status_refresh_due(hot: bool, last: Option<Instant>, now: Instant) -> bool {
    !hot || last
        .is_none_or(|last| now.saturating_duration_since(last) >= HOT_STATUS_REFRESH_INTERVAL)
}

#[cfg(test)]
thread_local! {
    static STATUS_REFRESH_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn status_refresh_calls() -> u64 {
    STATUS_REFRESH_CALLS.with(|calls| calls.get())
}

impl Runtime {
    pub(super) fn maybe_refresh_runtime_status(
        &self,
        last_refresh: &mut Option<Instant>,
        hot: bool,
    ) {
        let now = Instant::now();
        if !status_refresh_due(hot, *last_refresh, now) {
            return;
        }
        self.refresh_runtime_status();
        *last_refresh = Some(now);
    }

    pub(super) fn refresh_runtime_status(&self) {
        #[cfg(test)]
        STATUS_REFRESH_CALLS.with(|calls| calls.set(calls.get() + 1));
        let presence = match self.network.network_presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        };
        let session = match self.session_state.session.platform_session {
            PlatformSession::Allowed => "allowed",
            PlatformSession::Locked => "locked",
            PlatformSession::Inactive => "inactive",
            PlatformSession::Unknown => "unknown",
            PlatformSession::Blocked => "blocked",
        };
        let now = Self::now_ms();
        let outbound = self.leases.outbound().map(|lease| LeaseView {
            target: hex(&lease.target.0),
            source: hex(&self.local.0),
            epoch: lease.epoch,
            state: match lease.state {
                OutboundState::Provisional => "provisional",
                OutboundState::Active => "active",
            }
            .to_owned(),
            remaining_ms: lease.expires_at_ms.saturating_sub(now),
            policy: "local_priority".to_owned(),
        });
        let inbounds: Vec<LeaseView> = self
            .leases
            .inbounds()
            .iter()
            .copied()
            .filter(|lease| !lease.is_expired(now))
            .map(|lease| LeaseView {
                target: hex(&self.local.0),
                source: hex(&lease.source.0),
                epoch: lease.epoch,
                state: "active".to_owned(),
                remaining_ms: lease.expires_at_ms.saturating_sub(now),
                policy: "local_priority".to_owned(),
            })
            .collect();
        let reject = self
            .last_input_reject
            .as_ref()
            .map(|(peer, epoch, reason)| RejectView {
                peer: hex(&peer.0),
                epoch: *epoch,
                reason: reason.clone(),
            });
        let has_active_lease =
            self.leases.outbound().is_some_and(|lease| {
                lease.state == OutboundState::Active && !lease.is_expired(now)
            }) || self.leases.has_active_inbound(now);
        let idle_gate = self.network.network_presence == NetworkPresence::Active
            && self.session_state.session.platform_session == PlatformSession::Allowed
            && !self.session_state.session.sleeping()
            && self.session_state.capture_block_reason.is_none();
        let inhibit_idle = self.input_telemetry.inhibit_idle_desired(
            self.settings.prevent_sleep_while_active,
            has_active_lease,
            idle_gate,
            now,
        );
        let rdp_session_active = self.input_telemetry.rdp_session_active;
        let input_conflict_warning = self.input_telemetry.input_conflict_warning.clone();
        if let Ok(mut status) = self.shared_status.lock() {
            status.presence = presence.to_owned();
            self.clipboard
                .project_status_fields(&mut status, &self.settings);
            status.visual_cues = self.settings.visual_cues;
            status.shake_to_locate = self.settings.shake_to_locate;
            status.edge_suppressed = self.edge_state.suppress.active();
            status.edge_suppress_shortcut = self.settings.effective_edge_suppress_shortcut();
            status.edge_suppress_notice = self.edge_state.suppress.notice(Instant::now());
            status.action_hotkeys = self.settings.action_hotkeys.clone();
            status.peer_scroll_scales = self.settings.peer_scroll_scales.clone();
            status.peer_natural_scroll = self.settings.peer_natural_scroll.clone();
            status.game_mode_active = self.input_telemetry.game_mode.is_active();
            status.pause_edge_while_modifier_held = self.settings.pause_edge_while_modifier_held;
            status.ignore_third_party_injected_input =
                self.settings.ignore_third_party_injected_input;
            status.capture_linux_touchpad = self.settings.capture_linux_touchpad;
            status.capture = if self.session_state.session.capture_intent == CaptureIntent::On {
                "on"
            } else {
                "off"
            }
            .to_owned();
            let capture_enabled = self.network.network_presence == NetworkPresence::Active
                && self.session_state.session.capture_intent == CaptureIntent::On
                && self.session_state.capture_block_reason.is_none();
            status.enabled = capture_enabled;
            status.capture_effective = capture_enabled && self.session_state.local_capture;
            status.session = session.to_owned();
            status.capture_block_reason = self.session_state.capture_block_reason.clone();
            status.outbound = outbound;
            status.inbounds = inbounds;
            status.reject = reject;
            if status.inhibit_idle_active != inhibit_idle {
                status.inhibit_idle_active = inhibit_idle;
                if let Some(helper) = self.helper.as_ref() {
                    let _ = helper.try_critical(HelperCommand::SetIdleInhibit(inhibit_idle));
                }
            }
            status.rdp_session_active = rdp_session_active;
            status.input_conflict_warning = input_conflict_warning;
            status.remote_unlock = self.settings.remote_unlock;
            status.allow_admin_windows = self.settings.allow_admin_windows;
            status.remote_lock_allowed = self.session_state.session.remote_lock_allowed;
            status.conflict_cooldown_ms = self.conflict_cooldown_ms;
            status.conflict_pointer_preempts = self.conflict_pointer_preempts;
            status.conflict_mode = self.conflict_mode.as_str().to_owned();
            status.emergency_shortcut = self.settings.emergency_shortcut.clone();
            status.emergency_single_key = self.settings.emergency_single_key;
            status.emergency_hold_ms = self.settings.emergency_hold_ms;
            status.emergency_double_tap_ms = self.settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = self.settings.emergency_allow_inactive;
            status.emergency_trigger_mode =
                self.settings.emergency_trigger_mode.as_str().to_owned();
            status.emergency_tap_count = self.settings.emergency_tap_count;
            status.watchdog_enabled = self.settings.watchdog_enabled;
            status.watchdog_timeout_ms = self.settings.watchdog_timeout_ms;
            status.watchdog_threshold = self.settings.watchdog_threshold;
            let mut latencies: Vec<u32> = self.input_telemetry.latency.iter().copied().collect();
            latencies.sort_unstable();
            status.input_latency_samples = u32::try_from(latencies.len()).unwrap_or(u32::MAX);
            status.input_latency_p50_ms = percentile(&latencies, 50);
            status.input_latency_p99_ms = percentile(&latencies, 99);
            let rtt_peer = self
                .leases
                .outbound()
                .map(|lease| lease.target)
                .or_else(|| {
                    (self.focus_state.focus != self.local).then_some(self.focus_state.focus)
                });
            let mesh_rtt = rtt_peer.and_then(|peer| {
                self.input_telemetry
                    .mesh_rtt
                    .get(&peer)
                    .copied()
                    .or_else(|| {
                        let estimator = self.input_telemetry.rtt.get(&peer)?;
                        Some((
                            estimator.srtt_ms()?.round() as u32,
                            estimator.rttvar_ms()?.round() as u32,
                        ))
                    })
            });
            status.mesh_rtt_ms = mesh_rtt.map(|(srtt, _)| srtt);
            status.mesh_rttvar_ms = mesh_rtt.map(|(_, rttvar)| rttvar);
            self.input_telemetry.write_pointer_pacing(&mut status);
            project_peer_live(
                &mut status,
                &self.network.peer_app_versions,
                &self.input_telemetry.mesh_rtt,
            );
            status.local_name = Some(self.network.name.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_status_refreshes_are_throttled_to_the_interval() {
        let now = Instant::now();
        assert!(status_refresh_due(true, None, now));
        assert!(!status_refresh_due(true, Some(now), now));
        assert!(!status_refresh_due(
            true,
            Some(now),
            now + HOT_STATUS_REFRESH_INTERVAL - Duration::from_millis(1)
        ));
        assert!(status_refresh_due(
            true,
            Some(now),
            now + HOT_STATUS_REFRESH_INTERVAL
        ));
        assert!(status_refresh_due(false, Some(now), now));
    }
}
