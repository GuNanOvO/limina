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

pub(super) async fn on_logind_state(runtime: &mut Runtime, state: LogindState) {
    #[cfg(windows)]
    if runtime.session_state.session.sleeping() {
        runtime.session_state.session.last_logind = Some(state);
        tracing::debug!("ignoring Windows session state while sleep latch is active");
        return;
    }
    runtime.session_state.session.last_logind = Some(state);
    let label = lock_status_label(state.locked);
    if let Ok(mut status) = runtime.shared_status.lock() {
        if status.lock != label {
            status.lock = label.to_owned();
        }
    }
    let previous_session = runtime.session_state.session.platform_session;
    let was_lockdown = runtime.session_state.session.logind_lockdown;
    let previous_remote_lock_allowed = runtime.session_state.session.remote_lock_allowed;
    runtime.session_state.session.remote_lock_allowed = remote_lock_input_allowed(
        &state,
        runtime.session_state.target_uid,
        runtime.settings.remote_unlock,
    );
    if remote_unlock_gate_closed(
        previous_remote_lock_allowed,
        runtime.session_state.session.remote_lock_allowed,
    ) {
        runtime.shortcut_filter.reset();
        send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
        runtime.edge_state.deferred_pointer.clear();
        runtime.edge_state.warp_pending = false;
    }
    let policy = logind_policy(&state, runtime.session_state.target_uid);
    runtime.session_state.session.apply_logind_policy(policy);
    match policy {
        LogindPolicy::Allow => {
            if previous_session == PlatformSession::Locked || was_lockdown {
                let source = runtime
                    .session_state
                    .session
                    .remote_unlock_source
                    .take()
                    .filter(|_| runtime.settings.remote_unlock);
                if let Some(source) = source {
                    let keep_after_unlock = keep_remote_unlock_continuity(
                        runtime.settings.remote_unlock_keep_after_unlock,
                        runtime.session_state.local_input_presence,
                    );
                    if keep_after_unlock {
                        runtime
                            .session_state
                            .session
                            .unlock_continuity
                            .keep_after_unlock(source);
                        tracing::info!(
                            source = hex(&source.0),
                            configured = runtime.settings.remote_unlock_keep_after_unlock,
                            no_local_input_devices =
                                runtime.session_state.local_input_presence == Some(false),
                            "remote unlock ended; keeping authenticated remote input continuity"
                        );
                    } else {
                        let now = Runtime::now_ms();
                        runtime.session_state.session.unlock_continuity.on_unlock(
                            Some(source),
                            now,
                            runtime.settings.remote_unlock_grace_ms,
                        );
                        match runtime.session_state.session.unlock_continuity {
                            UnlockContinuity::Grace { expires_at_ms, .. } => tracing::info!(
                                source = hex(&source.0),
                                grace_ms = runtime.settings.remote_unlock_grace_ms,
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
            if runtime.session_state.session.logind_lockdown
                && logind_confirms_unlock(&state, runtime.session_state.target_uid)
            {
                tracing::info!(
                    "logind session is available again; capture remains suspended until resumed"
                );
                runtime.session_state.session.logind_lockdown = false;
            }
        }
        LogindPolicy::Locked => {
            runtime.session_state.session.clear_kept_continuity();
            if previous_session != PlatformSession::Locked {
                runtime.session_state.session.unlock_continuity.on_lock();
                runtime.session_state.session.remote_unlock_source = None;
            }
            if !runtime.session_state.session.logind_lockdown {
                tracing::info!("logind session locked; releasing capture");
            }
            fail_closed_for_logind(runtime).await;
        }
        LogindPolicy::Inactive => {
            runtime.session_state.session.clear_kept_continuity();
            runtime.session_state.session.unlock_continuity.on_lock();
            runtime.session_state.session.remote_unlock_source = None;
            if !runtime.session_state.session.logind_lockdown {
                tracing::info!("logind session inactive; releasing capture");
            }
            fail_closed_for_logind(runtime).await;
        }
        LogindPolicy::Unknown => {
            runtime.session_state.session.clear_kept_continuity();
            // Keep a locked-to-unlocked source across a transient unknown
            // snapshot so the bounded grace can begin once logind
            // confirms the target session.
            if !runtime.session_state.session.logind_lockdown {
                tracing::warn!("logind session state unknown; releasing capture");
            }
            fail_closed_for_logind(runtime).await;
        }
        LogindPolicy::UserMismatch { uid } => {
            runtime.session_state.session.clear_kept_continuity();
            runtime.session_state.session.unlock_continuity.on_lock();
            runtime.session_state.session.remote_unlock_source = None;
            if !runtime.session_state.session.logind_lockdown {
                tracing::info!(
                    active_uid = uid,
                    target_uid = runtime.session_state.target_uid,
                    "logind active user differs from the target user; releasing capture"
                );
            }
            fail_closed_for_logind(runtime).await;
        }
    }
}

/// Lock screen, logout, a user switch, or system sleep is a hard stop:
/// release every lease, clear injected state, and release the local grab
/// without waiting for a Suspend command.
async fn release_for_stop(runtime: &mut Runtime, reason: RejectReason) {
    suppress::clear(runtime);
    runtime.session_state.session.clear_kept_continuity();
    runtime.cancel_pending_edge();
    runtime.release_all_leases(reason).await;
    runtime.pending.clear();
    runtime.edge_state.deferred_pointer.clear();
    runtime.edge_state.early_pointer.clear();
    runtime.edge_state.warp_pending = false;
    runtime.pending_input_ack = None;
    runtime.edge_state.pending_handoff_source = None;
    runtime.edge_state.handoff.target.reject("capture released");
    runtime.shortcut_filter.reset();
    runtime.edge_state.clear_entry_edge();
    runtime.edge_state.reset_emergency_gesture();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    if runtime.helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(&runtime.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(&runtime.helper, HelperCommand::ReleaseLocal).await;
    }
    runtime.session_state.local_capture = false;
    runtime.refresh_runtime_status();
}

async fn fail_closed_for_logind(runtime: &mut Runtime) {
    runtime.session_state.session.capture_intent = CaptureIntent::Off;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = false;
    }
    if runtime.session_state.session.logind_lockdown {
        return;
    }
    runtime.session_state.session.logind_lockdown = true;
    release_for_stop(runtime, RejectReason::Locked).await;
    // Do not reclaim or broadcast focus: moving focus would make peers
    // capture and send input into this locked/foreign session.
}

/// systemd-logind broadcasts PrepareForSleep before suspending and after
/// waking. Sleep is a hard stop; a wake restores only what was explicitly
/// enabled before sleep, and only while the latest logind snapshot still
/// allows input. Repeated sleep notifications keep the first saved state.
#[cfg(not(windows))]
pub(super) async fn on_prepare_for_sleep(runtime: &mut Runtime, sleeping: bool) {
    if sleeping {
        let first = runtime.session_state.session.enter_sleep(
            runtime.network.network_presence,
            runtime.session_state.local_capture,
        );
        if first {
            let (restore_session, restore_capture) =
                runtime.session_state.session.sleep_restore_state();
            tracing::info!(
                restore_session,
                restore_capture,
                "systemd-logind is preparing for sleep; releasing capture"
            );
        }
        // Even when a previous wake signal was lost, a new suspend must
        // release the grab. The first latch keeps the pre-sleep restore
        // state; Resume/Suspend invalidate a stale latch explicitly.
        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = runtime.shared_status.lock() {
            status.enabled = false;
        }
        release_for_stop(runtime, RejectReason::SessionUnavailable).await;
        return;
    }

    let Some((restore_session, restore_capture, restore_intent)) =
        runtime.session_state.session.leave_sleep()
    else {
        return;
    };
    // Query logind after wake instead of trusting the last snapshot: the
    // session may have locked while suspended, and a stale pre-sleep
    // "Allow" must never re-enable capture. If the query fails, stay
    // fail-closed and let logind's normal monitor/Resume path recover.
    #[cfg(unix)]
    let fresh = if restore_session {
        super::read_logind_snapshot(&runtime.seat).await
    } else {
        None
    };
    if let Some(state) = fresh {
        on_logind_state(runtime, state).await;
    }
    if !sleep_wake_restores(
        restore_session,
        runtime.session_state.session.logind_lockdown,
        fresh.as_ref(),
        runtime.session_state.target_uid,
    ) {
        tracing::info!(
            restore_session,
            logind_lockdown = runtime.session_state.session.logind_lockdown,
            logind_state = ?runtime.session_state.session.last_logind,
            fresh_logind = fresh.is_none(),
            "sleep ended; capture remains suspended"
        );
        // A control Resume could have raced the wake notification. Enforce
        // the fail-closed state instead of trusting the pre-sleep latch.
        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = runtime.shared_status.lock() {
            status.enabled = false;
        }
        release_for_stop(runtime, RejectReason::SessionUnavailable).await;
        return;
    }
    runtime.session_state.session.capture_intent = restore_intent;
    runtime.edge_state.reset_emergency_gesture();
    let desired = restore_capture
        && runtime.focus_state.focus != runtime.local
        && runtime.session_state.session.capture_intent == CaptureIntent::On;
    runtime.apply_capture(desired).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = runtime.session_state.session.capture_intent == CaptureIntent::On;
    }
    tracing::info!("sleep ended; capture restored");
}

#[cfg(windows)]
pub(super) async fn on_prepare_for_sleep(runtime: &mut Runtime, sleeping: bool) {
    if sleeping {
        on_windows_power_suspend(runtime).await;
    } else {
        let fresh = super::windows_power_session_state(runtime.session_state.target_uid);
        on_windows_power_resume_with(runtime, fresh).await;
    }
}

/// Windows service suspend: release every lease, helper-held input and
/// local capture before the machine sleeps, and stay fail-closed until a
/// fresh post-wake session check confirms an unlocked target session.
#[cfg(windows)]
pub(super) async fn on_windows_power_suspend(runtime: &mut Runtime) {
    suppress::clear(runtime);
    let first = runtime.session_state.session.enter_sleep(
        runtime.network.network_presence,
        runtime.session_state.local_capture,
    );
    let (restore_session, restore_capture) = runtime.session_state.session.sleep_restore_state();
    if first {
        tracing::info!(
            restore_session,
            restore_capture,
            "Windows power suspend; releasing leases, helper input, and capture"
        );
    }
    runtime.session_state.session.capture_intent = CaptureIntent::Off;
    runtime.session_state.session.logind_lockdown = true;
    runtime.session_state.session.clear_kept_continuity();
    runtime.session_state.session.remote_unlock_source = None;
    if runtime.session_state.session.platform_session != PlatformSession::Blocked {
        runtime.session_state.session.platform_session = PlatformSession::Unknown;
    }
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = false;
        status.capture_effective = false;
    }
    runtime.cancel_pending_edge();
    runtime
        .release_all_leases(RejectReason::SessionUnavailable)
        .await;
    runtime.pending.clear();
    runtime.edge_state.deferred_pointer.clear();
    runtime.edge_state.early_pointer.clear();
    runtime.edge_state.warp_pending = false;
    runtime.pending_input_ack = None;
    runtime.edge_state.pending_handoff_source = None;
    runtime.edge_state.handoff.target.reject("system suspended");
    runtime.shortcut_filter.reset();
    runtime.edge_state.clear_entry_edge();
    runtime.edge_state.reset_emergency_gesture();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    if runtime.helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(&runtime.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(&runtime.helper, HelperCommand::ReleaseLocal).await;
    }
    runtime.session_state.local_capture = false;
    runtime.refresh_runtime_status();
}

#[cfg(windows)]
pub(super) async fn on_windows_power_resume_with(
    runtime: &mut Runtime,
    fresh: Option<LogindState>,
) {
    let Some((restore_session, restore_capture, restore_intent)) =
        runtime.session_state.session.leave_sleep()
    else {
        return;
    };
    // Refresh the mesh and local output projection before deciding whether
    // capture may come back. Displays may have changed while suspended.
    runtime.network.connected.clear();
    runtime.last_input.clear();
    runtime.mesh.reconnect();
    refresh_network_status(
        &runtime.shared_status,
        &runtime.network.network_state,
        &runtime.network.peer_store,
        &runtime.network.connected,
    );
    dispatch::on_outputs_tick(runtime).await;
    if let Some(state) = fresh {
        // The sleep latch was consumed above, so this state is now a
        // post-wake snapshot rather than a concurrent monitor sample.
        on_logind_state(runtime, state).await;
    } else {
        runtime.session_state.session.logind_lockdown = true;
        if runtime.session_state.session.platform_session != PlatformSession::Blocked {
            runtime.session_state.session.platform_session = PlatformSession::Unknown;
        }
    }
    let restore = sleep_wake_restores(
        restore_session,
        runtime.session_state.session.logind_lockdown,
        fresh.as_ref(),
        runtime.session_state.target_uid,
    );
    if !restore {
        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = runtime.shared_status.lock() {
            status.enabled = false;
            status.capture_effective = false;
        }
        runtime.apply_capture(false).await;
        runtime.session_state.local_capture = false;
        runtime.refresh_runtime_status();
        tracing::info!(
            restore_session,
            restore_capture,
            restore_intent = ?restore_intent,
            logind_state = ?fresh,
            "Windows resume: session not confirmed unlocked/allowed; capture remains suspended"
        );
        return;
    }
    runtime.session_state.session.capture_intent = restore_intent;
    runtime.edge_state.reset_emergency_gesture();
    let desired = restore_capture
        && runtime.focus_state.focus != runtime.local
        && runtime.session_state.session.capture_intent == CaptureIntent::On;
    runtime.apply_capture(desired).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = runtime.session_state.session.capture_intent == CaptureIntent::On;
        status.capture_effective = runtime.session_state.local_capture;
    }
    runtime.refresh_runtime_status();
    tracing::info!(
        restore_session,
        restore_capture,
        "Windows resume: session allowed; capture restored"
    );
}

pub(super) async fn expire_unlock_grace(runtime: &mut Runtime) {
    let source = match runtime.session_state.session.unlock_continuity {
        UnlockContinuity::Grace { source, .. } => Some(source),
        _ => None,
    };
    if !runtime
        .session_state
        .session
        .unlock_continuity
        .expire_if_due(Runtime::now_ms())
    {
        return;
    }
    suppress::clear(runtime);
    let inbounds = runtime.leases.clear_inbounds();
    runtime.inbound_held.clear();
    if !inbounds.is_empty() {
        runtime.edge_state.clear_entry_edge();
        runtime.focus_state.note_focus_transition();
        for lease in inbounds {
            runtime
                .reject_input(
                    lease.source,
                    lease.epoch as u32,
                    0,
                    RejectReason::UnlockGraceExpired,
                )
                .await;
        }
    } else if let Some(source) = source {
        runtime
            .reject_input(
                source,
                runtime.focus_state.generation as u32,
                0,
                RejectReason::UnlockGraceExpired,
            )
            .await;
    }
    runtime.shortcut_filter.reset();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    runtime.edge_state.deferred_pointer.clear();
    runtime.edge_state.warp_pending = false;
    runtime.session_state.session.remote_unlock_source = None;
    tracing::info!("remote unlock grace expired; local recovery required");
}

pub(super) async fn helper_capture_blocked(runtime: &mut Runtime, reason: String, generation: u32) {
    if !runtime.session_state.session.block_capture(generation) {
        return;
    }
    suppress::clear(runtime);
    runtime.session_state.capture_block_reason = Some(reason.clone());
    runtime.session_state.session.clear_kept_continuity();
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
        runtime.edge_state.clear_entry_edge();
        runtime.focus_state.note_focus_transition();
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
    runtime.edge_state.deferred_pointer.clear();
    runtime.edge_state.early_pointer.clear();
    runtime.edge_state.warp_pending = false;
    runtime.shortcut_filter.reset();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    if runtime.helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(&runtime.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(&runtime.helper, HelperCommand::ReleaseLocal).await;
    }
    runtime.session_state.local_capture = false;
    runtime.pending_input_ack = None;
    runtime.apply_capture(false).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = false;
        status.capture_effective = false;
        status.capture_block_reason = Some(reason);
    }
}

pub(super) async fn helper_capture_ready(runtime: &mut Runtime, generation: u32) {
    let last_logind = runtime.session_state.session.last_logind;
    if !runtime.session_state.session.ready_capture(
        generation,
        last_logind.as_ref(),
        runtime.session_state.target_uid,
    ) {
        // A normal helper reconnect also starts at generation 1. The gate is
        // not blocked, so there is nothing to clear, but the helper may have
        // re-grabbed during `HelperSession::start`; re-apply the desired
        // capture so `local_capture` and `Status.capture_effective` agree.
        let desired = runtime
            .session_state
            .session
            .capture_desired(runtime.focus_state.focus, runtime.local);
        runtime.apply_capture(desired).await;
        if let Ok(mut status) = runtime.shared_status.lock() {
            status.enabled = runtime.session_state.session.capture_intent == CaptureIntent::On;
            status.capture_effective = runtime.session_state.local_capture;
            status.capture_block_reason = None;
        }
        return;
    }
    tracing::info!(
        generation,
        "helper capture ready after an integrity boundary"
    );
    runtime.session_state.capture_block_reason = None;
    let desired = runtime
        .session_state
        .session
        .capture_desired(runtime.focus_state.focus, runtime.local);
    runtime.apply_capture(desired).await;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = runtime.session_state.session.capture_intent == CaptureIntent::On;
        status.capture_block_reason = None;
    }
}
