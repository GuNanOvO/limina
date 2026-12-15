//! Runtime status projection.

use super::*;

impl Runtime {
    pub(super) fn refresh_runtime_status(&self) {
        let presence = match self.network_presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        };
        let session = match self.session.platform_session {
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
        let (unlock_grace, unlock_grace_expires_in_ms) = match self.session.unlock_continuity {
            UnlockContinuity::Normal => ("none", None),
            UnlockContinuity::Grace { expires_at_ms, .. } => {
                ("grace", Some(expires_at_ms.saturating_sub(now)))
            }
            UnlockContinuity::Kept { .. } => ("kept", None),
            UnlockContinuity::Expired => ("expired", None),
        };
        if let Ok(mut status) = self.shared_status.lock() {
            status.presence = presence.to_owned();
            status.capture = if self.session.capture_intent == CaptureIntent::On {
                "on"
            } else {
                "off"
            }
            .to_owned();
            status.capture_effective = self.local_capture;
            status.session = session.to_owned();
            status.capture_block_reason = self.capture_block_reason.clone();
            status.lease = lease;
            status.outbound = outbound;
            status.inbound = inbound;
            status.inbounds = inbounds;
            status.reject = reject;
            status.remote_unlock = self.settings.remote_unlock;
            status.remote_unlock_keep_after_unlock = self.settings.remote_unlock_keep_after_unlock;
            status.remote_unlock_grace_ms = self.settings.remote_unlock_grace_ms;
            status.allow_admin_windows = self.settings.allow_admin_windows;
            status.remote_lock_allowed = self.session.remote_lock_allowed;
            status.lock_grant = self.session.remote_lock_allowed;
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
            status.local_name = Some(self.name.clone());
        }
    }
}
