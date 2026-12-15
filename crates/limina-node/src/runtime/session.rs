//! Session effect handlers: logind transitions, sleep, unlock grace expiry,
//! and the fail-closed release path. Pure decisions live in
//! `limina_node::session::SessionGate`; this module owns the side effects.

use limina_node::session::{
    CaptureRefusal, LogindPolicy, LogindState, keep_remote_unlock_continuity, lock_status_label,
    logind_confirms_unlock, logind_policy, remote_lock_input_allowed, remote_unlock_gate_closed,
    sleep_wake_restores,
};

use super::*;

/// Map the pure `capture on` refusal to the existing fail-closed reply.
pub(super) fn capture_on_refusal_reply(refusal: CaptureRefusal) -> Reply {
    let message = match refusal {
        CaptureRefusal::PlatformBlocked => "capture blocked: the session is unavailable",
        CaptureRefusal::LogindLockdown => {
            "capture blocked: the session is locked or another user is active"
        }
    };
    Reply::coded(ReplyCode::CaptureSuspended, message)
}

impl Runtime {
    pub(super) async fn on_logind_state(&mut self, state: LogindState) {
        #[cfg(windows)]
        if self.session.sleeping() {
            self.session.last_logind = Some(state);
            tracing::debug!("ignoring Windows session state while sleep latch is active");
            return;
        }
        self.session.last_logind = Some(state);
        let label = lock_status_label(state.locked);
        if let Ok(mut status) = self.shared_status.lock() {
            if status.lock != label {
                status.lock = label.to_owned();
            }
        }
        let previous_session = self.session.platform_session;
        let was_lockdown = self.session.logind_lockdown;
        let previous_remote_lock_allowed = self.session.remote_lock_allowed;
        self.session.remote_lock_allowed =
            remote_lock_input_allowed(&state, self.target_uid, self.settings.remote_unlock);
        if remote_unlock_gate_closed(
            previous_remote_lock_allowed,
            self.session.remote_lock_allowed,
        ) {
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.deferred_pointer.clear();
            self.warp_pending = false;
        }
        let policy = logind_policy(&state, self.target_uid);
        self.session.apply_logind_policy(policy);
        match policy {
            LogindPolicy::Allow => {
                if previous_session == PlatformSession::Locked || was_lockdown {
                    let source = self
                        .session
                        .remote_unlock_source
                        .take()
                        .filter(|_| self.settings.remote_unlock);
                    if let Some(source) = source {
                        let keep_after_unlock = keep_remote_unlock_continuity(
                            self.settings.remote_unlock_keep_after_unlock,
                            self.local_input_presence,
                        );
                        if keep_after_unlock {
                            self.session.unlock_continuity.keep_after_unlock(source);
                            tracing::info!(
                                source = hex(&source.0),
                                configured = self.settings.remote_unlock_keep_after_unlock,
                                no_local_input_devices = self.local_input_presence == Some(false),
                                "remote unlock ended; keeping authenticated remote input continuity"
                            );
                        } else {
                            let now = Self::now_ms();
                            self.session.unlock_continuity.on_unlock(
                                Some(source),
                                now,
                                self.settings.remote_unlock_grace_ms,
                            );
                            match self.session.unlock_continuity {
                                UnlockContinuity::Grace { expires_at_ms, .. } => tracing::info!(
                                    source = hex(&source.0),
                                    grace_ms = self.settings.remote_unlock_grace_ms,
                                    expires_at_ms,
                                    "remote unlock ended; starting bounded input grace"
                                ),
                                UnlockContinuity::Expired => tracing::info!(
                                    source = hex(&source.0),
                                    "remote unlock ended; no grace configured, local recovery required"
                                ),
                                UnlockContinuity::Kept { .. } | UnlockContinuity::Normal => {}
                            }
                        }
                    }
                }
                if self.session.logind_lockdown && logind_confirms_unlock(&state, self.target_uid) {
                    tracing::info!(
                        "logind session is available again; capture remains suspended until resumed"
                    );
                    self.session.logind_lockdown = false;
                }
            }
            LogindPolicy::Locked => {
                self.session.clear_kept_continuity();
                if previous_session != PlatformSession::Locked {
                    self.session.unlock_continuity.on_lock();
                    self.session.remote_unlock_source = None;
                }
                if !self.session.logind_lockdown {
                    tracing::info!("logind session locked; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::Inactive => {
                self.session.clear_kept_continuity();
                self.session.unlock_continuity.on_lock();
                self.session.remote_unlock_source = None;
                if !self.session.logind_lockdown {
                    tracing::info!("logind session inactive; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::Unknown => {
                self.session.clear_kept_continuity();
                // Keep a locked-to-unlocked source across a transient unknown
                // snapshot so the bounded grace can begin once logind
                // confirms the target session.
                if !self.session.logind_lockdown {
                    tracing::warn!("logind session state unknown; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::UserMismatch { uid } => {
                self.session.clear_kept_continuity();
                self.session.unlock_continuity.on_lock();
                self.session.remote_unlock_source = None;
                if !self.session.logind_lockdown {
                    tracing::info!(
                        active_uid = uid,
                        target_uid = self.target_uid,
                        "logind active user differs from the target user; releasing capture"
                    );
                }
                self.fail_closed_for_logind().await;
            }
        }
    }

    /// Lock screen, logout, a user switch, or system sleep is a hard stop:
    /// drop injected state and the local grab without waiting for a Suspend
    /// command. Focus is deliberately left unchanged so peers are not
    /// redirected into a locked or foreign session.
    async fn release_for_stop(&mut self, reason: RejectReason) {
        self.session.clear_kept_continuity();
        self.abort_handoff("capture released", false).await;
        let inbounds = self.leases.clear_inbounds();
        self.inbound_held.clear();
        if !inbounds.is_empty() {
            self.clear_entry_edge();
            for lease in inbounds {
                self.reject_input(lease.source, lease.epoch as u32, 0, reason)
                    .await;
            }
        }
        // Release injected keys/buttons before the physical devices, matching
        // the explicit Suspend ordering so a queued Apply cannot re-press.
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.reset_emergency_gesture();
        self.pending.clear();
        self.deferred_pointer.clear();
        self.early_pointer.clear();
        self.warp_pending = false;
    }

    async fn fail_closed_for_logind(&mut self) {
        self.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        if self.session.logind_lockdown {
            return;
        }
        self.session.logind_lockdown = true;
        self.release_for_stop(RejectReason::Locked).await;
        // Do not reclaim or broadcast focus: moving focus would make peers
        // capture and send input into this locked/foreign session.
    }

    /// systemd-logind broadcasts PrepareForSleep before suspending and after
    /// waking. Sleep is a hard stop; a wake restores only what was explicitly
    /// enabled before sleep, and only while the latest logind snapshot still
    /// allows input. Repeated sleep notifications keep the first saved state.
    #[cfg(not(windows))]
    pub(super) async fn on_prepare_for_sleep(&mut self, sleeping: bool) {
        if sleeping {
            let first = self
                .session
                .enter_sleep(self.network_presence, self.local_capture);
            if first {
                let (restore_session, restore_capture) = self.session.sleep_restore_state();
                tracing::info!(
                    restore_session,
                    restore_capture,
                    "systemd-logind is preparing for sleep; releasing capture"
                );
            }
            // Even when a previous wake signal was lost, a new suspend must
            // release the grab. The first latch keeps the pre-sleep restore
            // state; Resume/Suspend invalidate a stale latch explicitly.
            self.session.capture_intent = CaptureIntent::Off;
            if let Ok(mut status) = self.shared_status.lock() {
                status.enabled = false;
            }
            self.release_for_stop(RejectReason::SessionUnavailable)
                .await;
            return;
        }

        let Some((restore_session, restore_capture, restore_intent)) = self.session.leave_sleep()
        else {
            return;
        };
        // Query logind after wake instead of trusting the last snapshot: the
        // session may have locked while suspended, and a stale pre-sleep
        // "Allow" must never re-enable capture. If the query fails, stay
        // fail-closed and let logind's normal monitor/Resume path recover.
        #[cfg(unix)]
        let fresh = if restore_session {
            super::read_logind_snapshot(&self.seat).await
        } else {
            None
        };
        if let Some(state) = fresh {
            self.on_logind_state(state).await;
        }
        if !sleep_wake_restores(
            restore_session,
            self.session.logind_lockdown,
            fresh.as_ref(),
            self.target_uid,
        ) {
            tracing::info!(
                restore_session,
                logind_lockdown = self.session.logind_lockdown,
                logind_state = ?self.session.last_logind,
                fresh_logind = fresh.is_none(),
                "sleep ended; capture remains suspended"
            );
            // A control Resume could have raced the wake notification. Enforce
            // the fail-closed state instead of trusting the pre-sleep latch.
            self.session.capture_intent = CaptureIntent::Off;
            if let Ok(mut status) = self.shared_status.lock() {
                status.enabled = false;
            }
            self.release_for_stop(RejectReason::SessionUnavailable)
                .await;
            return;
        }
        self.session.capture_intent = restore_intent;
        self.reset_emergency_gesture();
        let desired = restore_capture
            && self.focus != self.local
            && self.session.capture_intent == CaptureIntent::On;
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.session.capture_intent == CaptureIntent::On;
        }
        tracing::info!("sleep ended; capture restored");
    }

    #[cfg(windows)]
    pub(super) async fn on_prepare_for_sleep(&mut self, sleeping: bool) {
        if sleeping {
            self.on_windows_power_suspend().await;
        } else {
            let fresh = super::windows_power_session_state(self.target_uid);
            self.on_windows_power_resume_with(fresh).await;
        }
    }

    /// Windows service suspend: release every lease, helper-held input and
    /// local capture before the machine sleeps, and stay fail-closed until a
    /// fresh post-wake session check confirms an unlocked target session.
    #[cfg(windows)]
    pub(super) async fn on_windows_power_suspend(&mut self) {
        let first = self
            .session
            .enter_sleep(self.network_presence, self.local_capture);
        let (restore_session, restore_capture) = self.session.sleep_restore_state();
        if first {
            tracing::info!(
                restore_session,
                restore_capture,
                "Windows power suspend; releasing leases, helper input, and capture"
            );
        }
        self.session.capture_intent = CaptureIntent::Off;
        self.session.logind_lockdown = true;
        self.session.clear_kept_continuity();
        self.session.remote_unlock_source = None;
        if self.session.platform_session != PlatformSession::Blocked {
            self.session.platform_session = PlatformSession::Unknown;
        }
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
            status.capture_effective = false;
        }
        self.cancel_pending_edge();
        self.release_all_leases(RejectReason::SessionUnavailable)
            .await;
        self.pending.clear();
        self.deferred_pointer.clear();
        self.early_pointer.clear();
        self.warp_pending = false;
        self.pending_input_ack = None;
        self.pending_handoff_source = None;
        self.handoff.target.reject("system suspended");
        self.shortcut_filter.reset();
        self.clear_entry_edge();
        self.reset_emergency_gesture();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        if self.helper.is_some() {
            let (ack_tx, ack_rx) = oneshot::channel();
            send_helper(&self.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
            let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
        } else {
            send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        }
        self.local_capture = false;
        self.refresh_runtime_status();
    }

    #[cfg(windows)]
    pub(super) async fn on_windows_power_resume_with(&mut self, fresh: Option<LogindState>) {
        let Some((restore_session, restore_capture, restore_intent)) = self.session.leave_sleep()
        else {
            return;
        };
        // Refresh the mesh and local output projection before deciding whether
        // capture may come back. Displays may have changed while suspended.
        self.connected.clear();
        self.last_input.clear();
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        self.on_outputs_tick().await;
        if let Some(state) = fresh {
            // The sleep latch was consumed above, so this state is now a
            // post-wake snapshot rather than a concurrent monitor sample.
            self.on_logind_state(state).await;
        } else {
            self.session.logind_lockdown = true;
            if self.session.platform_session != PlatformSession::Blocked {
                self.session.platform_session = PlatformSession::Unknown;
            }
        }
        let restore = sleep_wake_restores(
            restore_session,
            self.session.logind_lockdown,
            fresh.as_ref(),
            self.target_uid,
        );
        if !restore {
            self.session.capture_intent = CaptureIntent::Off;
            if let Ok(mut status) = self.shared_status.lock() {
                status.enabled = false;
                status.capture_effective = false;
            }
            self.apply_capture(false).await;
            self.local_capture = false;
            self.refresh_runtime_status();
            tracing::info!(
                restore_session,
                restore_capture,
                restore_intent = ?restore_intent,
                logind_state = ?fresh,
                "Windows resume: session not confirmed unlocked/allowed; capture remains suspended"
            );
            return;
        }
        self.session.capture_intent = restore_intent;
        self.reset_emergency_gesture();
        let desired = restore_capture
            && self.focus != self.local
            && self.session.capture_intent == CaptureIntent::On;
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.session.capture_intent == CaptureIntent::On;
            status.capture_effective = self.local_capture;
        }
        self.refresh_runtime_status();
        tracing::info!(
            restore_session,
            restore_capture,
            "Windows resume: session allowed; capture restored"
        );
    }

    pub(super) async fn expire_unlock_grace(&mut self) {
        let source = match self.session.unlock_continuity {
            UnlockContinuity::Grace { source, .. } => Some(source),
            _ => None,
        };
        if !self.session.unlock_continuity.expire_if_due(Self::now_ms()) {
            return;
        }
        let inbounds = self.leases.clear_inbounds();
        self.inbound_held.clear();
        if !inbounds.is_empty() {
            self.clear_entry_edge();
            self.note_focus_transition();
            for lease in inbounds {
                self.reject_input(
                    lease.source,
                    lease.epoch as u32,
                    0,
                    RejectReason::UnlockGraceExpired,
                )
                .await;
            }
        } else if let Some(source) = source {
            self.reject_input(
                source,
                self.generation as u32,
                0,
                RejectReason::UnlockGraceExpired,
            )
            .await;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.deferred_pointer.clear();
        self.warp_pending = false;
        self.session.remote_unlock_source = None;
        tracing::info!("remote unlock grace expired; local recovery required");
    }
}

pub(super) async fn helper_capture_blocked(runtime: &mut Runtime, reason: String, generation: u32) {
    if !runtime.session.block_capture(generation) {
        return;
    }
    runtime.capture_block_reason = Some(reason.clone());
    runtime.session.clear_kept_continuity();
    tracing::warn!(
        reason,
        generation,
        "helper capture blocked at an integrity boundary"
    );
    runtime.abort_handoff("capture blocked", false).await;
    runtime.cancel_pending_lease("capture blocked").await;
    // A blocked capture must not leave a remote claim alive: the target would
    // keep a dead lease and could take input again the moment the secure
    // desktop closes.
    runtime.stop_outbound().await;
    let inbounds = runtime.leases.clear_inbounds();
    runtime.inbound_held.clear();
    if !inbounds.is_empty() {
        runtime.clear_entry_edge();
        runtime.note_focus_transition();
        for lease in inbounds {
            runtime
                .reject_input(
                    lease.source,
                    lease.epoch as u32,
                    0,
                    RejectReason::SessionUnavailable,
                )
                .await;
        }
    }
    runtime.pending.clear();
    runtime.deferred_pointer.clear();
    runtime.early_pointer.clear();
    runtime.warp_pending = false;
    runtime.shortcut_filter.reset();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    if runtime.helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(&runtime.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(&runtime.helper, HelperCommand::ReleaseLocal).await;
    }
    runtime.local_capture = false;
    runtime.pending_input_ack = None;
    runtime.apply_capture(false).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = false;
        status.capture_effective = false;
        status.capture_block_reason = Some(reason);
    }
}

pub(super) async fn helper_capture_ready(runtime: &mut Runtime, generation: u32) {
    let last_logind = runtime.session.last_logind;
    if !runtime
        .session
        .ready_capture(generation, last_logind.as_ref(), runtime.target_uid)
    {
        // A normal helper reconnect also starts at generation 1. The gate is
        // not blocked, so there is nothing to clear, but the helper may have
        // re-grabbed during `HelperSession::start`; re-apply the desired
        // capture so `local_capture` and `Status.capture_effective` agree.
        let desired = runtime
            .session
            .capture_desired(runtime.focus, runtime.local);
        runtime.apply_capture(desired).await;
        if let Ok(mut status) = runtime.shared_status.lock() {
            status.enabled = runtime.session.capture_intent == CaptureIntent::On;
            status.capture_effective = runtime.local_capture;
            status.capture_block_reason = None;
        }
        return;
    }
    tracing::info!(
        generation,
        "helper capture ready after an integrity boundary"
    );
    runtime.capture_block_reason = None;
    let desired = runtime
        .session
        .capture_desired(runtime.focus, runtime.local);
    runtime.apply_capture(desired).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = runtime.session.capture_intent == CaptureIntent::On;
        status.capture_block_reason = None;
    }
}
