//! Per-connection helper state machine.
//!
//! `helper_loop` owns connection/retry and the `select!` orchestration; this
//! module owns the state that lives for one helper connection: the client,
//! capture state, event receivers, and the deferred release deadline.

use std::collections::HashMap;
use std::io;
use std::time::Instant;

use limina_helper::{HelperClient, HelperEvent};
use limina_proto::{InputBatch, InputEvent, Side};
use tokio::sync::mpsc;

use crate::events::{Event, HelperEdgeCandidate};
use crate::runtime::valid_outputs;
use crate::touchpad_prefs::TouchpadPrefs;

use super::{
    CAPTURE_RELEASE_GRACE, HelperCommand, capture_update_applies, coalesce_pointer_events,
    helper_has_no_devices, helper_is_prewarming, helper_warp,
};

fn helper_is_blocked(err: &io::Error) -> bool {
    err.to_string()
        .contains("capture blocked by the Windows integrity boundary")
}

fn helper_edge_candidate(
    scales: &HashMap<u16, u16>,
    output: u16,
    side: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Option<HelperEdgeCandidate> {
    let side = match side {
        "left" => Side::Left,
        "right" => Side::Right,
        "top" => Side::Top,
        "bottom" => Side::Bottom,
        _ => return None,
    };
    let scale = scales.get(&output).copied().unwrap_or(1000);
    let x = limina_proto::physical_to_logical(x, scale);
    let y = limina_proto::physical_to_logical(y, scale);
    let width = limina_proto::physical_to_logical(width, scale);
    let height = limina_proto::physical_to_logical(height, scale);
    let extent = match side {
        Side::Left | Side::Right => height,
        Side::Top | Side::Bottom => width,
    };
    let position = match side {
        Side::Left | Side::Right => y,
        Side::Top | Side::Bottom => x,
    };
    let along = if extent > 0 {
        (i64::from(position.max(0)) * 1000 / i64::from(extent)).clamp(0, 1000) as u16
    } else {
        0
    };
    let position = if extent > 0 {
        position.clamp(0, extent.saturating_sub(1))
    } else {
        0
    };
    Some(HelperEdgeCandidate {
        output,
        side,
        along,
        position,
    })
}

/// What the connection loop must do after delegating work to the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    /// Keep this connection and continue the select loop.
    Continue,
    /// Drop this helper connection and retry after the usual backoff.
    Reconnect,
    /// Stop the helper task entirely.
    Exit,
}

/// Startup failure classification for the connection/retry loop.
#[derive(Debug)]
pub(crate) enum StartFailure {
    /// Retry the connection after the usual backoff.
    Retry,
    /// Stop the helper task; reconnecting cannot recover this helper.
    Fatal,
}

enum GrabOutcome {
    Grabbed,
    NoStream,
    NoDevices,
    Prewarming,
    Blocked,
    Failed(io::Error),
}

pub(crate) struct HelperSession {
    client: HelperClient,
    pub(super) captured: bool,
    pub(super) capture_requested: bool,
    pub(super) events: Option<mpsc::Receiver<Vec<InputEvent>>>,
    pub(super) control_events: Option<mpsc::Receiver<HelperEvent>>,
    pending_apply: Vec<InputEvent>,
    deferred_command: Option<HelperCommand>,
    pub(super) release_deadline: Option<tokio::time::Instant>,
    pub(super) monitor_available: bool,
    /// Latest helper-reported output scale by output id; used to convert
    /// Windows physical edge coordinates into the logical mesh space.
    output_scale_milli: HashMap<u16, u16>,
}

impl HelperSession {
    /// Wrap a freshly connected client. Building the session before the
    /// handshake keeps the connection and its receivers alive through a retry
    /// backoff, matching the pre-extraction inline locals.
    pub(crate) fn new(client: HelperClient, capture_requested: bool) -> Self {
        Self {
            client,
            captured: false,
            capture_requested,
            events: None,
            control_events: None,
            pending_apply: Vec::new(),
            deferred_command: None,
            release_deadline: None,
            monitor_available: false,
            output_scale_milli: HashMap::new(),
        }
    }

    /// Finish the startup handshake and restore the previous capture intent.
    /// Version mismatch and warmup failures ask the loop to reconnect; an
    /// unreadable capture event stream or an unexpected grab failure ends the
    /// helper task, exactly as before.
    pub(crate) async fn start(
        &mut self,
        node_events: &mpsc::Sender<Event>,
        touchpad: TouchpadPrefs,
    ) -> Result<(), StartFailure> {
        let expected_version = limina_helper::wire_version();
        match self.client.version().await {
            Ok(version) if version == expected_version => {}
            Ok(version) => {
                tracing::warn!(
                    version,
                    expected = %expected_version,
                    "helper protocol/package version mismatch; refusing this helper"
                );
                return Err(StartFailure::Retry);
            }
            Err(err) => {
                tracing::warn!(%err, "helper version request failed; retrying");
                return Err(StartFailure::Retry);
            }
        }
        self.control_events = self.client.take_control_events();
        if let Err(err) = self
            .client
            .configure_touchpad(
                touchpad.enabled,
                touchpad.tap_to_click,
                touchpad.natural_scroll,
            )
            .await
        {
            tracing::warn!(%err, "helper touchpad configuration failed; retrying");
            return Err(StartFailure::Retry);
        }
        if let Err(err) = self.client.warmup().await {
            tracing::warn!(%err, "helper warmup failed; retrying");
            return Err(StartFailure::Retry);
        }
        // Local-monitor health for this helper connection. The first activity
        // frame after a hotplug proves the helper's monitor recovered without
        // the daemon polling discover().
        self.monitor_available = match self.client.monitor_local().await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(
                    %err,
                    "local activity monitor failed; continuing without preemption"
                );
                false
            }
        };
        let _ = node_events
            .send(Event::LocalMonitor {
                available: self.monitor_available,
            })
            .await;
        // Capture is opt-in: at boot/login the daemon and helper may be
        // running before any GUI exists. A reconnect must, however, restore a
        // capture the user already requested.
        if self.capture_requested {
            match self.grab().await {
                GrabOutcome::Grabbed => {}
                GrabOutcome::NoStream => {
                    tracing::warn!("helper reconnect did not expose an event stream");
                    return Err(StartFailure::Fatal);
                }
                GrabOutcome::NoDevices => {
                    tracing::info!("helper reconnect has no input devices yet");
                }
                GrabOutcome::Prewarming => {
                    tracing::info!("helper reconnect is prewarming capture");
                }
                GrabOutcome::Blocked => {
                    tracing::info!("helper reconnect capture is blocked at an integrity boundary");
                }
                GrabOutcome::Failed(err) => {
                    // A lost or slow grab reply means this connection is no
                    // longer trustworthy, not that the helper can never be
                    // used. Reconnect instead of killing the bridge forever.
                    tracing::warn!(%err, "helper reconnect grab failed; retrying");
                    return Err(StartFailure::Retry);
                }
            }
        } else if let Err(err) = self.client.release().await {
            tracing::debug!(%err, "startup helper release was a no-op");
        }
        tracing::info!(
            "helper connected; local capture requested={}",
            self.capture_requested
        );
        Ok(())
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    pub(crate) fn take_deferred_command(&mut self) -> Option<HelperCommand> {
        self.deferred_command.take()
    }

    /// Flush locally queued input as one coalesced frame. A failed apply
    /// means the helper connection is unusable, matching the old inline
    /// `apply_pending` helper.
    pub(crate) async fn apply_pending(&mut self) -> bool {
        if self.pending_apply.is_empty() {
            return true;
        }
        let events = coalesce_pointer_events(std::mem::take(&mut self.pending_apply));
        self.client
            .apply_fast(&InputBatch {
                epoch: 0,
                seq: 0,
                events,
            })
            .await
            .is_ok()
    }

    /// Execute one command from the normal (`critical == false`) or unbounded
    /// critical queue. Both queues share one executor; the flag selects only
    /// the genuinely different ack/ordering behavior.
    pub(crate) async fn handle_command(
        &mut self,
        command: HelperCommand,
        critical: bool,
        commands: &mut mpsc::Receiver<HelperCommand>,
        node_events: &mpsc::Sender<Event>,
    ) -> Flow {
        match command {
            HelperCommand::Apply(batch) if !critical => {
                self.pending_apply.extend(batch.events);
                // Drain all already-queued apply batches so a 1000Hz source
                // becomes one coalesced frame, not one SYN per packet. Keep a
                // non-apply command so it is processed immediately after flush.
                let mut deferred = None;
                while let Ok(next) = commands.try_recv() {
                    match next {
                        HelperCommand::Apply(batch) | HelperCommand::ApplyNow(batch) => {
                            self.pending_apply.extend(batch.events);
                        }
                        other => {
                            deferred = Some(other);
                            break;
                        }
                    }
                }
                if !self.apply_pending().await {
                    self.deferred_command = deferred;
                    return Flow::Reconnect;
                }
                if let Some(next) = deferred {
                    return Box::pin(self.handle_command(next, false, commands, node_events)).await;
                }
                Flow::Continue
            }
            HelperCommand::ApplyNow(batch) if !critical => self.apply_now(batch).await,
            command => {
                // A critical release/grab/teardown must not overtake batches
                // already queued on the ordered lane: otherwise a stale
                // key-down can be injected after ReleaseAll or capture-off.
                if critical {
                    self.absorb_queued_applies(commands);
                }
                if !self.apply_pending().await {
                    return Flow::Reconnect;
                }
                match command {
                    HelperCommand::ApplyNow(batch) => self.apply_now(batch).await,
                    HelperCommand::ReleaseAll => {
                        if self.client.release_all().await.is_ok() {
                            Flow::Continue
                        } else {
                            Flow::Reconnect
                        }
                    }
                    HelperCommand::ReleaseAllAck(ack) => {
                        let ok = self.client.release_all().await.is_ok();
                        let _ = ack.send(ok);
                        if ok { Flow::Continue } else { Flow::Reconnect }
                    }
                    HelperCommand::LockWorkstation => {
                        if let Err(err) = self.client.lock_workstation().await {
                            tracing::warn!(%err, "helper lock workstation failed");
                        }
                        Flow::Continue
                    }
                    HelperCommand::ReleaseLocal => {
                        self.capture_requested = false;
                        if self.captured {
                            // A second release must not extend the physical
                            // grace deadline indefinitely.
                            self.release_deadline.get_or_insert_with(|| {
                                tokio::time::Instant::now() + CAPTURE_RELEASE_GRACE
                            });
                            Flow::Continue
                        } else {
                            self.release_deadline = None;
                            self.drain_events();
                            // The normal queue never re-sends a physical
                            // release that the startup/connection path
                            // already performed; the critical queue does.
                            if critical && self.client.release().await.is_err() {
                                Flow::Reconnect
                            } else {
                                Flow::Continue
                            }
                        }
                    }
                    HelperCommand::ReleaseLocalAck(ack) => {
                        self.capture_requested = false;
                        self.captured = false;
                        self.release_deadline = None;
                        self.drain_events();
                        let ok = self.client.release().await.is_ok();
                        let _ = ack.send(ok);
                        if ok { Flow::Continue } else { Flow::Reconnect }
                    }
                    HelperCommand::ReleaseLocalKeepKeys => {
                        self.capture_requested = false;
                        self.captured = false;
                        self.release_deadline = None;
                        self.drain_events();
                        if self.client.release_keep_keys().await.is_ok() {
                            Flow::Continue
                        } else {
                            Flow::Reconnect
                        }
                    }
                    HelperCommand::ReleaseLocalKeepKeysAck(ack) => {
                        self.capture_requested = false;
                        self.captured = false;
                        self.release_deadline = None;
                        self.drain_events();
                        let ok = self.client.release_keep_keys().await.is_ok();
                        let _ = ack.send(ok);
                        if ok { Flow::Continue } else { Flow::Reconnect }
                    }
                    HelperCommand::PrepareLocal => {
                        if !self.captured
                            && let Err(err) = self.client.prepare().await
                        {
                            tracing::debug!(%err, "helper prepare failed");
                        }
                        Flow::Continue
                    }
                    HelperCommand::GrabLocal => {
                        if self.capture_requested {
                            // Keep any pending release grace intact.
                        } else {
                            self.capture_requested = true;
                            self.release_deadline = None;
                        }
                        if self.captured {
                            // A quick return crossing landed in the release
                            // grace period; the device grab is still live.
                            return Flow::Continue;
                        }
                        let outcome = self.grab().await;
                        // The critical queue is the focus path: it has never
                        // logged the deferred grab on success.
                        if !critical
                            && matches!(outcome, GrabOutcome::Grabbed | GrabOutcome::NoStream)
                        {
                            tracing::info!("local capture grabbed");
                        }
                        match outcome {
                            GrabOutcome::Grabbed => Flow::Continue,
                            GrabOutcome::NoStream => {
                                if !critical {
                                    tracing::warn!("helper grab succeeded without an event stream");
                                }
                                Flow::Reconnect
                            }
                            GrabOutcome::NoDevices => {
                                let _ = node_events.send(Event::InputDevicesUnavailable).await;
                                Flow::Continue
                            }
                            GrabOutcome::Prewarming | GrabOutcome::Blocked => Flow::Continue,
                            GrabOutcome::Failed(_) => Flow::Reconnect,
                        }
                    }
                    HelperCommand::PushTrack(enabled) => {
                        if let Err(err) = self.client.push_track(enabled).await {
                            tracing::debug!(%err, "helper push tracking update failed");
                        }
                        Flow::Continue
                    }
                    HelperCommand::SetShakeTracking(enabled) => {
                        if let Err(err) = self.client.set_shake_tracking(enabled).await {
                            tracing::debug!(%err, enabled, "helper shake tracking update failed");
                            if self.client.is_poisoned() {
                                return Flow::Reconnect;
                            }
                        }
                        Flow::Continue
                    }
                    HelperCommand::QueryCursorPosition(reply) => {
                        match self.client.query_cursor_position().await {
                            Ok(position) => {
                                let _ = reply.send(Some(position));
                                Flow::Continue
                            }
                            Err(err) => {
                                let _ = reply.send(None);
                                tracing::debug!(%err, "helper cursor position unavailable");
                                if self.client.is_poisoned() {
                                    Flow::Reconnect
                                } else {
                                    Flow::Continue
                                }
                            }
                        }
                    }
                    HelperCommand::SetIdleInhibit(enabled) => {
                        if let Err(err) = self.client.set_idle_inhibit(enabled).await {
                            tracing::debug!(%err, enabled, "helper idle inhibit update failed");
                            if self.client.is_poisoned() {
                                return Flow::Reconnect;
                            }
                        }
                        Flow::Continue
                    }
                    HelperCommand::SetInjectionPolicy(ignore) => {
                        if let Err(err) = self.client.set_injection_policy(ignore).await {
                            tracing::debug!(%err, ignore, "helper injection policy update failed");
                            if self.client.is_poisoned() {
                                return Flow::Reconnect;
                            }
                        }
                        Flow::Continue
                    }
                    HelperCommand::ConfigureTouchpad {
                        enabled,
                        tap_to_click,
                        natural_scroll,
                    } => {
                        if let Err(err) = self
                            .client
                            .configure_touchpad(enabled, tap_to_click, natural_scroll)
                            .await
                        {
                            tracing::debug!(
                                %err,
                                enabled,
                                tap_to_click,
                                natural_scroll,
                                "helper touchpad configuration update failed"
                            );
                            if self.client.is_poisoned() {
                                return Flow::Reconnect;
                            }
                        }
                        Flow::Continue
                    }
                    HelperCommand::SetActionSideButtons {
                        mouse_back,
                        mouse_forward,
                    } => {
                        if let Err(err) = self
                            .client
                            .set_action_side_buttons(mouse_back, mouse_forward)
                            .await
                        {
                            tracing::debug!(
                                %err,
                                mouse_back,
                                mouse_forward,
                                "helper action side-button update failed"
                            );
                            if self.client.is_poisoned() {
                                return Flow::Reconnect;
                            }
                        }
                        Flow::Continue
                    }
                    HelperCommand::Shutdown => {
                        let _ = self.client.shutdown().await;
                        // The normal queue ends the task; a shutdown routed
                        // through the critical queue has always reconnected.
                        if critical {
                            Flow::Reconnect
                        } else {
                            Flow::Exit
                        }
                    }
                    warp @ HelperCommand::Warp { .. } => {
                        self.handle_warp(Some(warp), critical, false, node_events)
                            .await
                    }
                    HelperCommand::Apply(_) => Flow::Continue,
                }
            }
        }
    }

    /// Refresh lightweight helper process metrics for `limina diag`.
    pub(crate) async fn refresh_metrics(&mut self, node_events: &mpsc::Sender<Event>) -> Flow {
        match self.client.metrics().await {
            Ok(metrics) => {
                let _ = node_events.send(Event::HelperMetrics(metrics)).await;
                Flow::Continue
            }
            Err(err) => {
                tracing::debug!(%err, "helper metrics sample failed");
                if self.client.is_poisoned() {
                    Flow::Reconnect
                } else {
                    Flow::Continue
                }
            }
        }
    }

    /// Warp priority arm or a warp arriving on a command queue. `flush`
    /// selects the priority-arm contract: flush pending input first and emit
    /// `WarpCompleted` if that flush fails.
    pub(crate) async fn handle_warp(
        &mut self,
        command: Option<HelperCommand>,
        critical: bool,
        flush: bool,
        node_events: &mpsc::Sender<Event>,
    ) -> Flow {
        let Some(HelperCommand::Warp {
            side,
            along,
            generation,
            output,
            workspace,
            entry,
            absolute,
        }) = command
        else {
            return Flow::Exit;
        };
        if flush && !self.apply_pending().await {
            let _ = node_events.send(Event::WarpCompleted { generation }).await;
            return Flow::Reconnect;
        }
        // Suppress the entry edge before the cursor moves: the compositor can
        // report the edge before this task would otherwise finish logging the
        // warp.
        let _ = node_events.send(Event::WarpStarted { generation }).await;
        let warp_started = Instant::now();
        let warp_result = helper_warp(
            &mut self.client,
            &side,
            along,
            output,
            workspace,
            entry,
            absolute,
        )
        .await;
        let _ = node_events.send(Event::WarpCompleted { generation }).await;
        if critical {
            tracing::info!(
                elapsed_us = warp_started.elapsed().as_micros() as u64,
                side,
                "edge warp completed"
            );
            if warp_result.is_ok() {
                Flow::Continue
            } else {
                Flow::Reconnect
            }
        } else {
            if let Err(err) = warp_result {
                // A warp failure must not tear down a healthy helper:
                // keyboard/pointer input continues even if the compositor
                // rejected this one placement.
                tracing::warn!(%err, "edge warp failed");
            } else {
                tracing::info!(
                    elapsed_us = warp_started.elapsed().as_micros() as u64,
                    side,
                    "edge warp completed"
                );
            }
            Flow::Continue
        }
    }

    /// Apply one ordered helper control event. A closed control channel is
    /// handled by the loop (which reconnects); every event here either
    /// continues or reports the connection as broken.
    pub(crate) async fn handle_control_event(
        &mut self,
        event: HelperEvent,
        node_events: &mpsc::Sender<Event>,
    ) -> Flow {
        match event {
            HelperEvent::CaptureUpdate(update) => {
                if update.ok {
                    if !capture_update_applies(self.capture_requested, update.ok) {
                        // A release raced the deferred grab. Undo the helper
                        // side instead of marking a released capture as live.
                        self.release_deadline = None;
                        let _ = self.client.release().await;
                        return Flow::Continue;
                    }
                    self.captured = true;
                    if self.events.is_none() {
                        self.events = self.client.take_events();
                    }
                    if self.events.is_some() {
                        tracing::info!("local capture grabbed");
                    } else {
                        tracing::warn!("helper grab succeeded without an event stream");
                        return Flow::Reconnect;
                    }
                } else {
                    self.captured = false;
                    self.release_deadline = None;
                    if update.message.contains("no keyboard or pointer found") {
                        let _ = node_events.send(Event::InputDevicesUnavailable).await;
                    } else {
                        tracing::debug!(
                            message = %update.message,
                            "deferred capture failed"
                        );
                    }
                }
            }
            HelperEvent::LocalActivity { key } => {
                if !self.monitor_available {
                    // Activity can have been queued before a MonitorLost;
                    // only an explicit MonitorReady may re-enable remote edge
                    // attribution. Drop the stale frame.
                    return Flow::Continue;
                }
                let _ = node_events.send(Event::LocalActivity { key }).await;
            }
            HelperEvent::LocalKey { event } => {
                let _ = node_events.send(Event::LocalKey { event }).await;
            }
            HelperEvent::PointerState { buttons } => {
                let _ = node_events
                    .send(Event::LocalPointerButtons { buttons })
                    .await;
            }
            HelperEvent::PointerDelta { dx, dy } => {
                if self.monitor_available {
                    let _ = node_events.send(Event::LocalPointerDelta { dx, dy }).await;
                }
            }
            HelperEvent::PointerCapability { available } => {
                let _ = node_events
                    .send(Event::LocalPointerCapability { available })
                    .await;
            }
            HelperEvent::MonitorLost => {
                // Monitor loss invalidates any prior presence observation even
                // if the health flag was already false; the runtime must see
                // every loss so stale `Some(false)` cannot grant automatic keep.
                self.monitor_available = false;
                let _ = node_events
                    .send(Event::LocalMonitor { available: false })
                    .await;
            }
            HelperEvent::MonitorReady => {
                if !self.monitor_available {
                    self.monitor_available = true;
                    let _ = node_events
                        .send(Event::LocalMonitor { available: true })
                        .await;
                }
            }
            HelperEvent::InputPresence { present } => {
                // Presence is an independent latest observation; accept it
                // even while the activity monitor is being refreshed.
                let _ = node_events
                    .send(Event::InputPresence {
                        present: Some(present),
                    })
                    .await;
            }
            HelperEvent::Outputs(outputs) => {
                if !valid_outputs(&outputs) {
                    tracing::warn!(
                        count = outputs.len(),
                        "helper reported invalid output geometry; ignoring"
                    );
                    return Flow::Continue;
                }
                self.output_scale_milli = outputs
                    .iter()
                    .map(|output| (output.id, output.scale_milli))
                    .collect();
                // The node assigns a single monotonic u64 revision source; a
                // helper-local wall-clock revision could jump backwards on
                // NTP steps and freeze peer display updates.
                let _ = node_events
                    .send(Event::OutputsReported {
                        revision: 0,
                        outputs,
                    })
                    .await;
            }
            HelperEvent::Edge {
                output,
                side,
                x,
                y,
                width,
                height,
                candidates,
            } => {
                let scales = &self.output_scale_milli;
                let mapped: Vec<HelperEdgeCandidate> = if candidates.is_empty() {
                    helper_edge_candidate(scales, output, &side, x, y, width, height)
                        .into_iter()
                        .collect()
                } else {
                    candidates
                        .into_iter()
                        .filter_map(|candidate_report| {
                            helper_edge_candidate(
                                scales,
                                candidate_report.output,
                                &candidate_report.side,
                                candidate_report.x,
                                candidate_report.y,
                                candidate_report.width,
                                candidate_report.height,
                            )
                        })
                        .collect()
                };
                if !mapped.is_empty() {
                    let _ = node_events
                        .send(Event::HelperEdge { candidates: mapped })
                        .await;
                }
            }
            HelperEvent::EdgePosition {
                output,
                side,
                x,
                y,
                width,
                height,
            } => {
                if let Some(candidate) = helper_edge_candidate(
                    &self.output_scale_milli,
                    output,
                    &side,
                    x,
                    y,
                    width,
                    height,
                ) {
                    let _ = node_events
                        .send(Event::EdgePosition {
                            output,
                            side: candidate.side,
                            along: candidate.along,
                            position: Some(candidate.position),
                        })
                        .await;
                }
            }
            HelperEvent::CaptureBlocked { reason, generation } => {
                let _ = node_events
                    .send(Event::HelperCaptureBlocked { reason, generation })
                    .await;
            }
            HelperEvent::CaptureReady { generation } => {
                let _ = node_events
                    .send(Event::HelperCaptureReady { generation })
                    .await;
            }
            HelperEvent::EdgeCancel => {
                let _ = node_events.send(Event::EdgeCancel).await;
            }
            HelperEvent::SessionInfo { rdp_session_active } => {
                let _ = node_events
                    .send(Event::HelperSessionInfo { rdp_session_active })
                    .await;
            }
            HelperEvent::InputConflict { active } => {
                let _ = node_events
                    .send(Event::HelperInputConflict { active })
                    .await;
            }
        }
        Flow::Continue
    }

    /// Release the physical grab once the post-focus grace deadline expires.
    pub(crate) async fn flush_release_deadline(&mut self) -> Flow {
        self.release_deadline = None;
        self.captured = false;
        self.drain_events();
        if self.client.release().await.is_err() {
            Flow::Reconnect
        } else {
            Flow::Continue
        }
    }

    /// Retry a requested grab while the helper has no devices yet. Runs only
    /// while capture is requested and not held.
    pub(crate) async fn regrab(&mut self, node_events: &mpsc::Sender<Event>) -> Flow {
        match self.grab().await {
            GrabOutcome::Grabbed => {
                tracing::info!("local input devices appeared; grabbing");
                Flow::Continue
            }
            GrabOutcome::NoStream => Flow::Reconnect,
            GrabOutcome::NoDevices => {
                let _ = node_events.send(Event::InputDevicesUnavailable).await;
                Flow::Continue
            }
            GrabOutcome::Prewarming | GrabOutcome::Blocked => Flow::Continue,
            GrabOutcome::Failed(err) => {
                tracing::warn!(%err, "helper re-grab failed");
                Flow::Continue
            }
        }
    }

    async fn grab(&mut self) -> GrabOutcome {
        match self.client.grab().await {
            Ok(()) => {
                self.captured = true;
                if self.events.is_none() {
                    self.events = self.client.take_events();
                }
                if self.events.is_some() {
                    GrabOutcome::Grabbed
                } else {
                    GrabOutcome::NoStream
                }
            }
            Err(err) if helper_has_no_devices(&err) => {
                self.captured = false;
                GrabOutcome::NoDevices
            }
            Err(err) if helper_is_prewarming(&err) => {
                self.captured = false;
                GrabOutcome::Prewarming
            }
            Err(err) if helper_is_blocked(&err) => {
                self.captured = false;
                GrabOutcome::Blocked
            }
            Err(err) => GrabOutcome::Failed(err),
        }
    }

    async fn apply_now(&mut self, batch: InputBatch) -> Flow {
        let batch = InputBatch {
            events: coalesce_pointer_events(batch.events),
            ..batch
        };
        if self.client.apply_fast(&batch).await.is_ok() {
            Flow::Continue
        } else {
            Flow::Reconnect
        }
    }

    /// Move already-queued Apply batches into `pending_apply` so the next
    /// `apply_pending()` flush happens before a critical lock action. The
    /// first non-Apply command is preserved in the loop's deferred slot so
    /// its ordering is not lost.
    fn absorb_queued_applies(&mut self, commands: &mut mpsc::Receiver<HelperCommand>) {
        while let Ok(next) = commands.try_recv() {
            match next {
                HelperCommand::Apply(batch) | HelperCommand::ApplyNow(batch) => {
                    self.pending_apply.extend(batch.events);
                }
                other => {
                    self.deferred_command = Some(other);
                    break;
                }
            }
        }
    }

    fn drain_events(&mut self) {
        if let Some(rx) = self.events.as_mut() {
            while rx.try_recv().is_ok() {}
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use limina_helper::{HelperClient, Request, WireMessage, wire_version};
    use limina_proto::{InputBatch, InputEvent};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::*;
    use crate::events::Event;

    struct FakeHelper {
        _dir: tempfile::TempDir,
        path: PathBuf,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeHelper {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_fake_helper<F>(handler: F) -> FakeHelper
    where
        F: Fn(&Request) -> (bool, String) + Send + 'static,
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Request>(&line) else {
                    break;
                };
                let apply_fast = matches!(&request, Request::ApplyFast { .. });
                let (ok, message) = handler(&request);
                if apply_fast {
                    continue;
                }
                let reply = WireMessage::Reply { ok, message };
                let mut line = serde_json::to_string(&reply).expect("encode helper reply");
                line.push('\n');
                if write.write_all(line.as_bytes()).await.is_err() || write.flush().await.is_err() {
                    break;
                }
            }
        });
        FakeHelper {
            _dir: dir,
            path,
            task,
        }
    }

    async fn connected_session(
        handler: FakeHelper,
        capture_requested: bool,
    ) -> (HelperSession, FakeHelper) {
        let client = HelperClient::connect(handler.path.as_path())
            .await
            .expect("connect fake helper");
        (HelperSession::new(client, capture_requested), handler)
    }

    fn rel(value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code: 0,
            value,
        }
    }

    fn batch(seq: u64, events: Vec<InputEvent>) -> InputBatch {
        InputBatch {
            epoch: 0,
            seq,
            events,
        }
    }

    #[tokio::test]
    async fn version_mismatch_is_a_retryable_start_failure() {
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(|request| match request {
                Request::Version => (true, "not-the-wire-version".to_owned()),
                _ => (true, String::new()),
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        let result = session.start(&node_tx, TouchpadPrefs::default()).await;
        assert!(matches!(result, Err(StartFailure::Retry)));
        assert!(!session.captured);
        assert!(session.control_events.is_none());
    }

    #[tokio::test]
    async fn startup_configures_touchpad_before_warmup() {
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<Request>();
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(move |request| {
                let _ = observed_tx.send(request.clone());
                match request {
                    Request::Version => (true, wire_version()),
                    _ => (true, String::new()),
                }
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        session
            .start(
                &node_tx,
                TouchpadPrefs {
                    enabled: false,
                    tap_to_click: false,
                    natural_scroll: true,
                },
            )
            .await
            .expect("start fake session");
        let mut kinds = Vec::new();
        for _ in 0..5 {
            let request = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
                .await
                .expect("startup request timeout")
                .expect("startup request channel closed");
            match request {
                Request::Version => kinds.push("version"),
                Request::ConfigureTouchpad {
                    enabled,
                    tap_to_click,
                    natural_scroll,
                } => {
                    assert!(!enabled);
                    assert!(!tap_to_click);
                    assert!(natural_scroll);
                    kinds.push("configure_touchpad");
                }
                Request::Warmup => kinds.push("warmup"),
                Request::MonitorLocal => kinds.push("monitor_local"),
                Request::Release => kinds.push("release"),
                other => panic!("unexpected startup request: {other:?}"),
            }
        }
        assert_eq!(
            kinds,
            [
                "version",
                "configure_touchpad",
                "warmup",
                "monitor_local",
                "release"
            ]
        );
    }

    #[tokio::test]
    async fn grab_failure_during_start_requests_retry_without_claiming_capture() {
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(|request| match request {
                Request::Version => (true, wire_version()),
                Request::Grab => (false, "grab timed out".to_owned()),
                _ => (true, String::new()),
            })
            .await,
            true,
        )
        .await;
        let (node_tx, mut node_rx) = mpsc::channel(8);
        let result = session.start(&node_tx, TouchpadPrefs::default()).await;
        assert!(matches!(result, Err(StartFailure::Retry)));
        assert!(session.capture_requested);
        assert!(!session.captured);
        assert!(session.events.is_none());
        let event = tokio::time::timeout(Duration::from_secs(1), node_rx.recv())
            .await
            .expect("monitor event timeout")
            .expect("node event channel closed");
        assert!(matches!(event, Event::LocalMonitor { available: true }));
    }

    #[tokio::test]
    async fn queued_apply_batches_coalesce_and_deferred_command_runs_after_flush() {
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<Request>();
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(move |request| {
                let _ = observed_tx.send(request.clone());
                match request {
                    Request::Version => (true, wire_version()),
                    _ => (true, String::new()),
                }
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        session
            .start(&node_tx, TouchpadPrefs::default())
            .await
            .expect("start fake session");
        for _ in 0..5 {
            tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
                .await
                .expect("startup request timeout")
                .expect("startup request channel closed");
        }
        let (commands_tx, mut commands_rx) = mpsc::channel(8);
        commands_tx
            .send(HelperCommand::Apply(batch(2, vec![rel(2)])))
            .await
            .expect("queue second apply");
        commands_tx
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("queue deferred release");
        let flow = session
            .handle_command(
                HelperCommand::Apply(batch(1, vec![rel(1)])),
                false,
                &mut commands_rx,
                &node_tx,
            )
            .await;
        assert_eq!(flow, Flow::Continue);
        assert!(session.pending_apply.is_empty());

        let first = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
            .await
            .expect("apply request timeout")
            .expect("observed request channel closed");
        match first {
            Request::ApplyFast { batch } => assert_eq!(
                batch.events,
                vec![
                    rel(3),
                    InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    }
                ]
            ),
            other => panic!("expected coalesced apply, got {other:?}"),
        }
        let second = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
            .await
            .expect("release request timeout")
            .expect("observed request channel closed");
        assert!(matches!(second, Request::ReleaseAll));

        let flow = session
            .handle_command(HelperCommand::Shutdown, false, &mut commands_rx, &node_tx)
            .await;
        assert_eq!(flow, Flow::Exit);
        let flow = session
            .handle_command(HelperCommand::Shutdown, true, &mut commands_rx, &node_tx)
            .await;
        assert_eq!(flow, Flow::Reconnect);
    }

    #[tokio::test]
    async fn critical_command_absorbs_queued_applies_and_preserves_next_command() {
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<Request>();
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(move |request| {
                let _ = observed_tx.send(request.clone());
                match request {
                    Request::Version => (true, wire_version()),
                    _ => (true, String::new()),
                }
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        session
            .start(&node_tx, TouchpadPrefs::default())
            .await
            .expect("start fake session");
        for _ in 0..5 {
            tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
                .await
                .expect("startup request timeout")
                .expect("startup request channel closed");
        }
        let (commands_tx, mut commands_rx) = mpsc::channel(8);
        commands_tx
            .send(HelperCommand::Apply(batch(1, vec![rel(2)])))
            .await
            .expect("queue apply");
        commands_tx
            .send(HelperCommand::ApplyNow(batch(2, vec![rel(3)])))
            .await
            .expect("queue apply now");
        commands_tx
            .send(HelperCommand::PushTrack(true))
            .await
            .expect("queue trailing command");

        let flow = session
            .handle_command(HelperCommand::ReleaseAll, true, &mut commands_rx, &node_tx)
            .await;
        assert_eq!(flow, Flow::Continue);
        assert!(matches!(
            session.take_deferred_command(),
            Some(HelperCommand::PushTrack(true))
        ));
        let first = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
            .await
            .expect("apply request timeout")
            .expect("observed request channel closed");
        match first {
            Request::ApplyFast { batch } => assert_eq!(
                batch.events,
                vec![
                    rel(5),
                    InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    }
                ]
            ),
            other => panic!("expected absorbed apply, got {other:?}"),
        }
        let second = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
            .await
            .expect("release request timeout")
            .expect("observed request channel closed");
        assert!(matches!(second, Request::ReleaseAll));
    }

    #[tokio::test]
    async fn action_side_button_command_sends_helper_request() {
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<Request>();
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(move |request| {
                let _ = observed_tx.send(request.clone());
                match request {
                    Request::Version => (true, wire_version()),
                    _ => (true, String::new()),
                }
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        session
            .start(&node_tx, TouchpadPrefs::default())
            .await
            .expect("start fake session");
        for _ in 0..5 {
            tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
                .await
                .expect("startup request timeout")
                .expect("startup request channel closed");
        }
        let (_commands_tx, mut commands_rx) = mpsc::channel(1);
        let flow = session
            .handle_command(
                HelperCommand::SetActionSideButtons {
                    mouse_back: true,
                    mouse_forward: false,
                },
                false,
                &mut commands_rx,
                &node_tx,
            )
            .await;
        assert_eq!(flow, Flow::Continue);
        let request = tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
            .await
            .expect("side-button request timeout")
            .expect("observed request channel closed");
        assert!(matches!(
            request,
            Request::SetActionSideButtons {
                mouse_back: true,
                mouse_forward: false,
            }
        ));
    }

    #[tokio::test]
    async fn repeated_release_local_does_not_extend_capture_grace_deadline() {
        let (mut session, _fake) =
            connected_session(spawn_fake_helper(|_| (true, wire_version())).await, false).await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        let (_commands_tx, mut commands_rx) = mpsc::channel(1);
        session.captured = true;
        session.capture_requested = true;
        session.release_deadline = None;
        assert_eq!(
            session
                .handle_command(
                    HelperCommand::ReleaseLocal,
                    false,
                    &mut commands_rx,
                    &node_tx,
                )
                .await,
            Flow::Continue
        );
        let first_deadline = session.release_deadline.expect("grace deadline");
        assert!(!session.capture_requested);
        assert!(session.captured);
        assert_eq!(
            session
                .handle_command(
                    HelperCommand::ReleaseLocal,
                    false,
                    &mut commands_rx,
                    &node_tx,
                )
                .await,
            Flow::Continue
        );
        assert_eq!(session.release_deadline, Some(first_deadline));
    }

    #[tokio::test]
    async fn cursor_position_failure_without_poison_continues_connection() {
        let (mut session, _fake) = connected_session(
            spawn_fake_helper(|request| match request {
                Request::QueryCursorPosition => (false, "cursor position unavailable".to_owned()),
                _ => (true, String::new()),
            })
            .await,
            false,
        )
        .await;
        let (node_tx, _node_rx) = mpsc::channel(8);
        let (_commands_tx, mut commands_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let flow = session
            .handle_command(
                HelperCommand::QueryCursorPosition(reply_tx),
                false,
                &mut commands_rx,
                &node_tx,
            )
            .await;
        assert_eq!(flow, Flow::Continue);
        assert_eq!(reply_rx.await.expect("cursor reply"), None);
        assert!(!session.client.is_poisoned());
    }

    #[tokio::test]
    async fn cursor_position_failure_on_poisoned_connection_reconnects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let (read, write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let _ = lines.next_line().await;
            drop(lines);
            drop(write);
        });
        let client = HelperClient::connect(path.as_path())
            .await
            .expect("connect fake helper");
        let mut session = HelperSession::new(client, false);
        let (node_tx, _node_rx) = mpsc::channel(8);
        let (_commands_tx, mut commands_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let flow = session
            .handle_command(
                HelperCommand::QueryCursorPosition(reply_tx),
                false,
                &mut commands_rx,
                &node_tx,
            )
            .await;
        assert_eq!(flow, Flow::Reconnect);
        assert_eq!(reply_rx.await.expect("cursor reply"), None);
        assert!(session.client.is_poisoned());
        server.abort();
    }
}
