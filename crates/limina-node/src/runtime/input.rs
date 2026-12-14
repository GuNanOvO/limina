use super::*;

impl Runtime {
    pub(super) async fn on_edge_dwell(&mut self, token: u64) {
        let Some(pending) = self.pending_edge.as_ref() else {
            return;
        };
        if pending.token != token {
            return;
        }
        let Some(pending) = self.pending_edge.take() else {
            return;
        };
        self.on_edge_command_inner(
            pending.output,
            pending.side,
            pending.along,
            pending.reply,
            false,
        )
        .await;
    }

    /// Arm entry-edge suppression and warp the cursor to the edge the source
    /// left. The claim is the only routing authority; `Focus` is not needed.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_inbound_warp(
        &mut self,
        source: PeerId,
        side: Option<&str>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        self.entry_edge = claim_entry_edge(side);
        self.entry_edge_armed = false;
        let Some(side) = side else {
            return;
        };
        let duplicate_warp = self.last_warp.as_ref().is_some_and(|(at, previous)| {
            previous == side && at.elapsed() < Duration::from_millis(40)
        });
        if duplicate_warp {
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
            return;
        }
        self.deferred_pointer.clear();
        let workspace = workspace_geometry(&self.layout);
        let output = output_rect(&self.layout, to_output).unwrap_or(workspace);
        let entry = if aligned {
            let (node_x, node_y) = {
                let state = self.network_state.lock().expect("network state mutex");
                state
                    .topology()
                    .and_then(|topology| {
                        topology
                            .nodes()
                            .iter()
                            .find(|node| node.peer == self.local)
                            .map(|node| (node.x, node.y))
                    })
                    .unwrap_or((0, 0))
            };
            let width = i32::from(output.2.max(17));
            let height = i32::from(output.3.max(17));
            match side {
                "right" => Some((8, (global_y - node_y - output.1).clamp(8, height - 9))),
                "left" => Some((
                    width - 9,
                    (global_y - node_y - output.1).clamp(8, height - 9),
                )),
                "top" => Some((
                    (global_x - node_x - output.0).clamp(8, width - 9),
                    height - 9,
                )),
                "bottom" => Some(((global_x - node_x - output.0).clamp(8, width - 9), 8)),
                _ => None,
            }
        } else {
            None
        };
        let queued = send_helper(
            &self.helper,
            HelperCommand::Warp {
                side: side.to_owned(),
                along,
                generation: self.generation as u32,
                output,
                workspace,
                entry,
            },
        )
        .await;
        self.warp_pending = queued;
        if queued {
            self.last_warp = Some((Instant::now(), side.to_owned()));
        } else {
            tracing::warn!(target: "limina_node::runtime", "warp not queued; cursor stays on the source edge");
        }
        tracing::debug!(target: "limina_node::runtime", peer = %hex(&source.0), side, "inbound warp queued");
    }

    /// Global workspace position of the pointer on `output`, plus whether the
    /// topology is aligned enough for the target to place the entry precisely.
    pub(super) fn edge_geometry(&self, output: u16, along: u16) -> (i32, i32, bool) {
        let (node_x, node_y, aligned) = {
            let state = self.network_state.lock().expect("network state mutex");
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
        let source_output =
            output_rect(&self.layout, output).unwrap_or_else(|| workspace_geometry(&self.layout));
        let local_x = i32::from(along.min(1000)) * i32::from(source_output.2) / 1000;
        let local_y = i32::from(along.min(1000)) * i32::from(source_output.3) / 1000;
        (
            node_x + source_output.0 + local_x,
            node_y + source_output.1 + local_y,
            aligned,
        )
    }

    pub(super) async fn on_input_applied(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        seq: u32,
    ) {
        if parse_peer(&source) != Some(self.local) || parse_peer(&target) != Some(peer) {
            return;
        }
        let Some(lease) = self.outbound_active() else {
            return;
        };
        if lease.target != peer || lease.epoch != epoch {
            return;
        }
        self.leases
            .refresh_outbound(peer, epoch, Self::now_ms(), LEASE_TTL_MS);
        if self.pending_input_ack.as_ref().is_some_and(|pending| {
            pending.peer == peer && u64::from(pending.epoch) == epoch && pending.seq <= seq
        }) {
            self.pending_input_ack = None;
        }
        self.last_input_applied = Some((peer, epoch, seq));
    }

    pub(super) async fn on_edge_handoff_probe(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        source: PeerId,
        epoch: u64,
        reply: oneshot::Sender<Reply>,
    ) {
        if self.network_presence != NetworkPresence::Active
            || self
                .edge_suppressed_until
                .is_some_and(|until| Instant::now() < until)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge crossing expired during the attribution hold",
            ));
            return;
        }
        let target = self
            .layout
            .lock()
            .expect("layout mutex")
            .resolve(output, side);
        let Some((target, target_output)) = target else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoPeerOnEdge,
                "no peer on that edge after the attribution hold",
            ));
            return;
        };
        if target == self.local || !self.connected.contains(&target) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgePeerDisconnected,
                "edge peer is not connected after the attribution hold",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
            ));
            return;
        };
        if lease.source != source || lease.epoch != epoch {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
            ));
            return;
        }
        if lease.is_expired(now_ms)
            || target_edge_decision(
                self.entry_edge,
                self.entry_edge_armed,
                side,
                lease.source,
                target,
            ) != EdgeDecision::RequestHandoff
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the edge is no longer a remote handoff",
            ));
            return;
        }
        // Re-read attribution after the hold; a local monitor frame from the
        // same physical motion must win over a stale injection timestamp.
        if !self.remote_pointer_attributed() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge was not attributed to remote input after the hold",
            ));
            return;
        }
        self.request_target_handoff(reply, lease, target, target_output, output, side, along)
            .await;
    }

    pub(super) async fn apply_capture(&mut self, desired: bool) {
        let enabled = self.session.session_enabled(self.network_presence);
        set_local_capture(&self.helper, &mut self.local_capture, desired, enabled).await;
    }

    pub(super) fn on_warp_started(&mut self, warp_generation: u32) {
        // Suppress every edge on the target briefly: at a corner the
        // compositor may report the perpendicular edge first, so suppressing
        // only the side opposite the source is not enough. The entry-edge
        // arming rule then decides when a real return is allowed.
        if self.entry_edge.is_some() && warp_generation == self.generation as u32 {
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        }
    }

    pub(super) async fn on_edge_prepare(&mut self) {
        if self.settings.focus_lock
            || self.warp_pending
            || self
                .edge_suppressed_until
                .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        if self.session.session_enabled(self.network_presence) && self.focus == self.local {
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .is_some();
            if active {
                tracing::info!(target: "limina_node::runtime", "edge approach: preparing local devices");
                send_helper(&self.helper, HelperCommand::PrepareLocal).await;
            }
        }
    }

    pub(super) async fn flush_early_pointer(&mut self, source: PeerId, epoch: u64) {
        let expected = epoch as u32;
        let mut early = Vec::new();
        let mut remaining = Vec::new();
        for (candidate, peer, at, events) in std::mem::take(&mut self.early_pointer) {
            if candidate == expected && peer == source {
                early.extend(events);
            } else {
                remaining.push((candidate, peer, at, events));
            }
        }
        self.early_pointer = remaining;
        if early.is_empty() {
            return;
        }
        if self.warp_pending {
            let room = 2048usize.saturating_sub(self.deferred_pointer.len());
            self.deferred_pointer.extend(early.into_iter().take(room));
        } else {
            send_helper(
                &self.helper,
                HelperCommand::ApplyNow(InputBatch {
                    epoch: expected,
                    seq: 0,
                    events: early,
                }),
            )
            .await;
        }
    }

    pub(super) fn corner_deadzone_hit(&self, output: u16, side: Side, along: u16) -> bool {
        let Some((_, _, width, height)) = output_rect(&self.layout, output) else {
            return false;
        };
        let extent = i32::from(match side {
            Side::Left | Side::Right => height,
            Side::Top | Side::Bottom => width,
        });
        in_corner_deadzone(along, extent, self.settings.corner_deadzone_px)
    }

    pub(super) async fn on_local_activity(&mut self, key: bool) {
        if !key {
            // Pointer activity from a local device overrides remote-edge
            // attribution even when it does not preempt the inbound lease.
            self.last_local_pointer_at = Some(Instant::now());
        }
        self.session.recover_unlock_from_physical_input();
        // A local pointer frame that lands while a remote handoff is waiting
        // for its source is ambiguous: the compositor Edge may have come from
        // that local device. Cancel the handoff and take the target local
        // instead of retargeting the source to a screen the user did not aim
        // at. Normal local pointer behavior is unchanged outside this window.
        let pointer_cancels_handoff = !key && self.handoff.target.is_pending();
        if self.conflict_mode == limina_config::ConflictMode::BlendConcurrent {
            if pointer_cancels_handoff {
                // A local pointer frame makes a pending retarget ambiguous.
                // Cancel the held bridge reply without revoking the inbound
                // lease, rejecting input as LocalInput, or arming cooldown.
                self.clear_entry_edge();
            }
            return;
        }
        let Some(lease) = self.leases.revoke_inbound_for_local_activity(
            self.conflict_mode,
            key,
            self.conflict_pointer_preempts,
            pointer_cancels_handoff,
            Self::now_ms(),
            self.conflict_cooldown_ms,
        ) else {
            return;
        };
        self.clear_entry_edge();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.sync_focus_projection();
        self.note_focus_transition();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        self.clear_rejection();
        self.reject_input(
            lease.source,
            lease.epoch as u32,
            0,
            RejectReason::LocalInput,
        )
        .await;
        tracing::info!(target: "limina_node::runtime",
            source = %hex(&lease.source.0),
            cooldown_ms = self.conflict_cooldown_ms,
            pointer = !key,
            "local input preempted the remote lease"
        );
    }

    pub(super) fn cancel_pending_edge(&mut self) {
        if let Some(pending) = self.pending_edge.take() {
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge dwell cancelled",
            ));
        }
    }

    pub(super) async fn on_warp_completed(&mut self, warp_generation: u32) {
        if warp_generation != self.generation as u32 {
            return;
        }
        self.warp_pending = false;
        if !self.deferred_pointer.is_empty() {
            let events = std::mem::take(&mut self.deferred_pointer);
            send_helper(
                &self.helper,
                HelperCommand::ApplyNow(InputBatch {
                    epoch: self.generation as u32,
                    seq: 0,
                    events,
                }),
            )
            .await;
        }
    }

    pub(super) async fn on_local_key(&mut self, event: InputEvent) {
        self.session.recover_unlock_from_physical_input();
        let now = Instant::now();
        let focus_local = self.focus == self.local;
        let lease_active = self.leases.inbound().is_some();
        let outcome = self.emergency.as_mut().map(|router| {
            router.observe(
                event,
                now,
                self.network_presence,
                self.session.platform_session,
                focus_local,
                lease_active,
            )
        });
        match outcome {
            Some(EmergencyOutcome::Reclaimed) => self.trigger_local_emergency().await,
            Some(EmergencyOutcome::Refused) => {
                tracing::info!(target: "limina_node::runtime", "emergency gesture refused while inactive or rate-limited")
            }
            _ => {}
        }
    }

    /// True when the latest pointer activity was injected by the session
    /// source rather than produced by a local device.
    pub(super) fn remote_pointer_attributed(&self) -> bool {
        let Some(remote) = self.last_remote_pointer_at else {
            return false;
        };
        remote_pointer_attributed(
            remote.elapsed(),
            self.last_local_pointer_at.map(|local| local.elapsed()),
        )
    }

    pub(super) async fn on_input_message(
        &mut self,
        peer: PeerId,
        source: String,
        epoch: u32,
        input_seq: u32,
        events: Vec<InputEvent>,
    ) {
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if source != peer {
            self.reject_input(peer, epoch, input_seq, RejectReason::SourceMismatch)
                .await;
            return;
        }
        if !self
            .session
            .inbound_allowed(self.network_presence, source, Self::now_ms())
        {
            let reason =
                self.session
                    .inbound_reject_reason(self.network_presence, source, Self::now_ms());
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        if events.len() > 512 || !inbound_input_allowed(&events) {
            self.reject_input(peer, epoch, input_seq, RejectReason::InvalidInput)
                .await;
            return;
        }
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            self.reject_input(peer, epoch, input_seq, RejectReason::NoLease)
                .await;
            return;
        };
        if lease.source != source {
            self.reject_input(peer, epoch, input_seq, RejectReason::SourceMismatch)
                .await;
            return;
        }
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, input_seq, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch as u32 != epoch {
            self.reject_input(peer, epoch, input_seq, RejectReason::NoLease)
                .await;
            return;
        }
        if events.iter().any(is_pointer_motion) {
            self.last_remote_pointer_at = Some(Instant::now());
        }
        self.observe_inbound_motion(&events);
        self.leases
            .refresh_inbound(source, lease.epoch, now, LEASE_TTL_MS);
        self.session.note_remote_unlock_source(source);
        self.clear_rejection();
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&source.0),
                    epoch: lease.epoch,
                    seq: input_seq,
                },
            )
            .await;
        let mut events = self.shortcut_filter.filter(&events);
        self.pointer_scaler.apply(&mut events);
        if self.warp_pending
            && events
                .iter()
                .all(|event| event.kind == 0 || event.kind == 2)
        {
            let room = 2048usize.saturating_sub(self.deferred_pointer.len());
            self.deferred_pointer.extend(events.into_iter().take(room));
            return;
        }
        let last = self.last_input.entry(source).or_insert((epoch, 0));
        if last.0 == epoch && input_seq <= last.1 {
            return;
        }
        *last = (epoch, input_seq);
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: input_seq,
                events,
            }),
        )
        .await;
    }

    pub(super) async fn on_input_event(&mut self, event: InputEvent) {
        if event.kind == 2 && self.pending_edge.is_some() {
            self.cancel_pending_edge();
        }
        self.pending.push(event);
        // EV_SYN(0)/SYN_REPORT(0) ends an input frame.
        let frame_end = self
            .pending
            .last()
            .is_some_and(|event| event.kind == 0 && event.code == 0);
        if !frame_end {
            return;
        }
        let events = std::mem::take(&mut self.pending);
        self.seq = self.seq.wrapping_add(1);
        if self.handoff.pending.is_some() {
            // Physical input during a retarget belongs to neither the old nor
            // the new target yet. Keep it ordered and bounded; the commit or
            // abort path replays it to whichever target wins.
            push_handoff_events(&mut self.handoff.buffer, events);
            return;
        }
        if !self.session.session_enabled(self.network_presence) {
            return;
        }
        if self.session.capture_intent != CaptureIntent::On {
            send_helper(
                &self.helper,
                HelperCommand::Apply(InputBatch {
                    epoch: self.generation as u32,
                    seq: self.seq,
                    events,
                }),
            )
            .await;
            return;
        }
        let outbound = self
            .outbound_active()
            .filter(|lease| self.connected.contains(&lease.target));
        if outbound.is_none() && self.outbound_active().is_some() {
            // The target vanished without a disconnect event. Never drop
            // physical input silently; return to local consumption.
            self.stop_outbound().await;
        }
        if let Some(lease) = outbound {
            let now = Instant::now();
            let lease_active = self.leases.inbound().is_some();
            let mut consumed = false;
            let mut reclaimed = false;
            if let Some(router) = self.emergency.as_mut() {
                for event in &events {
                    consumed |= router.consumes(event);
                    if router.observe(
                        *event,
                        now,
                        self.network_presence,
                        self.session.platform_session,
                        false,
                        lease_active,
                    ) == EmergencyOutcome::Reclaimed
                    {
                        reclaimed = true;
                        break;
                    }
                }
            }
            if reclaimed {
                self.trigger_local_emergency().await;
                return;
            }
            if consumed {
                return;
            }
            self.leases
                .refresh_outbound(lease.target, lease.epoch, Self::now_ms(), LEASE_TTL_MS);
            let pointer_only = pointer_only_events(&events);
            if !pointer_only && !events.is_empty() {
                self.note_outbound_input(lease.target, lease.epoch as u32, self.seq);
            }
            if pointer_only {
                self.mesh
                    .send_pointer(
                        lease.target,
                        InputBatch {
                            epoch: lease.epoch as u32,
                            seq: self.seq,
                            events,
                        },
                    )
                    .await;
            } else {
                self.mesh
                    .send(
                        lease.target,
                        MeshMessage::Input {
                            source: hex(&self.local.0),
                            epoch: lease.epoch as u32,
                            seq: self.seq,
                            events,
                        },
                    )
                    .await;
            }
            return;
        }
        // Local physical input is never filtered by `blocked_shortcuts`; the
        // filter is applied only when remote events are injected.
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch: self.generation as u32,
                seq: self.seq,
                events,
            }),
        )
        .await;
    }

    pub(super) fn note_outbound_input(&mut self, peer: PeerId, epoch: u32, seq: u32) {
        if !self.settings.watchdog_enabled || !self.session.session_enabled(self.network_presence) {
            self.pending_input_ack = None;
            return;
        }
        self.pending_input_ack = Some(PendingInputAck {
            peer,
            epoch,
            seq,
            deadline: Instant::now() + Duration::from_millis(self.settings.watchdog_timeout_ms),
        });
    }

    pub(super) fn buffer_early_pointer(
        &mut self,
        peer: PeerId,
        epoch: u32,
        events: Vec<InputEvent>,
    ) {
        if let Some(entry) = self
            .early_pointer
            .iter_mut()
            .find(|(candidate, source, _, _)| *candidate == epoch && *source == peer)
        {
            let room = 2048usize.saturating_sub(entry.3.len());
            entry.3.extend(events.into_iter().take(room));
        } else if self.early_pointer.len() < 16 {
            self.early_pointer
                .push((epoch, peer, Instant::now(), events));
        }
    }

    pub(super) fn on_input_devices_unavailable(&mut self) {
        // Keep the requested capture state. The helper loop owns the retry
        // and will grab as soon as a device appears or the helper restarts.
        // Dropping this flag here made a later hotplug look like "not
        // requested", so a remote focus could never get local input back.
        tracing::debug!(target: "limina_node::runtime", "local helper has no input devices; capture intent retained");
    }

    /// Injected pointer motion away from the entry edge arms the return edge.
    /// Without this, the warp itself or a stationary cursor would bounce the
    /// lease back on the first compositor edge report.
    pub(super) fn observe_inbound_motion(&mut self, events: &[InputEvent]) {
        if self.entry_edge_armed {
            return;
        }
        let Some(edge) = self.entry_edge else {
            return;
        };
        if entry_motion_arms(edge, events) {
            self.entry_edge_armed = true;
        }
    }

    pub(super) async fn on_pointer(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u32,
        pointer_seq: u64,
        events: Vec<InputEvent>,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !self.connected.contains(&peer) {
            return;
        }
        if !self
            .session
            .inbound_allowed(self.network_presence, peer, Self::now_ms())
        {
            let reason =
                self.session
                    .inbound_reject_reason(self.network_presence, peer, Self::now_ms());
            self.reject_input(peer, epoch, pointer_seq as u32, reason)
                .await;
            return;
        }
        if events.len() > 64
            || events
                .iter()
                .any(|event| event.kind != 0 && event.kind != 2)
        {
            self.reject_input(peer, epoch, pointer_seq as u32, RejectReason::InvalidInput)
                .await;
            return;
        }
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            self.buffer_early_pointer(peer, epoch, events);
            return;
        };
        if lease.source != peer {
            self.reject_input(
                peer,
                epoch,
                pointer_seq as u32,
                RejectReason::SourceMismatch,
            )
            .await;
            return;
        }
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, pointer_seq as u32, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch as u32 != epoch {
            // UDP can arrive before the reliable TCP claim that establishes
            // the new epoch. Hold it briefly instead of dropping the first
            // motion.
            self.buffer_early_pointer(peer, epoch, events);
            return;
        }
        self.last_remote_pointer_at = Some(Instant::now());
        let mut events = events;
        self.pointer_scaler.apply(&mut events);
        self.observe_inbound_motion(&events);
        self.leases
            .refresh_inbound(peer, lease.epoch, now, LEASE_TTL_MS);
        self.session.note_remote_unlock_source(peer);
        self.clear_rejection();
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&peer.0),
                    epoch: lease.epoch,
                    seq: pointer_seq as u32,
                },
            )
            .await;
        // UDP has its own replay window and relative motion is
        // additive; the strict TCP sequence ordering below
        // must not discard an out-of-order UDP frame. Doing so
        // drops real relative displacement.
        if self.warp_pending {
            let room = 2048usize.saturating_sub(self.deferred_pointer.len());
            self.deferred_pointer.extend(events.into_iter().take(room));
            return;
        }
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: pointer_seq as u32,
                events,
            }),
        )
        .await;
    }
}
