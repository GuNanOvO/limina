//! Manual target switching: route input to a chosen peer and return local.
//! Both paths reuse the edge lease claim/ack/timeout machinery; the only
//! difference is that a manual claim has no side and no warp.

use super::*;

impl Runtime {
    pub(super) async fn on_operate(&mut self, target: String, reply: oneshot::Sender<Reply>) {
        let Some(target) = parse_peer(&target) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "invalid target peer id",
            ));
            return;
        };
        if target == self.local {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusNotLocal,
                "focus is already local",
            ));
            return;
        }
        if self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .is_none()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        }
        if !self.network.connected.contains(&target) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgePeerDisconnected,
                "target peer is not connected",
            ));
            return;
        }
        if self.session_state.session.capture_intent == CaptureIntent::Off {
            let _ = reply.send(Reply::coded(ReplyCode::CaptureSuspended, "capture is off"));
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
        if self.edge_state.pending_edge.is_some() {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "edge dwell is pending",
            ));
            return;
        }
        if self.leases.has_active_inbound(Self::now_ms()) {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "this node is receiving input from another target",
            ));
            return;
        }
        if self.pending_lease.is_some() {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "input lease is already pending",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        if let Some(expired) = self
            .leases
            .outbound()
            .filter(|lease| lease.is_expired(now_ms))
        {
            self.leases.clear_outbound_if(expired.target, expired.epoch);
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
        self.edge_state.clear_warp_state();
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
        self.pending_lease = Some(PendingLease {
            target,
            epoch,
            side: None,
            cancel_on_edge_cancel: true,
            deadline: Instant::now() + self.peer_ack_timeout(target, LEASE_ACK_TIMEOUT),
            reply,
        });
        let policy = self.operator_pointer_policy(target);
        self.mesh
            .send(
                target,
                MeshMessage::LeaseClaim {
                    target: hex(&target.0),
                    source: hex(&self.local.0),
                    epoch,
                    side: None,
                    along: 0,
                    to_output: 0,
                    global_x: 0,
                    global_y: 0,
                    aligned: false,
                    edge_push_px: policy.edge_push_px,
                    edge_dwell_ms: policy.edge_dwell_ms,
                    corner_deadzone_px: policy.corner_deadzone_px,
                    pointer_scale_milli: policy.pointer_scale_milli,
                },
            )
            .await;
        self.refresh_runtime_status();
        tracing::info!(
            peer = %hex(&target.0),
            epoch,
            "manual target claim pending"
        );
    }

    pub(super) async fn on_release_target(&mut self, reply: oneshot::Sender<Reply>) {
        // A manual release returns local and invalidates any edge dwell timer
        // that could otherwise claim a target afterwards.
        self.cancel_pending_edge();
        if self.pending_lease.is_some() {
            self.cancel_pending_lease("manual release").await;
            self.refresh_runtime_status();
            let _ = reply.send(Reply::ok("target release cancelled", None));
        } else if self.leases.outbound().is_some() {
            self.stop_outbound().await;
            self.refresh_runtime_status();
            let _ = reply.send(Reply::ok("returned to local", None));
        } else {
            self.focus_state.sync_projection(&self.leases);
            self.refresh_runtime_status();
            let _ = reply.send(Reply::ok("already local", None));
        }
    }
    pub(super) async fn on_take_focus(&mut self, reply: oneshot::Sender<Reply>) {
        if self.session_state.session.platform_session == PlatformSession::Blocked {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture blocked: the session is unavailable",
            ));
            return;
        }
        if self.session_state.session.logind_lockdown {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture blocked: the session is locked, inactive, or another user is active",
            ));
            return;
        }
        if self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .is_none()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        }
        self.reclaim_local_focus().await;
        let _ = reply.send(Reply::ok("focus claimed", None));
    }
}
