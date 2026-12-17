//! Runtime status projection.

use super::*;

pub(super) const HOT_STATUS_REFRESH_INTERVAL: Duration = Duration::from_millis(200);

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
            state: Some(
                match lease.state {
                    OutboundState::Provisional => "provisional",
                    OutboundState::Active => "active",
                }
                .to_owned(),
            ),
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
                state: Some("active".to_owned()),
                remaining_ms: lease.expires_at_ms.saturating_sub(now),
                policy: "local_priority".to_owned(),
            })
            .collect();
        let inbound = inbounds.first().cloned();
        // Compatibility projection: the single lease older readers expect.
        let lease = outbound.clone().or_else(|| inbound.clone());
        let reject = self
            .last_input_reject
            .as_ref()
            .map(|(peer, epoch, reason)| RejectView {
                peer: hex(&peer.0),
                epoch: *epoch,
                reason: reason.clone(),
            });
        let (unlock_grace, unlock_grace_expires_in_ms) =
            match self.session_state.session.unlock_continuity {
                UnlockContinuity::Normal => ("none", None),
                UnlockContinuity::Grace { expires_at_ms, .. } => {
                    ("grace", Some(expires_at_ms.saturating_sub(now)))
                }
                UnlockContinuity::Kept { .. } => ("kept", None),
                UnlockContinuity::Expired => ("expired", None),
            };
        if let Ok(mut status) = self.shared_status.lock() {
            status.presence = presence.to_owned();
            status.clipboard_enabled = self.clipboard.enabled;
            status.visual_cues = self.settings.visual_cues;
            status.edge_suppressed = self.edge_state.suppress.active();
            status.edge_suppress_shortcut = self.settings.effective_edge_suppress_shortcut();
            status.edge_suppress_notice = self.edge_state.suppress.notice(Instant::now());
            status.capture = if self.session_state.session.capture_intent == CaptureIntent::On {
                "on"
            } else {
                "off"
            }
            .to_owned();
            status.capture_effective = self.session_state.local_capture;
            status.session = session.to_owned();
            status.capture_block_reason = self.session_state.capture_block_reason.clone();
            status.lease = lease;
            status.outbound = outbound;
            status.inbound = inbound;
            status.inbounds = inbounds;
            status.reject = reject;
            status.remote_unlock = self.settings.remote_unlock;
            status.remote_unlock_keep_after_unlock = self.settings.remote_unlock_keep_after_unlock;
            status.remote_unlock_grace_ms = self.settings.remote_unlock_grace_ms;
            status.allow_admin_windows = self.settings.allow_admin_windows;
            status.remote_lock_allowed = self.session_state.session.remote_lock_allowed;
            status.lock_grant = self.session_state.session.remote_lock_allowed;
            status.unlock_grace = unlock_grace.to_owned();
            status.unlock_grace_expires_in_ms = unlock_grace_expires_in_ms;
            status.conflict_cooldown_ms = self.conflict_cooldown_ms;
            status.conflict_pointer_preempts = self.conflict_pointer_preempts;
            status.conflict_mode = self.conflict_mode.as_str().to_owned();
            status.emergency_shortcut = self.settings.emergency_shortcut.clone();
            status.emergency_single_key = self.settings.emergency_single_key;
            status.emergency_hold_ms = self.settings.emergency_hold_ms;
            status.emergency_double_tap_ms = self.settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = self.settings.emergency_allow_inactive;
            status.emergency_trigger_mode = self
                .settings
                .effective_emergency_trigger_mode()
                .as_str()
                .to_owned();
            status.emergency_tap_count = self.settings.emergency_tap_count;
            status.watchdog_enabled = self.settings.watchdog_enabled;
            status.watchdog_timeout_ms = self.settings.watchdog_timeout_ms;
            status.watchdog_threshold = self.settings.watchdog_threshold;
            let mut latencies: Vec<u32> = self.input_telemetry.latency.iter().copied().collect();
            latencies.sort_unstable();
            status.input_latency_samples = u32::try_from(latencies.len()).unwrap_or(u32::MAX);
            status.input_latency_p50_ms = percentile(&latencies, 50);
            status.input_latency_p99_ms = percentile(&latencies, 99);
            status.local_name = Some(self.network.name.clone());
        }
        self.shared_status.mark_dirty();
    }
}

fn percentile(sorted: &[u32], percentile: u32) -> Option<u32> {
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
