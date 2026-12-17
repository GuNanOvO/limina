//! Focus projection and watchdog ownership.

use super::*;

pub(super) struct FocusWatchdogCoordinator {
    pub(super) local: PeerId,
    pub(super) shared_status: Arc<StatusFeed>,
    pub(super) focus: PeerId,
    pub(super) generation: u64,
    pub(super) focus_generation_path: PathBuf,
    pub(super) focus_initialized: bool,
    pub(super) focus_watchdog: FocusWatchdog,
    pub(super) focus_recovery_pending: Option<&'static str>,
    pub(super) watchdog_last_action: String,
}

impl FocusWatchdogCoordinator {
    pub(super) fn new(
        local: PeerId,
        shared_status: Arc<StatusFeed>,
        generation: u64,
        focus_generation_path: PathBuf,
        focus_watchdog: FocusWatchdog,
    ) -> Self {
        Self {
            local,
            shared_status,
            focus: local,
            generation,
            focus_generation_path,
            focus_initialized: false,
            focus_watchdog,
            focus_recovery_pending: None,
            watchdog_last_action: String::new(),
        }
    }

    /// Keep `focus`/`generation` as a pure projection of the outbound lease.
    /// The inbound lease never changes local ownership.
    pub(super) fn sync_projection(&mut self, leases: &LeaseBook) {
        let now = Runtime::now_ms();
        let inbound = leases
            .inbounds()
            .iter()
            .copied()
            .find(|lease| !lease.is_expired(now));
        let projection = project_focus(
            self.local,
            self.generation,
            leases.outbound().filter(|lease| !lease.is_expired(now)),
            inbound,
        );
        if self.focus == projection.owner && self.generation == projection.epoch {
            return;
        }
        let owner_changed = self.focus != projection.owner;
        self.focus = projection.owner;
        self.generation = projection.epoch;
        set_focus(
            &self.shared_status,
            self.focus,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        if owner_changed {
            self.note_focus_transition();
        }
    }

    pub(super) fn note_focus_transition(&mut self) {
        if self.focus_recovery_pending.is_some() {
            return;
        }
        if let Some(reason) = self.focus_watchdog.note_focus_change(Instant::now()) {
            self.focus_recovery_pending = Some(reason);
        }
    }

    pub(super) fn note_watchdog_action(&mut self, reason: &'static str) {
        self.watchdog_last_action = reason.to_owned();
        if let Ok(mut status) = self.shared_status.lock() {
            status.watchdog_last_action = reason.to_owned();
        }
    }
}

pub(super) async fn flush_focus_recovery(runtime: &mut Runtime) {
    if let Some(reason) = runtime.focus_state.focus_recovery_pending.take() {
        recover_focus_ping_pong(runtime, reason).await;
        runtime.refresh_runtime_status();
    }
}

async fn recover_focus_ping_pong(runtime: &mut Runtime, reason: &'static str) {
    suppress::clear(runtime);
    runtime.focus_state.note_watchdog_action(reason);
    // Recovery runs after the triggering handler has finished. Publish
    // local ownership before clearing leases so cleanup cannot count as
    // another ping-pong transition.
    runtime.focus_state.focus = runtime.local;
    runtime.focus_state.generation = takeover_generation(runtime.focus_state.generation);
    set_focus(
        &runtime.shared_status,
        runtime.local,
        runtime.focus_state.generation,
        runtime.local,
        &runtime.focus_state.focus_generation_path,
    );
    runtime.edge_state.clear_transient_input();
    runtime.cancel_pending_edge();
    runtime.session_state.local_capture = false;
    runtime.release_all_leases(RejectReason::LocalInput).await;
    runtime.edge_state.clear_entry_edge();
    runtime.edge_state.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
    runtime.pending_input_ack = None;
    runtime.clear_rejection();
    runtime.shortcut_filter.reset();
    let desired = runtime
        .session_state
        .session
        .capture_desired(runtime.focus_state.focus, runtime.local);
    runtime.apply_capture(desired).await;
    if !desired {
        send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&runtime.helper).await;
    }
    runtime.refresh_runtime_status();
    tracing::warn!(
        target: "limina_node::runtime",
        reason,
        "focus watchdog forced local ownership"
    );
}
