use super::*;
use crate::pairing::lock_recover;
use crate::peer_endpoints::{connected_endpoint_address, persist_peer_endpoint, unix_ms_now};
use limina_proto::PeerErrorCode;

/// A persistence failure carrying an optional machine-readable rejection code.
/// The code is used by snapshot handling; command handlers map the message to
/// their own `ReplyCode`.
type PersistFailure = (Option<&'static str>, String);

fn persist_failure(message: impl Into<String>) -> PersistFailure {
    (None, message.into())
}

/// Run one network-state read-modify-write on the blocking pool. The config
/// lock and the store's fsync stay off the async worker; the guard lifetime
/// covers the whole mutation so cross-process writers remain serialized.
async fn persist_state<T, F>(
    state: &Arc<Mutex<NetworkState>>,
    mutate: F,
) -> Result<T, PersistFailure>
where
    T: Send + 'static,
    F: FnOnce(&mut NetworkState) -> Result<T, PersistFailure> + Send + 'static,
{
    let state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        let mut state = lock_recover(&state);
        let _config_lock = limina_config::lock_config_state(state.store().path())
            .map_err(|err| persist_failure(format!("config state lock failed: {err}")))?;
        mutate(&mut state)
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(persist_failure(format!(
            "network persistence task failed: {err}"
        ))),
    }
}

/// Persist a network-state and peer-store mutation under one config lock,
/// again entirely on the blocking pool. The lock order is network_state then
/// peer_store then config state, matching pairing.
async fn persist_state_and_store<T, F>(
    state: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    mutate: F,
) -> Result<T, PersistFailure>
where
    T: Send + 'static,
    F: FnOnce(&mut NetworkState, &mut PeerStore) -> Result<T, PersistFailure> + Send + 'static,
{
    let state = Arc::clone(state);
    let store = Arc::clone(store);
    match tokio::task::spawn_blocking(move || {
        let mut state = lock_recover(&state);
        let mut store = lock_recover(&store);
        let state_before = state.clone();
        let store_before = store.clone();
        (|| {
            let _config_lock = limina_config::lock_config_state(store.path())
                .map_err(|err| persist_failure(format!("config state lock failed: {err}")))?;
            let result = mutate(&mut state, &mut store);
            if result.is_err() {
                *state = state_before;
                *store = store_before;
                // Keep the config lock held while restoring both snapshots.
                if let Err(err) = state.persist_store() {
                    tracing::error!(
                        %err,
                        "could not restore networks.toml after failed transaction"
                    );
                }
                if let Err(err) = store.persist() {
                    tracing::error!(%err, "could not restore peers.toml after failed transaction");
                }
            }
            result
        })()
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(persist_failure(format!(
            "network persistence task failed: {err}"
        ))),
    }
}

/// A persisted network tombstone is permanent. Re-announcing it must converge
/// even when the receiver's membership epoch advanced while the closer was
/// offline, so closure messages travel with the maximum epoch; stale
/// unpersisted closures are still rejected by the normal epoch checks.
pub(super) const AUTHORITATIVE_TOMBSTONE_EPOCH: u64 = u64::MAX;

pub(super) async fn on_set_peer_pinned_address(
    runtime: &mut Runtime,
    peer_id: String,
    address: Option<String>,
    reply: oneshot::Sender<Reply>,
) {
    let Some(network) = lock_recover(&runtime.network.network_state)
        .active()
        .map(ToOwned::to_owned)
    else {
        let _ = reply.send(Reply::coded(
            ReplyCode::NoActiveNetwork,
            "no active network",
        ));
        return;
    };
    let Some(peer) = parse_peer(&peer_id) else {
        let _ = reply.send(Reply::coded(
            ReplyCode::InvalidSettings,
            "peer id must be 32 hexadecimal characters",
        ));
        return;
    };
    let normalized = match address.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(value) => match limina_config::PeerEndpoint::new(
            value,
            limina_config::EndpointSource::Pinned,
            0,
            None,
        ) {
            Ok(endpoint) => Some(endpoint.address),
            Err(_) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    "connection address must be 1..=256 characters without spaces or control characters",
                ));
                return;
            }
        },
    };
    let clearing = normalized.is_none();
    let store = Arc::clone(&runtime.network.peer_store);
    let network_for_store = network.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let mut store = lock_recover(&store);
        if store.get_in(&network_for_store, peer).is_none() {
            return Ok(None);
        }
        store
            .set_pinned_address(&network_for_store, peer, normalized.as_deref())
            .map(Some)
    })
    .await;
    let changed = match outcome {
        Ok(Ok(Some(changed))) => changed,
        Ok(Ok(None)) => {
            let _ = reply.send(Reply::coded(
                ReplyCode::InvalidSettings,
                "peer is not a member of the active network",
            ));
            return;
        }
        Ok(Err(err)) => {
            let _ = reply.send(Reply::coded(ReplyCode::PeerStoreFailed, err.to_string()));
            return;
        }
        Err(err) => {
            tracing::warn!(%err, "peer pin persistence task failed");
            let _ = reply.send(Reply::coded(
                ReplyCode::PeerStoreFailed,
                "peer store update failed",
            ));
            return;
        }
    };
    refresh_network_status_for(runtime);
    if changed && lock_recover(&runtime.network.network_state).active() == Some(network.as_str()) {
        runtime.mesh.reload();
    }
    let status = runtime
        .shared_status
        .lock()
        .ok()
        .map(|status| status.clone());
    let message = if clearing {
        "fixed connection address cleared"
    } else {
        "fixed connection address saved"
    };
    let _ = reply.send(Reply::ok(message, status));
}

fn record_snapshot_rejection(
    runtime: &mut Runtime,
    peer: PeerId,
    epoch: u64,
    code: &str,
    detail: &str,
) {
    tracing::warn!(
        target: "limina_node::runtime",
        peer = %hex(&peer.0),
        epoch,
        code,
        detail,
        "network snapshot rejected"
    );
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.network_sync_error = Some(limina_ipc::NetworkSyncError {
            code: code.to_owned(),
            peer_id: Some(hex(&peer.0)),
            epoch: Some(epoch),
            detail: detail.to_owned(),
            timestamp_ms: unix_ms_now(),
        });
    }
    runtime.shared_status.mark_dirty();
}

fn clear_snapshot_error(runtime: &mut Runtime) {
    let cleared = runtime
        .shared_status
        .lock()
        .ok()
        .is_some_and(|mut status| status.network_sync_error.take().is_some());
    if cleared {
        runtime.shared_status.mark_dirty();
    }
}

fn remote_network_name_wins(current: &str, remote: &str, remote_is_newer: bool) -> bool {
    remote_is_newer || remote > current
}

fn apply_remote_network_name(
    runtime: &mut Runtime,
    network: &str,
    name: &str,
    remote_is_newer: bool,
) -> bool {
    let current = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .store()
        .get(network)
        .map(|record| record.name.clone());
    let Some(current) = current else {
        return false;
    };
    if current == name {
        return false;
    }
    if remote_network_name_wins(&current, name, remote_is_newer) {
        let renamed = runtime
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rename(network, name);
        if renamed.is_err() {
            return false;
        }
    }
    runtime.network.refresh_discovery_announcement();
    refresh_network_status_for(runtime);
    true
}

fn peer_is_active_control(runtime: &Runtime, peer: PeerId) -> bool {
    let now = Runtime::now_ms();
    runtime
        .pending_lease
        .as_ref()
        .is_some_and(|pending| pending.target == peer)
        || runtime
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer && !lease.is_expired(now))
        || runtime
            .leases
            .inbounds()
            .iter()
            .any(|lease| lease.source == peer && !lease.is_expired(now))
}

pub(super) async fn prepare_mesh_reconnect(runtime: &mut Runtime) {
    runtime.release_all_leases(RejectReason::Unreachable).await;
    runtime.network.clear_connected();
    runtime.last_input.clear();
    runtime.network.peer_outputs.clear();
    publish_peer_outputs(&runtime.shared_status, &runtime.network.peer_outputs);
    runtime.edge_state.pending_handoff_source = None;
    runtime.edge_state.handoff.target.reject("mesh reconnect");
    runtime.clear_rejection();
    runtime.edge_state.clear_entry_edge();
}

pub(super) async fn forget_local_member(runtime: &mut Runtime, peer: PeerId) {
    let mut affected = false;
    if runtime
        .leases
        .outbound()
        .is_some_and(|lease| lease.target == peer)
    {
        runtime.stop_outbound().await;
        affected = true;
    }
    if let Some(lease) = runtime.leases.inbound_for(peer) {
        affected = true;
        runtime.leases.clear_inbound_if(peer, lease.epoch);
        super::input::invalidate_input_reorder(runtime, peer);
        runtime
            .edge_state
            .cancel_target_handoff_for_lease(peer, lease.epoch);
        runtime.edge_state.clear_entry_edge_for(peer);
        if runtime.edge_state.last_remote_pointer_source == Some(peer) {
            runtime.edge_state.last_remote_pointer_source = None;
        }
        if runtime.edge_state.warp_source == Some(peer) {
            runtime.edge_state.clear_warp_state();
        }
        if runtime.leases.inbounds().is_empty() {
            suppress::clear(runtime);
            runtime.inbound_held.clear();
            runtime.input_telemetry.sas_armed.clear();
            runtime.input_telemetry.lock_armed.clear();
            runtime.edge_state.clear_entry_edge();
            runtime.shortcut_filter.reset();
            send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
            runtime.focus_state.note_focus_transition();
        } else {
            runtime.release_inbound_source_input(peer).await;
        }
        runtime
            .reject_input(peer, lease.epoch, 0, RejectReason::Unreachable)
            .await;
        runtime.focus_state.sync_projection(&runtime.leases);
    }
    runtime.network.connected.remove(&peer);
    runtime.network.peer_app_versions.remove(&peer);
    runtime.input_telemetry.mesh_rtt.remove(&peer);
    runtime.last_input.remove(&peer);
    runtime.network.peer_outputs.remove(&peer);
    publish_peer_outputs(&runtime.shared_status, &runtime.network.peer_outputs);
    if affected {
        let desired = runtime
            .session_state
            .session
            .capture_desired(runtime.focus_state.focus, runtime.local);
        runtime.apply_capture(desired).await;
    }
}

pub(super) async fn remove_member(
    runtime: &mut Runtime,
    network: String,
    peer_text: String,
    reply: oneshot::Sender<Reply>,
) {
    let Some(target) = parse_peer(&peer_text) else {
        let _ = reply.send(
            Reply::coded(ReplyCode::NetworkSetupFailed, "invalid peer id")
                .with_param("peer", peer_text),
        );
        return;
    };
    if target == runtime.local {
        let _ = reply.send(
            Reply::coded(
                ReplyCode::NetworkSetupFailed,
                "cannot remove this device from its own network",
            )
            .with_param("network", network),
        );
        return;
    }
    let (known_open, active, was_member, already_removed) = {
        let state = lock_recover(&runtime.network.network_state);
        let known_open = state
            .store()
            .get(&network)
            .is_some_and(|record| !record.closed);
        let active = state.active() == Some(network.as_str());
        let in_topology = state
            .topology()
            .is_some_and(|topology| topology.nodes().iter().any(|node| node.peer == target));
        let store = lock_recover(&runtime.network.peer_store);
        let was_member = in_topology || store.contains_in(&network, target);
        (
            known_open,
            active,
            was_member,
            state.removed_members().contains(&target),
        )
    };
    if !known_open || !active {
        let _ = reply.send(
            Reply::coded(
                ReplyCode::NetworkNotActive,
                "requested network is unknown, closed, or not active",
            )
            .with_param("network", network),
        );
        return;
    }
    if !was_member {
        if already_removed {
            let _ = reply.send(Reply::ok(
                format!("member {} already removed", hex(&target.0)),
                None,
            ));
        } else {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkSetupFailed,
                    "peer is not a member of this network",
                )
                .with_param("peer", peer_text),
            );
        }
        return;
    }
    #[derive(Clone, Copy)]
    enum RemoveMemberOutcome {
        NotActive,
        Removed,
    }
    let persistence = persist_state_and_store(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        {
            let network = network.clone();
            move |state, store| {
                if state.active() != Some(network.as_str()) {
                    return Ok(RemoveMemberOutcome::NotActive);
                }
                let removed = state
                    .remove_member(target)
                    .map_err(|err| (Some("membership"), format!("member removal failed: {err}")))?;
                if let Some(topology) = removed.as_ref() {
                    crate::alignment_store::persist_alignments_for(
                        store.path(),
                        &network,
                        topology,
                    )
                    .map_err(|err| {
                        (
                            Some("membership"),
                            format!("member removal alignment persistence failed: {err}"),
                        )
                    })?;
                }
                if let Err(err) = store.remove_in(&network, target) {
                    return Err((Some("peer-store"), format!("member removal failed: {err}")));
                }
                Ok(RemoveMemberOutcome::Removed)
            }
        },
    )
    .await;
    match persistence {
        Ok(RemoveMemberOutcome::Removed) => {}
        Ok(RemoveMemberOutcome::NotActive) => {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkNotActive,
                    "requested network is not active",
                )
                .with_param("network", network),
            );
            return;
        }
        Err((code, err)) => {
            let code = if code == Some("peer-store") {
                ReplyCode::PeerStoreFailed
            } else {
                ReplyCode::NetworkSetupFailed
            };
            let _ = reply.send(Reply::coded(code, err));
            return;
        }
    }
    forget_local_member(runtime, target).await;
    if let Some(snapshot) = build_snapshot(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        runtime.local,
        &runtime.network.name,
        runtime.network.identity.tls().cert_der(),
        runtime.network.pairing.session_port,
    ) {
        runtime.mesh.broadcast(snapshot).await;
    }
    // Reload refreshes the dynamic trust table and gracefully drains/closes
    // the removed member with CLOSE_UNTRUSTED_OR_REMOVED (0x02), flushing the
    // snapshot above first. The explicit disconnect is a fallback.
    refresh_network_status_for(runtime);
    sync_layout_from_topology(&runtime.network, &runtime.shared_status);
    super::calibration::refresh_after_connectivity(runtime).await;
    runtime.mesh.reload();
    runtime.mesh.disconnect(target);
    let _ = reply.send(Reply::ok(
        format!("member {} removed from network {}", hex(&target.0), network),
        None,
    ));
}

async fn on_removed_from_network(runtime: &mut Runtime, by: PeerId, network: String) {
    let active = lock_recover(&runtime.network.network_state)
        .active()
        .map(ToOwned::to_owned);
    if active.as_deref() != Some(network.as_str()) {
        return;
    }
    tracing::warn!(target: "limina_node::runtime", peer=%hex(&by.0), %network, "local member removed from network");
    let persisted = persist_state_and_store(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        {
            let network = network.clone();
            move |state, store| {
                state
                    .leave_network(&network)
                    .map_err(|err| persist_failure(format!("leave network failed: {err}")))?;
                store
                    .remove_network(&network)
                    .map_err(|err| persist_failure(format!("peer store removal failed: {err}")))?;
                Ok(())
            }
        },
    )
    .await;
    if let Err((_, err)) = persisted {
        tracing::warn!(
            target: "limina_node::runtime",
            peer=%hex(&by.0),
            %network,
            %err,
            "removed-from-network persistence failed; keeping session state"
        );
        return;
    }
    runtime.network.clear_discovery_announcement_network();
    runtime.network.pairing.cancel_for_network(&network).await;
    runtime.session_state.local_capture = false;
    runtime.release_all_leases(RejectReason::Unreachable).await;
    runtime.clear_rejection();
    runtime.network.network_presence = NetworkPresence::Left;
    runtime.network.away_network = None;
    runtime.session_state.session.capture_intent = CaptureIntent::Off;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.enabled = false;
        status.pairing_error = Some(format!("removed from network by {}", hex(&by.0)));
    }
    runtime.shortcut_filter.reset();
    send_helper(&runtime.helper, HelperCommand::ReleaseAll).await;
    release_local_immediate(&runtime.helper).await;
    runtime.session_state.local_capture = false;
    runtime.focus_state.focus = runtime.local;
    runtime.edge_state.clear_entry_edge();
    runtime.focus_state.generation = takeover_generation(runtime.focus_state.generation);
    set_focus(
        &runtime.shared_status,
        runtime.local,
        runtime.focus_state.generation,
        runtime.local,
        &runtime.focus_state.focus_generation_path,
    );
    runtime.network.clear_connected();
    runtime.last_input.clear();
    runtime.network.peer_outputs.clear();
    publish_peer_outputs(&runtime.shared_status, &runtime.network.peer_outputs);
    runtime.mesh.set_network("__inactive__");
    runtime.mesh.reconnect();
    runtime.network.refresh_discovery_announcement();
    refresh_network_status_for(runtime);
    runtime.refresh_runtime_status();
}

impl Runtime {
    pub(super) async fn on_network_rename(
        &mut self,
        id: String,
        name: String,
        reply: oneshot::Sender<Reply>,
    ) {
        let previous_name = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .store()
            .get(&id)
            .map(|record| record.name.clone());
        let renamed = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rename(&id, &name);
        match renamed {
            Ok(name) => {
                let active = {
                    let mut state = self
                        .network
                        .network_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let active = state.active() == Some(id.as_str());
                    if active && previous_name.as_deref() != Some(name.as_str()) {
                        let next = state.membership_epoch().saturating_add(1);
                        let _ = state.raise_membership_epoch(next);
                    }
                    active
                };
                if active
                    && let Some(snapshot) = build_snapshot(
                        &self.network.network_state,
                        &self.network.peer_store,
                        self.local,
                        &self.network.name,
                        self.network.identity.tls().cert_der(),
                        self.network.pairing.session_port,
                    )
                {
                    self.mesh.broadcast(snapshot).await;
                }
                self.network.refresh_discovery_announcement();
                refresh_network_status_for(self);
                let _ = reply.send(Reply::ok(format!("network {id} renamed to {name}"), None));
            }
            Err(err) => {
                let message = err.to_string();
                let code = if message.starts_with("network name must be") {
                    ReplyCode::InvalidSettings
                } else if message == "unknown network" || message == "network is closed" {
                    ReplyCode::NetworkNotActive
                } else {
                    ReplyCode::NetworkSetupFailed
                };
                let _ = reply.send(Reply::coded(code, message).with_param("network", id));
            }
        }
    }

    pub(super) async fn on_network_create(
        &mut self,
        requested_name: Option<String>,
        reply: oneshot::Sender<Reply>,
    ) {
        let requested_name = requested_name.unwrap_or_else(|| {
            format!(
                "Network {}",
                self.network
                    .network_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .store()
                    .iter()
                    .count()
                    + 1
            )
        });
        let created = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .create(&requested_name);
        match created {
            Ok((id, active)) => {
                if active {
                    self.network.network_presence = NetworkPresence::Active;
                    self.session_state.session.capture_intent = CaptureIntent::Off;
                    prepare_mesh_reconnect(self).await;
                    self.mesh.set_network(id.clone());
                    self.mesh.reconnect();
                }
                self.network.refresh_discovery_announcement();
                refresh_network_status_for(self);
                sync_layout_from_topology(&self.network, &self.shared_status);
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
        let is_member = lock_recover(&self.network.peer_store).contains_in(&network, sender);
        if !is_member {
            return;
        }
        let (known, active, current_epoch, closed) = {
            let state = lock_recover(&self.network.network_state);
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
            let closed =
                persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                    let network = network.clone();
                    move |state, store| {
                        let closed = state
                            .close_network(&network, tombstone_epoch)
                            .map_err(|err| persist_failure(format!("close failed: {err}")))?;
                        if closed {
                            store.remove_network(&network).map_err(|err| {
                                persist_failure(format!("peer store removal failed: {err}"))
                            })?;
                        }
                        Ok(closed)
                    }
                })
                .await;
            let closed = match closed {
                Ok(closed) => closed,
                Err((_, err)) => {
                    tracing::warn!(
                        target: "limina_node::runtime",
                        peer=%hex(&peer.0),
                        %network,
                        %err,
                        "remote network close could not be persisted"
                    );
                    return;
                }
            };
            if !closed {
                return;
            }
            self.network.pairing.cancel_for_network(&network).await;
            if self.network.away_network.as_deref() == Some(network.as_str()) {
                self.network.away_network = None;
            }
            // Relay the tombstone over the active network so members that were
            // already connected to us but not to the closer also converge.
            self.mesh
                .broadcast(MeshMessage::NetworkClosed {
                    network: network.clone(),
                    epoch: AUTHORITATIVE_TOMBSTONE_EPOCH,
                    by: hex(&self.local.0),
                })
                .await;
            self.network.refresh_discovery_announcement();
            refresh_network_status_for(self);
            return;
        }
        let tombstone_epoch = epoch.max(current_epoch.saturating_add(1));
        let persisted =
            persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                let network = network.clone();
                move |state, store| {
                    state
                        .close_remote(&network, tombstone_epoch)
                        .map_err(|err| persist_failure(format!("close failed: {err}")))?;
                    store.remove_network(&network).map_err(|err| {
                        persist_failure(format!("peer store removal failed: {err}"))
                    })?;
                    Ok(())
                }
            })
            .await;
        if let Err((_, err)) = persisted {
            tracing::warn!(
                target: "limina_node::runtime",
                peer=%hex(&peer.0),
                %network,
                %err,
                "remote network close could not be persisted"
            );
            return;
        }
        self.network.clear_discovery_announcement_network();
        self.network.pairing.cancel_for_network(&network).await;
        self.session_state.local_capture = false;
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.network.network_presence = NetworkPresence::Closed;
        self.network.away_network = None;
        self.session_state.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
            status.pairing_error = Some(format!("network closed by {}", hex(&sender.0)));
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.session_state.local_capture = false;
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.focus_state.generation = takeover_generation(self.focus_state.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        // Relay the durable tombstone to every connected member before the
        // mesh tears down this network. Recipients that already applied it
        // ignore duplicates.
        self.mesh
            .broadcast(MeshMessage::NetworkClosed {
                network: network.clone(),
                epoch: AUTHORITATIVE_TOMBSTONE_EPOCH,
                by: hex(&self.local.0),
            })
            .await;
        self.network.clear_connected();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        self.refresh_runtime_status();
    }

    pub(super) async fn on_topology_message(
        &mut self,
        peer: PeerId,
        network: String,
        topology: TopologyAnnounce,
    ) {
        let active = lock_recover(&self.network.network_state)
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        let allowed: std::collections::HashSet<PeerId> = {
            let store = lock_recover(&self.network.peer_store);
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
            || allowed
                .iter()
                .any(|peer| !topology.nodes.iter().any(|node| node.peer == *peer))
        {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "ignoring topology that disagrees with known membership; awaiting snapshot");
            return;
        }
        let topology_revision = topology.revision;
        let topology_for_store = topology.clone();
        let network_for_persist = network.clone();
        let local_presence = if self.network.network_presence == NetworkPresence::Away {
            NodePresence::Away
        } else {
            NodePresence::Active
        };
        let applied = persist_state_and_store(
            &self.network.network_state,
            &self.network.peer_store,
            move |state, store| {
                let applied = state
                    .apply_topology(topology)
                    .map_err(|err| persist_failure(format!("topology failed: {err}")))?;
                if applied {
                    let _ = state.set_local_presence(local_presence);
                    crate::alignment_store::persist_alignments_for(
                        store.path(),
                        &network_for_persist,
                        &topology_for_store,
                    )
                    .map_err(|err| {
                        persist_failure(format!(
                            "topology alignments could not be persisted: {err}"
                        ))
                    })?;
                }
                Ok(applied)
            },
        )
        .await;
        let applied = match applied {
            Ok(applied) => applied,
            Err((_, err)) => {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network,
                    %err,
                    "topology could not be persisted"
                );
                return;
            }
        };
        if applied {
            self.note_topology_revision(topology_revision);
            refresh_network_status_for(self);
            sync_layout_from_topology(&self.network, &self.shared_status);
            super::calibration::refresh_after_connectivity(self).await;
        }
    }

    pub(super) async fn on_network_leave(
        &mut self,
        network: String,
        reply: oneshot::Sender<Reply>,
    ) {
        let (known, active) = {
            let state = lock_recover(&self.network.network_state);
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
            let persisted =
                persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                    let network = network.clone();
                    move |state, store| {
                        state.leave_network(&network).map_err(|err| {
                            persist_failure(format!("leave network failed: {err}"))
                        })?;
                        store.remove_network(&network).map_err(|err| {
                            persist_failure(format!("peer store removal failed: {err}"))
                        })?;
                        Ok(())
                    }
                })
                .await;
            if let Err((_, err)) = persisted {
                let _ = reply.send(
                    Reply::coded(ReplyCode::PeerStoreFailed, err).with_param("network", network),
                );
                return;
            }
            if self.network.away_network.as_deref() == Some(network.as_str()) {
                self.network.away_network = None;
            }
            self.network.refresh_discovery_announcement();
            refresh_network_status_for(self);
            let _ = reply.send(Reply::ok(format!("left network {network}"), None));
            return;
        }
        let epoch = lock_recover(&self.network.network_state)
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        // Retire the durable active entry and its peer pins before waiting on
        // helpers so a concurrent pairing join cannot recreate the network we
        // are leaving.
        let persisted =
            persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                let network = network.clone();
                move |state, store| {
                    state
                        .leave_active()
                        .map_err(|err| persist_failure(format!("leave network failed: {err}")))?;
                    store.remove_network(&network).map_err(|err| {
                        persist_failure(format!("peer store removal failed: {err}"))
                    })?;
                    Ok(())
                }
            })
            .await;
        if let Err((_, err)) = persisted {
            let _ = reply
                .send(Reply::coded(ReplyCode::PeerStoreFailed, err).with_param("network", network));
            return;
        }
        self.network.clear_discovery_announcement_network();
        self.network.pairing.cancel_for_network(&network).await;
        self.session_state.local_capture = false;
        self.release_all_leases(RejectReason::Unreachable).await;
        // Queued reliable control frames drain ahead of SetNetwork teardown;
        // no fixed sleep is needed for the leave notice to reach live peers.
        self.mesh
            .broadcast(MeshMessage::NetworkMemberLeft {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
            })
            .await;
        self.network.network_presence = NetworkPresence::Left;
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.clear_leases_and_reject_inbounds(RejectReason::Unreachable)
            .await;
        self.edge_state.pending_handoff_source = None;
        self.edge_state
            .handoff
            .target
            .reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.session_state.local_capture = false;
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.focus_state.generation = takeover_generation(self.focus_state.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        self.network.clear_connected();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok(format!("left network {network}"), None));
    }

    pub(super) async fn on_reconnect(&mut self, reply: oneshot::Sender<Reply>) {
        suppress::clear(self);
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.network.clear_connected();
        self.last_input.clear();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.mesh.reconnect();
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
        super::calibration::refresh_after_connectivity(self).await;
        let _ = reply.send(Reply::ok("mesh reconnect requested", None));
    }

    pub(super) async fn on_disconnected(&mut self, peer: PeerId, network: String) {
        let active = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        if self.calibration.session_opened_by() == Some(peer)
            && self.calibration.session_network() == Some(network.as_str())
        {
            self.clear_calibration_drafts().await;
        }
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer)
            || self
                .leases
                .outbound()
                .is_some_and(|lease| lease.target == peer)
        {
            suppress::clear(self);
        }
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), "mesh disconnected");
        self.clipboard.on_peer_disconnected(peer).await;
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer)
        {
            self.cancel_pending_lease("target disconnected").await;
        }
        if self
            .edge_state
            .handoff
            .pending
            .is_some_and(|handoff| handoff.next == peer)
        {
            self.abort_handoff("handoff candidate disconnected", true)
                .await;
        }
        if self
            .edge_state
            .handoff
            .pending
            .is_some_and(|handoff| handoff.from == peer)
        {
            self.abort_handoff("target disconnected", false).await;
        }
        if self
            .edge_state
            .handoff
            .target
            .pending()
            .is_some_and(|handoff| handoff.next == peer)
        {
            self.edge_state
                .handoff
                .target
                .reject("handoff candidate disconnected");
        }
        self.network.connected.remove(&peer);
        self.network.peer_app_versions.remove(&peer);
        self.input_telemetry.mesh_rtt.remove(&peer);
        if self.network.peer_outputs.remove(&peer).is_some() {
            publish_peer_outputs(&self.shared_status, &self.network.peer_outputs);
        }
        let unreachable = {
            let mut state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        }
        sync_layout_from_topology(&self.network, &self.shared_status);
        super::calibration::refresh_after_connectivity(self).await;
        let lost_outbound = self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer);
        if lost_outbound {
            if let Some(reason) = self
                .focus_state
                .focus_watchdog
                .note_disconnected(Instant::now())
            {
                self.focus_state.note_watchdog_action(reason);
            }
            tracing::warn!(target: "limina_node::runtime",
                target = %hex(&peer.0),
                "outbound target disconnected; returning local input"
            );
            self.stop_outbound().await;
        }
        if let Some(lease) = self.leases.inbound_for(peer) {
            self.leases.clear_inbound_if(peer, lease.epoch);
            super::input::invalidate_input_reorder(self, peer);
            self.edge_state
                .cancel_target_handoff_for_lease(peer, lease.epoch);
            self.edge_state.clear_entry_edge_for(peer);
            if self.edge_state.last_remote_pointer_source == Some(peer) {
                self.edge_state.last_remote_pointer_source = None;
            }
            if self.leases.inbounds().is_empty() {
                suppress::clear(self);
                self.edge_state.clear_warp_state();
                self.inbound_held.clear();
                self.input_telemetry.sas_armed.clear();
                self.input_telemetry.lock_armed.clear();
                self.edge_state.clear_entry_edge();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.focus_state.note_focus_transition();
            } else {
                if self.edge_state.warp_source == Some(peer) {
                    self.edge_state.clear_warp_state();
                }
                self.release_inbound_source_input(peer).await;
            }
            self.focus_state.sync_projection(&self.leases);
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
        if self.edge_state.warp_source == Some(peer) {
            self.edge_state.clear_warp_state();
        }
        self.edge_state
            .early_pointer
            .retain(|(_, source, _, _)| *source != peer);
        refresh_network_status_for(self);
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.refresh_runtime_status();
    }

    /// Make `id` the active network without touching the stored membership of
    /// the previous network. Presence for the old network is broadcast while
    /// the mesh is still attached to it; the mesh switch happens afterwards.
    async fn switch_active_network(&mut self, id: &str) -> Result<(), String> {
        let active_before = lock_recover(&self.network.network_state)
            .active()
            .map(ToOwned::to_owned);
        let already_active = active_before.as_deref() == Some(id);
        if already_active
            && self.network.network_presence == NetworkPresence::Active
            && self.mesh.network() == id
        {
            return Ok(());
        }
        self.clear_calibration_drafts().await;
        let previous = if already_active {
            // Pairing may have written the target network as active before
            // this runtime event. Still park the mesh network it replaced.
            let mesh_network = self.mesh.network();
            (mesh_network != "__inactive__" && mesh_network != id).then_some(mesh_network)
        } else {
            active_before
        };
        let id_for_persist = id.to_owned();
        persist_state(&self.network.network_state, move |state| {
            state
                .activate(&id_for_persist)
                .map_err(|err| persist_failure(err.to_string()))?;
            state
                .set_local_presence(NodePresence::Active)
                .map_err(|err| persist_failure(err.to_string()))?;
            Ok(())
        })
        .await
        .map_err(|(_, err)| err)?;
        self.network.refresh_discovery_announcement();
        self.session_state.local_capture = false;
        self.release_all_leases(RejectReason::Unreachable).await;
        if let Some(previous) = previous.filter(|previous| previous != id) {
            let epoch = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            // This reliable control frame is queued before the SetNetwork
            // command and the session stop path drains writer queues, so no
            // timer-based flush is needed before the mesh switch.
            self.network.away_network = Some(previous);
        } else if self.network.away_network.as_deref() == Some(id) {
            self.network.away_network = None;
        }

        self.network.network_presence = NetworkPresence::Active;
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.clear_leases_and_reject_inbounds(RejectReason::Unreachable)
            .await;
        self.edge_state.pending_handoff_source = None;
        self.edge_state
            .handoff
            .target
            .reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.session_state.local_capture = false;
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.focus_state.generation = takeover_generation(self.focus_state.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        self.refresh_runtime_status();
        self.network.clear_connected();
        self.last_input.clear();
        self.network.peer_outputs.clear();
        publish_peer_outputs(&self.shared_status, &self.network.peer_outputs);
        self.mesh.set_network(id.to_owned());
        self.mesh.reconnect();
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
        Ok(())
    }

    pub(super) async fn on_network_activate(&mut self, id: String, reply: oneshot::Sender<Reply>) {
        let previous = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        let already_active = previous.as_deref() == Some(id.as_str());
        if already_active
            && self.network.network_presence == NetworkPresence::Active
            && self.mesh.network() == id
        {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        if previous.as_deref() != Some(id.as_str()) {
            // A pending invitation belongs to the old active network. Cancel
            // it before switching so a late pairing completion cannot mutate
            // the newly active PeerStore/Topology out from under the switch.
            self.network.pairing.cancel().await;
        }
        if let Err(err) = self.switch_active_network(&id).await {
            let _ = reply
                .send(Reply::coded(ReplyCode::NetworkSetupFailed, err).with_param("network", id));
            return;
        }
        let _ = reply.send(Reply::ok(format!("network {id} activated"), None));
    }

    pub(super) async fn on_mesh_event(&mut self, event: MeshEvent) {
        let peer_generation = match &event {
            MeshEvent::Connected {
                peer, generation, ..
            }
            | MeshEvent::Disconnected {
                peer, generation, ..
            }
            | MeshEvent::AddressChanged {
                peer, generation, ..
            }
            | MeshEvent::Message {
                peer, generation, ..
            }
            | MeshEvent::Pointer {
                peer, generation, ..
            }
            | MeshEvent::InputTail {
                peer, generation, ..
            }
            | MeshEvent::IncomingBulk {
                peer, generation, ..
            }
            | MeshEvent::Rtt {
                peer, generation, ..
            } => Some((*peer, *generation)),
            MeshEvent::HandshakeFailed { .. } => None,
        };
        if let Some((peer, event_generation)) = peer_generation {
            let known = self
                .input_telemetry
                .peer_generations
                .get(&peer)
                .copied()
                .unwrap_or(0);
            if event_generation < known {
                return;
            }
            if matches!(event, MeshEvent::Connected { .. }) && event_generation > known {
                self.input_telemetry
                    .peer_generations
                    .insert(peer, event_generation);
            }
        }
        match event {
            MeshEvent::Connected {
                peer,
                name: peer_name,
                network,
                address,
                session_port,
                incoming,
                app_version,
                generation: _,
            } => {
                if let Some(version) = app_version.filter(|version| !version.is_empty()) {
                    self.network.peer_app_versions.insert(peer, version);
                } else {
                    self.network.peer_app_versions.remove(&peer);
                }
                self.on_connected(peer, peer_name, network, address, session_port, incoming)
                    .await
            }
            MeshEvent::Disconnected {
                peer,
                network,
                generation: _,
            } => self.on_disconnected(peer, network).await,
            MeshEvent::AddressChanged {
                peer,
                network,
                address,
                generation: _,
            } => {
                if self.network.connected.contains(&peer) {
                    let stored_port = lock_recover(&self.network.peer_store)
                        .get_in(&network, peer)
                        .map(|record| record.session_port)
                        .unwrap_or(0);
                    let port = if stored_port != 0 {
                        stored_port
                    } else {
                        address.port()
                    };
                    let updated = std::net::SocketAddr::new(address.ip(), port).to_string();
                    let last_rtt_ms = self
                        .input_telemetry
                        .mesh_rtt
                        .get(&peer)
                        .map(|(srtt, _)| *srtt);
                    match persist_peer_endpoint(
                        &self.network.peer_store,
                        network.clone(),
                        peer,
                        None,
                        0,
                        Some(updated),
                        last_rtt_ms,
                    )
                    .await
                    {
                        Ok(Some(true)) => refresh_network_status_for(self),
                        Ok(_) => {}
                        Err(err) => tracing::warn!(
                            target: "limina_node::runtime",
                            peer=%hex(&peer.0),
                            %network,
                            %err,
                            "migrated peer address could not be persisted"
                        ),
                    }
                }
            }
            MeshEvent::Pointer {
                peer,
                network,
                epoch,
                seq,
                events,
                generation: _,
            } => self.on_pointer(peer, &network, epoch, seq, events).await,
            MeshEvent::InputTail {
                peer,
                network,
                epoch,
                entries,
                generation: _,
            } => {
                super::input::on_input_tail(self, peer, &network, epoch, &entries).await;
            }
            MeshEvent::Message {
                peer,
                network,
                message,
                generation: _,
            } => self.on_mesh_message(peer, network, message).await,
            MeshEvent::IncomingBulk {
                peer,
                network,
                lane,
                offer_id,
                meta,
                stream,
                generation: _,
            } => {
                let active = self
                    .network
                    .network_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active()
                    .map(ToOwned::to_owned);
                if active.as_deref() != Some(network.as_str())
                    || !self.network.connected.contains(&peer)
                {
                    tokio::spawn(async move {
                        stream.abort(limina_mesh::CLOSE_GATE_CLOSED).await;
                    });
                    return;
                }
                let clipboard_enabled = self.clipboard.enabled;
                let gate = self.clipboard.gate_receiver();
                let bulk = self.clipboard.bulk.clone();
                tokio::spawn(async move {
                    crate::bulk::handle_incoming(
                        crate::bulk::IncomingBulk {
                            peer_id: peer,
                            lane,
                            offer_id,
                            meta,
                            stream,
                        },
                        clipboard_enabled,
                        gate,
                        &bulk,
                    )
                    .await;
                });
            }
            MeshEvent::Rtt {
                peer,
                generation: _,
                srtt_ms,
                rttvar_ms,
                loss_hint,
                ..
            } => {
                if self
                    .input_telemetry
                    .update_mesh_rtt(peer, srtt_ms, rttvar_ms)
                {
                    self.shared_status.mark_dirty();
                }
                self.input_telemetry
                    .rtt
                    .entry(peer)
                    .or_default()
                    .observe_estimate(srtt_ms, rttvar_ms);
                self.input_telemetry.mesh_loss.insert(
                    peer,
                    if loss_hint.is_finite() {
                        loss_hint.clamp(0.0, 1.0)
                    } else {
                        0.0
                    },
                );
            }
            MeshEvent::HandshakeFailed {
                peer,
                network,
                error,
            } => {
                let active = self
                    .network
                    .network_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active()
                    .map(ToOwned::to_owned);
                if active.as_deref().is_some_and(|active| active != network) {
                    tracing::debug!(?peer, %network, "ignoring stale mesh handshake failure");
                    return;
                }
                if error.code == PeerErrorCode::TlsHandshake && error.peer_id.is_some() {
                    tracing::debug!(
                        ?peer,
                        %network,
                        code = ?error.code,
                        "mesh handshake timed out for unreachable peer"
                    );
                    return;
                }
                tracing::warn!(
                    ?peer,
                    %network,
                    code = ?error.code,
                    peer_version = ?error.peer_version,
                    local_version = %error.local_version,
                    "mesh handshake failed"
                );
                if let Ok(mut status) = self.shared_status.lock() {
                    status.last_peer_error = Some(error);
                }
                self.shared_status.mark_dirty();
            }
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
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            if let Some(lease) = self.leases.inbound_for(target) {
                self.leases.clear_inbound_if(target, lease.epoch);
                super::input::invalidate_input_reorder(self, target);
                self.edge_state
                    .cancel_target_handoff_for_lease(target, lease.epoch);
                self.edge_state.clear_entry_edge_for(target);
                if self.edge_state.last_remote_pointer_source == Some(target) {
                    self.edge_state.last_remote_pointer_source = None;
                }
                if self.leases.inbounds().is_empty() {
                    suppress::clear(self);
                    self.inbound_held.clear();
                    self.input_telemetry.sas_armed.clear();
                    self.input_telemetry.lock_armed.clear();
                    self.edge_state.clear_entry_edge();
                    self.shortcut_filter.reset();
                    send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                    self.focus_state.note_focus_transition();
                } else {
                    self.release_inbound_source_input(target).await;
                }
                self.focus_state.sync_projection(&self.leases);
            }
        }
        let changed = {
            let mut state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            sync_layout_from_topology(&self.network, &self.shared_status);
            refresh_network_status_for(self);
            super::calibration::refresh_after_connectivity(self).await;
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
                "device name must be 1..=128 visible characters without control characters",
            ));
            return;
        };
        let previous_settings = self.settings.clone();
        let mut settings = self.settings.clone();
        settings.device_name = Some(name.clone());
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("device name not persisted: {err}"),
            ));
            return;
        }
        let persisted = persist_state(&self.network.network_state, {
            let name = name.clone();
            move |state| {
                state.set_local_name_locked(&name).map_err(|err| {
                    (
                        None,
                        format!("device name not persisted in network topology: {err}"),
                    )
                })
            }
        })
        .await;
        if let Err((_, err)) = persisted {
            // The settings file was written first; restore it so a network
            // topology failure cannot leave a half-applied device name.
            let _ = previous_settings.save(&self.settings_path);
            let _ = reply.send(Reply::coded(ReplyCode::SettingsRejected, err));
            return;
        }
        self.settings = settings;
        self.network.name = name.clone();
        self.network.pairing.set_local_name(&name);
        self.mesh.set_name(&name);
        prepare_mesh_reconnect(self).await;
        self.mesh.reconnect();
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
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
            let state = lock_recover(&self.network.network_state);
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
            let closed =
                persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                    let network = network.clone();
                    move |state, store| {
                        let closed = state
                            .close_network(&network, epoch)
                            .map_err(|err| persist_failure(format!("close failed: {err}")))?;
                        if closed {
                            store.remove_network(&network).map_err(|err| {
                                persist_failure(format!("peer store removal failed: {err}"))
                            })?;
                        }
                        Ok(closed)
                    }
                })
                .await;
            let closed = match closed {
                Ok(closed) => closed,
                Err((_, err)) => {
                    let _ = reply.send(
                        Reply::coded(ReplyCode::PeerStoreFailed, err)
                            .with_param("network", network),
                    );
                    return;
                }
            };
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
            self.network.pairing.cancel_for_network(&network).await;
            self.mesh
                .broadcast(MeshMessage::NetworkClosed {
                    network: network.clone(),
                    epoch: AUTHORITATIVE_TOMBSTONE_EPOCH,
                    by: hex(&self.local.0),
                })
                .await;
            if self.network.away_network.as_deref() == Some(network.as_str()) {
                self.network.away_network = None;
            }
            self.network.refresh_discovery_announcement();
            refresh_network_status_for(self);
            let _ = reply.send(Reply::ok(format!("network {network} closed"), None));
            return;
        }
        // Persist the tombstone and remove peer pins before awaiting helper
        // teardown so a concurrent pairing join cannot enter the closing
        // network or observe a torn membership.
        let persisted =
            persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                let network = network.clone();
                move |state, store| {
                    state
                        .close_active(epoch)
                        .map_err(|err| persist_failure(format!("close failed: {err}")))?;
                    store.remove_network(&network).map_err(|err| {
                        persist_failure(format!("peer store removal failed: {err}"))
                    })?;
                    Ok(())
                }
            })
            .await;
        if let Err((_, err)) = persisted {
            let _ = reply
                .send(Reply::coded(ReplyCode::PeerStoreFailed, err).with_param("network", network));
            return;
        }
        suppress::clear(self);
        self.network.clear_discovery_announcement_network();
        self.network.pairing.cancel_for_network(&network).await;
        self.session_state.local_capture = false;
        self.release_all_leases(RejectReason::Unreachable).await;
        // Reliable control frames queue ahead of SetNetwork on the mesh
        // command channel and SetNetwork drains the session writer, so no
        // timer-based flush is needed here.
        self.mesh
            .broadcast(MeshMessage::NetworkClosed {
                network: network.clone(),
                epoch: AUTHORITATIVE_TOMBSTONE_EPOCH,
                by: hex(&self.local.0),
            })
            .await;
        self.network.network_presence = NetworkPresence::Closed;
        self.network.away_network = None;
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.clear_leases_and_reject_inbounds(RejectReason::Unreachable)
            .await;
        self.edge_state.pending_handoff_source = None;
        self.edge_state
            .handoff
            .target
            .reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.session_state.local_capture = false;
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.focus_state.generation = takeover_generation(self.focus_state.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        self.network.clear_connected();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok(format!("network {network} closed"), None));
    }

    pub(super) async fn persist_alignments(
        &self,
        network: &str,
        topology: &TopologyAnnounce,
    ) -> Result<(), String> {
        let store = Arc::clone(&self.network.peer_store);
        let network = network.to_owned();
        let topology = topology.clone();
        match tokio::task::spawn_blocking(move || {
            let path = lock_recover(&store).path().to_path_buf();
            crate::alignment_store::persist_alignments_for(&path, &network, &topology)
        })
        .await
        {
            Ok(result) => result,
            Err(err) => Err(format!("alignment persistence task failed: {err}")),
        }
    }

    pub(super) async fn on_set_topology(
        &mut self,
        topology: TopologyAnnounce,
        expected_network_id: String,
        expected_revision: u64,
        reply: oneshot::Sender<Reply>,
    ) {
        let (active, active_revision) = {
            let state = lock_recover(&self.network.network_state);
            (
                state.active().map(ToOwned::to_owned),
                state.topology().map(|graph| graph.revision()).unwrap_or(0),
            )
        };
        let Some(network) = active else {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::TopologyRejected,
                    "stale topology: active network changed since it was read",
                )
                .with_param("network", expected_network_id),
            );
            return;
        };
        if expected_network_id != network {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::TopologyRejected,
                    "stale topology: active network changed since it was read",
                )
                .with_param("network", expected_network_id),
            );
            return;
        }
        if active_revision != expected_revision {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::TopologyRejected,
                    "stale topology revision: topology changed since it was read",
                )
                .with_param("network", network.as_str()),
            );
            return;
        }
        let allowed: std::collections::HashSet<PeerId> = {
            let store = lock_recover(&self.network.peer_store);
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
            node.presence = if self.network.network_presence == NetworkPresence::Away {
                NodePresence::Away
            } else {
                NodePresence::Active
            };
        }
        #[derive(Clone, Copy)]
        enum TopologyOutcome {
            StaleActive,
            StaleRevision,
            MembersMismatch,
        }
        let stored =
            persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                let expected_network_id = expected_network_id.clone();
                let network = network.clone();
                let nodes = nodes.clone();
                let local = self.local;
                move |state, store| {
                    if state.active() != Some(expected_network_id.as_str()) {
                        return Ok(Err(TopologyOutcome::StaleActive));
                    }
                    let current_revision =
                        state.topology().map(|graph| graph.revision()).unwrap_or(0);
                    if current_revision != expected_revision {
                        return Ok(Err(TopologyOutcome::StaleRevision));
                    }
                    let allowed_now: std::collections::HashSet<PeerId> = std::iter::once(local)
                        .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                        .collect();
                    if nodes != allowed_now {
                        return Ok(Err(TopologyOutcome::MembersMismatch));
                    }
                    if topology.revision <= current_revision {
                        topology.revision = current_revision.saturating_add(1);
                    }
                    state
                        .replace_topology(topology.clone())
                        .map_err(|err| persist_failure(format!("topology failed: {err}")))?;
                    crate::alignment_store::persist_alignments_for(
                        store.path(),
                        &network,
                        &topology,
                    )
                    .map_err(|err| {
                        persist_failure(format!(
                            "topology alignments could not be persisted: {err}"
                        ))
                    })?;
                    Ok(Ok(topology))
                }
            })
            .await;
        let topology = match stored {
            Ok(Ok(topology)) => topology,
            Ok(Err(TopologyOutcome::StaleActive)) => {
                let _ = reply.send(
                    Reply::coded(
                        ReplyCode::TopologyRejected,
                        "stale topology: active network changed since it was read",
                    )
                    .with_param("network", expected_network_id.as_str()),
                );
                return;
            }
            Ok(Err(TopologyOutcome::StaleRevision)) => {
                let _ = reply.send(
                    Reply::coded(
                        ReplyCode::TopologyRejected,
                        "stale topology revision: topology changed since it was read",
                    )
                    .with_param("network", network.as_str()),
                );
                return;
            }
            Ok(Err(TopologyOutcome::MembersMismatch)) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::TopologyMembersMismatch,
                    "topology must include exactly the active network members",
                ));
                return;
            }
            Err((_, err)) => {
                let _ = reply.send(
                    Reply::coded(ReplyCode::TopologyRejected, err).with_param("network", network),
                );
                return;
            }
        };
        self.mesh
            .broadcast(MeshMessage::Topology {
                network: network.clone(),
                topology,
            })
            .await;
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
        super::calibration::refresh_after_connectivity(self).await;
        let _ = reply.send(Reply::ok("topology updated", None));
    }
}

struct ValidatedSnapshot {
    local_topology: Option<TopologyAnnounce>,
    local_topology_raw: Option<TopologyAnnounce>,
    incoming_topology: Option<TopologyAnnounce>,
    incoming_records: std::collections::HashMap<PeerId, PeerRecord>,
    incoming_members: std::collections::HashSet<PeerId>,
    removed_members: std::collections::HashSet<PeerId>,
    advertise_tombstones: bool,
    same_epoch_conflict: bool,
}

/// Validate a snapshot end to end before any durable or runtime state changes.
/// Rejections are recorded on the runtime; `None` means the caller must stop.
#[allow(clippy::too_many_arguments)]
async fn validate_snapshot(
    runtime: &mut Runtime,
    peer: PeerId,
    network: &str,
    epoch: u64,
    current_epoch: u64,
    members: Vec<MemberInfo>,
    topology: Option<TopologyAnnounce>,
    all_removed: std::collections::HashSet<PeerId>,
    incoming_tombstones: &std::collections::HashSet<PeerId>,
    local_topology_raw: Option<TopologyAnnounce>,
) -> Option<ValidatedSnapshot> {
    let removed_members: std::collections::HashSet<PeerId> = if epoch == current_epoch {
        all_removed.union(incoming_tombstones).copied().collect()
    } else {
        incoming_tombstones.clone()
    };
    let local_topology = local_topology_raw.clone().map(|mut topology| {
        if !removed_members.is_empty() {
            topology
                .nodes
                .retain(|node| !removed_members.contains(&node.peer));
            topology.edges.retain(|edge| {
                !removed_members.contains(&edge.from) && !removed_members.contains(&edge.to)
            });
        }
        topology
    });
    let local_topology_nodes: std::collections::HashSet<PeerId> = local_topology
        .as_ref()
        .map(|topology| topology.nodes.iter().map(|node| node.peer).collect())
        .unwrap_or_default();
    let existing_members: std::collections::HashSet<PeerId> =
        lock_recover(&runtime.network.peer_store)
            .iter_network(network)
            .map(|record| record.peer_id)
            .filter(|peer| *peer == runtime.local || !removed_members.contains(peer))
            .collect();
    // Validate the whole snapshot before changing any durable or runtime
    // state. A malformed member record or topology must not partially install
    // members.
    let mut incoming_records = std::collections::HashMap::new();
    let mut seen_members = std::collections::HashSet::new();
    for info in &members {
        let Some(peer_id) = parse_peer(&info.peer_id) else {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "member",
                "snapshot contains a malformed member peer id",
            );
            return None;
        };
        if !seen_members.insert(peer_id) {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "member",
                "snapshot contains duplicate members",
            );
            return None;
        }
        if peer_id == runtime.local {
            continue;
        }
        // Every remote certificate in a snapshot must be a valid self-signed
        // Ed25519 identity whose derived peer id matches.
        let Some(record) = member_record(info, network) else {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "certificate",
                "snapshot member certificate or record is invalid",
            );
            return None;
        };
        if removed_members.contains(&peer_id) {
            continue;
        }
        incoming_records.insert(peer_id, record);
    }
    let incoming_topology = match topology {
        Some(mut topology) => {
            if !removed_members.is_empty() {
                topology
                    .nodes
                    .retain(|node| !removed_members.contains(&node.peer));
                topology.edges.retain(|edge| {
                    !removed_members.contains(&edge.from) && !removed_members.contains(&edge.to)
                });
            }
            if limina_layout::Topology::from_announcement(topology.clone()).is_err() {
                record_snapshot_rejection(
                    runtime,
                    peer,
                    epoch,
                    "topology",
                    "snapshot topology is malformed",
                );
                return None;
            }
            Some(topology)
        }
        None => None,
    };

    if removed_members.contains(&runtime.local) && seen_members.contains(&runtime.local) {
        record_snapshot_rejection(
            runtime,
            peer,
            epoch,
            "membership",
            "snapshot tombstones local member while still listing it",
        );
        return None;
    }
    if !seen_members.contains(&runtime.local) {
        if epoch == current_epoch {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "membership",
                "same-epoch snapshot omits the local member",
            );
            return None;
        }
        if incoming_topology
            .as_ref()
            .is_some_and(|topology| topology.nodes.iter().any(|node| node.peer == runtime.local))
        {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "membership",
                "snapshot omits the local member but topology still contains it",
            );
            return None;
        }
        on_removed_from_network(runtime, peer, network.to_owned()).await;
        return None;
    }
    let mut local_members: std::collections::HashSet<PeerId> = std::iter::once(runtime.local)
        .chain(local_topology_nodes.iter().copied())
        .collect();
    local_members.extend(existing_members.iter().copied());
    let incoming_topology_nodes: std::collections::HashSet<PeerId> = incoming_topology
        .as_ref()
        .map(|topology| topology.nodes.iter().map(|node| node.peer).collect())
        .unwrap_or_default();
    if let Some(topology) = incoming_topology.as_ref() {
        let expected_nodes: std::collections::HashSet<PeerId> = std::iter::once(runtime.local)
            .chain(incoming_records.keys().copied())
            .collect();
        if incoming_topology_nodes != expected_nodes {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "membership",
                "snapshot topology node set does not match snapshot members",
            );
            return None;
        }
        let allowed_nodes: std::collections::HashSet<PeerId> = local_members
            .iter()
            .copied()
            .chain(incoming_records.keys().copied())
            .collect();
        if !topology
            .nodes
            .iter()
            .all(|node| allowed_nodes.contains(&node.peer))
        {
            record_snapshot_rejection(
                runtime,
                peer,
                epoch,
                "membership",
                "snapshot topology references an unknown member",
            );
            return None;
        }
    }
    let incoming_members: std::collections::HashSet<PeerId> = std::iter::once(runtime.local)
        .chain(incoming_records.keys().copied())
        .chain(incoming_topology_nodes.iter().copied())
        .collect();
    let membership_changed = local_members != incoming_members;
    let node_set_changed =
        incoming_topology.is_some() && local_topology_nodes != incoming_topology_nodes;
    let removes_known_member = incoming_tombstones.iter().any(|removed| {
        existing_members.contains(removed)
            || local_topology_raw
                .as_ref()
                .is_some_and(|topology| topology.nodes.iter().any(|node| node.peer == *removed))
    });
    let advertise_tombstones = removed_members
        .iter()
        .any(|removed| !incoming_tombstones.contains(removed));
    let same_epoch_conflict =
        epoch == current_epoch && (membership_changed || node_set_changed || removes_known_member);
    Some(ValidatedSnapshot {
        local_topology,
        local_topology_raw,
        incoming_topology,
        incoming_records,
        incoming_members,
        removed_members,
        advertise_tombstones,
        same_epoch_conflict,
    })
}

enum SnapshotBranch {
    Applied,
    Retry,
    Rejected,
}

/// Persist and propagate a same-epoch membership/topology merge. Returns
/// `Retry` when the local state raced ahead; the caller owns the retry budget.
#[allow(clippy::too_many_arguments)]
async fn apply_same_epoch_snapshot(
    runtime: &mut Runtime,
    peer: PeerId,
    network: String,
    epoch: u64,
    current_epoch: u64,
    local_topology_raw: Option<TopologyAnnounce>,
    local_topology: Option<TopologyAnnounce>,
    incoming_topology: Option<TopologyAnnounce>,
    incoming_records: std::collections::HashMap<PeerId, PeerRecord>,
    removed_members: std::collections::HashSet<PeerId>,
    network_name: Option<String>,
) -> SnapshotBranch {
    let Some(new_epoch) = current_epoch.checked_add(1) else {
        record_snapshot_rejection(
            runtime,
            peer,
            epoch,
            "membership",
            "membership epoch overflow during same-epoch merge",
        );
        return SnapshotBranch::Rejected;
    };
    let mut member_names = std::collections::HashMap::new();
    member_names.insert(runtime.local, runtime.network.name.clone());
    for record in lock_recover(&runtime.network.peer_store).iter_network(&network) {
        if !removed_members.contains(&record.peer_id) {
            member_names.insert(record.peer_id, record.name.clone());
        }
    }
    for (peer, record) in &incoming_records {
        member_names
            .entry(*peer)
            .or_insert_with(|| record.name.clone());
    }
    for topology in [local_topology.as_ref(), incoming_topology.as_ref()]
        .into_iter()
        .flatten()
    {
        for node in &topology.nodes {
            member_names
                .entry(node.peer)
                .or_insert_with(|| node.name.clone());
        }
    }
    let local_presence = if runtime.network.network_presence == NetworkPresence::Away {
        NodePresence::Away
    } else {
        NodePresence::Active
    };
    let merged = if local_topology.is_some() || incoming_topology.is_some() {
        match merge_same_epoch_topology(
            local_topology.as_ref(),
            incoming_topology.as_ref(),
            &member_names,
            runtime.local,
            &runtime.network.name,
            local_presence,
        ) {
            Some(merged) => Some(merged),
            None => {
                record_snapshot_rejection(
                    runtime,
                    peer,
                    epoch,
                    "topology",
                    "same-epoch topology merge failed validation",
                );
                return SnapshotBranch::Rejected;
            }
        }
    } else {
        None
    };
    let connected = runtime.network.connected.clone();
    let local_topology_raw_for_persist = local_topology_raw.clone();
    let removed_members_for_persist = removed_members.clone();
    let outcome = persist_state_and_store(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        move |state, store| {
            if state.membership_epoch() != current_epoch
                || state.topology().map(|topology| topology.announcement())
                    != local_topology_raw_for_persist
            {
                return Ok(false);
            }
            if let Some(mut merged) = merged {
                crate::layout_projection::merge_state_alignments(state, &mut merged);
                state.replace_topology(merged).map_err(|err| {
                    (
                        Some("topology"),
                        format!("same-epoch merged topology could not be persisted: {err}"),
                    )
                })?;
            }
            state.raise_membership_epoch(new_epoch).map_err(|err| {
                (
                    Some("membership"),
                    format!("membership epoch could not be persisted: {err}"),
                )
            })?;
            for record in incoming_records.into_values() {
                let preserve_address = connected.contains(&record.peer_id);
                store
                    .merge_snapshot_peer(record, preserve_address)
                    .map_err(|err| {
                        (
                            Some("membership"),
                            format!("snapshot peer could not be persisted: {err}"),
                        )
                    })?;
            }
            for peer_id in &removed_members_for_persist {
                state.remember_removed_member(*peer_id).map_err(|err| {
                    (
                        Some("membership"),
                        format!("snapshot tombstone could not be persisted: {err}"),
                    )
                })?;
            }
            Ok(true)
        },
    )
    .await;
    match outcome {
        Ok(true) => {}
        Ok(false) => return SnapshotBranch::Retry,
        Err((code, detail)) => {
            record_snapshot_rejection(runtime, peer, epoch, code.unwrap_or("membership"), &detail);
            return SnapshotBranch::Rejected;
        }
    }
    if let Some(name) = network_name.as_deref() {
        let _ = apply_remote_network_name(runtime, &network, name, false);
    }
    clear_snapshot_error(runtime);
    let removed_for_store = removed_members.clone();
    let persisted = persist_state_and_store(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        {
            let network = network.clone();
            move |_state, store| {
                for removed in removed_for_store {
                    store.remove_in(&network, removed).map_err(|err| {
                        persist_failure(format!("removed peer pin could not be persisted: {err}"))
                    })?;
                }
                Ok(())
            }
        },
    )
    .await;
    if let Err((_, err)) = persisted {
        tracing::warn!(
            target: "limina_node::runtime",
            peer=%hex(&peer.0),
            %network,
            %err,
            "removed peer pins could not be persisted after snapshot merge"
        );
    }
    let snapshot = build_snapshot(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        runtime.local,
        &runtime.network.name,
        runtime.network.identity.tls().cert_der(),
        runtime.network.pairing.session_port,
    );
    if let Some(snapshot) = snapshot.as_ref() {
        runtime.mesh.broadcast(snapshot.clone()).await;
    }
    let removed_list: Vec<PeerId> = removed_members.iter().copied().collect();
    for removed in removed_list.iter().copied() {
        if let Some(snapshot) = snapshot.as_ref() {
            runtime.mesh.send(removed, snapshot.clone()).await;
        }
        forget_local_member(runtime, removed).await;
    }
    refresh_network_status_for(runtime);
    sync_layout_from_topology(&runtime.network, &runtime.shared_status);
    super::calibration::refresh_after_connectivity(runtime).await;
    runtime.mesh.reload();
    for removed in removed_list {
        runtime.mesh.disconnect(removed);
    }
    SnapshotBranch::Applied
}

/// Persist a newer or reconciliatory snapshot and propagate the result.
/// Returns `Retry` when the local state raced ahead; the caller owns the retry
/// budget.
#[allow(clippy::too_many_arguments)]
async fn apply_snapshot_merge(
    runtime: &mut Runtime,
    peer: PeerId,
    network: String,
    epoch: u64,
    current_epoch: u64,
    local_topology_raw: Option<TopologyAnnounce>,
    incoming_topology: Option<TopologyAnnounce>,
    incoming_records: std::collections::HashMap<PeerId, PeerRecord>,
    incoming_members: std::collections::HashSet<PeerId>,
    removed_members: std::collections::HashSet<PeerId>,
    network_name: Option<String>,
    advertise_tombstones: bool,
) -> SnapshotBranch {
    let topology_nodes = incoming_topology.as_ref().map(|topology| {
        topology
            .nodes
            .iter()
            .map(|node| node.peer)
            .collect::<std::collections::HashSet<_>>()
    });
    let local_presence = if runtime.network.network_presence == NetworkPresence::Away {
        NodePresence::Away
    } else {
        NodePresence::Active
    };
    let connected = runtime.network.connected.clone();
    let local = runtime.local;
    let local_name = runtime.network.name.clone();
    let local_topology_raw_for_persist = local_topology_raw.clone();
    let removed_members_for_persist = removed_members.clone();
    let network_for_persist = network.clone();
    let outcome = persist_state_and_store(
        &runtime.network.network_state,
        &runtime.network.peer_store,
        move |state, store| {
            if state.membership_epoch() != current_epoch
                || state.topology().map(|topology| topology.announcement())
                    != local_topology_raw_for_persist
            {
                return Ok(None);
            }
            let mut changed = false;
            let mut removed_now = Vec::new();
            let applied: Result<bool, PersistFailure> = if let Some(topology) =
                incoming_topology.as_ref()
            {
                if epoch > current_epoch {
                    let mut merged = topology.clone();
                    crate::layout_projection::merge_state_alignments(state, &mut merged);
                    state.replace_topology(merged).map_err(|err| {
                        (
                            Some("topology"),
                            format!("newer snapshot topology could not be persisted: {err}"),
                        )
                    })?;
                    state.raise_membership_epoch(epoch).map_err(|err| {
                        (
                            Some("membership"),
                            format!("membership epoch could not be persisted: {err}"),
                        )
                    })?;
                    changed = true;
                    Ok(true)
                } else {
                    let mut merged = topology.clone();
                    crate::layout_projection::merge_state_alignments(state, &mut merged);
                    if matches!(state.apply_topology(merged), Ok(true)) {
                        changed = true;
                    }
                    Ok(true)
                }
            } else if epoch > current_epoch || !removed_members_for_persist.is_empty() {
                let mut member_names = std::collections::HashMap::new();
                member_names.insert(local, local_name.clone());
                for (peer_id, record) in &incoming_records {
                    member_names.insert(*peer_id, record.name.clone());
                }
                match state.reconcile_remote_members(
                    epoch,
                    &member_names,
                    &local_name,
                    local_presence,
                ) {
                    Ok(true) => {
                        changed = true;
                        Ok(true)
                    }
                    Ok(false) => Ok(false),
                    Err(_) => Err((
                        Some("membership"),
                        "snapshot membership could not be reconciled without topology".to_owned(),
                    )),
                }
            } else {
                Ok(true)
            };
            match applied {
                Ok(false) => return Ok(None),
                Err(err) => return Err(err),
                Ok(true) => {}
            }
            state.set_local_name_locked(&local_name).map_err(|err| {
                (
                    Some("membership"),
                    format!("snapshot local name could not be persisted: {err}"),
                )
            })?;
            state.set_local_presence(local_presence).map_err(|err| {
                (
                    Some("membership"),
                    format!("snapshot local presence could not be persisted: {err}"),
                )
            })?;
            for (peer_id, record) in incoming_records.iter() {
                if topology_nodes
                    .as_ref()
                    .is_some_and(|nodes| !nodes.contains(peer_id))
                {
                    continue;
                }
                let preserve_address = connected.contains(peer_id);
                if store
                    .merge_snapshot_peer(record.clone(), preserve_address)
                    .map_err(|err| {
                        (
                            Some("membership"),
                            format!("snapshot peer could not be persisted: {err}"),
                        )
                    })?
                {
                    changed = true;
                }
            }
            if epoch > current_epoch {
                for peer_id in &incoming_members {
                    if state.removed_members().contains(peer_id) {
                        changed = true;
                    }
                    state.clear_removed_member(*peer_id).map_err(|err| {
                        (
                            Some("membership"),
                            format!("removed-member tombstone could not be cleared: {err}"),
                        )
                    })?;
                }
                let stored_peers: Vec<PeerId> = store
                    .iter_network(&network_for_persist)
                    .map(|record| record.peer_id)
                    .collect();
                for record in stored_peers {
                    if record != local && !incoming_members.contains(&record) {
                        store
                            .remove_in(&network_for_persist, record)
                            .map_err(|err| {
                                (
                                    Some("membership"),
                                    format!("stale peer pin could not be removed: {err}"),
                                )
                            })?;
                        state.remember_removed_member(record).map_err(|err| {
                            (
                                Some("membership"),
                                format!("snapshot tombstone could not be persisted: {err}"),
                            )
                        })?;
                        removed_now.push(record);
                        changed = true;
                    }
                }
            }
            for peer_id in &removed_members_for_persist {
                if !state.removed_members().contains(peer_id) {
                    changed = true;
                }
                state.remember_removed_member(*peer_id).map_err(|err| {
                    (
                        Some("membership"),
                        format!("snapshot tombstone could not be persisted: {err}"),
                    )
                })?;
                let store_removed =
                    store
                        .remove_in(&network_for_persist, *peer_id)
                        .map_err(|err| {
                            (
                                Some("membership"),
                                format!("removed peer pin could not be persisted: {err}"),
                            )
                        })?;
                if store_removed {
                    changed = true;
                }
                if (store_removed || connected.contains(peer_id)) && !removed_now.contains(peer_id)
                {
                    removed_now.push(*peer_id);
                }
            }
            Ok(Some((changed, removed_now)))
        },
    )
    .await;
    let (changed, removed_now) = match outcome {
        Ok(Some(applied)) => applied,
        Ok(None) => return SnapshotBranch::Retry,
        Err((code, detail)) => {
            record_snapshot_rejection(runtime, peer, epoch, code.unwrap_or("membership"), &detail);
            return SnapshotBranch::Rejected;
        }
    };
    let name_conflict = network_name.as_deref().is_some_and(|name| {
        apply_remote_network_name(runtime, &network, name, epoch > current_epoch)
    });
    clear_snapshot_error(runtime);
    if epoch > current_epoch || changed || advertise_tombstones || name_conflict {
        let snapshot = build_snapshot(
            &runtime.network.network_state,
            &runtime.network.peer_store,
            runtime.local,
            &runtime.network.name,
            runtime.network.identity.tls().cert_der(),
            runtime.network.pairing.session_port,
        );
        if let Some(snapshot) = snapshot.as_ref() {
            runtime.mesh.broadcast(snapshot.clone()).await;
            for removed in removed_now.iter().copied() {
                runtime.mesh.send(removed, snapshot.clone()).await;
            }
        }
    }
    let removed_list = removed_now;
    for removed in removed_list.iter().copied() {
        forget_local_member(runtime, removed).await;
    }
    refresh_network_status_for(runtime);
    sync_layout_from_topology(&runtime.network, &runtime.shared_status);
    super::calibration::refresh_after_connectivity(runtime).await;
    runtime.mesh.reload();
    for removed in removed_list {
        runtime.mesh.disconnect(removed);
    }
    SnapshotBranch::Applied
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_network_snapshot(
    runtime: &mut Runtime,
    peer: PeerId,
    network: String,
    epoch: u64,
    members: Vec<MemberInfo>,
    topology: Option<TopologyAnnounce>,
    network_name: Option<String>,
    incoming_removed_members: Vec<PeerId>,
) {
    tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, members=members.len(), "network snapshot received");
    let active = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .map(ToOwned::to_owned);
    if active.as_deref() != Some(network.as_str())
        || !limina_mesh::validate_snapshot_with_tombstones(&members, &incoming_removed_members)
    {
        tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), active=?active, %network, "snapshot rejected by network/validation");
        record_snapshot_rejection(
            runtime,
            peer,
            epoch,
            "validation",
            "snapshot network is inactive or member list exceeds the limit",
        );
        return;
    }
    let sender_is_member = runtime
        .network
        .peer_store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_in(&network, peer);
    if !sender_is_member {
        record_snapshot_rejection(
            runtime,
            peer,
            epoch,
            "sender",
            "snapshot sender is not a member of this network",
        );
        return;
    }

    let mut retries = 0u8;
    let incoming_tombstones: std::collections::HashSet<PeerId> =
        incoming_removed_members.iter().copied().collect();
    if incoming_tombstones.contains(&peer) {
        record_snapshot_rejection(
            runtime,
            peer,
            epoch,
            "membership",
            "snapshot tombstones include its sender",
        );
        return;
    }
    'snapshot_retry: loop {
        let (current_epoch, local_topology_raw, all_removed) = {
            let state = runtime
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let local_topology = state.topology().map(|topology| topology.announcement());
            (
                state.membership_epoch(),
                local_topology,
                state.removed_members(),
            )
        };
        if epoch < current_epoch {
            tracing::debug!(target: "limina_node::runtime", peer=%hex(&peer.0), epoch, current_epoch, "stale network snapshot rejected");
            return;
        }
        let Some(validated) = validate_snapshot(
            runtime,
            peer,
            &network,
            epoch,
            current_epoch,
            members.clone(),
            topology.clone(),
            all_removed,
            &incoming_tombstones,
            local_topology_raw,
        )
        .await
        else {
            return;
        };
        let ValidatedSnapshot {
            local_topology,
            local_topology_raw,
            incoming_topology,
            incoming_records,
            incoming_members,
            removed_members,
            advertise_tombstones,
            same_epoch_conflict,
        } = validated;

        if same_epoch_conflict {
            match apply_same_epoch_snapshot(
                runtime,
                peer,
                network.clone(),
                epoch,
                current_epoch,
                local_topology_raw.clone(),
                local_topology,
                incoming_topology.clone(),
                incoming_records.clone(),
                removed_members.clone(),
                network_name.clone(),
            )
            .await
            {
                SnapshotBranch::Applied | SnapshotBranch::Rejected => return,
                SnapshotBranch::Retry => {
                    retries = retries.saturating_add(1);
                    if retries >= 8 {
                        record_snapshot_rejection(
                            runtime,
                            peer,
                            epoch,
                            "conflict",
                            "same-epoch snapshot kept racing local membership changes",
                        );
                        return;
                    }
                    continue 'snapshot_retry;
                }
            }
        }

        match apply_snapshot_merge(
            runtime,
            peer,
            network.clone(),
            epoch,
            current_epoch,
            local_topology_raw.clone(),
            incoming_topology.clone(),
            incoming_records.clone(),
            incoming_members.clone(),
            removed_members.clone(),
            network_name.clone(),
            advertise_tombstones,
        )
        .await
        {
            SnapshotBranch::Applied | SnapshotBranch::Rejected => return,
            SnapshotBranch::Retry => {
                retries = retries.saturating_add(1);
                if retries >= 8 {
                    record_snapshot_rejection(
                        runtime,
                        peer,
                        epoch,
                        "conflict",
                        "snapshot kept racing local membership changes",
                    );
                    return;
                }
                continue 'snapshot_retry;
            }
        }
    }
}

impl Runtime {
    #[cfg(test)]
    pub(super) async fn on_network_snapshot(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        members: Vec<MemberInfo>,
        topology: Option<TopologyAnnounce>,
        network_name: Option<String>,
    ) {
        apply_network_snapshot(
            self,
            peer,
            network,
            epoch,
            members,
            topology,
            network_name,
            Vec::new(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_connected(
        &mut self,
        peer: PeerId,
        peer_name: String,
        network: String,
        remote_addr: std::net::SocketAddr,
        announced_session_port: u16,
        incoming: bool,
    ) {
        let active = lock_recover(&self.network.network_state)
            .active()
            .map(ToOwned::to_owned);
        let stored = lock_recover(&self.network.peer_store)
            .get_in(&network, peer)
            .map(|record| (record.name.clone(), record.session_port));
        let Some((stored_name, stored_session_port)) = stored else {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "disconnecting non-member from stale connected event");
            self.mesh.disconnect(peer);
            return;
        };
        if active.as_deref() != Some(network.as_str()) {
            tracing::warn!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, "disconnecting stale connected event");
            self.mesh.disconnect(peer);
            return;
        }
        let peer_hex = hex(&peer.0);
        let cleared_error = if let Ok(mut status) = self.shared_status.lock() {
            if status.last_peer_error.as_ref().is_some_and(|error| {
                error
                    .peer_id
                    .as_deref()
                    .is_none_or(|reported| reported == peer_hex.as_str())
            }) {
                status.last_peer_error = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        if cleared_error {
            self.shared_status.mark_dirty();
        }
        let peer_name =
            limina_node::naming::trusted_peer_name(Some(&stored_name), Some(&peer_name));
        let endpoint = connected_endpoint_address(
            remote_addr,
            announced_session_port,
            stored_session_port,
            incoming,
        )
        .map(|address| address.to_string());
        let last_rtt_ms = self
            .input_telemetry
            .mesh_rtt
            .get(&peer)
            .map(|(srtt, _)| *srtt);
        if let Err(err) = persist_peer_endpoint(
            &self.network.peer_store,
            network.clone(),
            peer,
            Some(peer_name.clone()),
            announced_session_port,
            endpoint,
            last_rtt_ms,
        )
        .await
        {
            tracing::warn!(
                target: "limina_node::runtime",
                peer=%hex(&peer.0),
                %network,
                %err,
                "connected peer endpoint could not be persisted"
            );
        }
        if peer_is_active_control(self, peer) {
            suppress::clear(self);
        }
        if self.edge_state.warp_source == Some(peer) {
            self.edge_state.clear_warp_state();
        }
        if self.network.peer_outputs.remove(&peer).is_some() {
            publish_peer_outputs(&self.shared_status, &self.network.peer_outputs);
        }
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), "mesh connected");
        self.network.connected.insert(peer);
        self.last_input.remove(&peer);
        // Presence must be delivered after this peer's handshake. A broadcast
        // sent right after `reconnect()` can be dropped while the dialer is
        // still replacing sessions.
        let epoch = lock_recover(&self.network.network_state)
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        let local_away = self.network.network_presence != NetworkPresence::Active;
        if local_away {
            let persisted = persist_state(&self.network.network_state, |state| {
                state
                    .set_local_presence(NodePresence::Away)
                    .map_err(|err| persist_failure(err.to_string()))
            })
            .await;
            if let Err((_, err)) = persisted {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network,
                    %err,
                    "local away presence could not be persisted"
                );
            }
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
            let (_, outputs) = local_outputs(&self.network.layout);
            let revision = dispatch::next_outputs_revision(self);
            self.network
                .peer_outputs
                .insert(self.local, (revision, outputs.clone()));
            publish_peer_outputs(&self.shared_status, &self.network.peer_outputs);
            self.mesh
                .broadcast(MeshMessage::Outputs {
                    peer: hex(&self.local.0),
                    revision,
                    outputs,
                })
                .await;
        }
        let network_for_persist = network.clone();
        let named = persist_state(&self.network.network_state, move |state| {
            let added = state.add_member(peer, &peer_name);
            if let Err(err) = &added {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network_for_persist,
                    %err,
                    "connected member name could not be persisted"
                );
            }
            let active = state.set_presence(peer, NodePresence::Active);
            if let Err(err) = &active {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network_for_persist,
                    %err,
                    "connected member presence could not be persisted"
                );
            }
            let placed = state.place_new_member(peer);
            if let Err(err) = &placed {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network_for_persist,
                    %err,
                    "connected member placement could not be persisted"
                );
            }
            Ok(placed
                .ok()
                .flatten()
                .or(active.ok().flatten())
                .or(added.ok().flatten()))
        })
        .await;
        let named = match named {
            Ok(named) => named,
            Err((_, err)) => {
                tracing::warn!(
                    target: "limina_node::runtime",
                    peer=%hex(&peer.0),
                    %network,
                    %err,
                    "connected member could not be persisted"
                );
                None
            }
        };
        let active_network = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        sync_layout_from_topology(&self.network, &self.shared_status);
        refresh_network_status_for(self);
        super::calibration::refresh_after_connectivity(self).await;
        if let Some(snapshot) = build_snapshot(
            &self.network.network_state,
            &self.network.peer_store,
            self.local,
            &self.network.name,
            self.network.identity.tls().cert_der(),
            self.network.pairing.session_port,
        ) {
            self.mesh.send(peer, snapshot).await;
        }
        // A peer that was offline when a network was dissolved may still hold
        // the stale network. Re-announce every durable tombstone after this
        // peer's handshake; receivers validate membership before applying it.
        for tombstone in self.network.closed_network_tombstones() {
            self.mesh.send(peer, tombstone).await;
        }
        if !self.focus_state.focus_initialized {
            self.focus_state.focus_initialized = true;
            let owner_changed = self.focus_state.focus != self.local;
            self.focus_state.focus = self.local;
            // Always stamp the first claim after a daemon start. Reconnect
            // never recreates a lease; a new crossing must claim again.
            self.focus_state.generation = takeover_generation(self.focus_state.generation);
            if owner_changed {
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            }
            set_focus(
                &self.shared_status,
                self.focus_state.focus,
                self.focus_state.generation,
                self.local,
                &self.focus_state.focus_generation_path,
            );
            let desired = self
                .session_state
                .session
                .capture_desired(self.focus_state.focus, self.local);
            self.apply_capture(desired).await;
        }
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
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
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !self.network.connected.contains(&peer) {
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
            MeshMessage::IdentifyScreen { target, output } => {
                if target.eq_ignore_ascii_case(&hex(&self.local.0)) {
                    visual::identify_local(self, output);
                }
            }
            MeshMessage::ToggleEdgeSuppress { target } => {
                let now_ms = Runtime::now_ms();
                if target.eq_ignore_ascii_case(&hex(&self.local.0))
                    && self
                        .leases
                        .inbound_for(peer)
                        .is_some_and(|lease| !lease.is_expired(now_ms))
                {
                    suppress::toggle_local(self, true);
                    tracing::info!(target: "limina_node::runtime", peer = %hex(&peer.0), "remote hotkey toggled edge-switching suppression");
                }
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
                edge_push_px,
                edge_dwell_ms,
                corner_deadzone_px,
                pointer_scale_milli,
                pause_edge_while_modifier_held,
                suppress_edges,
            } => {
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
                    PointerLeasePolicy {
                        edge_push_px,
                        edge_dwell_ms,
                        corner_deadzone_px,
                        pointer_scale_milli,
                        pause_edge_while_modifier_held: pause_edge_while_modifier_held
                            .unwrap_or(false),
                        suppress_edges,
                    },
                )
                .await
            }
            MeshMessage::LeasePolicy {
                target,
                source,
                epoch,
                edge_push_px,
                edge_dwell_ms,
                corner_deadzone_px,
                pointer_scale_milli,
                pause_edge_while_modifier_held,
                suppress_edges,
            } => {
                self.on_lease_policy(
                    peer,
                    target,
                    source,
                    epoch,
                    PointerLeasePolicy {
                        edge_push_px,
                        edge_dwell_ms,
                        corner_deadzone_px,
                        pointer_scale_milli,
                        pause_edge_while_modifier_held: pause_edge_while_modifier_held
                            .unwrap_or(false),
                        suppress_edges,
                    },
                );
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
            } => {
                self.on_lease_release(peer, target, source, epoch, None)
                    .await
            }
            MeshMessage::LeaseReturn {
                target,
                source,
                epoch,
                side,
                along,
                global_x,
                global_y,
            } => {
                self.on_lease_release(
                    peer,
                    target,
                    source,
                    epoch,
                    Some(limina_mesh::LeaseExit {
                        side,
                        along,
                        global_x,
                        global_y,
                    }),
                )
                .await
            }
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
            MeshMessage::NetworkSnapshot {
                network,
                network_name,
                removed_members,
                epoch,
                members,
                topology,
            } => {
                apply_network_snapshot(
                    self,
                    peer,
                    network,
                    epoch,
                    members,
                    topology,
                    network_name,
                    removed_members,
                )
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
            MeshMessage::CalibrationOpen { network, session } => {
                self.on_global_open(peer, network, session).await
            }
            MeshMessage::CalibrationDraft {
                network,
                session,
                seq,
                owner,
                seam,
                u0,
                u1,
                v0,
                v1,
                active,
            } => {
                self.on_global_draft(calibration::GlobalDraft {
                    peer,
                    network,
                    session,
                    seq,
                    owner,
                    seam,
                    u0,
                    u1,
                    v0,
                    v1,
                    active,
                })
                .await
            }
            MeshMessage::CalibrationPointer {
                network,
                session,
                owner,
                seq,
                output,
                x_norm,
                y_norm,
                active,
            } => {
                self.on_global_pointer(
                    peer, network, session, owner, seq, output, x_norm, y_norm, active,
                )
                .await
            }
            MeshMessage::CalibrationClose {
                network,
                session,
                by,
                action,
                phase,
                revision,
                error,
            } => {
                if peer == by {
                    self.on_global_close(peer, network, session, action, phase, revision, error)
                        .await
                }
            }
            MeshMessage::ClipboardAnnounce { announce } => {
                crate::clipboard_runtime::on_mesh_announce(self, peer, announce).await;
            }
            MeshMessage::ClipboardRevoke { revoke } => {
                crate::clipboard_runtime::on_mesh_revoke(self, peer, revoke).await;
            }
            MeshMessage::LocateCursor => super::visual::locate_cursor(self).await,
            MeshMessage::Ping { .. }
            | MeshMessage::Pong { .. }
            | MeshMessage::Hello { .. }
            | MeshMessage::Reject { .. }
            | MeshMessage::DirectFileOffer { .. }
            | MeshMessage::DirectFileDecision { .. } => {}
        }
        crate::clipboard_runtime::enforce_clipboard_gate(self).await;
    }

    pub(super) async fn on_peer_paired(&mut self, peer: PeerId, network: String, inviter: bool) {
        tracing::info!(target: "limina_node::runtime", peer=%hex(&peer.0), %network, inviter, "peer paired event");
        let active = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        let mut reconnected = false;
        if active.as_deref() != Some(network.as_str())
            || self.mesh.network() != network
            || matches!(
                self.network.network_presence,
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
            reconnected = true;
        }
        // A snapshot sent before the peer's handshake is dropped by the mesh;
        // `on_connected` sends the authoritative snapshot. Broadcast only to
        // already-connected peers when no reconnect just drained every session.
        if !reconnected
            && !self.network.connected.is_empty()
            && let Some(snapshot) = build_snapshot(
                &self.network.network_state,
                &self.network.peer_store,
                self.local,
                &self.network.name,
                self.network.identity.tls().cert_der(),
                self.network.pairing.session_port,
            )
        {
            self.mesh.broadcast(snapshot).await;
        }
        self.mesh.reload();
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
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
        if reported_peer != peer {
            tracing::warn!(transport = %hex(&peer.0), reported = %hex(&reported_peer.0), "peer output report identity mismatch");
            return;
        }
        if !self.network.connected.contains(&peer) {
            return;
        }
        if !valid_outputs(&outputs) {
            tracing::warn!(peer = %hex(&peer.0), count = outputs.len(), "peer output geometry is invalid or mismatched; keeping the previous layout");
            return;
        }
        let active_member = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned)
            .is_some_and(|network| {
                self.network
                    .peer_store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_in(&network, peer)
            });
        if !active_member {
            return;
        }
        let replace = self
            .network
            .peer_outputs
            .get(&peer)
            .is_none_or(|(known, _)| revision >= *known);
        if replace {
            self.network.peer_outputs.insert(peer, (revision, outputs));
            publish_peer_outputs(&self.shared_status, &self.network.peer_outputs);
            sync_layout_from_topology(&self.network, &self.shared_status);
        }
    }

    pub(super) async fn on_resume_network(&mut self, reply: oneshot::Sender<Reply>) {
        if self.network.network_presence == NetworkPresence::Active {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        let Some(network) = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned)
        else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        self.network.network_presence = NetworkPresence::Active;
        self.clear_rejection();
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.session_state.session.capture_intent == CaptureIntent::On;
        }
        self.refresh_runtime_status();
        // Publish the local presence in the stored topology before the mesh
        // reconnects. The reconnect path sends the current presence and
        // topology to each peer after the handshake; a broadcast immediately
        // after `reconnect()` can race the dialer and be dropped.
        let _ = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_local_presence(NodePresence::Active);
        if self.network.away_network.as_deref() == Some(network.as_str()) {
            self.network.away_network = None;
        }
        self.mesh.set_network(network.clone());
        self.mesh.reconnect();
        self.network.clear_connected();
        self.last_input.clear();
        sync_layout_from_topology(&self.network, &self.shared_status);
        super::calibration::refresh_after_connectivity(self).await;
        self.network.refresh_discovery_announcement();
        refresh_network_status_for(self);
        let _ = reply.send(Reply::ok("network active", None));
    }

    pub(super) async fn on_away(&mut self, reply: oneshot::Sender<Reply>) {
        let active = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        let Some(network) = active else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        if self.network.network_presence == NetworkPresence::Away {
            let _ = reply.send(Reply::ok("network already away", None));
            return;
        }
        self.session_state.local_capture = false;
        self.release_all_leases(RejectReason::Away).await;
        self.clear_rejection();
        self.network.network_presence = NetworkPresence::Away;
        self.session_state.local_capture = false;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.apply_capture(false).await;
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        let epoch = self
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_local_presence(NodePresence::Away);
        if let Ok(Some(topology)) = topology {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
        }
        sync_layout_from_topology(&self.network, &self.shared_status);
        refresh_network_status_for(self);
        super::calibration::refresh_after_connectivity(self).await;
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok("network away", None));
    }

    /// Emergency escape: reclaim local focus with a fresh generation, drop
    /// injected keys and the physical grab, and tell the mesh this was an
    pub(super) async fn reclaim_local_focus(&mut self) {
        suppress::clear(self);
        self.clear_calibration_drafts().await;
        self.session_state.local_capture = false;
        self.leases
            .cool_down(Self::now_ms(), self.conflict_cooldown_ms);
        self.release_all_leases(RejectReason::LocalInput).await;
        self.focus_state.focus = self.local;
        self.edge_state.clear_entry_edge();
        self.focus_state.generation = takeover_generation(self.focus_state.generation);
        self.pending_input_ack = None;
        self.clear_rejection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        release_local_immediate(&self.helper).await;
        self.session_state.local_capture = false;
        self.edge_state.clear_transient_input();
        set_focus(
            &self.shared_status,
            self.local,
            self.focus_state.generation,
            self.local,
            &self.focus_state.focus_generation_path,
        );
        self.refresh_runtime_status();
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
        if self.calibration.session_opened_by() == Some(left) {
            self.clear_calibration_drafts().await;
        }
        let active = lock_recover(&self.network.network_state)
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
        let removed =
            persist_state_and_store(&self.network.network_state, &self.network.peer_store, {
                let network = network.clone();
                move |state, store| {
                    if let Err(err) = state.raise_membership_epoch(epoch) {
                        tracing::warn!(
                            target: "limina_node::runtime",
                            %network,
                            %err,
                            "member leave epoch could not be persisted"
                        );
                    }
                    let removed = state.remove_member(left).map_err(|err| {
                        (
                            Some("membership"),
                            format!("member leave could not be persisted: {err}"),
                        )
                    })?;
                    if let Err(err) = store.remove_in(&network, left) {
                        tracing::warn!(
                            target: "limina_node::runtime",
                            %network,
                            peer=%hex(&left.0),
                            %err,
                            "departed member pin could not be removed"
                        );
                    }
                    Ok(removed)
                }
            })
            .await;
        match removed {
            Ok(Some(topology)) => {
                self.mesh
                    .broadcast(MeshMessage::Topology {
                        network: network.clone(),
                        topology,
                    })
                    .await;
            }
            Ok(None) => {}
            Err((_, err)) => {
                tracing::warn!(
                    target: "limina_node::runtime",
                    %network,
                    peer=%hex(&left.0),
                    %err,
                    "member leave could not be persisted; announcing disconnect only"
                );
            }
        }
        forget_local_member(self, left).await;
        self.mesh.disconnect(left);
        if let Some(snapshot) = build_snapshot(
            &self.network.network_state,
            &self.network.peer_store,
            self.local,
            &self.network.name,
            self.network.identity.tls().cert_der(),
            self.network.pairing.session_port,
        ) {
            self.mesh.broadcast(snapshot).await;
        }
        refresh_network_status_for(self);
        sync_layout_from_topology(&self.network, &self.shared_status);
        super::calibration::refresh_after_connectivity(self).await;
        self.mesh.reload();
    }
}

fn sorted_nodes(
    nodes: &std::collections::HashMap<PeerId, limina_proto::TopologyNode>,
) -> Vec<limina_proto::TopologyNode> {
    let mut values: Vec<_> = nodes.values().cloned().collect();
    values.sort_by_key(|node| node.peer.0);
    values
}

fn merge_same_epoch_topology(
    local_topology: Option<&TopologyAnnounce>,
    incoming_topology: Option<&TopologyAnnounce>,
    member_names: &std::collections::HashMap<PeerId, String>,
    local_peer: PeerId,
    local_name: &str,
    local_presence: NodePresence,
) -> Option<TopologyAnnounce> {
    use limina_proto::{TopologyEdge, TopologyNode};
    use std::collections::{HashMap, HashSet};

    let (winner, loser) = match (local_topology, incoming_topology) {
        (Some(local), Some(incoming)) => {
            if (local.revision, local.author.0) >= (incoming.revision, incoming.author.0) {
                (Some(local), Some(incoming))
            } else {
                (Some(incoming), Some(local))
            }
        }
        (Some(local), None) => (Some(local), None),
        (None, Some(incoming)) => (Some(incoming), None),
        (None, None) => return None,
    };
    let max_revision = [local_topology, incoming_topology]
        .into_iter()
        .flatten()
        .map(|topology| topology.revision)
        .max()
        .unwrap_or(0);
    if max_revision == u64::MAX {
        return None;
    }
    let revision = max_revision + 1;
    let aligned = winner.is_some_and(|topology| topology.aligned);

    let mut nodes: HashMap<PeerId, TopologyNode> = HashMap::new();
    for topology in [winner, loser].into_iter().flatten() {
        for node in &topology.nodes {
            nodes.entry(node.peer).or_insert_with(|| node.clone());
        }
    }
    for (peer, name) in member_names {
        nodes.entry(*peer).or_insert_with(|| TopologyNode {
            peer: *peer,
            name: name.clone(),
            x: 0,
            y: 0,
            presence: NodePresence::Active,
            hidden_outputs: Vec::new(),
        });
    }
    if let Some(local) = nodes.get_mut(&local_peer) {
        local.name = local_name.to_owned();
        local.presence = local_presence;
    } else {
        nodes.insert(
            local_peer,
            TopologyNode {
                peer: local_peer,
                name: local_name.to_owned(),
                x: 0,
                y: 0,
                presence: local_presence,
                hidden_outputs: Vec::new(),
            },
        );
    }

    let mut edges: Vec<TopologyEdge> = Vec::new();
    let mut seen_edges: HashSet<(PeerId, u16, u8, PeerId, u16)> = HashSet::new();
    for topology in [winner, loser].into_iter().flatten() {
        for edge in &topology.edges {
            if !nodes.contains_key(&edge.from)
                || !nodes.contains_key(&edge.to)
                || edge.from == edge.to
            {
                continue;
            }
            let reverse = topology.edges.iter().any(|candidate| {
                candidate.from == edge.to
                    && candidate.from_output == edge.to_output
                    && candidate.side == edge.side.opposite()
                    && candidate.to == edge.from
                    && candidate.to_output == edge.from_output
            });
            if !reverse
                || !seen_edges.insert((
                    edge.from,
                    edge.from_output,
                    edge.side as u8,
                    edge.to,
                    edge.to_output,
                ))
            {
                continue;
            }
            edges.push(*edge);
        }
    }
    edges.sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
    let mut alignments = Vec::new();
    let mut seen_keys = HashSet::new();
    for topology in [winner, loser].into_iter().flatten() {
        for calibration in &topology.alignments {
            if alignments.len() >= limina_layout::MAX_STORED_ALIGNMENTS {
                break;
            }
            if seen_keys.insert(calibration.key.clone())
                && nodes.contains_key(&calibration.key.first.peer)
                && nodes.contains_key(&calibration.key.second.peer)
            {
                alignments.push(calibration.clone());
            }
        }
    }

    let merged = TopologyAnnounce {
        revision,
        author: local_peer,
        nodes: sorted_nodes(&nodes),
        edges,
        aligned,
        alignments,
    };
    limina_layout::Topology::from_announcement(merged.clone())
        .ok()
        .map(|_| merged)
}

#[cfg(test)]
mod tests {
    use super::super::network_state::{NetworkRuntimeState, member_info};
    use super::super::{
        InboundShortcutFilter, InputTelemetry, calibration, edge, focus, session_state,
    };
    use super::*;
    use crate::pairing::PairingService;
    use crate::status_feed::StatusFeed;
    use limina_config::{Identity, LocalSettings, NetworkStore, PeerRecord, PeerStore};
    use limina_input::pointer::PointerScaler;
    use limina_layout::Layout;
    use limina_mesh::start as start_mesh;
    use limina_node::input_state::NetworkPresence;
    use limina_node::network::NetworkState;
    use limina_node::session::SessionGate;
    use limina_node::watchdog::FocusWatchdog;
    use std::time::Duration;

    struct TestNode {
        runtime: Runtime,
        dir: tempfile::TempDir,
    }

    async fn test_node() -> TestNode {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let identity = Arc::new(Identity::load_or_create(&config_dir).expect("identity"));
        let local = identity.peer_id();
        let listen = "127.0.0.1:0";
        let session_port = listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(0);
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let networks = NetworkStore::load(dir.path().join("networks.toml")).expect("network store");
        let network_state = Arc::new(Mutex::new(
            NetworkState::load(networks, local).expect("network state"),
        ));
        let layout = Arc::new(Mutex::new(Layout::new()));
        let status = Arc::new(StatusFeed::new(Status::default()));
        let (events_tx, events_rx) = mpsc::channel(CONTROL_CHANNEL);
        let (mesh_tx, mesh_rx) = mpsc::channel(64);
        let mesh = start_mesh(
            identity.clone(),
            "test-node".to_owned(),
            "__inactive__".to_owned(),
            store.clone(),
            listen.parse().expect("listen address"),
            None,
            mesh_tx,
        )
        .await
        .expect("mesh starts on loopback");
        let pairing = Arc::new(PairingService {
            identity: identity.clone(),
            store: store.clone(),
            status: status.clone(),
            local,
            default_listen: "127.0.0.1:0".to_owned(),
            session_port,
            task: Arc::new(Mutex::new(None)),
            events: events_tx.clone(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks: network_state.clone(),
            local_name: Arc::new(Mutex::new("test-node".to_owned())),
            discovery_announcement: None,
            connect_cancel: Arc::new(Mutex::new(None)),
            install_token: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: crate::pairing::PAIRING_CODE_TTL,
            audit: None,
        });
        let (input_tx, input_rx) = mpsc::channel(16);
        let (clipboard_gate_tx, _clipboard_gate_rx) =
            tokio::sync::watch::channel(crate::bulk::ClipboardGateState::opened());
        let active_network = network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        let settings = LocalSettings::default();
        let mut watchdog = tokio::time::interval(Duration::from_secs(5));
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut focus_announce = tokio::time::interval(Duration::from_millis(200));
        focus_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
        outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let runtime = Runtime {
            network: NetworkRuntimeState {
                peer_store: store,
                layout,
                local,
                name: "test-node".to_owned(),
                network_state,
                identity,
                pairing,
                peer_outputs: HashMap::new(),
                discovery_announcement: None,
                away_network: None,
                active_network,
                network_presence: NetworkPresence::Left,
                connected: HashSet::new(),
                outputs_revision: 0,
                peer_app_versions: HashMap::new(),
            },
            local,
            shared_status: status.clone(),
            mesh: mesh.clone(),
            helper: None,
            events_rx,
            mesh_rx,
            input_rx,
            _input_keepalive: input_tx,
            focus_state: focus::FocusWatchdogCoordinator::new(
                local,
                status.clone(),
                1,
                dir.path().join("focus.generation"),
                FocusWatchdog::default(),
            ),
            seq: 0,
            pending: Vec::new(),
            last_input: HashMap::new(),
            watchdog,
            focus_announce,
            outputs_announce,
            edge_state: edge::EdgeCoordinator::new(None),
            inbound_held: HashMap::new(),
            session_state: session_state::SessionGateCoordinator::new(SessionGate::default(), 0),
            leases: LeaseBook::with_conflict_mode(settings.conflict_mode),
            last_input_reject: None,
            seat: "seat-test".to_owned(),
            conflict_cooldown_ms: settings.conflict_cooldown_ms,
            conflict_pointer_preempts: settings.conflict_pointer_preempts,
            conflict_mode: settings.conflict_mode,
            clipboard: crate::clipboard::ClipboardCoordinator::new(
                limina_proto::ClipboardMode::Off,
                false,
                local,
                status.clone(),
                Some(mesh.clone()),
                clipboard_gate_tx,
                Arc::new(crate::bulk::BulkCoordinator::new(None)),
            ),
            calibration: calibration::CalibrationCoordinator::default(),
            shutdown_requested: false,
            shutdown: None,
            drained: None,
            settings_path: dir.path().join("settings.toml"),
            settings,
            shortcut_filter: InboundShortcutFilter::new(Vec::new()),
            pointer_scaler: PointerScaler::default(),
            peer_pointer_scalers: HashMap::new(),
            events_tx,
            pending_lease: None,
            input_telemetry: InputTelemetry::default(),
            pending_input_ack: None,
            last_remote_pointer_at: None,
            last_local_pointer_at: None,
            released_outbounds: Vec::new(),
            presence_events: Vec::new(),
            presence_broadcast_mesh: Vec::new(),
            topology_sent: Vec::new(),
        };
        TestNode { runtime, dir }
    }

    fn valid_identity(seed: u8) -> (PeerId, Vec<u8>) {
        let tls = limina_tls::TlsIdentity::from_ed25519_key([seed; 32]).expect("test TLS identity");
        let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(tls.cert_der())
            .expect("valid test certificate");
        (peer, tls.cert_der().to_vec())
    }

    fn peer_record(peer: PeerId, cert: Vec<u8>, name: &str, network: &str) -> PeerRecord {
        PeerRecord::new_with_cert(peer, name, cert)
            .expect("peer record")
            .with_network(network.to_owned())
            .expect("network membership")
    }

    fn create_active(runtime: &mut Runtime, name: &str) -> String {
        let network = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active(name)
            .expect("active network");
        runtime.network.sync_active_network();
        network
    }

    #[tokio::test]
    async fn topology_message_persists_member_update_and_alignments() {
        let TestNode { mut runtime, dir } = test_node().await;
        runtime.network.network_presence = NetworkPresence::Active;
        let local = runtime.local;
        let network = create_active(&mut runtime, "home");
        let (member, cert) = valid_identity(0x91);
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(peer_record(member, cert, "node-member", &network))
            .expect("store member");

        let mut base = limina_layout::Topology::empty(local, "test-node");
        base.upsert_node(member, "node-member")
            .expect("member node");
        let base_announce = base.announcement();
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(base_announce.clone())
            .expect("store base topology");

        let mut graph =
            limina_layout::Topology::from_announcement(base_announce.clone()).expect("graph");
        let mut updated = graph
            .upsert_node(member, "member-renamed")
            .expect("rename member")
            .expect("changed");
        updated.author = member;
        assert!(updated.revision > base_announce.revision);

        runtime
            .on_topology_message(member, network.clone(), updated.clone())
            .await;

        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        let applied = state.topology().expect("topology").announcement();
        assert_eq!(applied.revision, updated.revision);
        let member_node = applied
            .nodes
            .iter()
            .find(|node| node.peer == member)
            .expect("updated member");
        assert_eq!(member_node.name, "member-renamed");
        drop(state);

        let stored =
            limina_config::AlignmentStore::load(dir.path().join(limina_config::ALIGNMENT_FILE))
                .expect("alignment store");
        assert_eq!(stored.network_id(), network);
    }

    #[tokio::test]
    async fn snapshot_updates_member_record_and_adds_new_member() {
        let mut node = test_node().await;
        let runtime = &mut node.runtime;
        runtime.network.network_presence = NetworkPresence::Active;
        let local = runtime.local;
        let network = create_active(runtime, "home");
        let (sender, sender_cert) = valid_identity(0x92);
        let sender_record = peer_record(sender, sender_cert.clone(), "node-old", &network);
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(sender_record)
            .expect("store sender");
        let epoch = {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state.add_member(sender, "node-old").expect("add sender");
            state.membership_epoch()
        };
        let (new_peer, new_cert) = valid_identity(0x93);
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record")
        .with_network(network.clone())
        .expect("local membership");
        let updated_sender = peer_record(sender, sender_cert, "node-new", &network);
        let new_record = peer_record(new_peer, new_cert, "node-added", &network);
        runtime
            .on_network_snapshot(
                sender,
                network.clone(),
                epoch + 1,
                vec![
                    member_info(&local_record),
                    member_info(&updated_sender),
                    member_info(&new_record),
                ],
                None,
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.membership_epoch(), epoch + 1);
        let topology = state.topology().expect("topology");
        assert!(
            topology
                .nodes()
                .iter()
                .any(|node| node.peer == sender && node.name == "node-new")
        );
        assert!(
            topology
                .nodes()
                .iter()
                .any(|node| node.peer == new_peer && node.name == "node-added")
        );
        drop(state);
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert_eq!(
            store.get_in(&network, sender).expect("sender record").name,
            "node-new"
        );
        assert!(store.contains_in(&network, new_peer));
    }

    #[tokio::test]
    async fn newer_snapshot_removes_offline_member_and_tombstones_it() {
        let mut node = test_node().await;
        let runtime = &mut node.runtime;
        runtime.network.network_presence = NetworkPresence::Active;
        let local = runtime.local;
        let network = create_active(runtime, "home");
        let (sender, sender_cert) = valid_identity(0x94);
        let (offline, offline_cert) = valid_identity(0x95);
        let sender_record = peer_record(sender, sender_cert, "node-sender", &network);
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(sender_record.clone())
            .expect("store sender");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(peer_record(offline, offline_cert, "node-offline", &network))
            .expect("store offline");
        let epoch = {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state.add_member(sender, "node-sender").expect("add sender");
            state
                .add_member(offline, "node-offline")
                .expect("add offline");
            state.membership_epoch()
        };
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record")
        .with_network(network.clone())
        .expect("local membership");
        runtime
            .on_network_snapshot(
                sender,
                network.clone(),
                epoch + 1,
                vec![member_info(&local_record), member_info(&sender_record)],
                None,
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.membership_epoch(), epoch + 1);
        assert!(state.removed_members().contains(&offline));
        let nodes: HashSet<PeerId> = state
            .topology()
            .expect("topology")
            .nodes()
            .iter()
            .map(|node| node.peer)
            .collect();
        assert!(nodes.contains(&local));
        assert!(nodes.contains(&sender));
        assert!(!nodes.contains(&offline));
        drop(state);
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(!store.contains_in(&network, offline));
        assert!(store.contains_in(&network, sender));
    }

    #[tokio::test]
    async fn stale_topology_revision_is_rejected_without_state_change() {
        let mut node = test_node().await;
        let runtime = &mut node.runtime;
        runtime.network.network_presence = NetworkPresence::Active;
        let local = runtime.local;
        let network = create_active(runtime, "home");
        let base = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("base topology")
            .announcement();
        let mut graph =
            limina_layout::Topology::from_announcement(base.clone()).expect("base graph");
        let first = graph
            .set_position(local, local, 100, 20)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(first, network.clone(), base.revision, reply_tx)
            .await;
        assert!(reply_rx.await.expect("reply").ok);
        let before = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        assert!(before.revision > base.revision);

        let mut stale_graph =
            limina_layout::Topology::from_announcement(before.clone()).expect("graph");
        let stale = stale_graph
            .set_position(local, local, 500, 500)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(stale, network.clone(), base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::TopologyRejected));
        assert!(reply.message.contains("revision"), "{}", reply.message);
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .expect("topology")
                .announcement(),
            before
        );
    }

    #[tokio::test]
    async fn alignment_persistence_failure_rolls_back_topology_and_recovers() {
        let TestNode { mut runtime, dir } = test_node().await;
        runtime.network.network_presence = NetworkPresence::Active;
        let local = runtime.local;
        let network = create_active(&mut runtime, "home");
        let base = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("base topology")
            .announcement();
        let alignment_path = dir.path().join(limina_config::ALIGNMENT_FILE);
        std::fs::create_dir_all(&alignment_path).expect("block alignment path");
        let mut graph =
            limina_layout::Topology::from_announcement(base.clone()).expect("base graph");
        let updated = graph
            .set_position(local, local, 140, 30)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(updated, network.clone(), base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::TopologyRejected));
        assert!(reply.message.contains("alignment"), "{}", reply.message);
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .expect("topology")
                .announcement(),
            base
        );
        let networks =
            NetworkStore::load(dir.path().join("networks.toml")).expect("reload networks");
        assert_eq!(
            networks
                .get(&network)
                .expect("network record")
                .topology
                .as_ref()
                .expect("persisted topology"),
            &base
        );

        std::fs::remove_dir_all(&alignment_path).expect("remove blocker");
        let mut retry_graph =
            limina_layout::Topology::from_announcement(base.clone()).expect("base graph");
        let retry = retry_graph
            .set_position(local, local, 140, 30)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(retry.clone(), network.clone(), base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("reply");
        assert!(reply.ok, "{reply:?}");
        let applied = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        assert_eq!(applied.revision, retry.revision);
        let alignment =
            limina_config::AlignmentStore::load(alignment_path).expect("alignment store");
        assert_eq!(alignment.network_id(), network);
    }

    #[tokio::test]
    async fn offline_handshake_timeout_does_not_pollute_last_peer_error() {
        let TestNode { mut runtime, .. } = test_node().await;
        let peer = PeerId([0x47; 16]);
        let timeout = limina_proto::LastPeerError {
            code: PeerErrorCode::TlsHandshake,
            peer_id: Some(hex(&peer.0)),
            peer_version: None,
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 1,
        };
        runtime
            .on_mesh_event(MeshEvent::HandshakeFailed {
                peer: Some(peer),
                network: "net".to_owned(),
                error: timeout,
            })
            .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .last_peer_error
                .is_none(),
            "offline timeout must not populate last_peer_error"
        );
        let previous = limina_proto::LastPeerError {
            code: PeerErrorCode::VersionMismatch,
            peer_id: Some(hex(&peer.0)),
            peer_version: Some("0.5.0".to_owned()),
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 2,
        };
        runtime
            .shared_status
            .lock()
            .expect("status mutex")
            .last_peer_error = Some(previous.clone());
        let retry_timeout = limina_proto::LastPeerError {
            code: PeerErrorCode::TlsHandshake,
            peer_id: Some(hex(&peer.0)),
            peer_version: None,
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 3,
        };
        runtime
            .on_mesh_event(MeshEvent::HandshakeFailed {
                peer: Some(peer),
                network: "net".to_owned(),
                error: retry_timeout,
            })
            .await;
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .last_peer_error,
            Some(previous),
            "offline retries must not overwrite the previous real peer error"
        );
        let version_error = limina_proto::LastPeerError {
            code: PeerErrorCode::VersionMismatch,
            peer_id: Some(hex(&peer.0)),
            peer_version: Some("0.4.0".to_owned()),
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 4,
        };
        runtime
            .on_mesh_event(MeshEvent::HandshakeFailed {
                peer: Some(peer),
                network: "net".to_owned(),
                error: version_error.clone(),
            })
            .await;
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .last_peer_error,
            Some(version_error),
            "real handshake errors still update last_peer_error"
        );
    }

    #[tokio::test]
    async fn failed_state_store_transaction_restores_memory_and_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = PeerId([0x44; 16]);
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let networks = NetworkState::load(
            NetworkStore::load(dir.path().join("networks.toml")).expect("network store"),
            local,
        )
        .expect("network state");
        let networks = Arc::new(Mutex::new(networks));
        let network = networks
            .lock()
            .expect("network state mutex")
            .create_active("home")
            .expect("create network");
        let (peer, cert) = valid_identity(0x96);
        let record = peer_record(peer, cert.clone(), "node-x", &network);
        let result = persist_state_and_store(&networks, &store, {
            let network = network.clone();
            move |state, store| {
                state
                    .rename(&network, "renamed")
                    .map_err(|err| persist_failure(format!("rename failed: {err}")))?;
                store
                    .upsert(record)
                    .map_err(|err| persist_failure(format!("peer failed: {err}")))?;
                Err::<(), PersistFailure>(persist_failure("injected failure"))
            }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            networks
                .lock()
                .expect("network state mutex")
                .store()
                .get(&network)
                .expect("network record")
                .name,
            "home"
        );
        assert!(
            !store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network, peer)
        );
        let reloaded_store =
            PeerStore::load(dir.path().join("peers.toml")).expect("reload peer store");
        assert!(!reloaded_store.contains_in(&network, peer));
        let reloaded_networks =
            NetworkStore::load(dir.path().join("networks.toml")).expect("reload network store");
        assert_eq!(
            reloaded_networks
                .get(&network)
                .expect("network record")
                .name,
            "home"
        );

        let recovered = persist_state_and_store(&networks, &store, {
            let network = network.clone();
            move |state, store| {
                state
                    .rename(&network, "recovered")
                    .map_err(|err| persist_failure(format!("rename failed: {err}")))?;
                store
                    .upsert(peer_record(peer, cert, "node-x", &network))
                    .map_err(|err| persist_failure(format!("peer failed: {err}")))?;
                Ok::<(), PersistFailure>(())
            }
        })
        .await;
        assert!(recovered.is_ok());
        assert_eq!(
            networks
                .lock()
                .expect("network state mutex")
                .store()
                .get(&network)
                .expect("network record")
                .name,
            "recovered"
        );
        assert!(
            store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network, peer)
        );
    }

    #[test]
    fn same_epoch_merge_preserves_winner_hidden_outputs() {
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let mut winner = limina_layout::Topology::empty(local, "local");
        winner.upsert_node(remote, "desk").expect("remote");
        winner
            .set_hidden_outputs(local, local, &[0])
            .expect("hide local")
            .expect("changed");
        winner
            .set_hidden_outputs(local, remote, &[2, 1])
            .expect("hide remote")
            .expect("changed");
        let winner = winner.announcement();

        let mut loser = limina_layout::Topology::empty(local, "local");
        loser.upsert_node(remote, "desk").expect("remote");
        let loser = loser.announcement();
        assert!(winner.revision > loser.revision);

        let merged = merge_same_epoch_topology(
            Some(&winner),
            Some(&loser),
            &std::collections::HashMap::new(),
            local,
            "local",
            NodePresence::Active,
        )
        .expect("merged topology");
        let local_node = merged
            .nodes
            .iter()
            .find(|node| node.peer == local)
            .expect("local node");
        assert_eq!(local_node.hidden_outputs, vec![0]);
        let remote_node = merged
            .nodes
            .iter()
            .find(|node| node.peer == remote)
            .expect("remote node");
        assert_eq!(remote_node.hidden_outputs, vec![1, 2]);
    }
}
