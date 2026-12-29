//! Lease and handoff handlers: per-target claims, acknowledgements, releases,
//! heartbeats, and the edge retarget that buffers physical input across the
//! switch. Pure decisions live in `limina_node::input_state`.

use super::*;

/// Flat state owned by the lease and handoff handlers.
#[derive(Default)]
pub(super) struct HandoffState {
    /// Source side: a target-requested retarget waiting for the candidate ack.
    pub(super) pending: Option<PendingHandoff>,
    /// Physical input buffered while a retarget is unresolved.
    pub(super) buffer: Vec<InputEvent>,
    /// Target side: a handoff request holding the bridge reply.
    pub(super) target: TargetHandoffSlot,
    /// Last handoff this node committed or aborted, used to reject a replay.
    pub(super) last_resolved: Option<(PeerId, u64, u64)>,
    /// Next target-generated handoff request id.
    pub(super) next_id: u64,
}

async fn reject_claim_for_focus_recovery(
    runtime: &mut Runtime,
    peer: PeerId,
    source: PeerId,
    epoch: u64,
) {
    // Send the explicit reject first so the source never waits on a pending
    // claim that recovery is about to tear down.
    runtime
        .mesh
        .send(
            peer,
            MeshMessage::LeaseReject {
                target: hex(&runtime.local.0),
                source: hex(&peer.0),
                epoch,
                reason: "FocusRecovery".to_owned(),
            },
        )
        .await;
    runtime.leases.clear_inbound_if(source, epoch);
    super::input::invalidate_input_reorder(runtime, source);
    runtime.edge_state.clear_entry_edge_for(source);
    runtime.edge_state.clear_warp_state();
    runtime.edge_state.early_pointer.clear();
    runtime.focus_state.sync_projection(&runtime.leases);
    runtime.refresh_runtime_status();
}

impl Runtime {
    /// The active outbound lease: input may only leave this node after the
    /// target acknowledged the claim.
    pub(super) fn outbound_active(&self) -> Option<OutboundLease> {
        let now = Self::now_ms();
        self.leases
            .outbound()
            .filter(|lease| lease.state == OutboundState::Active && !lease.is_expired(now))
    }

    pub(super) async fn reject_inbound_leases(
        &mut self,
        leases: Vec<InboundLease>,
        reason: RejectReason,
    ) {
        for lease in leases {
            self.mesh
                .send(
                    lease.source,
                    MeshMessage::InputRejected {
                        source: hex(&lease.source.0),
                        epoch: lease.epoch,
                        seq: 0,
                        reason: format!("{reason:?}"),
                    },
                )
                .await;
        }
    }

    pub(super) async fn clear_leases_and_reject_inbounds(&mut self, reason: RejectReason) {
        super::input::exit_game_mode(self).await;
        let inbounds = self.leases.clear_inbounds();
        for lease in &inbounds {
            super::input::invalidate_input_reorder(self, lease.source);
        }
        self.leases.clear_leases();
        self.input_telemetry.clear_lease_activity();
        self.input_telemetry.reset_scroll_scaler();
        self.input_telemetry.reset_shake();
        self.inbound_held.clear();
        self.input_telemetry.sas_armed.clear();
        self.input_telemetry.lock_armed.clear();
        self.input_telemetry.sync_high_res_timer(false);
        self.shortcut_filter.reset();
        self.reject_inbound_leases(inbounds, reason).await;
    }

    /// Stop using the current target. The target clears its inbound lease;
    /// this node returns to local input immediately.
    pub(super) async fn stop_outbound(&mut self) {
        super::input::exit_game_mode(self).await;
        suppress::clear(self);
        self.edge_state.clear_warp_state();
        self.edge_state.early_pointer.clear();
        self.abort_handoff("outbound stopped", false).await;
        self.edge_state.pending_handoff_source = None;
        self.edge_state.handoff.target.reject("outbound stopped");
        self.input_telemetry.pointer.clear();
        self.input_telemetry.pointer_owner = None;
        self.input_telemetry.reset_scroll_scaler();
        self.input_telemetry.reset_shake();
        self.input_telemetry.sync_high_res_timer(false);
        if let Some(lease) = self.leases.clear_outbound() {
            self.mesh
                .send(
                    lease.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&lease.target.0),
                        source: hex(&self.local.0),
                        epoch: lease.epoch,
                    },
                )
                .await;
            #[cfg(test)]
            self.released_outbounds.push((lease.target, lease.epoch));
        }
        self.input_telemetry.clear_lease_activity();
        self.pending_input_ack = None;
        self.edge_state.entry_edge_armed = false;
        self.edge_state.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        self.focus_state.sync_projection(&self.leases);
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.refresh_runtime_status();
    }

    /// Release every lease that touches this node. Used by emergency
    /// recovery, shutdown, and network teardown. This is a direct release,
    /// never a global focus takeover broadcast.
    pub(super) async fn release_all_leases(&mut self, reason: RejectReason) {
        super::input::exit_game_mode(self).await;
        suppress::clear(self);
        let focus_before = self.focus_state.focus;
        let inbounds = self.leases.clear_inbounds();
        for lease in &inbounds {
            super::input::invalidate_input_reorder(self, lease.source);
        }
        let had_inbound = !inbounds.is_empty();
        self.input_telemetry.clear_lease_activity();
        self.input_telemetry.reset_scroll_scaler();
        self.input_telemetry.reset_shake();
        self.inbound_held.clear();
        self.input_telemetry.sas_armed.clear();
        self.input_telemetry.lock_armed.clear();
        self.abort_handoff("leases cleared", false).await;
        self.cancel_pending_lease("leases cleared").await;
        self.input_telemetry.sync_high_res_timer(false);
        if let Some(lease) = self.leases.clear_outbound() {
            self.mesh
                .send(
                    lease.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&lease.target.0),
                        source: hex(&self.local.0),
                        epoch: lease.epoch,
                    },
                )
                .await;
            #[cfg(test)]
            self.released_outbounds.push((lease.target, lease.epoch));
        }
        self.reject_inbound_leases(inbounds, reason).await;
        self.pending_input_ack = None;
        self.edge_state.clear_entry_edge();
        self.focus_state.sync_projection(&self.leases);
        if had_inbound && self.focus_state.focus == focus_before {
            self.focus_state.note_focus_transition();
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.refresh_runtime_status();
    }

    pub(super) async fn cancel_pending_lease(&mut self, message: &str) {
        self.input_telemetry.reset_scroll_scaler();
        if let Some(pending) = self.pending_lease.take() {
            super::input::exit_game_mode(self).await;
            self.edge_state.clear_warp_state();
            self.leases.clear_outbound_if(pending.target, pending.epoch);
            self.focus_state.sync_projection(&self.leases);
            let desired = self
                .session_state
                .session
                .capture_desired(self.focus_state.focus, self.local);
            self.apply_capture(desired).await;
            self.mesh
                .send(
                    pending.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&pending.target.0),
                        source: hex(&self.local.0),
                        epoch: pending.epoch,
                    },
                )
                .await;
            #[cfg(test)]
            self.released_outbounds
                .push((pending.target, pending.epoch));
            let _ = pending
                .reply
                .send(Reply::coded(ReplyCode::CaptureSuspended, message));
        }
    }

    async fn commit_pending_lease(&mut self, pending: PendingLease, elapsed: Duration) {
        super::input::exit_game_mode(self).await;
        self.input_telemetry.reset_scroll_scaler();
        self.input_telemetry.reset_shake();
        self.edge_state.pending_edge = None;
        self.edge_state.clear_warp_state();
        self.shortcut_filter.reset();
        self.edge_state.entry_edge_armed = false;
        self.pending_lease = None;
        let acked = self.leases.activate_outbound(
            pending.target,
            pending.epoch,
            Self::now_ms(),
            LEASE_TTL_MS,
        );
        if acked.is_none() {
            self.mesh
                .send(
                    pending.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&pending.target.0),
                        source: hex(&self.local.0),
                        epoch: pending.epoch,
                    },
                )
                .await;
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "lease ack no longer matches the pending claim",
            ));
            return;
        }
        self.clear_rejection();
        self.focus_state.sync_projection(&self.leases);
        if self.focus_state.focus_recovery_pending.is_some() {
            self.mesh
                .send(
                    pending.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&pending.target.0),
                        source: hex(&self.local.0),
                        epoch: pending.epoch,
                    },
                )
                .await;
            self.leases.clear_outbound_if(pending.target, pending.epoch);
            self.focus_state.sync_projection(&self.leases);
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "focus ping-pong recovery",
            ));
            return;
        }
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        match pending.side {
            Some(side) => tracing::info!(target: "limina_node::runtime",
                elapsed_us = elapsed.as_micros() as u64,
                side = side.as_str(),
                "edge switch completed"
            ),
            None => tracing::info!(target: "limina_node::runtime",
                elapsed_us = elapsed.as_micros() as u64,
                target = %hex(&pending.target.0),
                "manual target switch completed"
            ),
        }
        let _ = pending.reply.send(Reply::ok("focus moved", None));
        self.refresh_runtime_status();
    }

    pub(super) async fn return_to_source(
        &mut self,
        target: PeerId,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
    ) {
        self.cancel_pending_remote_push(Reply::coded(
            ReplyCode::EdgeDwellCancelled,
            "returning to source",
        ));
        let Some(lease) = self.leases.inbound_for(target) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusNotLocal,
                "no input lease to return",
            ));
            return;
        };
        self.leases.clear_inbound_if(target, lease.epoch);
        super::input::invalidate_input_reorder(self, target);
        self.edge_state.clear_warp_state();
        self.edge_state
            .cancel_target_handoff_for_lease(target, lease.epoch);
        let remaining = !self.leases.inbounds().is_empty();
        if remaining {
            self.edge_state.clear_entry_edge_for(target);
            self.release_inbound_source_input(target).await;
            self.focus_state.sync_projection(&self.leases);
        } else {
            self.inbound_held.clear();
            self.input_telemetry.sas_armed.clear();
            self.input_telemetry.lock_armed.clear();
            self.edge_state.clear_entry_edge();
            // A compositor can report the same crossing twice. The entry-edge
            // arming rule is the real authority; this short guard only absorbs
            // the duplicate report that would otherwise claim the source again.
            self.edge_state.edge_suppressed_until =
                Some(Instant::now() + Duration::from_millis(80));
            self.clear_rejection();
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.focus_state.sync_projection(&self.leases);
            self.focus_state.note_focus_transition();
            let desired = self
                .session_state
                .session
                .capture_desired(self.focus_state.focus, self.local);
            self.apply_capture(desired).await;
        }
        let (global_x, global_y) =
            super::input::edge_global_exit(self, output, side, along, position);
        let message = match (global_x, global_y) {
            (Some(global_x), Some(global_y)) => lease_return_message(
                self.local,
                target,
                lease.epoch,
                LeaseExit {
                    side: side.as_str().to_owned(),
                    along: along.min(1000),
                    global_x,
                    global_y,
                },
            ),
            _ => lease_release_message(self.local, target, lease.epoch),
        };
        self.mesh.send(target, message).await;
        tracing::info!(target: "limina_node::runtime", peer = %hex(&target.0), side = side.as_str(), along = along.min(1000), "input lease returned");
        let _ = reply.send(Reply::ok("focus returned", None));
    }

    /// A target asks the source to move the session to the neighbouring node
    /// on this edge. The target never claims that neighbour itself.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn request_target_handoff(
        &mut self,
        reply: oneshot::Sender<Reply>,
        lease: InboundLease,
        target: PeerId,
        target_output: u16,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    ) {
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
        if limina_node::input_state::edge_allowed(
            self.network.network_presence,
            self.session_state.session.capture_intent,
            InputOrigin::RemoteRelay,
        )
        .is_err()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "edge relays are suspended",
            ));
            return;
        }
        // Without a healthy local monitor this node cannot prove that the
        // edge was remote rather than local physical input. Cross-machine
        // handoff stays off; a local edge still works.
        if !self.session_state.local_monitor_available {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "local input monitor is unavailable",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        if lease.is_expired(now_ms) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "inbound lease expired",
            ));
            return;
        }
        let policy = self
            .edge_state
            .inbound_policy(lease.source, lease.epoch)
            .unwrap_or_default();
        if crate::game_mode::edges_suppressed_for_target(policy) {
            reject_game_mode_edge(reply);
            return;
        }
        // Best-effort attribution: an `Edge` report alone cannot prove the
        // pointer is remote-injected. Without recent injection this is a local
        // edge and must never retarget the source.
        if !self.remote_pointer_attributed() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge was not attributed to remote input",
            ));
            return;
        }
        if self.edge_state.handoff.target.is_pending() {
            // The first request is still waiting for the source. Answer this
            // duplicate non-ok (keeping KWin armed) and leave the original
            // reply outstanding.
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "a handoff request is already pending",
            ));
            return;
        }
        self.edge_state.handoff.next_id = self.edge_state.handoff.next_id.wrapping_add(1);
        let handoff_id = self.edge_state.handoff.next_id;
        let (global_x, global_y, aligned) = self.edge_geometry(output, side, along, position);
        let pending = TargetHandoff {
            next: target,
            epoch: lease.epoch,
            handoff_id,
            deadline_ms: now_ms.saturating_add(HANDOFF_PENDING_TTL_MS),
        };
        if let Err(reply) = self.edge_state.handoff.target.begin(pending, reply) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "a handoff request is already pending",
            ));
            return;
        }
        self.edge_state.pending_handoff_source = Some(lease.source);
        self.mesh
            .send(
                lease.source,
                MeshMessage::LeaseHandoff {
                    owner: hex(&lease.source.0),
                    from: hex(&self.local.0),
                    to: hex(&target.0),
                    epoch: lease.epoch,
                    handoff_id,
                    side: Some(side.as_str().to_owned()),
                    along,
                    to_output: target_output,
                    global_x,
                    global_y,
                    aligned,
                },
            )
            .await;
        tracing::info!(target: "limina_node::runtime",
            owner = %hex(&lease.source.0),
            next = %hex(&target.0),
            epoch = lease.epoch,
            handoff_id,
            side = side.as_str(),
            "edge handoff requested from the session source; reply held until the source resolves it"
        );
    }

    async fn send_handoff_reject(
        &mut self,
        from: PeerId,
        to: PeerId,
        epoch: u64,
        handoff_id: u64,
        reason: &str,
    ) {
        self.mesh
            .send(
                from,
                MeshMessage::LeaseHandoffReject {
                    owner: hex(&self.local.0),
                    from: hex(&from.0),
                    to: hex(&to.0),
                    epoch,
                    handoff_id,
                    reason: reason.to_owned(),
                },
            )
            .await;
    }

    /// Source side: the current target asked to move the session. The request
    /// is authenticated against the current outbound lease before any state
    /// changes; the old target keeps the lease until the candidate acks.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_lease_handoff(
        &mut self,
        peer: PeerId,
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        let (Some(owner), Some(from), Some(to)) =
            (parse_peer(&owner), parse_peer(&from), parse_peer(&to))
        else {
            return;
        };
        // Transport authentication: only the current target may speak for it.
        if peer != from || owner != self.local {
            return;
        }
        if let Some(pending) = self.edge_state.handoff.pending {
            if pending.handoff_id == handoff_id
                && pending.from == from
                && pending.next == to
                && pending.from_epoch == epoch
            {
                // The target retried the same request; the claim is in flight.
                return;
            }
            self.send_handoff_reject(from, to, epoch, handoff_id, "HandoffBusy")
                .await;
            return;
        }
        // A resolved request must never be claimed again, even if its reject
        // or release was lost and the target retried the same id.
        if handoff_already_resolved(
            self.edge_state.handoff.last_resolved,
            from,
            epoch,
            handoff_id,
        ) {
            self.send_handoff_reject(from, to, epoch, handoff_id, "HandoffResolved")
                .await;
            return;
        }
        if let Err(reason) = validate_handoff_request(
            self.local,
            owner,
            from,
            to,
            epoch,
            self.network.connected.contains(&to),
            self.outbound_active(),
        ) {
            self.edge_state.handoff.last_resolved = Some((from, epoch, handoff_id));
            self.send_handoff_reject(from, to, epoch, handoff_id, &format!("{reason:?}"))
                .await;
            return;
        }
        let next_epoch = next_generation(self.focus_state.generation.max(epoch));
        self.pending_input_ack = None;
        self.edge_state.handoff.buffer.clear();
        self.shortcut_filter.reset();
        self.edge_state.handoff.pending = Some(PendingHandoff {
            from,
            from_epoch: epoch,
            next: to,
            next_epoch,
            handoff_id,
            deadline: Instant::now() + self.peer_ack_timeout(to, HANDOFF_ACK_TIMEOUT),
        });
        let policy = self.operator_pointer_policy(to);
        self.mesh
            .send(
                to,
                MeshMessage::LeaseClaim {
                    target: hex(&to.0),
                    source: hex(&self.local.0),
                    epoch: next_epoch,
                    side,
                    along,
                    to_output,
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
            from = %hex(&from.0),
            next = %hex(&to.0),
            from_epoch = epoch,
            next_epoch,
            handoff_id,
            "handoff accepted; claiming the next target while holding the old one"
        );
    }

    /// Target side: the source declined the retarget. Clear the matching
    /// request and keep the inbound session.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_handoff_reject(
        &mut self,
        peer: PeerId,
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        reason: String,
    ) {
        let (Some(owner), Some(from), Some(to)) =
            (parse_peer(&owner), parse_peer(&from), parse_peer(&to))
        else {
            return;
        };
        let Some(pending) = self.edge_state.handoff.target.pending() else {
            return;
        };
        // The reject must come from the source that holds this inbound lease,
        // not merely from any peer naming itself the owner.
        let known_owner = self
            .leases
            .inbound_for(owner)
            .is_some_and(|lease| lease.epoch == pending.epoch);
        if !known_owner
            || !pending.matches_reject(
                RejectPeers {
                    transport_peer: peer,
                    owner,
                    local: self.local,
                    from,
                    to,
                },
                epoch,
                handoff_id,
            )
        {
            return;
        }
        self.edge_state.reject_target_handoff(&reason);
        tracing::warn!(target: "limina_node::runtime",
            owner = %hex(&peer.0),
            candidate = %hex(&to.0),
            handoff_id,
            %reason,
            "source declined the edge handoff; keeping the inbound lease"
        );
    }

    /// Source side: the candidate acknowledged. Atomically move the outbound
    /// lease to it, release the old target, and replay buffered input.
    async fn commit_handoff(&mut self, handoff: PendingHandoff) {
        self.edge_state.handoff.last_resolved =
            Some((handoff.from, handoff.from_epoch, handoff.handoff_id));
        super::input::exit_game_mode(self).await;
        match self.leases.replace_outbound(
            handoff.next,
            handoff.next_epoch,
            Self::now_ms(),
            LEASE_TTL_MS,
        ) {
            Ok((lease, previous)) => {
                self.input_telemetry.reset_scroll_scaler();
                self.pending_input_ack = None;
                self.edge_state.entry_edge_armed = false;
                self.edge_state.pending_handoff_source = None;
                self.edge_state.handoff.target.reject("handoff committed");
                self.edge_state.clear_warp_state();
                self.shortcut_filter.reset();
                self.clear_rejection();
                self.focus_state.sync_projection(&self.leases);
                if self.focus_state.focus_recovery_pending.is_some() {
                    // The old target treats a bare LeaseRelease as proof that
                    // the handoff committed. Reject the handoff first so it
                    // cannot answer the held edge request with success, then
                    // release its inbound lease. Recovery will release the
                    // candidate on the next event-loop turn.
                    self.send_handoff_reject(
                        handoff.from,
                        handoff.next,
                        handoff.from_epoch,
                        handoff.handoff_id,
                        "focus ping-pong recovery",
                    )
                    .await;
                    self.mesh
                        .send(
                            handoff.from,
                            MeshMessage::LeaseRelease {
                                target: hex(&handoff.from.0),
                                source: hex(&self.local.0),
                                epoch: previous.epoch,
                            },
                        )
                        .await;
                    return;
                }
                self.mesh
                    .send(
                        handoff.from,
                        MeshMessage::LeaseRelease {
                            target: hex(&handoff.from.0),
                            source: hex(&self.local.0),
                            epoch: previous.epoch,
                        },
                    )
                    .await;
                let desired = self
                    .session_state
                    .session
                    .capture_desired(self.focus_state.focus, self.local);
                self.apply_capture(desired).await;
                self.flush_handoff_buffer_to(lease.target, lease.epoch)
                    .await;
                tracing::info!(target: "limina_node::runtime",
                    from = %hex(&handoff.from.0),
                    next = %hex(&handoff.next.0),
                    epoch = lease.epoch,
                    handoff_id = handoff.handoff_id,
                    "input session retargeted"
                );
            }
            Err(reason) => {
                // The old lease vanished while waiting. Tell the old target
                // that the retarget failed before any release clears its
                // inbound lease, otherwise it could accept the held KWin edge
                // even though this source stays local. Then release the
                // candidate and return local; a ghost target must never stay
                // claimed.
                self.send_handoff_reject(
                    handoff.from,
                    handoff.next,
                    handoff.from_epoch,
                    handoff.handoff_id,
                    "handoff acked but the old session was gone",
                )
                .await;
                self.mesh
                    .send(
                        handoff.next,
                        MeshMessage::LeaseRelease {
                            target: hex(&handoff.next.0),
                            source: hex(&self.local.0),
                            epoch: handoff.next_epoch,
                        },
                    )
                    .await;
                self.edge_state.handoff.buffer.clear();
                self.pending_input_ack = None;
                self.shortcut_filter.reset();
                self.stop_outbound().await;
                tracing::warn!(target: "limina_node::runtime",
                    from = %hex(&handoff.from.0),
                    next = %hex(&handoff.next.0),
                    ?reason,
                    "handoff acked but the old session was gone; staying local"
                );
            }
        }
    }

    /// Abandon a pending retarget. The candidate is always released (even if
    /// its ack was lost) and the old target is told the request failed so it
    /// can clear its pending marker. `flush_to_old` replays buffered physical
    /// input to the old session; teardown paths discard it.
    pub(super) async fn abort_handoff(&mut self, reason: &str, flush_to_old: bool) {
        self.input_telemetry.reset_scroll_scaler();
        let Some(handoff) = self.edge_state.handoff.pending.take() else {
            if !flush_to_old {
                self.edge_state.handoff.buffer.clear();
            }
            return;
        };
        self.edge_state.handoff.last_resolved =
            Some((handoff.from, handoff.from_epoch, handoff.handoff_id));
        self.mesh
            .send(
                handoff.next,
                MeshMessage::LeaseRelease {
                    target: hex(&handoff.next.0),
                    source: hex(&self.local.0),
                    epoch: handoff.next_epoch,
                },
            )
            .await;
        self.send_handoff_reject(
            handoff.from,
            handoff.next,
            handoff.from_epoch,
            handoff.handoff_id,
            reason,
        )
        .await;
        self.pending_input_ack = None;
        self.shortcut_filter.reset();
        let old_usable = self.leases.outbound().is_some_and(|lease| {
            lease.target == handoff.from
                && lease.epoch == handoff.from_epoch
                && !lease.is_expired(Self::now_ms())
                && self.network.connected.contains(&handoff.from)
        });
        if flush_to_old && old_usable {
            self.flush_handoff_buffer_to(handoff.from, handoff.from_epoch)
                .await;
        } else {
            self.edge_state.handoff.buffer.clear();
        }
        tracing::warn!(target: "limina_node::runtime",
            from = %hex(&handoff.from.0),
            next = %hex(&handoff.next.0),
            handoff_id = handoff.handoff_id,
            %reason,
            "input handoff aborted; keeping the previous target"
        );
    }

    /// Replay physical input buffered during a handoff. Batches end on frame
    /// boundaries and stay within the receiver's 512-event limit.
    async fn flush_handoff_buffer_to(&mut self, target: PeerId, epoch: u64) {
        let buffered = std::mem::take(&mut self.edge_state.handoff.buffer);
        if buffered.is_empty() {
            return;
        }
        self.leases
            .refresh_outbound(target, epoch, Self::now_ms(), LEASE_TTL_MS);
        let mut batch = Vec::new();
        for event in buffered {
            let frame_end = event.kind == 0 && event.code == 0;
            batch.push(event);
            if frame_end || batch.len() >= 512 {
                self.send_handoff_batch(target, epoch, std::mem::take(&mut batch))
                    .await;
            }
        }
        if !batch.is_empty() {
            self.send_handoff_batch(target, epoch, batch).await;
        }
    }

    pub(super) async fn send_handoff_batch(
        &mut self,
        target: PeerId,
        epoch: u64,
        mut events: Vec<InputEvent>,
    ) {
        let pointer_only = pointer_only_events(&events);
        if !pointer_only {
            super::input::scale_outbound_scroll(self, target, epoch, &mut events);
        }
        let seq = if pointer_only {
            super::input::next_pointer_sequence(self, epoch)
        } else {
            let seq = super::input::next_input_sequence(self, epoch);
            self.note_outbound_input(target, epoch, seq);
            seq
        };
        if pointer_only {
            self.mesh
                .send_pointer(target, InputBatch { epoch, seq, events })
                .await;
        } else {
            self.mesh
                .send(
                    target,
                    MeshMessage::Input {
                        source: hex(&self.local.0),
                        epoch,
                        seq,
                        events,
                    },
                )
                .await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub(super) async fn on_lease_claim(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        self.on_lease_claim_with_policy(
            peer,
            target,
            source,
            epoch,
            side,
            along,
            to_output,
            global_x,
            global_y,
            aligned,
            PointerLeasePolicy::default(),
        )
        .await;
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_lease_claim_with_policy(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
        policy: PointerLeasePolicy,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if target != self.local || source != peer {
            return;
        }
        if !policy.is_valid() {
            self.record_rejection(peer, epoch, RejectReason::InvalidInput);
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseReject {
                        target: hex(&self.local.0),
                        source: hex(&peer.0),
                        epoch,
                        reason: format!("{:?}", RejectReason::InvalidInput),
                    },
                )
                .await;
            return;
        }
        if !self
            .session_state
            .session
            .inbound_allowed(self.network.network_presence)
        {
            let reason = self
                .session_state
                .session
                .inbound_reject_reason(self.network.network_presence);
            self.record_rejection(peer, epoch, reason);
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseReject {
                        target: hex(&self.local.0),
                        source: hex(&peer.0),
                        epoch,
                        reason: format!("{reason:?}"),
                    },
                )
                .await;
            return;
        }
        let now_ms = Self::now_ms();
        let prior_source_epoch = self.leases.inbound_for(source).map(|lease| lease.epoch);
        let prior_inbound_source = self
            .leases
            .inbound_for(source)
            .filter(|lease| !lease.is_expired(now_ms))
            .map(|lease| lease.source);
        let focus_before = self.focus_state.focus;
        if self.input_telemetry.game_mode.is_active()
            && reciprocal_claim_cancels_outbound(self.leases.outbound(), peer, self.local, now_ms)
        {
            super::input::exit_game_mode(self).await;
        }
        let accepted = match self.leases.accept_claim_with_mode(
            self.local,
            source,
            epoch,
            now_ms,
            LEASE_TTL_MS,
            self.conflict_mode,
        ) {
            Ok(accepted) => accepted,
            Err(reason) => {
                self.record_rejection(peer, epoch, reason);
                self.mesh
                    .send(
                        peer,
                        MeshMessage::LeaseReject {
                            target: hex(&self.local.0),
                            source: hex(&peer.0),
                            epoch,
                            reason: format!("{reason:?}"),
                        },
                    )
                    .await;
                return;
            }
        };
        if let Some(cancelled) = accepted.cancelled_outbound {
            if self.edge_state.handoff.pending.is_some() {
                self.abort_handoff("reciprocal claim cancelled the outbound", false)
                    .await;
            }
            let owns_pending = self.pending_lease.as_ref().is_some_and(|pending| {
                pending.target == cancelled.target && pending.epoch == cancelled.epoch
            });
            if owns_pending {
                self.cancel_pending_lease("reciprocal input lease").await;
            } else {
                self.mesh
                    .send(
                        cancelled.target,
                        MeshMessage::LeaseRelease {
                            target: hex(&cancelled.target.0),
                            source: hex(&self.local.0),
                            epoch: cancelled.epoch,
                        },
                    )
                    .await;
            }
            self.pending_input_ack = None;
            self.shortcut_filter.reset();
            self.focus_state.sync_projection(&self.leases);
            let desired = self
                .session_state
                .session
                .capture_desired(self.focus_state.focus, self.local);
            self.apply_capture(desired).await;
            tracing::info!(target: "limina_node::runtime",
                peer = %hex(&peer.0),
                epoch,
                "reciprocal claim won by the smaller source; outbound released"
            );
        }
        if self.focus_state.focus_recovery_pending.is_some() {
            reject_claim_for_focus_recovery(self, peer, source, epoch).await;
            return;
        }
        if self.focus_state.focus == focus_before && prior_inbound_source != Some(source) {
            self.focus_state.note_focus_transition();
        }
        if self.focus_state.focus_recovery_pending.is_some() {
            reject_claim_for_focus_recovery(self, peer, source, epoch).await;
            return;
        }
        super::input::start_input_reorder(self, source, epoch);
        self.input_telemetry.reset_shake();
        self.edge_state.set_inbound_policy(source, epoch, policy);
        self.clear_rejection();
        if self.session_state.local_capture || self.session_state.helper_release_grace {
            if self.session_state.local_capture {
                self.session_state.local_capture = false;
                self.refresh_runtime_status();
            }
            self.session_state.helper_release_grace = false;
            send_helper(&self.helper, HelperCommand::ReleaseLocalKeepKeys).await;
        }
        // A fresh inbound epoch from the same source replaces its outstanding
        // retarget request; another source's concurrent lease does not.
        if self
            .edge_state
            .handoff
            .target
            .pending()
            .is_some_and(|handoff| {
                prior_source_epoch == Some(handoff.epoch)
                    && self
                        .edge_state
                        .pending_handoff_source
                        .is_none_or(|pending_source| pending_source == source)
            })
        {
            self.edge_state
                .reject_target_handoff("a new inbound claim superseded the handoff request");
        }
        self.begin_inbound_warp(
            peer,
            side.as_deref(),
            along,
            to_output,
            global_x,
            global_y,
            aligned,
            epoch,
        )
        .await;
        self.mesh
            .send(
                peer,
                MeshMessage::LeaseAck {
                    target: hex(&self.local.0),
                    source: hex(&peer.0),
                    epoch,
                },
            )
            .await;
        self.flush_early_pointer(peer, epoch).await;
        let entry_side = side
            .as_deref()
            .and_then(Side::parse)
            .unwrap_or(Side::Left)
            .opposite();
        if let Some((x, y, width, height)) = output_rect(&self.network.layout, to_output) {
            let rect = limina_ipc::VisualRect {
                x,
                y,
                width: i32::from(width),
                height: i32::from(height),
            };
            let (px, py) = limina_ipc::edge_point(rect, entry_side, along);
            visual::publish(
                self,
                limina_ipc::VisualCue::enter(0, to_output, entry_side, px - x, py - y),
            );
        }
        tracing::info!(target: "limina_node::runtime", peer = %hex(&peer.0), epoch, side = ?side, along, to_output, global_x, global_y, aligned, "input lease granted");
        self.refresh_runtime_status();
    }
    pub(super) fn on_lease_policy(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        policy: PointerLeasePolicy,
    ) {
        if parse_peer(&target) != Some(self.local)
            || parse_peer(&source) != Some(peer)
            || !policy.is_valid()
        {
            return;
        }
        let now = Self::now_ms();
        if self
            .leases
            .inbound_for(peer)
            .is_none_or(|lease| lease.epoch != epoch || lease.is_expired(now))
        {
            return;
        }
        let old_policy = self.edge_state.inbound_policy(peer, epoch);
        if policy_suppression_started(old_policy, policy) {
            if self.edge_state.handoff_probe.is_some() {
                self.edge_state.handoff_probe_cancelled = true;
            }
            self.edge_state.cancel_target_handoff_for_lease(peer, epoch);
        }
        self.edge_state.set_inbound_policy(peer, epoch, policy);
        if let Some(pending) = self.edge_state.pending_remote_push.as_mut()
            && pending.source == peer
            && pending.epoch == epoch
        {
            pending.push.set_threshold(policy.edge_push_px());
        }
    }
    pub(super) async fn on_lease_ack(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if source != self.local || target != peer {
            return;
        }
        if let Some(handoff) = self
            .edge_state
            .handoff
            .pending
            .filter(|handoff| handoff.next == target && handoff.next_epoch == epoch)
        {
            self.edge_state.handoff.pending = None;
            self.commit_handoff(handoff).await;
            return;
        }
        let Some(pending) = self.pending_lease.take() else {
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseRelease {
                        target: hex(&peer.0),
                        source: hex(&self.local.0),
                        epoch,
                    },
                )
                .await;
            return;
        };
        if pending.target != target || pending.epoch != epoch {
            self.pending_lease = Some(pending);
            self.mesh
                .send(peer, lease_release_message(peer, self.local, epoch))
                .await;
            return;
        }
        let elapsed = LEASE_ACK_TIMEOUT
            .saturating_sub(pending.deadline.saturating_duration_since(Instant::now()));
        self.commit_pending_lease(pending, elapsed).await;
    }
    pub(super) async fn on_lease_reject(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        reason: String,
    ) {
        if parse_peer(&source) != Some(self.local) || parse_peer(&target) != Some(peer) {
            return;
        }
        if let Some(handoff) = self.edge_state.handoff.pending
            && handoff.next == peer
            && handoff.next_epoch == epoch
        {
            self.abort_handoff("handoff candidate rejected", true).await;
            return;
        }
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target != peer || pending.epoch != epoch)
        {
            return;
        }
        let matching_pending = self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer && pending.epoch == epoch);
        let had_outbound = self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer && lease.epoch == epoch);
        if !matching_pending && !had_outbound {
            return;
        }
        if matching_pending && let Some(pending) = self.pending_lease.take() {
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                format!("lease rejected: {reason}"),
            ));
        }
        super::input::exit_game_mode(self).await;
        self.leases.clear_outbound_if(peer, epoch);
        self.input_telemetry.reset_scroll_scaler();
        self.input_telemetry.reset_shake();
        suppress::clear(self);
        self.edge_state.clear_warp_state();
        self.edge_state.early_pointer.clear();
        self.pending_input_ack = None;
        self.record_rejection_text(peer, epoch, reason.clone());
        self.edge_state.entry_edge_armed = false;
        self.focus_state.sync_projection(&self.leases);
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.refresh_runtime_status();
        tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), epoch, %reason, "input lease rejected");
        self.mesh
            .send(
                peer,
                MeshMessage::LeaseRelease {
                    target: hex(&peer.0),
                    source: hex(&self.local.0),
                    epoch,
                },
            )
            .await;
    }

    pub(super) async fn on_lease_release(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        exit: Option<LeaseExit>,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if target == self.local && source == peer {
            let Some(lease) = self.leases.clear_inbound_if(source, epoch) else {
                return;
            };
            self.input_telemetry.reset_shake();
            super::input::invalidate_input_reorder(self, source);
            self.cancel_remote_edge_pending_for(source, epoch, "inbound lease released");
            if self.edge_state.warp_source == Some(source) {
                self.edge_state.clear_warp_state();
            }
            // A release from the source is how a committed retarget reaches
            // this old target. Only now may the held edge reply be accepted;
            // every other inbound teardown answers it non-ok below.
            let resolved = if self
                .edge_state
                .handoff
                .target
                .pending()
                .is_some_and(|handoff| {
                    handoff.epoch == epoch
                        && self
                            .edge_state
                            .pending_handoff_source
                            .is_none_or(|pending_source| pending_source == source)
                }) {
                self.edge_state.pending_handoff_source = None;
                self.edge_state.handoff.target.resolve_accepted();
                true
            } else {
                false
            };
            if !resolved {
                self.edge_state
                    .cancel_target_handoff_for_lease(source, epoch);
            }
            let remaining = !self.leases.inbounds().is_empty();
            if remaining {
                self.edge_state.clear_entry_edge_for(source);
                self.release_inbound_source_input(source).await;
                self.focus_state.sync_projection(&self.leases);
            } else {
                suppress::clear(self);
                self.edge_state.clear_warp_state();
                self.inbound_held.clear();
                self.input_telemetry.sas_armed.clear();
                self.input_telemetry.lock_armed.clear();
                self.edge_state.clear_entry_edge();
                self.clear_rejection();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.focus_state.sync_projection(&self.leases);
                self.focus_state.note_focus_transition();
                let desired = self
                    .session_state
                    .session
                    .capture_desired(self.focus_state.focus, self.local);
                self.apply_capture(desired).await;
            }
            tracing::info!(target: "limina_node::runtime", peer = %hex(&lease.source.0), epoch, "inbound lease released by source");
            self.refresh_runtime_status();
            return;
        }
        if source == self.local && target == peer {
            let now_ms = Self::now_ms();
            let mut warp_candidate = self.leases.outbound().is_some_and(|lease| {
                lease.target == peer
                    && lease.epoch == epoch
                    && lease.state == OutboundState::Active
                    && !lease.is_expired(now_ms)
            });
            if handoff_candidate_matches(
                self.edge_state
                    .handoff
                    .pending
                    .map(|handoff| (handoff.next, handoff.next_epoch)),
                peer,
                epoch,
            ) {
                // The candidate gave up its provisional claim before acking.
                // Do not wait for a late ack that would commit a dead target.
                self.abort_handoff("handoff candidate released the claim", true)
                    .await;
                return;
            }
            if self
                .edge_state
                .handoff
                .pending
                .is_some_and(|handoff| handoff.from == peer && handoff.from_epoch == epoch)
            {
                // The old target preempted or returned while a retarget was in
                // flight: drop the candidate and stay local. A release that
                // raced a handoff must not also reposition the local cursor.
                self.abort_handoff("target released the session", false)
                    .await;
                warp_candidate = false;
            }
            let matching_pending = self
                .pending_lease
                .as_ref()
                .is_some_and(|pending| pending.target == peer && pending.epoch == epoch);
            if matching_pending {
                if let Some(pending) = self.pending_lease.take() {
                    let _ = pending.reply.send(Reply::coded(
                        ReplyCode::CaptureSuspended,
                        "target released the pending input lease",
                    ));
                }
                warp_candidate = false;
            }
            let releases_current = self
                .leases
                .outbound()
                .is_some_and(|lease| lease.target == peer && lease.epoch == epoch);
            if releases_current {
                super::input::exit_game_mode(self).await;
            }
            let released = self.leases.clear_outbound_if(peer, epoch);
            if released.is_none() {
                return;
            }
            self.input_telemetry.reset_scroll_scaler();
            self.input_telemetry.reset_shake();
            suppress::clear(self);
            self.edge_state.clear_warp_state();
            self.edge_state.early_pointer.clear();
            self.pending_input_ack = None;
            self.edge_state.entry_edge_armed = false;
            self.edge_state.edge_suppressed_until =
                Some(Instant::now() + Duration::from_millis(80));
            self.focus_state.sync_projection(&self.leases);
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            let desired = self
                .session_state
                .session
                .capture_desired(self.focus_state.focus, self.local);
            self.apply_capture(desired).await;
            if warp_candidate
                && let Some(exit) = exit
                && let Some(side) = validated_return_warp_side(&exit.side, exit.along)
            {
                self.warp_local_return(peer, side, exit.along, exit.global_x, exit.global_y)
                    .await;
            }
            tracing::info!(target: "limina_node::runtime", peer = %hex(&peer.0), epoch, "outbound lease released by target");
            self.refresh_runtime_status();
        }
    }

    pub(super) async fn on_heartbeat(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
    ) {
        if parse_peer(&target) != Some(self.local) || parse_peer(&source) != Some(peer) {
            return;
        }
        let _ = self
            .leases
            .refresh_inbound(peer, epoch, Self::now_ms(), LEASE_TTL_MS);
    }

    pub(super) async fn on_input_rejected(
        &mut self,
        peer: PeerId,
        source: String,
        epoch: u64,
        seq: u64,
        reason: String,
    ) {
        if !limina_node::input_state::rejection_targets_local(&source, self.local) {
            return;
        }
        if handoff_candidate_matches_wire(
            self.edge_state
                .handoff
                .pending
                .map(|handoff| (handoff.next, handoff.next_epoch)),
            peer,
            epoch,
        ) {
            // The candidate rejected input before (or instead of) acking.
            // Releasing it and returning to the old target is the only safe
            // outcome; a late ack must never commit it.
            self.abort_handoff("handoff candidate rejected input", true)
                .await;
            return;
        }
        if let Some((target, lease_epoch)) = self
            .pending_lease
            .as_ref()
            .filter(|pending| {
                pending.target == peer && lease_epoch_matches_wire(pending.epoch, epoch)
            })
            .map(|pending| (pending.target, pending.epoch))
        {
            self.leases
                .record_rejection(target, lease_epoch, reason.clone());
            self.last_input_reject = Some((peer, epoch, reason.clone()));
            tracing::warn!(target: "limina_node::runtime",
                peer = %hex(&peer.0),
                epoch,
                seq,
                %reason,
                "target rejected input during pending claim; cancelling outbound"
            );
            self.cancel_pending_lease("target rejected input").await;
            self.refresh_runtime_status();
            return;
        }
        let Some(lease) = self.outbound_active() else {
            return;
        };
        if lease.target != peer || !lease_epoch_matches_wire(lease.epoch, epoch) {
            return;
        }
        self.leases
            .record_rejection(peer, lease.epoch, reason.clone());
        self.last_input_reject = Some((peer, epoch, reason.clone()));
        tracing::warn!(target: "limina_node::runtime",
            peer = %hex(&peer.0),
            epoch,
            seq,
            %reason,
            "target rejected input; releasing the outbound lease and staying local"
        );
        self.stop_outbound().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_release_carries_normalized_exit_coordinates() {
        let target = PeerId([1; 16]);
        let source = PeerId([2; 16]);
        assert_eq!(
            lease_return_message(
                target,
                source,
                7,
                LeaseExit {
                    side: "left".to_owned(),
                    along: 1_250,
                    global_x: 960,
                    global_y: 540,
                }
            ),
            MeshMessage::LeaseReturn {
                target: hex(&target.0),
                source: hex(&source.0),
                epoch: 7,
                side: "left".to_owned(),
                along: 1000,
                global_x: 960,
                global_y: 540,
            }
        );
        assert_eq!(
            lease_release_message(target, source, 8),
            MeshMessage::LeaseRelease {
                target: hex(&target.0),
                source: hex(&source.0),
                epoch: 8,
            }
        );
    }
}
