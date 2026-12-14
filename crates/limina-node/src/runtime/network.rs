use super::*;

impl Runtime {
    pub(super) async fn on_network_create(
        &mut self,
        requested_name: Option<String>,
        reply: oneshot::Sender<Reply>,
    ) {
        let requested_name = requested_name.unwrap_or_else(|| {
            format!(
                "Network {}",
                self.network_state
                    .lock()
                    .expect("network state mutex")
                    .store()
                    .iter()
                    .count()
                    + 1
            )
        });
        let created = self
            .network_state
            .lock()
            .expect("network state mutex")
            .create(&requested_name);
        match created {
            Ok((id, active)) => {
                if active {
                    self.network_presence = NetworkPresence::Active;
                    self.session.capture_intent = CaptureIntent::Off;
                    self.leases.clear_leases();
                    self.handoff.target.reject("network session changed");
                    self.clear_rejection();
                    self.clear_entry_edge();
                    self.mesh.set_network(id.clone());
                    self.mesh.reconnect();
                }
                refresh_network_status(
                    &self.shared_status,
                    &self.network_state,
                    &self.peer_store,
                    &self.connected,
                );
                sync_layout_from_topology(
                    &self.network_state,
                    &self.layout,
                    &self.layout_path,
                    &self.shared_status,
                    self.local,
                );
                let _ = reply.send(Reply::ok(
                    if active {
                        format!("network {requested_name} created and active")
                    } else {
                        format!("network {requested_name} created inactive")
                    },
                    None,
                ));
            }
            Err(err) => {
                let _ = reply.send(
                    Reply::coded(ReplyCode::NetworkSetupFailed, err.to_string())
                        .with_param("network", requested_name),
                );
            }
        }
    }

    pub(super) async fn on_remote_network_closed(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        by: String,
    ) {
        let Some(sender) = parse_peer(&by) else {
            return;
        };
        if sender != peer {
            return;
        }
        let is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, sender);
        if !is_member {
            return;
        }
        let (known, active, current_epoch, closed) = {
            let state = self.network_state.lock().expect("network state mutex");
            match state.store().get(&network) {
                Some(record) => (
                    true,
                    state.active() == Some(network.as_str()),
                    record.membership_epoch,
                    record.closed,
                ),
                None => (false, false, 0, false),
            }
        };
        if !known || closed {
            return;
        }
        if !active {
            if epoch < current_epoch {
                return;
            }
            let tombstone_epoch = epoch.max(current_epoch.saturating_add(1));
            let closed = self
                .network_state
                .lock()
                .expect("network state mutex")
                .close_network(&network, tombstone_epoch)
                .unwrap_or(false);
            if !closed {
                return;
            }
            {
                let mut store = self.peer_store.lock().expect("peer store mutex");
                let _ = store.remove_network(&network);
            }
            if self.away_network.as_deref() == Some(network.as_str()) {
                self.away_network = None;
            }
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
            return;
        }
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.network_presence = NetworkPresence::Closed;
        self.away_network = None;
        self.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
            status.pairing_error = Some(format!("network closed by {}", hex(&sender.0)));
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.close_remote(&network, epoch);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
    }

    pub(super) async fn on_topology_message(
        &mut self,
        peer: PeerId,
        network: String,
        topology: TopologyAnnounce,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        let allowed: std::collections::HashSet<PeerId> = {
            let store = self.peer_store.lock().expect("peer store mutex");
            if !store.contains_in(&network, peer) {
                return;
            }
            std::iter::once(self.local)
                .chain(store.iter_network(&network).map(|record| record.peer_id))
                .collect()
        };
        // A topology can be relayed after reconnect by a different member;
        // keep the original LWW author, but only accept authors that belong
        // to this network.
        if !allowed.contains(&topology.author)
            || !topology
                .nodes
                .iter()
                .all(|node| allowed.contains(&node.peer))
        {
            return;
        }
        let applied = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let applied = state.apply_topology(topology).is_ok();
            if applied {
                let local_presence = if self.network_presence == NetworkPresence::Away {
                    NodePresence::Away
                } else {
                    NodePresence::Active
                };
                let _ = state.set_local_presence(local_presence);
            }
            applied
        };
        if applied {
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
        }
    }

    pub(super) async fn on_network_leave(
        &mut self,
        network: String,
        reply: oneshot::Sender<Reply>,
    ) {
        let (known, active) = {
            let state = self.network_state.lock().expect("network state mutex");
            let known = state
                .store()
                .get(&network)
                .is_some_and(|record| !record.closed);
            (known, state.active() == Some(network.as_str()))
        };
        if !known {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkNotActive,
                    "requested network is unknown or closed",
                )
                .with_param("network", network),
            );
            return;
        }
        if !active {
            let _ = self
                .network_state
                .lock()
                .expect("network state mutex")
                .leave_network(&network);
            {
                let mut store = self.peer_store.lock().expect("peer store mutex");
                let _ = store.remove_network(&network);
            }
            if self.away_network.as_deref() == Some(network.as_str()) {
                self.away_network = None;
            }
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
            let _ = reply.send(Reply::ok(format!("left network {network}"), None));
            return;
        }
        self.release_all_leases(RejectReason::Unreachable).await;
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        self.mesh
            .broadcast(MeshMessage::NetworkMemberLeft {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
            })
            .await;
        self.network_presence = NetworkPresence::Left;
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.handoff.target.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self
            .network_state
            .lock()
            .expect("network state mutex")
            .leave_active();
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok(format!("left network {network}"), None));
    }

    pub(super) async fn on_reconnect(&mut self, reply: oneshot::Sender<Reply>) {
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.connected.clear();
        self.last_input.clear();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("mesh reconnect requested", None));
    }

    pub(super) async fn on_disconnected(&mut self, peer: PeerId, network: String) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), "mesh disconnected");
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer)
        {
            self.cancel_pending_lease("target disconnected").await;
        }
        if self
            .handoff
            .pending
            .is_some_and(|handoff| handoff.next == peer)
        {
            self.abort_handoff("handoff candidate disconnected", true)
                .await;
        }
        if self
            .handoff
            .pending
            .is_some_and(|handoff| handoff.from == peer)
        {
            self.abort_handoff("target disconnected", false).await;
        }
        if self
            .handoff
            .target
            .pending()
            .is_some_and(|handoff| handoff.next == peer)
        {
            self.handoff.target.reject("handoff candidate disconnected");
        }
        self.connected.remove(&peer);
        let unreachable = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let already_away = state
                .topology()
                .and_then(|topology| topology.presence(peer))
                == Some(NodePresence::Away);
            if already_away {
                Ok(None)
            } else {
                state.set_presence(peer, NodePresence::Unreachable)
            }
        };
        if let Ok(Some(topology)) = unreachable {
            self.mesh
                .broadcast(MeshMessage::Topology {
                    network: network.clone(),
                    topology,
                })
                .await;
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
        }
        let lost_outbound = self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer);
        if lost_outbound {
            if let Some(reason) = self.focus_watchdog.note_disconnected(Instant::now()) {
                self.note_watchdog_action(reason);
            }
            tracing::warn!(target: "limina_node::runtime",
                target = %hex(&peer.0),
                "outbound target disconnected; returning local input"
            );
            self.stop_outbound().await;
        }
        if self
            .leases
            .inbound()
            .is_some_and(|lease| lease.source == peer)
        {
            self.leases.clear_inbound();
            self.clear_entry_edge();
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.sync_focus_projection();
            self.note_focus_transition();
            tracing::info!(target: "limina_node::runtime",
                source = %hex(&peer.0),
                "inbound source disconnected; releasing injected state"
            );
        }
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| pending.peer == peer)
        {
            self.pending_input_ack = None;
        }
        self.last_input.remove(&peer);
        self.warp_pending = false;
        self.deferred_pointer.clear();
        self.early_pointer
            .retain(|(_, source, _, _)| *source != peer);
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
    }

    /// Make `id` the active network without touching the stored membership of
    /// the previous network. Presence for the old network is broadcast while
    /// the mesh is still attached to it; the mesh switch happens afterwards.
    async fn switch_active_network(&mut self, id: &str) -> Result<(), String> {
        let previous = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let already_active = previous.as_deref() == Some(id);
        if already_active && self.network_presence == NetworkPresence::Active {
            return Ok(());
        }
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.activate(id).map_err(|err| err.to_string())?;
            let _ = state.set_local_presence(NodePresence::Active);
        }

        self.release_all_leases(RejectReason::Unreachable).await;
        if let Some(previous) = previous.filter(|previous| previous != id) {
            let epoch = self
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&previous)
                .map(|record| record.membership_epoch)
                .unwrap_or(1);
            #[cfg(test)]
            {
                self.presence_broadcast_mesh.push(self.mesh.network());
                self.presence_events
                    .push((None, previous.clone(), epoch, true));
            }
            self.mesh
                .broadcast(MeshMessage::NetworkMemberPresence {
                    network: previous.clone(),
                    epoch,
                    peer: hex(&self.local.0),
                    away: true,
                })
                .await;
            self.away_network = Some(previous);
        } else if self.away_network.as_deref() == Some(id) {
            self.away_network = None;
        }

        self.network_presence = NetworkPresence::Active;
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.handoff.target.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        self.refresh_runtime_status();

        self.mesh.set_network(id.to_owned());
        self.mesh.reconnect();
        self.connected.clear();
        self.last_input.clear();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        Ok(())
    }

    pub(super) async fn on_network_activate(&mut self, id: String, reply: oneshot::Sender<Reply>) {
        let already_active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
            == Some(id.clone());
        if already_active && self.network_presence == NetworkPresence::Active {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        if let Err(err) = self.switch_active_network(&id).await {
            let _ = reply
                .send(Reply::coded(ReplyCode::NetworkSetupFailed, err).with_param("network", id));
            return;
        }
        let _ = reply.send(Reply::ok(format!("network {id} activated"), None));
    }

    pub(super) async fn on_mesh_event(&mut self, event: MeshEvent) {
        match event {
            MeshEvent::Connected {
                peer,
                name: peer_name,
                network,
            } => self.on_connected(peer, peer_name, network).await,
            MeshEvent::Disconnected { peer, network } => self.on_disconnected(peer, network).await,
            MeshEvent::Pointer {
                peer,
                network,
                epoch,
                seq,
                events,
            } => self.on_pointer(peer, network, epoch, seq, events).await,
            MeshEvent::Message {
                peer,
                network,
                message,
            } => self.on_mesh_message(peer, network, message).await,
        }
    }

    pub(super) async fn on_member_presence(
        &mut self,
        sender: PeerId,
        network: String,
        _epoch: u64,
        target: String,
        away: bool,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        if target != sender || target == self.local {
            return;
        }
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        if away {
            if self
                .leases
                .outbound()
                .is_some_and(|lease| lease.target == target)
            {
                self.stop_outbound().await;
            }
            if self
                .leases
                .inbound()
                .is_some_and(|lease| lease.source == target)
            {
                self.leases.clear_inbound();
                self.clear_entry_edge();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.sync_focus_projection();
                self.note_focus_transition();
            }
        }
        let changed = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let presence = if away {
                NodePresence::Away
            } else {
                NodePresence::Active
            };
            state.set_presence(target, presence)
        };
        if let Ok(Some(topology)) = changed {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
        }
    }

    pub(super) async fn on_set_device_name(
        &mut self,
        requested: String,
        reply: oneshot::Sender<Reply>,
    ) {
        let Some(name) = limina_node::naming::normalize_name(&requested) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::InvalidSettings,
                "device name must be 1..=128 visible characters and not a legacy placeholder",
            ));
            return;
        };
        let mut settings = self.settings.clone();
        settings.device_name = Some(name.clone());
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("device name not persisted: {err}"),
            ));
            return;
        }
        self.settings = settings;
        self.name = name.clone();
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.set_local_name(&name);
        }
        self.pairing.set_local_name(&name);
        self.mesh.set_name(&name);
        self.mesh.reconnect();
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok(
            limina_node::naming::device_name_update_message(&name),
            self.shared_status.lock().ok().map(|status| status.clone()),
        ));
    }

    pub(super) async fn on_network_close(
        &mut self,
        network: String,
        reply: oneshot::Sender<Reply>,
    ) {
        let (known, active, epoch) = {
            let state = self.network_state.lock().expect("network state mutex");
            match state.store().get(&network) {
                Some(record) => (
                    !record.closed,
                    state.active() == Some(network.as_str()),
                    record.membership_epoch.saturating_add(1),
                ),
                None => (false, false, 2),
            }
        };
        if !known {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkNotActive,
                    "requested network is unknown or closed",
                )
                .with_param("network", network),
            );
            return;
        }
        if !active {
            let closed = self
                .network_state
                .lock()
                .expect("network state mutex")
                .close_network(&network, epoch)
                .unwrap_or(false);
            if !closed {
                let _ = reply.send(
                    Reply::coded(
                        ReplyCode::NetworkNotActive,
                        "requested network is unknown or closed",
                    )
                    .with_param("network", network),
                );
                return;
            }
            {
                let mut store = self.peer_store.lock().expect("peer store mutex");
                let _ = store.remove_network(&network);
            }
            if self.away_network.as_deref() == Some(network.as_str()) {
                self.away_network = None;
            }
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
            let _ = reply.send(Reply::ok(format!("network {network} closed"), None));
            return;
        }
        self.release_all_leases(RejectReason::Unreachable).await;
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch + 1)
            .unwrap_or(2);
        self.mesh
            .broadcast(MeshMessage::NetworkClosed {
                network: network.clone(),
                epoch,
                by: hex(&self.local.0),
            })
            .await;
        self.network_presence = NetworkPresence::Closed;
        self.away_network = None;
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.handoff.target.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self
            .network_state
            .lock()
            .expect("network state mutex")
            .close_active(epoch);
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok(format!("network {network} closed"), None));
    }

    pub(super) async fn on_set_topology(
        &mut self,
        topology: TopologyAnnounce,
        reply: oneshot::Sender<Reply>,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let Some(network) = active else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        let allowed: std::collections::HashSet<PeerId> = {
            let store = self.peer_store.lock().expect("peer store mutex");
            std::iter::once(self.local)
                .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                .collect()
        };
        let nodes: std::collections::HashSet<PeerId> =
            topology.nodes.iter().map(|node| node.peer).collect();
        if nodes != allowed {
            let _ = reply.send(Reply::coded(
                ReplyCode::TopologyMembersMismatch,
                "topology must include exactly the active network members",
            ));
            return;
        }
        let mut topology = topology;
        topology.author = self.local;
        if let Some(node) = topology
            .nodes
            .iter_mut()
            .find(|node| node.peer == self.local)
        {
            node.presence = if self.network_presence == NetworkPresence::Away {
                NodePresence::Away
            } else {
                NodePresence::Active
            };
        }
        let current_revision = self
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .map(|graph| graph.revision())
            .unwrap_or(0);
        if topology.revision <= current_revision {
            topology.revision = current_revision.saturating_add(1);
        }
        let stored = {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.replace_topology(topology.clone())
        };
        match stored {
            Ok(()) => {
                self.mesh
                    .broadcast(MeshMessage::Topology {
                        network: network.clone(),
                        topology,
                    })
                    .await;
                refresh_network_status(
                    &self.shared_status,
                    &self.network_state,
                    &self.peer_store,
                    &self.connected,
                );
                sync_layout_from_topology(
                    &self.network_state,
                    &self.layout,
                    &self.layout_path,
                    &self.shared_status,
                    self.local,
                );
                let _ = reply.send(Reply::ok("topology updated", None));
            }
            Err(err) => {
                let _ = reply.send(
                    Reply::coded(ReplyCode::TopologyRejected, err.to_string())
                        .with_param("network", network),
                );
            }
        }
    }

    pub(super) async fn on_network_snapshot(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        members: Vec<MemberInfo>,
        topology: Option<TopologyAnnounce>,
    ) {
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, members=members.len(), "network snapshot received");
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !limina_mesh::validate_snapshot(&members)
        {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), active=?active, %network, "snapshot rejected by network/validation");
            return;
        }
        let sender_is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, peer);
        if !sender_is_member {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "snapshot sender not a member");
            return;
        }
        {
            let state = self.network_state.lock().expect("network state mutex");
            let current_epoch = state.membership_epoch();
            if epoch < current_epoch {
                tracing::debug!(target: "limina_node::runtime", peer=%hex(&peer.0), epoch, current_epoch, "stale network snapshot rejected");
                return;
            }
            if epoch == current_epoch
                && let Some(topology) = topology.as_ref()
            {
                let current: std::collections::HashSet<PeerId> = state
                    .topology()
                    .map(|graph| graph.nodes().iter().map(|node| node.peer).collect())
                    .unwrap_or_default();
                let incoming: std::collections::HashSet<PeerId> =
                    topology.nodes.iter().map(|node| node.peer).collect();
                if current != incoming {
                    tracing::debug!(target: "limina_node::runtime", peer=%hex(&peer.0), epoch, "same-epoch membership change rejected");
                    return;
                }
            }
        }
        let topology_nodes = topology.as_ref().map(|topology| {
            topology
                .nodes
                .iter()
                .map(|node| node.peer)
                .collect::<std::collections::HashSet<_>>()
        });
        for info in &members {
            if info.peer_id == hex(&self.local.0) {
                continue;
            }
            let Some(peer_id) = parse_peer(&info.peer_id) else {
                continue;
            };
            if topology_nodes
                .as_ref()
                .is_some_and(|nodes| !nodes.contains(&peer_id))
            {
                continue;
            }
            let Some(record) = member_record(info, &network) else {
                continue;
            };
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if !store.contains_in(&network, record.peer_id) {
                let _ = store.insert_if_absent(record);
            }
        }
        if let Some(topology) = topology {
            let allowed: std::collections::HashSet<PeerId> = {
                let store = self.peer_store.lock().expect("peer store mutex");
                std::iter::once(self.local)
                    .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                    .collect()
            };
            let nodes: std::collections::HashSet<PeerId> =
                topology.nodes.iter().map(|node| node.peer).collect();
            // A newly joined node starts with a two-node
            // topology of its own. Never let that
            // smaller snapshot overwrite an established
            // network merely because its author id wins
            // the revision tie.
            let (current_epoch, current_nodes): (u64, std::collections::HashSet<PeerId>) = {
                let state = self.network_state.lock().expect("network state mutex");
                (
                    state.membership_epoch(),
                    state
                        .topology()
                        .map(|graph| {
                            graph
                                .nodes()
                                .iter()
                                .map(|node| node.peer)
                                .collect::<std::collections::HashSet<_>>()
                        })
                        .unwrap_or_default(),
                )
            };
            // A snapshot from the same or an older membership epoch may add
            // members but must not erase a node this daemon already removed.
            // A genuinely newer epoch may shrink membership, which is how a
            // quit/leave converges without waiting for a local timeout.
            let membership_changed = current_nodes != nodes;
            // Same-epoch snapshots may refresh presence, positions, or edges
            // only when they describe exactly the same member set. Any add or
            // remove needs a newer epoch, otherwise a peer that missed a leave
            // can silently resurrect the departed node.
            let applied = if nodes.is_subset(&allowed)
                && (epoch > current_epoch || (epoch == current_epoch && !membership_changed))
            {
                let mut state = self.network_state.lock().expect("network state mutex");
                let applied = state
                    .apply_remote_topology(topology, epoch)
                    .unwrap_or(false);
                let _ = state.add_member(self.local, &self.name);
                let local_presence = if self.network_presence == NetworkPresence::Away {
                    NodePresence::Away
                } else {
                    NodePresence::Active
                };
                let _ = state.set_local_presence(local_presence);
                applied
            } else {
                false
            };
            if applied && epoch > current_epoch {
                let mut store = self.peer_store.lock().expect("peer store mutex");
                for record in store
                    .iter_network(&network)
                    .map(|record| record.peer_id)
                    .collect::<Vec<_>>()
                {
                    if !nodes.contains(&record) && record != self.local {
                        let _ = store.remove_in(&network, record);
                    }
                }
            }
            if !applied && epoch < current_epoch {
                tracing::debug!(target: "limina_node::runtime", peer=%hex(&peer.0), epoch, current_epoch, "stale snapshot topology rejected");
            }
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }

    pub(super) async fn on_connected(&mut self, peer: PeerId, peer_name: String, network: String) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let stored_name = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .get_in(&network, peer)
            .map(|record| record.name.clone());
        let Some(stored_name) = stored_name else {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "ignoring stale connected event");
            return;
        };
        if active.as_deref() != Some(network.as_str()) {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "ignoring stale connected event");
            return;
        }
        let peer_name =
            limina_node::naming::trusted_peer_name(Some(&stored_name), Some(&peer_name));
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if let Some(mut record) = store.get_in(&network, peer).cloned() {
                if record.name != peer_name {
                    record.name = peer_name.clone();
                    let _ = store.upsert(record);
                }
            }
        }
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), "mesh connected");
        self.connected.insert(peer);
        self.last_input.remove(&peer);
        // Presence must be delivered after this peer's handshake. A broadcast
        // sent right after `reconnect()` can be dropped while the dialer is
        // still replacing sessions.
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        let local_away = self.network_presence != NetworkPresence::Active;
        if local_away {
            let _ = self
                .network_state
                .lock()
                .expect("network state mutex")
                .set_local_presence(NodePresence::Away);
        }
        #[cfg(test)]
        self.presence_events
            .push((Some(peer), network.clone(), epoch, local_away));
        self.mesh
            .send(
                peer,
                MeshMessage::NetworkMemberPresence {
                    network: network.clone(),
                    epoch,
                    peer: hex(&self.local.0),
                    away: local_away,
                },
            )
            .await;
        {
            let (revision, outputs) = local_outputs(&self.layout);
            self.mesh
                .broadcast(MeshMessage::Outputs {
                    peer: hex(&self.local.0),
                    revision,
                    outputs,
                })
                .await;
        }
        let named = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let added = state.add_member(peer, &peer_name);
            let active = state.set_presence(peer, NodePresence::Active);
            let placed = state.place_new_member(peer);
            placed
                .ok()
                .flatten()
                .or(active.ok().flatten())
                .or(added.ok().flatten())
        };
        let active_network = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if let (Some(topology), Some(active_network)) = (named, active_network) {
            self.mesh
                .broadcast(MeshMessage::Topology {
                    network: active_network,
                    topology,
                })
                .await;
        }
        let current_topology = self
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .map(|topology| topology.announcement());
        if let Some(topology) = current_topology {
            #[cfg(test)]
            self.topology_sent
                .push((peer, network.clone(), topology.author));
            self.mesh
                .send(
                    peer,
                    MeshMessage::Topology {
                        network: network.clone(),
                        topology,
                    },
                )
                .await;
        }
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        if let Some(snapshot) = build_snapshot(
            &self.network_state,
            &self.peer_store,
            self.local,
            &self.name,
            self.identity.tls().cert_der(),
        ) {
            self.mesh.send(peer, snapshot).await;
        }
        if !self.focus_initialized {
            self.focus_initialized = true;
            let owner_changed = self.focus != self.local;
            self.focus = self.local;
            // Always stamp the first claim after a daemon start. Reconnect
            // never recreates a lease; a new crossing must claim again.
            self.generation = takeover_generation(self.generation);
            if owner_changed {
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            }
            set_focus(
                &self.shared_status,
                self.focus,
                self.generation,
                self.local,
                &self.focus_generation_path,
            );
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
        }
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
    }

    pub(super) async fn on_mesh_message(
        &mut self,
        peer: PeerId,
        network: String,
        message: MeshMessage,
    ) {
        // Events can be queued behind a network switch or a
        // replaced session. Only a currently connected peer in
        // the active network may drive focus, input, or membership.
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !self.connected.contains(&peer) {
            return;
        }
        match message {
            MeshMessage::Input {
                source,
                epoch,
                seq,
                events,
            } => {
                self.on_input_message(peer, source, epoch, seq, events)
                    .await
            }
            MeshMessage::InputRejected {
                source,
                epoch,
                seq,
                reason,
            } => {
                self.on_input_rejected(peer, source, epoch, seq, reason)
                    .await
            }
            MeshMessage::LeaseClaim {
                target,
                source,
                epoch,
                side,
                along,
                to_output,
                global_x,
                global_y,
                aligned,
            } => {
                self.on_lease_claim(
                    peer, target, source, epoch, side, along, to_output, global_x, global_y,
                    aligned,
                )
                .await
            }
            MeshMessage::LeaseAck {
                target,
                source,
                epoch,
            } => self.on_lease_ack(peer, target, source, epoch).await,
            MeshMessage::LeaseReject {
                target,
                source,
                epoch,
                reason,
            } => {
                self.on_lease_reject(peer, target, source, epoch, reason)
                    .await
            }
            MeshMessage::LeaseRelease {
                target,
                source,
                epoch,
            } => self.on_lease_release(peer, target, source, epoch).await,
            MeshMessage::LeaseHandoff {
                owner,
                from,
                to,
                epoch,
                handoff_id,
                side,
                along,
                to_output,
                global_x,
                global_y,
                aligned,
            } => {
                self.on_lease_handoff(
                    peer, owner, from, to, epoch, handoff_id, side, along, to_output, global_x,
                    global_y, aligned,
                )
                .await
            }
            MeshMessage::LeaseHandoffReject {
                owner,
                from,
                to,
                epoch,
                handoff_id,
                reason,
            } => {
                self.on_handoff_reject(peer, owner, from, to, epoch, handoff_id, reason)
                    .await
            }
            MeshMessage::InputApplied {
                target,
                source,
                epoch,
                seq,
            } => {
                self.on_input_applied(peer, target, source, epoch, seq)
                    .await
            }
            MeshMessage::Heartbeat {
                target,
                source,
                epoch,
            } => self.on_heartbeat(peer, target, source, epoch).await,
            MeshMessage::Focus {
                owner, generation, ..
            } => {
                // Compatibility hint only. Routing, warp, and entry-edge
                // suppression all come from the per-target lease messages, so
                // an old Focus broadcast must never create or clear a lease.
                tracing::trace!(target: "limina_node::runtime", peer = %hex(&peer.0), %owner, generation, "ignoring focus hint");
            }
            MeshMessage::Placement { .. } => {
                // Legacy placement gossip was a remote layout mutation channel.
                // Topology is authoritative now.
            }
            MeshMessage::NetworkSnapshot {
                network,
                epoch,
                members,
                topology,
            } => {
                self.on_network_snapshot(peer, network, epoch, members, topology)
                    .await
            }
            MeshMessage::NetworkMemberJoined {
                network,
                epoch,
                inviter,
                member,
            } => {
                self.on_member_joined(peer, network, epoch, inviter, member)
                    .await
            }
            MeshMessage::NetworkMemberPresence {
                network,
                epoch,
                peer: member,
                away,
            } => {
                self.on_member_presence(peer, network, epoch, member, away)
                    .await
            }
            MeshMessage::NetworkMemberLeft {
                network,
                epoch,
                peer: left,
            } => self.on_member_left(peer, network, epoch, left).await,
            MeshMessage::NetworkClosed { network, epoch, by } => {
                self.on_remote_network_closed(peer, network, epoch, by)
                    .await
            }
            MeshMessage::Outputs {
                peer: reported,
                revision,
                outputs,
            } => {
                self.on_remote_outputs(peer, reported, revision, outputs)
                    .await
            }
            MeshMessage::Topology { network, topology } => {
                self.on_topology_message(peer, network, topology).await
            }
            MeshMessage::Clipboard { message } => self.on_remote_clipboard(peer, message).await,
            MeshMessage::Ping | MeshMessage::Hello { .. } => {}
        }
    }

    pub(super) async fn on_peer_paired(&mut self, peer: PeerId, network: String, inviter: bool) {
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, inviter, "peer paired event");
        if inviter {
            // Pairing may finish after the operator switched
            // networks. Do not touch the new active network.
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() == Some(network.as_str()) {
                if self.network_presence == NetworkPresence::Left {
                    self.network_presence = NetworkPresence::Active;
                    self.refresh_runtime_status();
                }
                if self.mesh.network() != network {
                    self.mesh.set_network(network.clone());
                    self.mesh.reconnect();
                }
                if let Some(snapshot) = build_snapshot(
                    &self.network_state,
                    &self.peer_store,
                    self.local,
                    &self.name,
                    self.identity.tls().cert_der(),
                ) {
                    self.mesh.broadcast(snapshot.clone()).await;
                    self.mesh.send(peer, snapshot).await;
                }
            }
        } else {
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() != Some(network.as_str())
                || matches!(
                    self.network_presence,
                    NetworkPresence::Left | NetworkPresence::Closed
                )
            {
                if let Err(err) = self.switch_active_network(&network).await {
                    // The peer is paired, but the network could not be made
                    // active (for example, it was closed between join and this
                    // event). Keep the durable membership and let the operator
                    // retry.
                    tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, %err, "paired network could not be activated");
                    return;
                }
            } else if self.mesh.network() != network {
                self.mesh.set_network(network.clone());
                self.mesh.reconnect();
            }
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
    }

    pub(super) async fn on_remote_outputs(
        &mut self,
        peer: PeerId,
        reported: String,
        revision: u64,
        outputs: Vec<OutputAnnounce>,
    ) {
        let Some(reported_peer) = parse_peer(&reported) else {
            return;
        };
        if reported_peer != peer || !self.connected.contains(&peer) || !valid_outputs(&outputs) {
            return;
        }
        let active_member = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
            .is_some_and(|network| {
                self.peer_store
                    .lock()
                    .expect("peer store mutex")
                    .contains_in(&network, peer)
            });
        if !active_member {
            return;
        }
        let replace = self
            .peer_outputs
            .get(&peer)
            .is_none_or(|(known, _)| revision >= *known);
        if replace {
            self.peer_outputs.insert(peer, (revision, outputs));
            publish_peer_outputs(&self.shared_status, &self.peer_outputs);
        }
    }

    pub(super) async fn on_resume_network(&mut self, reply: oneshot::Sender<Reply>) {
        if self.network_presence == NetworkPresence::Active {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        let Some(network) = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
        else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        self.network_presence = NetworkPresence::Active;
        self.clear_rejection();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.session.capture_intent == CaptureIntent::On;
        }
        self.refresh_runtime_status();
        // Publish the local presence in the stored topology before the mesh
        // reconnects. The reconnect path sends the current presence and
        // topology to each peer after the handshake; a broadcast immediately
        // after `reconnect()` can race the dialer and be dropped.
        let _ = self
            .network_state
            .lock()
            .expect("network state mutex")
            .set_local_presence(NodePresence::Active);
        if self.away_network.as_deref() == Some(network.as_str()) {
            self.away_network = None;
        }
        self.mesh.set_network(network.clone());
        self.mesh.reconnect();
        self.connected.clear();
        self.last_input.clear();
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("network active", None));
    }

    pub(super) async fn on_member_joined(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        inviter: String,
        member: MemberInfo,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        let sender = parse_peer(&inviter);
        if sender != Some(peer) {
            return;
        }
        {
            let state = self.network_state.lock().expect("network state mutex");
            if epoch < state.membership_epoch() {
                return;
            }
        }
        let inviter_is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, peer);
        if !inviter_is_member {
            return;
        }
        if member.peer_id == hex(&self.local.0) {
            return;
        }
        let Some(record) = member_record(&member, &network) else {
            return;
        };
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if store.contains_in(&network, record.peer_id) {
                return;
            }
            let _ = store.insert_if_absent(record);
        }
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.add_member(parse_peer(&member.peer_id).unwrap_or(peer), &member.name);
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }

    pub(super) async fn on_away(&mut self, reply: oneshot::Sender<Reply>) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let Some(network) = active else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        if self.network_presence == NetworkPresence::Away {
            let _ = reply.send(Reply::ok("network already away", None));
            return;
        }
        self.release_all_leases(RejectReason::Away).await;
        self.clear_rejection();
        self.network_presence = NetworkPresence::Away;
        self.local_capture = false;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.focus = self.local;
        self.clear_entry_edge();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.apply_capture(false).await;
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        self.mesh
            .broadcast(MeshMessage::NetworkMemberPresence {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
                away: true,
            })
            .await;
        let topology = self
            .network_state
            .lock()
            .expect("network state mutex")
            .set_local_presence(NodePresence::Away);
        if let Ok(Some(topology)) = topology {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
        }
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("network away", None));
    }

    /// Emergency escape: reclaim local focus with a fresh generation, drop
    /// injected keys and the physical grab, and tell the mesh this was an
    pub(super) async fn reclaim_local_focus(&mut self) {
        self.leases
            .cool_down(Self::now_ms(), self.conflict_cooldown_ms);
        self.release_all_leases(RejectReason::LocalInput).await;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        self.pending_input_ack = None;
        self.clear_rejection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.apply_capture(false).await;
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
    }

    pub(super) async fn on_member_left(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        left: String,
    ) {
        let Some(left) = parse_peer(&left) else {
            return;
        };
        if left != peer {
            return;
        }
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        // A graceful leave is authoritative for the sender even when this
        // node has since advanced its own membership epoch (for example by
        // admitting another member). Requiring a globally comparable epoch
        // would leave the departed node in the graph forever. The leave is
        // accepted only when the authenticated sender is the departed peer.
        let removed = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.raise_membership_epoch(epoch);
            state.remove_member(left)
        };
        if self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == left)
        {
            self.stop_outbound().await;
        }
        if self
            .leases
            .inbound()
            .is_some_and(|lease| lease.source == left)
        {
            self.leases.clear_inbound();
            self.clear_entry_edge();
            self.sync_focus_projection();
            self.note_focus_transition();
        }
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_in(&network, left);
        }
        if let Ok(Some(topology)) = removed {
            self.mesh
                .broadcast(MeshMessage::Topology {
                    network: network.clone(),
                    topology,
                })
                .await;
        }
        self.connected.remove(&left);
        self.last_input.remove(&left);
        self.peer_outputs.remove(&left);
        publish_peer_outputs(&self.shared_status, &self.peer_outputs);
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }
}
