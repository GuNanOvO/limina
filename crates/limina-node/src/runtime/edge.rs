//! Edge command handling shared by the Linux bridge and Windows helper.
//! Pure topology/geometry decisions stay in `limina_node::input_state`.

use super::*;

pub(super) fn record_cursor_position(
    runtime: &mut Runtime,
    output: u16,
    side: Side,
    along: u16,
    position: Option<i32>,
) {
    let layout = runtime
        .network
        .layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime
        .input_telemetry
        .record_edge_cursor(layout.outputs(), output, side, along, position);
}

/// Why an edge command is refused before any route is resolved. Keeping the
/// policy separate from the stateful command path makes the latch and
/// suppression boundaries directly testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeCommandRejection {
    CalibrationDrag,
    CaptureSuspended,
    Suppressed,
    EntrySuppressed,
}

impl EdgeCommandRejection {
    fn reply(self) -> (ReplyCode, &'static str) {
        match self {
            Self::CalibrationDrag => (ReplyCode::EdgeSuppressed, "calibration drag"),
            Self::CaptureSuspended => (ReplyCode::CaptureSuspended, "capture is suspended"),
            Self::Suppressed => (
                ReplyCode::EdgeSuppressed,
                "edge switching is temporarily paused",
            ),
            Self::EntrySuppressed => (ReplyCode::EntryEdgeSuppressed, "entry edge suppressed"),
        }
    }
}

fn pre_cursor_rejection(
    calibration_dragging: bool,
    presence: NetworkPresence,
) -> Option<EdgeCommandRejection> {
    if calibration_dragging {
        Some(EdgeCommandRejection::CalibrationDrag)
    } else if presence != NetworkPresence::Active {
        Some(EdgeCommandRejection::CaptureSuspended)
    } else {
        None
    }
}

fn suppression_rejection(
    suppress_active: bool,
    suppressed_until: Option<Instant>,
    now: Instant,
) -> Option<EdgeCommandRejection> {
    if suppress_active {
        Some(EdgeCommandRejection::Suppressed)
    } else if suppressed_until.is_some_and(|until| now < until) {
        Some(EdgeCommandRejection::EntrySuppressed)
    } else {
        None
    }
}

pub(crate) struct EdgeCoordinator {
    /// Transient edge-switching pause state (never persisted, never focus lock).
    pub(super) suppress: suppress::EdgeSuppress,
    pub(super) edge_suppressed_until: Option<Instant>,
    pub(super) entry_edge: Option<Side>,
    pub(super) entry_edge_armed: bool,
    pub(super) entry_edge_source: Option<PeerId>,
    pub(super) entry_edges: HashMap<PeerId, (Side, bool)>,
    pub(super) entry_edge_inward_px: i32,
    pub(super) entry_edges_inward: HashMap<PeerId, i32>,
    pub(super) inbound_policies: HashMap<PeerId, (u64, PointerLeasePolicy)>,
    pub(super) last_remote_pointer_source: Option<PeerId>,
    pub(super) pending_handoff_source: Option<PeerId>,
    pub(super) handoff: HandoffState,
    pub(super) last_warp: Option<(Instant, String, u32)>,
    pub(super) warp_pending: bool,
    pub(super) warp_generation: Option<u32>,
    pub(super) warp_epoch: Option<u64>,
    pub(super) warp_source: Option<PeerId>,
    pub(super) warp_deadline: Option<Instant>,
    pub(crate) handoff_probe: Option<(PeerId, u64, u16, Side)>,
    pub(crate) handoff_probe_edge: Option<(u16, Side, u16, Option<i32>)>,
    pub(crate) handoff_probe_cancelled: bool,
    pub(super) deferred_pointer: Vec<InputEvent>,
    pub(super) early_pointer: Vec<(u64, PeerId, Instant, Vec<InputEvent>)>,
    pub(super) emergency: Option<EmergencyRouter>,
    pub(crate) pending_edge: Option<PendingEdge>,
    pub(crate) pending_push: Option<PendingPush>,
    pub(crate) pending_remote_push: Option<PendingRemotePush>,
    pub(super) pending_remote_dwell: Option<(u64, PeerId, u64)>,
    pub(super) helper_edge_held: bool,
    /// Last time `on_edge_prepare` asked the helper to warm local devices.
    pub(super) last_edge_prepare_at: Option<Instant>,
    /// Latest left/right/middle buttons held by a local pointer.
    pub(super) local_buttons: u8,
    /// Modifier bitmask held by local physical keys.
    pub(super) local_modifiers: u8,
    /// Whether the helper monitor can report relative displacement.
    pub(super) local_push_available: bool,
    /// Whether the helper is currently streaming displacement for a pending
    /// barrier.
    pub(super) push_tracking_armed: bool,
    pub(super) edge_token: u64,
}

impl EdgeCoordinator {
    pub(super) fn new(emergency: Option<EmergencyRouter>) -> Self {
        Self {
            suppress: suppress::EdgeSuppress::new(),
            edge_suppressed_until: None,
            entry_edge: None,
            entry_edge_armed: false,
            entry_edge_source: None,
            entry_edges: HashMap::new(),
            entry_edge_inward_px: 0,
            entry_edges_inward: HashMap::new(),
            inbound_policies: HashMap::new(),
            last_remote_pointer_source: None,
            pending_handoff_source: None,
            handoff: HandoffState::default(),
            last_warp: None,
            warp_pending: false,
            warp_generation: None,
            warp_epoch: None,
            warp_source: None,
            warp_deadline: None,
            handoff_probe: None,
            handoff_probe_edge: None,
            handoff_probe_cancelled: false,
            deferred_pointer: Vec::new(),
            early_pointer: Vec::new(),
            emergency,
            pending_edge: None,
            pending_push: None,
            pending_remote_push: None,
            pending_remote_dwell: None,
            helper_edge_held: false,
            last_edge_prepare_at: None,
            local_buttons: 0,
            local_modifiers: 0,
            local_push_available: false,
            push_tracking_armed: false,
            edge_token: 0,
        }
    }

    pub(super) fn arm_warp(&mut self, token: u32, epoch: u64, queued: bool, timeout: Duration) {
        self.warp_pending = queued;
        if queued {
            self.warp_generation = Some(token);
            self.warp_epoch = Some(epoch);
            self.warp_deadline = Some(Instant::now() + timeout);
        } else {
            self.warp_generation = None;
            self.warp_epoch = None;
            self.warp_source = None;
            self.warp_deadline = None;
            self.deferred_pointer.clear();
        }
    }

    pub(super) fn refresh_warp_deadline(&mut self, token: u32, timeout: Duration) {
        if self.warp_pending && self.warp_generation == Some(token) {
            self.warp_deadline = Some(Instant::now() + timeout);
        }
    }

    pub(super) fn clear_warp_state(&mut self) {
        self.warp_pending = false;
        self.warp_generation = None;
        self.warp_epoch = None;
        self.warp_source = None;
        self.warp_deadline = None;
        self.deferred_pointer.clear();
    }

    pub(super) fn clear_transient_input(&mut self) {
        self.clear_warp_state();
        self.early_pointer.clear();
        self.handoff_probe = None;
        self.handoff_probe_edge = None;
        self.local_modifiers = 0;
    }

    pub(super) fn active_inbound_lease_for_edge(
        &self,
        leases: &LeaseBook,
        now: u64,
    ) -> Option<InboundLease> {
        let active_leases: Vec<_> = leases
            .inbounds()
            .iter()
            .copied()
            .filter(|lease| !lease.is_expired(now))
            .collect();
        if active_leases.is_empty() {
            return None;
        }
        Some(
            self.last_remote_pointer_source
                .and_then(|source| {
                    active_leases
                        .iter()
                        .copied()
                        .find(|lease| lease.source == source)
                })
                .or_else(|| {
                    self.entry_edge_source.and_then(|source| {
                        active_leases
                            .iter()
                            .copied()
                            .find(|lease| lease.source == source)
                    })
                })
                .unwrap_or(active_leases[0]),
        )
    }

    pub(super) fn entry_edge_for(&self, source: PeerId) -> (Option<Side>, bool) {
        if let Some((edge, armed)) = self.entry_edges.get(&source) {
            return (Some(*edge), *armed);
        }
        if self.entry_edge_source.is_none() || self.entry_edge_source == Some(source) {
            (self.entry_edge, self.entry_edge_armed)
        } else {
            (None, false)
        }
    }

    pub(super) fn set_inbound_policy(
        &mut self,
        source: PeerId,
        epoch: u64,
        policy: PointerLeasePolicy,
    ) {
        self.inbound_policies.insert(source, (epoch, policy));
    }

    pub(super) fn inbound_policy(&self, source: PeerId, epoch: u64) -> Option<PointerLeasePolicy> {
        self.inbound_policies
            .get(&source)
            .filter(|(stored_epoch, _)| *stored_epoch == epoch)
            .map(|(_, policy)| *policy)
    }

    pub(super) fn clear_entry_edge_for(&mut self, source: PeerId) {
        self.entry_edges.remove(&source);
        self.entry_edges_inward.remove(&source);
        self.inbound_policies.remove(&source);
        if self.entry_edge_source == Some(source) {
            self.entry_edge = None;
            self.entry_edge_armed = false;
            self.entry_edge_source = None;
            self.entry_edge_inward_px = 0;
        }
    }

    pub(super) fn reject_target_handoff(&mut self, reason: &str) -> bool {
        if let Some(source) = self.pending_handoff_source.take() {
            self.clear_entry_edge_for(source);
        } else {
            self.entry_edge = None;
            self.entry_edge_armed = false;
            self.entry_edge_source = None;
        }
        self.handoff.target.reject(reason)
    }

    pub(super) fn cancel_target_handoff_for_lease(&mut self, source: PeerId, epoch: u64) {
        let Some(pending) = self.handoff.target.pending() else {
            return;
        };
        let belongs = match self.pending_handoff_source {
            Some(pending_source) => pending_source == source,
            None => pending.epoch == epoch,
        };
        if belongs {
            self.reject_target_handoff("inbound lease removed");
        }
    }

    pub(super) fn clear_entry_edge(&mut self) {
        self.entry_edge = None;
        self.entry_edge_armed = false;
        self.entry_edge_source = None;
        self.entry_edges.clear();
        self.entry_edge_inward_px = 0;
        self.entry_edges_inward.clear();
        self.inbound_policies.clear();
        self.pending_remote_dwell = None;
        self.pending_handoff_source = None;
        // Any lease/release/handoff change invalidates a pending retarget
        // request on the target side. The held bridge reply must be answered
        // non-ok; dropping it would leave KWin latched on an accepted edge.
        self.handoff
            .target
            .reject("entry edge or lease state changed");
    }

    pub(super) fn reset_emergency_gesture(&mut self) {
        if let Some(router) = self.emergency.as_mut() {
            router.reset();
        }
    }
}

pub(super) struct ResolvedSeam {
    pub(super) target: PeerId,
    pub(super) target_output: u16,
    pub(super) mapped_coordinate: Option<f64>,
    pub(super) target_origin: Option<(i32, i32)>,
    pub(super) target_extent: Option<f64>,
}

async fn reject_corner_deadzone(runtime: &mut Runtime, reply: oneshot::Sender<Reply>) {
    // The Windows helper latches an edge until it leaves the edge. An empty
    // ApplyFast batch is a side-effect-free reset so the same edge can report
    // again after sliding out of the corner deadzone.
    send_helper(
        &runtime.helper,
        HelperCommand::ApplyNow(InputBatch {
            epoch: 0,
            seq: 0,
            events: Vec::new(),
        }),
    )
    .await;
    let _ = reply.send(Reply::coded(
        ReplyCode::EdgeDeadzone,
        "edge crossing is inside a corner deadzone",
    ));
}

fn game_mode_edge_reject(
    helper_edge: bool,
    edge_state: &mut EdgeCoordinator,
    reply: oneshot::Sender<Reply>,
) {
    reject_game_mode_edge(reply);
    if helper_edge {
        edge_state.helper_edge_held = true;
    }
}

impl Runtime {
    /// Resolve one output side with the stored seam calibrations. A
    /// calibration only selects a target while its geometry fingerprint still
    /// matches; stale calibrations fall back to the overlapping geometry.
    pub(super) fn resolve_seam(
        &self,
        output: u16,
        side: Side,
        position: Option<i32>,
        along: u16,
    ) -> Option<ResolvedSeam> {
        let (local_output, edges) = {
            let layout = self
                .network
                .layout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let local_output = layout
                .outputs()
                .iter()
                .find(|candidate| candidate.id == output)
                .cloned();
            let edges: Vec<limina_layout::LayoutEdge> =
                layout.resolve_all(output, side).cloned().collect();
            (local_output, edges)
        };
        if edges.is_empty() {
            return None;
        }
        let (calibrations, network_id, origins) = {
            let state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let calibrations = state
                .topology()
                .map(|topology| topology.calibrations().to_vec())
                .unwrap_or_default();
            let network_id = state.active().unwrap_or("").to_owned();
            let origins: HashMap<PeerId, (i32, i32)> = state
                .topology()
                .map(|topology| {
                    topology
                        .nodes()
                        .iter()
                        .map(|node| (node.peer, (node.x, node.y)))
                        .collect()
                })
                .unwrap_or_default();
            (calibrations, network_id, origins)
        };
        let coordinate = local_output.as_ref().map(|local| {
            position.map(f64::from).unwrap_or_else(|| {
                let extent = match side {
                    Side::Left | Side::Right => f64::from(local.height),
                    Side::Top | Side::Bottom => f64::from(local.width),
                };
                f64::from(along.min(1000)) * extent / 1000.0
            })
        });
        let default = |edge: &limina_layout::LayoutEdge| ResolvedSeam {
            target: edge.to_peer,
            target_output: edge.to_output,
            mapped_coordinate: None,
            target_origin: origins.get(&edge.to_peer).copied(),
            target_extent: None,
        };
        let mut fallback = None;
        let mut live_calibration = false;
        for edge in &edges {
            let Some(local) = local_output.as_ref() else {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            };
            let remote = self
                .network
                .peer_outputs
                .get(&edge.to_peer)
                .and_then(|(_, outputs)| {
                    outputs
                        .iter()
                        .find(|candidate| candidate.id == edge.to_output)
                        .cloned()
                });
            let local_end = limina_layout::SeamEnd {
                peer: self.local,
                output: local.id,
                side,
            };
            let remote_end = limina_layout::SeamEnd {
                peer: edge.to_peer,
                output: edge.to_output,
                side: side.opposite(),
            };
            let key = limina_layout::SeamKey::new(local_end, remote_end);
            let Some(calibration) = calibrations.iter().find(|candidate| candidate.key == key)
            else {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            };
            let Some(remote) = remote else {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            };
            let output_for = |end: limina_layout::SeamEnd| {
                if end.peer == self.local {
                    Some(local.clone())
                } else if end.peer == edge.to_peer && end.output == remote.id {
                    Some(remote.clone())
                } else {
                    None
                }
            };
            let (Some(first), Some(second)) = (output_for(key.first), output_for(key.second))
            else {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            };
            let geometry = limina_layout::GeometryFingerprint::new(&network_id, &first, &second);
            if calibration.is_stale(&geometry) {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            }
            live_calibration = true;
            let Some(source_coordinate) = coordinate else {
                fallback.get_or_insert_with(|| default(edge));
                continue;
            };
            let Some(mapped) = calibration.map_from(local_end, source_coordinate) else {
                // This seam's protected interval rejects the crossing. Keep
                // looking for another calibrated output on the same side.
                continue;
            };
            return Some(ResolvedSeam {
                target: edge.to_peer,
                target_output: edge.to_output,
                mapped_coordinate: Some(mapped),
                target_origin: origins.get(&edge.to_peer).copied(),
                target_extent: Some(match side {
                    Side::Left | Side::Right => f64::from(remote.height),
                    Side::Top | Side::Bottom => f64::from(remote.width),
                }),
            });
        }
        fallback.or_else(|| {
            // No calibrated candidate accepted the crossing. A calibrated
            // seam that owns this side must protect the whole edge rather
            // than silently routing through a different neighbour.
            if live_calibration {
                None
            } else {
                edges.first().map(default)
            }
        })
    }

    /// Whether a local physical crossing must first satisfy the push barrier.
    fn push_barrier_active(&self) -> bool {
        self.settings.edge_push_px > 0
            && self.edge_state.local_push_available
            && self.session_state.local_monitor_available
            && self.helper.is_some()
    }

    /// Arm the helper's unthrottled displacement stream. Failing to arm must
    /// not trap the user at the edge, so the caller falls back to the
    /// pre-barrier crossing path.
    fn arm_push_tracking(&mut self) -> bool {
        if self.edge_state.push_tracking_armed {
            return true;
        }
        let Some(helper) = self.helper.as_ref() else {
            return false;
        };
        if !helper.try_critical(HelperCommand::PushTrack(true)) {
            return false;
        }
        self.edge_state.push_tracking_armed = true;
        true
    }

    fn disarm_push_tracking(&mut self) {
        if !self.edge_state.push_tracking_armed {
            return;
        }
        self.edge_state.push_tracking_armed = false;
        if let Some(helper) = self.helper.as_ref() {
            helper.try_critical(HelperCommand::PushTrack(false));
        }
    }

    /// Answer a helper edge report's synthetic reset batch so the same
    /// physical edge can report again after a cancelled push.
    pub(super) fn reset_helper_edge_latch(&mut self, helper_edge: bool) {
        if !helper_edge {
            return;
        }
        if let Some(helper) = self.helper.as_ref() {
            helper.try_critical(HelperCommand::ApplyNow(InputBatch {
                epoch: 0,
                seq: 0,
                events: Vec::new(),
            }));
        }
    }
    pub(super) fn cancel_pending_push(&mut self, reply: Reply) {
        let Some(pending) = self.edge_state.pending_push.take() else {
            return;
        };
        let _ = pending.reply.send(reply);
        self.disarm_push_tracking();
        self.reset_helper_edge_latch(pending.helper_edge);
    }

    pub(super) fn cancel_remote_edge_pending_for(
        &mut self,
        source: PeerId,
        epoch: u64,
        reason: &str,
    ) {
        if self
            .edge_state
            .pending_remote_push
            .as_ref()
            .is_some_and(|pending| pending.source == source && pending.epoch == epoch)
        {
            self.cancel_pending_remote_push(Reply::coded(ReplyCode::EdgeDwellCancelled, reason));
        }
        if self
            .edge_state
            .pending_remote_dwell
            .is_some_and(|(_, own_source, own_epoch)| own_source == source && own_epoch == epoch)
        {
            self.cancel_pending_edge();
        }
    }

    pub(super) fn cancel_pending_remote_push(&mut self, reply: Reply) {
        let Some(pending) = self.edge_state.pending_remote_push.take() else {
            return;
        };
        let _ = pending.reply.send(reply);
        self.reset_helper_edge_latch(pending.helper_edge);
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn schedule_edge_dwell(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
        helper_edge: bool,
        dwell_ms: u64,
        remote: Option<(PeerId, u64)>,
    ) {
        self.edge_state.edge_token = self.edge_state.edge_token.wrapping_add(1);
        let token = self.edge_state.edge_token;
        self.edge_state.pending_remote_dwell = remote.map(|(source, epoch)| (token, source, epoch));
        if let Some(previous) = self.edge_state.pending_edge.replace(PendingEdge {
            token,
            output,
            side,
            along,
            position,
            reply,
            helper_edge,
        }) {
            let _ = previous.reply.send(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge dwell superseded",
            ));
        }
        let tx = self.events_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(dwell_ms)).await;
            let _ = tx.send(Event::EdgeDwell { token }).await;
        });
    }

    /// Feed raw pre-scale remote pointer displacement into the active remote
    /// push barrier. Returns true when the batch triggered the edge action and
    /// must not be injected afterwards.
    pub(super) async fn observe_remote_push_motion(
        &mut self,
        source: PeerId,
        epoch: u64,
        events: &[InputEvent],
    ) -> bool {
        let active = self
            .edge_state
            .pending_remote_push
            .as_ref()
            .is_some_and(|pending| pending.source == source && pending.epoch == epoch);
        if !active {
            return false;
        }
        if self
            .inbound_held
            .get(&source)
            .is_some_and(|held| held.buttons().next().is_some())
        {
            self.cancel_pending_remote_push(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "remote mouse button is down",
            ));
            return false;
        }
        let now = Instant::now();
        let Some(pending) = self.edge_state.pending_remote_push.as_mut() else {
            return false;
        };
        let mut crossed = false;
        for event in events {
            if event.kind != 2 || !matches!(event.code, 0 | 1) {
                continue;
            }
            let (dx, dy) = if event.code == 0 {
                (event.value, 0)
            } else {
                (0, event.value)
            };
            crossed = pending.push.motion(dx, dy, now);
            if pending.push.withdrew() {
                break;
            }
        }
        let withdrew = self
            .edge_state
            .pending_remote_push
            .as_ref()
            .is_some_and(|pending| pending.push.withdrew());
        if withdrew {
            self.cancel_pending_remote_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "remote pointer moved back from the edge",
            ));
            return false;
        }
        if !crossed {
            return false;
        }
        let Some(pending) = self.edge_state.pending_remote_push.take() else {
            return false;
        };
        let dwell_ms = self
            .edge_state
            .inbound_policy(pending.source, pending.epoch)
            .unwrap_or_default()
            .edge_dwell_ms();
        if dwell_ms > 0 {
            self.schedule_edge_dwell(
                pending.output,
                pending.side,
                pending.along,
                pending.position,
                pending.reply,
                pending.helper_edge,
                dwell_ms,
                Some((pending.source, pending.epoch)),
            )
            .await;
        } else {
            self.on_edge_command(
                pending.output,
                pending.side,
                pending.along,
                pending.position,
                pending.reply,
                false,
                true,
                pending.helper_edge,
            )
            .await;
        }
        true
    }

    /// Hold a local edge for raw outward displacement. Returns the reply when
    /// the barrier does not apply, so the caller continues normally.
    fn hold_for_edge_push(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
        helper_edge: bool,
    ) -> Option<oneshot::Sender<Reply>> {
        if !self.push_barrier_active() {
            return Some(reply);
        }
        if self.edge_state.pending_push.is_some() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "an edge push barrier is already pending",
            ));
            return None;
        }
        if !self.arm_push_tracking() {
            return Some(reply);
        }
        if self.edge_state.edge_token.checked_add(1).is_some() {
            self.edge_state.edge_token = self.edge_state.edge_token.wrapping_add(1);
        }
        if let Some(pending) = self.edge_state.pending_edge.take() {
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge push barrier superseded the dwell",
            ));
        }
        self.edge_state.pending_push = Some(PendingPush {
            output,
            side,
            along,
            position,
            reply,
            push: EdgePush::begin(
                side,
                self.settings.edge_push_px,
                self.edge_state.local_buttons,
                Instant::now(),
            ),
            helper_edge,
        });
        None
    }

    pub(super) fn push_deadline(&self) -> Option<Instant> {
        let local = self
            .edge_state
            .pending_push
            .as_ref()
            .map(|pending| pending.push.deadline());
        let remote = self
            .edge_state
            .pending_remote_push
            .as_ref()
            .map(|pending| pending.push.deadline());
        match (local, remote) {
            (Some(local), Some(remote)) => Some(local.min(remote)),
            (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
            (None, None) => None,
        }
    }

    pub(super) fn on_local_pointer_capability(&mut self, available: bool) {
        self.edge_state.local_push_available = available;
        if !available {
            self.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "relative pointer displacement is unavailable",
            ));
        }
    }

    pub(super) fn on_local_pointer_buttons(&mut self, buttons: u8) {
        self.edge_state.local_buttons = buttons;
        if buttons == 0 {
            if self.edge_state.helper_edge_held {
                self.edge_state.helper_edge_held = false;
                self.reset_helper_edge_latch(true);
            }
            return;
        }
        // A button pressed during a dwell or a push means the user is
        // resizing, dragging, or selecting, not crossing.
        if self.edge_state.pending_edge.is_some() {
            self.cancel_pending_edge();
        }
        self.cancel_pending_push(Reply::coded(
            ReplyCode::EdgeSuppressed,
            "mouse button is down",
        ));
    }

    pub(super) async fn on_local_pointer_delta(&mut self, dx: i32, dy: i32) {
        let shake_triggered = self.settings.shake_to_locate
            && self
                .input_telemetry
                .observe_local_pointer_delta(Self::now_ms(), dx, dy);
        if shake_triggered {
            super::visual::shake_locate(self).await;
        }
        if self.edge_state.local_buttons != 0
            || self
                .edge_state
                .pending_push
                .as_ref()
                .is_some_and(|pending| pending.push.suppressed())
        {
            self.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "mouse button is down",
            ));
            return;
        }
        let Some(pending) = self.edge_state.pending_push.as_mut() else {
            return;
        };
        let crossed = pending.push.motion(dx, dy, Instant::now());
        if pending.push.withdrew() {
            self.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "pointer moved back from the edge",
            ));
            return;
        }
        if !crossed {
            return;
        }
        let Some(pending) = self.edge_state.pending_push.take() else {
            return;
        };
        self.disarm_push_tracking();
        self.on_edge_command(
            pending.output,
            pending.side,
            pending.along,
            pending.position,
            pending.reply,
            true,
            true,
            pending.helper_edge,
        )
        .await;
    }

    pub(super) fn on_edge_push_timeout(&mut self) {
        let now = Instant::now();
        let local_expired = self
            .edge_state
            .pending_push
            .as_ref()
            .is_some_and(|pending| pending.push.idle_expired(now));
        if local_expired {
            self.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge push timed out",
            ));
        }
        let remote_expired = self
            .edge_state
            .pending_remote_push
            .as_ref()
            .is_some_and(|pending| pending.push.idle_expired(now));
        if remote_expired {
            self.cancel_pending_remote_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "remote edge push timed out",
            ));
        }
    }

    /// A Windows corner can report more than one outer edge at once. Choose
    /// the first candidate that is not in the corner deadzone and is eligible
    /// for the current entry-edge/session context; an unusable first candidate
    /// must not shadow a connected second candidate.
    pub(super) async fn on_helper_edge(&mut self, candidates: Vec<HelperEdgeCandidate>) {
        if self.edge_state.suppress.active() {
            return;
        }
        let mut saw_deadzone = false;
        let now = Self::now_ms();
        for candidate in candidates {
            record_cursor_position(
                self,
                candidate.output,
                candidate.side,
                candidate.along,
                Some(candidate.position),
            );
            if self.corner_deadzone_hit(candidate.output, candidate.side, candidate.along) {
                saw_deadzone = true;
                continue;
            }
            let Some(ResolvedSeam { target, .. }) = self.resolve_seam(
                candidate.output,
                candidate.side,
                Some(candidate.position),
                candidate.along,
            ) else {
                continue;
            };
            if target == self.local || !self.network.connected.contains(&target) {
                continue;
            }
            if let Some(lease) = self
                .edge_state
                .active_inbound_lease_for_edge(&self.leases, now)
            {
                let (entry_edge, entry_armed) = self.edge_state.entry_edge_for(lease.source);
                if target_edge_decision(
                    entry_edge,
                    entry_armed,
                    candidate.side,
                    lease.source,
                    target,
                ) == EdgeDecision::Suppressed
                {
                    continue;
                }
            }
            let (reply, _drop) = oneshot::channel();
            self.on_edge_command_inner(
                candidate.output,
                candidate.side,
                candidate.along,
                Some(candidate.position),
                reply,
                true,
                true,
            )
            .await;
            return;
        }
        if saw_deadzone {
            // Match the single-edge deadzone path: reset the Windows helper
            // latch so the same physical crossing can report after sliding out.
            send_helper(
                &self.helper,
                HelperCommand::ApplyNow(InputBatch {
                    epoch: 0,
                    seq: 0,
                    events: Vec::new(),
                }),
            )
            .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_edge_command_inner(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
        allow_dwell: bool,
        helper_edge: bool,
    ) {
        self.on_edge_command(
            output,
            side,
            along,
            position,
            reply,
            allow_dwell,
            false,
            helper_edge,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_edge_command(
        &mut self,
        output: u16,
        side: Side,
        mut along: u16,
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
        allow_dwell: bool,
        push_ready: bool,
        helper_edge: bool,
    ) {
        record_cursor_position(self, output, side, along, position);
        if let Some(rejection) =
            pre_cursor_rejection(self.calibration.dragging(), self.network.network_presence)
        {
            let (code, message) = rejection.reply();
            let _ = reply.send(Reply::coded(code, message));
            return;
        }
        let _ = position;
        if let Some(rejection) = suppression_rejection(
            self.edge_state.suppress.active(),
            self.edge_state.edge_suppressed_until,
            Instant::now(),
        ) {
            let (code, message) = rejection.reply();
            let _ = reply.send(Reply::coded(code, message));
            return;
        }
        if self.corner_deadzone_hit(output, side, along) {
            reject_corner_deadzone(self, reply).await;
            return;
        }
        let Some(resolved) = self.resolve_seam(output, side, position, along) else {
            let _ = reply.send(
                Reply::coded(ReplyCode::NoPeerOnEdge, "no peer on that edge")
                    .with_param("output", output.to_string())
                    .with_param("side", side.as_str()),
            );
            return;
        };
        let target = resolved.target;
        let target_output = resolved.target_output;
        if target == self.local || !self.network.connected.contains(&target) {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::EdgePeerDisconnected,
                    "edge peer is not connected",
                )
                .with_param("peer", hex(&target.0)),
            );
            return;
        }
        let now = Self::now_ms();
        // A node with an active inbound session never opens its own outbound.
        // It can only return to the session source or ask the source to move
        // the session to the neighbouring node on this edge.
        let expired = self.leases.take_expired_inbounds(now);
        if !expired.is_empty() {
            suppress::clear(self);
            self.edge_state.clear_warp_state();
            let remaining = self.leases.has_active_inbound(now);
            if !remaining {
                self.inbound_held.clear();
                self.input_telemetry.sas_armed.clear();
                self.input_telemetry.lock_armed.clear();
                self.edge_state.clear_entry_edge();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.focus_state.note_focus_transition();
            }
            for lease in &expired {
                super::input::invalidate_input_reorder(self, lease.source);
                self.input_telemetry.sas_armed.remove(&lease.source);
                self.input_telemetry.lock_armed.remove(&lease.source);
                self.cancel_remote_edge_pending_for(
                    lease.source,
                    lease.epoch,
                    "inbound lease expired",
                );
                self.edge_state
                    .cancel_target_handoff_for_lease(lease.source, lease.epoch);
                self.edge_state.clear_entry_edge_for(lease.source);
                if remaining {
                    self.release_inbound_source_input(lease.source).await;
                }
                self.reject_input(lease.source, lease.epoch, 0, RejectReason::LeaseExpired)
                    .await;
            }
            self.focus_state.sync_projection(&self.leases);
        }
        if let Some(lease) = self
            .edge_state
            .active_inbound_lease_for_edge(&self.leases, now)
        {
            let policy = self
                .edge_state
                .inbound_policy(lease.source, lease.epoch)
                .unwrap_or_default();
            if crate::game_mode::edges_suppressed_for_target(policy) {
                game_mode_edge_reject(helper_edge, &mut self.edge_state, reply);
                return;
            }
            let inbound_modifiers = super::input::active_inbound_modifiers(self, now);
            if limina_node::edge_policy::edge_paused_by_modifiers(
                policy.pause_edge_while_modifier_held(),
                self.edge_state.local_modifiers,
                inbound_modifiers,
            ) {
                let _ = reply.send(Reply::coded(
                    ReplyCode::EdgeSuppressed,
                    "modifier key is down",
                ));
                if helper_edge {
                    self.edge_state.helper_edge_held = true;
                }
                return;
            }
            if !self.remote_pointer_attributed() {
                let _ = reply.send(Reply::coded(
                    ReplyCode::EntryEdgeSuppressed,
                    "edge was not attributed to remote input",
                ));
                if helper_edge && self.conflict_mode != limina_config::ConflictMode::BlendConcurrent
                {
                    self.edge_state.helper_edge_held = true;
                }
                return;
            }
            let (entry_edge, entry_armed) = self.edge_state.entry_edge_for(lease.source);
            let decision =
                target_edge_decision(entry_edge, entry_armed, side, lease.source, target);
            if decision != EdgeDecision::Suppressed {
                if self
                    .inbound_held
                    .get(&lease.source)
                    .is_some_and(|held| held.buttons().next().is_some())
                {
                    let _ = reply.send(Reply::coded(
                        ReplyCode::EdgeSuppressed,
                        "remote mouse button is down",
                    ));
                    if helper_edge {
                        self.edge_state.helper_edge_held = true;
                    }
                    return;
                }
                if allow_dwell && !push_ready {
                    let push_px = policy.edge_push_px();
                    if push_px > 0 {
                        if self.edge_state.pending_remote_push.is_some() {
                            let _ = reply.send(Reply::coded(
                                ReplyCode::EdgeSuppressed,
                                "an edge push barrier is already pending",
                            ));
                            return;
                        }
                        self.edge_state.pending_remote_push = Some(PendingRemotePush {
                            output,
                            side,
                            along,
                            position,
                            reply,
                            push: EdgePush::begin(side, push_px, 0, Instant::now()),
                            source: lease.source,
                            epoch: lease.epoch,
                            helper_edge,
                        });
                        return;
                    }
                    let dwell_ms = policy.edge_dwell_ms();
                    if dwell_ms > 0 {
                        self.schedule_edge_dwell(
                            output,
                            side,
                            along,
                            position,
                            reply,
                            helper_edge,
                            dwell_ms,
                            Some((lease.source, lease.epoch)),
                        )
                        .await;
                        return;
                    }
                }
            }
            match decision {
                EdgeDecision::Suppressed => {
                    let _ = reply.send(Reply::coded(
                        ReplyCode::EntryEdgeSuppressed,
                        "entry edge is suppressed until the pointer leaves it",
                    ));
                }
                EdgeDecision::ReturnToSource => {
                    self.return_to_source(target, output, side, along, position, reply)
                        .await;
                }
                EdgeDecision::RequestHandoff => {
                    if self.edge_state.handoff_probe.is_some() {
                        let _ = reply.send(Reply::coded(
                            ReplyCode::EntryEdgeSuppressed,
                            "a handoff probe is already pending",
                        ));
                        return;
                    }
                    let key = (lease.source, lease.epoch, output, side);
                    self.edge_state.handoff_probe = Some(key);
                    self.edge_state.handoff_probe_edge = Some((output, side, along, position));
                    self.edge_state.handoff_probe_cancelled = false;
                    // Hold the reply while the same physical motion's
                    // LocalActivity reaches the daemon, then re-check the
                    // attribution, session, target, and connectivity.
                    // Replying accepted now would disarm KWin even if the
                    // crossing then turns out to be local.
                    let (source, epoch) = (lease.source, lease.epoch);
                    let tx = self.events_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(EDGE_ATTRIBUTION_HOLD).await;
                        let _ = tx
                            .send(Event::EdgeHandoffProbe {
                                output,
                                side,
                                along,
                                position,
                                source,
                                epoch,
                                reply,
                            })
                            .await;
                    });
                }
            }
            return;
        }
        // Everything below is a local physical edge crossing. A released
        // target has no inbound lease any more, so its local edge must claim
        // a new target normally even if injected motion was recent.
        if limina_node::input_state::edge_allowed(
            self.network.network_presence,
            self.session_state.session.capture_intent,
            InputOrigin::LocalPhysical,
        )
        .is_err()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is off for this edge origin",
            ));
            return;
        }
        if !self
            .session_state
            .session
            .session_enabled(self.network.network_presence)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is suspended",
            ));
            return;
        }
        if let Some(expired) = self.leases.outbound().filter(|lease| lease.is_expired(now)) {
            super::input::exit_game_mode(self).await;
            self.leases.clear_outbound_if(expired.target, expired.epoch);
            self.input_telemetry.reset_scroll_scaler();
            self.mesh
                .send(
                    expired.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&expired.target.0),
                        source: hex(&self.local.0),
                        epoch: expired.epoch,
                    },
                )
                .await;
            self.focus_state.sync_projection(&self.leases);
            #[cfg(test)]
            self.released_outbounds
                .push((expired.target, expired.epoch));
        }
        if let Some(lease) = self.leases.outbound() {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::CaptureSuspended,
                    "this node is already operating another target",
                )
                .with_param("peer", hex(&lease.target.0)),
            );
            return;
        }
        if self.edge_state.local_buttons != 0 {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "mouse button is down",
            ));
            self.edge_state.helper_edge_held |= helper_edge;
            return;
        }
        let local_modifier_paused = limina_node::edge_policy::edge_paused_by_modifiers(
            self.settings.pause_edge_while_modifier_held,
            self.edge_state.local_modifiers,
            0,
        );
        if local_modifier_paused {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "modifier key is down",
            ));
            self.edge_state.helper_edge_held |= helper_edge;
            return;
        }
        let reply = if allow_dwell && !push_ready {
            match self.hold_for_edge_push(output, side, along, position, reply, helper_edge) {
                Some(reply) => reply,
                None => return,
            }
        } else {
            reply
        };
        if allow_dwell && self.settings.edge_dwell_ms > 0 {
            self.edge_state.edge_token = self.edge_state.edge_token.wrapping_add(1);
            let token = self.edge_state.edge_token;
            self.edge_state.pending_remote_dwell = None;
            // The reply is held until the dwell actually claims; a cancel or
            // superseding edge answers this exact request non-ok.
            if let Some(previous) = self.edge_state.pending_edge.replace(PendingEdge {
                token,
                output,
                side,
                along,
                position,
                reply,
                helper_edge,
            }) {
                let _ = previous.reply.send(Reply::coded(
                    ReplyCode::EdgeDwellCancelled,
                    "edge dwell superseded",
                ));
            }
            let tx = self.events_tx.clone();
            let delay = Duration::from_millis(self.settings.edge_dwell_ms);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = tx.send(Event::EdgeDwell { token }).await;
            });
            return;
        }
        if self.pending_lease.is_some() {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "input lease is already pending",
            ));
            return;
        }
        // A new outgoing edge invalidates any warp still in
        // flight for the old direction.
        self.edge_state.pending_edge = None;
        self.edge_state.clear_warp_state();
        // Input already queued before the handoff belongs to
        // the old local cursor. Forwarding it after warp makes
        // the target overshoot and can immediately re-trigger
        // the entry edge; drop the stale frames.
        self.pending.clear();
        while self.input_rx.try_recv().is_ok() {}
        let (source_x, source_y, aligned) = {
            let state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .topology()
                .and_then(|topology| {
                    topology
                        .nodes()
                        .iter()
                        .find(|node| node.peer == self.local)
                        .map(|node| (node.x, node.y, topology.aligned()))
                })
                .unwrap_or((0, 0, false))
        };
        let source_output = output_rect(&self.network.layout, output)
            .unwrap_or_else(|| workspace_geometry(&self.network.layout));
        let local_x = position
            .map(|value| value.clamp(0, i32::from(source_output.2).saturating_sub(1)))
            .unwrap_or_else(|| i32::from(along.min(1000)) * i32::from(source_output.2) / 1000);
        let local_y = position
            .map(|value| value.clamp(0, i32::from(source_output.3).saturating_sub(1)))
            .unwrap_or_else(|| i32::from(along.min(1000)) * i32::from(source_output.3) / 1000);
        let global_x = match side {
            Side::Left => source_x + source_output.0,
            Side::Right => source_x + source_output.0 + i32::from(source_output.2),
            Side::Top | Side::Bottom => source_x + source_output.0 + local_x,
        };
        let mut global_y = match side {
            Side::Top => source_y + source_output.1,
            Side::Bottom => source_y + source_output.1 + i32::from(source_output.3),
            Side::Left | Side::Right => source_y + source_output.1 + local_y,
        };
        let mut global_x = global_x;
        if let (Some(mapped), Some(origin), Some(extent)) = (
            resolved.mapped_coordinate,
            resolved.target_origin,
            resolved.target_extent,
        ) {
            if extent > 0.0 {
                along = ((mapped / extent) * 1000.0).round().clamp(0.0, 1000.0) as u16;
            }
            let target_output_rect =
                self.network
                    .peer_outputs
                    .get(&target)
                    .and_then(|(_, outputs)| {
                        outputs
                            .iter()
                            .find(|candidate| candidate.id == target_output)
                    });
            if let Some(target_output_rect) = target_output_rect {
                let mapped = mapped.round() as i32;
                match side {
                    Side::Left | Side::Right => {
                        global_y = origin.1 + target_output_rect.y + mapped;
                    }
                    Side::Top | Side::Bottom => {
                        global_x = origin.0 + target_output_rect.x + mapped;
                    }
                }
            }
        }
        let epoch = next_generation(self.focus_state.generation);
        if let Err(reason) = self
            .leases
            .begin_outbound(target, epoch, Self::now_ms(), LEASE_TTL_MS)
        {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::CaptureSuspended,
                    format!("input lease unavailable: {reason:?}"),
                )
                .with_param("peer", hex(&target.0)),
            );
            return;
        }
        let pending = PendingLease {
            target,
            epoch,
            side: Some(side),
            cancel_on_edge_cancel: !allow_dwell || self.settings.edge_dwell_ms > 0,
            deadline: Instant::now() + self.peer_ack_timeout(target, LEASE_ACK_TIMEOUT),
            reply,
        };
        self.pending_lease = Some(pending);
        visual::publish(self, limina_ipc::VisualCue::edge_flash(0, output, side));
        let policy = self.operator_pointer_policy(target);
        self.mesh
            .send(
                target,
                MeshMessage::LeaseClaim {
                    target: hex(&target.0),
                    source: hex(&self.local.0),
                    epoch,
                    side: Some(side.as_str().to_owned()),
                    along,
                    to_output: target_output,
                    global_x,
                    global_y,
                    aligned,
                    edge_push_px: policy.edge_push_px,
                    edge_dwell_ms: policy.edge_dwell_ms,
                    corner_deadzone_px: policy.corner_deadzone_px,
                    pointer_scale_milli: policy.pointer_scale_milli,
                    pause_edge_while_modifier_held: Some(policy.pause_edge_while_modifier_held),
                    suppress_edges: policy.suppress_edges,
                },
            )
            .await;
        tracing::info!(target: "limina_node::runtime",
            peer = %hex(&target.0),
            epoch,
            side = side.as_str(),
            "edge claim pending"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_cursor_rejection_reports_calibration_and_suspended_capture() {
        assert_eq!(
            pre_cursor_rejection(true, NetworkPresence::Active),
            Some(EdgeCommandRejection::CalibrationDrag)
        );
        assert_eq!(
            pre_cursor_rejection(false, NetworkPresence::Left),
            Some(EdgeCommandRejection::CaptureSuspended)
        );
        assert_eq!(pre_cursor_rejection(false, NetworkPresence::Active), None);
        assert_eq!(
            EdgeCommandRejection::CalibrationDrag.reply(),
            (ReplyCode::EdgeSuppressed, "calibration drag")
        );
        assert_eq!(
            EdgeCommandRejection::CaptureSuspended.reply(),
            (ReplyCode::CaptureSuspended, "capture is suspended")
        );
    }

    #[test]
    fn suppression_rejection_holds_until_the_deadline() {
        let now = Instant::now();
        assert_eq!(
            suppression_rejection(true, None, now),
            Some(EdgeCommandRejection::Suppressed)
        );
        assert_eq!(
            suppression_rejection(false, Some(now + Duration::from_millis(1)), now),
            Some(EdgeCommandRejection::EntrySuppressed)
        );
        assert_eq!(
            suppression_rejection(false, Some(now), now),
            None,
            "the deadline is a strict boundary"
        );
        assert_eq!(
            suppression_rejection(false, Some(now - Duration::from_millis(1)), now),
            None
        );
        assert_eq!(
            EdgeCommandRejection::Suppressed.reply(),
            (
                ReplyCode::EdgeSuppressed,
                "edge switching is temporarily paused"
            )
        );
        assert_eq!(
            EdgeCommandRejection::EntrySuppressed.reply(),
            (ReplyCode::EntryEdgeSuppressed, "entry edge suppressed")
        );
    }

    #[test]
    fn entry_edge_latch_suppresses_until_armed_then_allows_handoff() {
        let source = PeerId([0x11; 16]);
        let neighbor = PeerId([0x22; 16]);
        let mut edge = EdgeCoordinator::new(None);
        assert_eq!(edge.entry_edge_for(source), (None, false));

        edge.entry_edge = Some(Side::Left);
        edge.entry_edge_source = Some(source);
        edge.entry_edge_armed = false;
        assert_eq!(edge.entry_edge_for(source), (Some(Side::Left), false));
        assert_eq!(edge.entry_edge_for(neighbor), (None, false));
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Left, source, neighbor),
            EdgeDecision::Suppressed
        );
        assert_eq!(
            target_edge_decision(Some(Side::Left), false, Side::Right, source, neighbor),
            EdgeDecision::RequestHandoff
        );

        edge.entry_edge_armed = true;
        assert_eq!(
            target_edge_decision(Some(Side::Left), true, Side::Left, source, source),
            EdgeDecision::ReturnToSource
        );
        assert_eq!(
            target_edge_decision(Some(Side::Left), true, Side::Left, source, neighbor),
            EdgeDecision::RequestHandoff
        );
    }

    #[test]
    fn per_source_entry_edges_override_and_clear_independently() {
        let first = PeerId([0x31; 16]);
        let second = PeerId([0x32; 16]);
        let mut edge = EdgeCoordinator::new(None);
        edge.entry_edge = Some(Side::Top);
        edge.entry_edge_source = Some(first);
        edge.entry_edge_armed = true;
        edge.entry_edges.insert(second, (Side::Bottom, true));

        assert_eq!(edge.entry_edge_for(first), (Some(Side::Top), true));
        assert_eq!(edge.entry_edge_for(second), (Some(Side::Bottom), true));

        edge.clear_entry_edge_for(second);
        assert_eq!(edge.entry_edge_for(second), (None, false));
        assert_eq!(edge.entry_edge_for(first), (Some(Side::Top), true));

        edge.clear_entry_edge_for(first);
        assert_eq!(edge.entry_edge_for(first), (None, false));
    }

    #[test]
    fn inbound_lease_selection_prefers_pointer_then_entry_source() {
        let local = PeerId([0x40; 16]);
        let first = PeerId([0x41; 16]);
        let second = PeerId([0x42; 16]);
        let now = 1_000u64;
        let mut leases =
            LeaseBook::with_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        assert!(leases.accept_claim(local, first, 1, now, 5_000).is_ok());
        assert!(leases.accept_claim(local, second, 1, now, 5_000).is_ok());

        let mut edge = EdgeCoordinator::new(None);
        assert_eq!(
            edge.active_inbound_lease_for_edge(&leases, now)
                .map(|lease| lease.source),
            Some(first)
        );
        edge.entry_edge_source = Some(second);
        assert_eq!(
            edge.active_inbound_lease_for_edge(&leases, now)
                .map(|lease| lease.source),
            Some(second)
        );
        edge.last_remote_pointer_source = Some(first);
        assert_eq!(
            edge.active_inbound_lease_for_edge(&leases, now)
                .map(|lease| lease.source),
            Some(first)
        );
        assert!(
            edge.active_inbound_lease_for_edge(&leases, now + 5_000)
                .is_none(),
            "expired leases must not be selected"
        );
    }

    #[test]
    fn reject_target_handoff_answers_held_reply_and_clears_latch() {
        let source = PeerId([0x51; 16]);
        let next = PeerId([0x52; 16]);
        let mut edge = EdgeCoordinator::new(None);
        edge.entry_edges.insert(source, (Side::Left, true));
        edge.pending_handoff_source = Some(source);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        assert!(
            edge.handoff
                .target
                .begin(
                    TargetHandoff {
                        next,
                        epoch: 4,
                        handoff_id: 9,
                        deadline_ms: 0,
                    },
                    reply_tx,
                )
                .is_ok()
        );

        assert!(edge.reject_target_handoff("test rejection"));
        assert!(edge.pending_handoff_source.is_none());
        assert!(!edge.entry_edges.contains_key(&source));
        let reply = reply_rx.try_recv().expect("held reply");
        assert_eq!(reply.code, Some(ReplyCode::EntryEdgeSuppressed));
        assert!(reply.message.contains("test rejection"), "{reply:?}");

        edge.entry_edge = Some(Side::Right);
        edge.entry_edge_source = Some(source);
        edge.entry_edge_armed = true;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        assert!(
            edge.handoff
                .target
                .begin(
                    TargetHandoff {
                        next,
                        epoch: 5,
                        handoff_id: 10,
                        deadline_ms: 0,
                    },
                    reply_tx,
                )
                .is_ok()
        );
        assert!(edge.reject_target_handoff("second rejection"));
        assert_eq!(edge.entry_edge, None);
        assert!(!edge.entry_edge_armed);
        assert_eq!(edge.entry_edge_source, None);
        assert_eq!(
            reply_rx.try_recv().expect("held reply").code,
            Some(ReplyCode::EntryEdgeSuppressed)
        );
    }
}
