use super::*;
use crate::runtime_support::{
    lock_chord_held, lock_chord_trigger, peer_scale_key, remote_lock_should_send, sas_chord_held,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct EdgePosition {
    pub along: u16,
    pub position: Option<i32>,
}

const EDGE_PREPARE_COOLDOWN: Duration = Duration::from_secs(5);

async fn send_sas_after_release(
    helper: &Option<HelperHandle>,
    send: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if !release_all_ordered(helper).await {
        return Err(std::io::Error::other(
            "helper did not confirm ReleaseAll before SendSAS",
        ));
    }
    send()
}

#[cfg(test)]
thread_local! {
    static TEST_REMOTE_LOCK_TARGET: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

fn remote_lock_target_is_windows() -> bool {
    #[cfg(test)]
    if let Some(value) = TEST_REMOTE_LOCK_TARGET.with(std::cell::Cell::get) {
        return value;
    }
    cfg!(windows)
}

#[cfg(test)]
pub(super) struct RemoteLockTestTarget(Option<bool>);

#[cfg(test)]
impl RemoteLockTestTarget {
    pub(super) fn set(value: bool) -> Self {
        let previous = TEST_REMOTE_LOCK_TARGET.with(|slot| slot.replace(Some(value)));
        Self(previous)
    }
}

#[cfg(test)]
impl Drop for RemoteLockTestTarget {
    fn drop(&mut self) {
        TEST_REMOTE_LOCK_TARGET.with(|slot| slot.set(self.0));
    }
}

pub(super) fn scale_outbound_scroll(
    runtime: &mut Runtime,
    target: PeerId,
    epoch: u64,
    events: &mut Vec<InputEvent>,
) {
    let mut key_buffer = [0u8; 32];
    let key = peer_scale_key(&target.0, &mut key_buffer);
    let scale_milli = runtime
        .settings
        .peer_scroll_scales
        .get(key)
        .copied()
        .unwrap_or(1000);
    let invert = runtime
        .settings
        .peer_natural_scroll
        .get(key)
        .copied()
        .unwrap_or(false);
    runtime
        .input_telemetry
        .apply_outbound_scroll(target, epoch, scale_milli, invert, events);
}

/// Global coordinate where the pointer leaves a local output through
/// `side`. The perpendicular component follows the normalized `along`
/// report; the edge component is the exact output boundary.
pub(super) fn edge_global_exit(
    runtime: &Runtime,
    output: u16,
    side: Side,
    along: u16,
    position: Option<i32>,
) -> (Option<i32>, Option<i32>) {
    let Some((node_x, node_y)) = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .topology()
        .and_then(|topology| {
            topology
                .nodes()
                .iter()
                .find(|node| node.peer == runtime.local)
                .map(|node| (node.x, node.y))
        })
    else {
        return (None, None);
    };
    let Some((x, y, width, height)) = output_rect(&runtime.network.layout, output) else {
        return (None, None);
    };
    let along = i32::from(along.min(1000));
    let width = i32::from(width);
    let height = i32::from(height);
    let raw = position.map(|value| value.max(0));
    let local_x = raw
        .map(|value| value.min(width.saturating_sub(1)))
        .unwrap_or_else(|| along * width / 1000);
    let local_y = raw
        .map(|value| value.min(height.saturating_sub(1)))
        .unwrap_or_else(|| along * height / 1000);
    let (global_x, global_y) = match side {
        Side::Left => (node_x + x, node_y + y + local_y),
        Side::Right => (node_x + x + width, node_y + y + local_y),
        Side::Top => (node_x + x + local_x, node_y + y),
        Side::Bottom => (node_x + x + local_x, node_y + y + height),
    };
    (Some(global_x), Some(global_y))
}

fn return_warp_entry(
    runtime: &Runtime,
    target: PeerId,
    source_output: &OutputAnnounce,
    target_output_id: Option<u16>,
    target_side: Side,
    global_x: i32,
    global_y: i32,
) -> Option<(i32, i32)> {
    let source_side = target_side.opposite();
    let (source_node_x, source_node_y, target_node_x, target_node_y, aligned) = {
        let state = runtime
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let topology = state.topology()?;
        let source_node = topology
            .nodes()
            .iter()
            .find(|node| node.peer == runtime.local)?;
        let target_node = topology.nodes().iter().find(|node| node.peer == target)?;
        (
            source_node.x,
            source_node.y,
            target_node.x,
            target_node.y,
            topology.aligned(),
        )
    };
    let target_output = target_output_id.and_then(|id| {
        runtime
            .network
            .peer_outputs
            .get(&target)
            .and_then(|(_, outputs)| outputs.iter().find(|output| output.id == id))
            .cloned()
    });
    let source_global = OutputAnnounce {
        id: source_output.id,
        x: source_node_x + source_output.x,
        y: source_node_y + source_output.y,
        width: source_output.width,
        height: source_output.height,
        scale_milli: source_output.scale_milli,
        seat: source_output.seat.clone(),
    };
    let target_global = target_output.clone().map(|output| OutputAnnounce {
        id: output.id,
        x: target_node_x + output.x,
        y: target_node_y + output.y,
        width: output.width,
        height: output.height,
        scale_milli: output.scale_milli,
        seat: output.seat,
    });
    let perpendicular = match source_side {
        Side::Left | Side::Right => global_y,
        Side::Top | Side::Bottom => global_x,
    };
    let calibrated = target_output.as_ref().and_then(|target_local| {
        let state = runtime
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let topology = state.topology()?;
        let active = state.active().unwrap_or("");
        let source_end = limina_layout::SeamEnd {
            peer: runtime.local,
            output: source_output.id,
            side: source_side,
        };
        let target_end = limina_layout::SeamEnd {
            peer: target,
            output: target_local.id,
            side: target_side,
        };
        let key = limina_layout::SeamKey::new(source_end, target_end);
        let calibration = topology.calibration(&key)?;
        let output_for = |end: limina_layout::SeamEnd| {
            if end.peer == runtime.local {
                Some(source_output.clone())
            } else if end.peer == target && end.output == target_local.id {
                Some(target_local.clone())
            } else {
                None
            }
        };
        let (first, second) = (output_for(key.first)?, output_for(key.second)?);
        let geometry = limina_layout::GeometryFingerprint::new(active, &first, &second);
        if calibration.is_stale(&geometry) {
            return None;
        }
        let target_coordinate = match source_side {
            Side::Left | Side::Right => global_y - target_node_y - target_local.y,
            Side::Top | Side::Bottom => global_x - target_node_x - target_local.x,
        } as f64;
        let source_coordinate = calibration.map_from(target_end, target_coordinate)?;
        let origin = match source_side {
            Side::Left | Side::Right => source_node_y + source_output.y,
            Side::Top | Side::Bottom => source_node_x + source_output.x,
        };
        Some(origin + source_coordinate.round() as i32)
    });
    let has_calibration = calibrated.is_some();
    let perpendicular = calibrated.unwrap_or(perpendicular);
    let (source_start, source_end) = match source_side {
        Side::Left | Side::Right => (
            source_node_y + source_output.y,
            source_node_y + source_output.y + i32::from(source_output.height),
        ),
        Side::Top | Side::Bottom => (
            source_node_x + source_output.x,
            source_node_x + source_output.x + i32::from(source_output.width),
        ),
    };
    let mapped = if aligned || has_calibration {
        // Aligned topology and explicit seam calibration already express the
        // crossing in source-global coordinates; only uncalibrated unaligned
        // topology needs the proportional fallback mapping.
        perpendicular.clamp(source_start, source_end)
    } else {
        target_global
            .as_ref()
            .and_then(|target| {
                map_overlap_position(&source_global, source_side, target, perpendicular)
            })
            .unwrap_or_else(|| perpendicular.clamp(source_start, source_end))
    };
    let source_origin = match source_side {
        Side::Left | Side::Right => source_node_y + source_output.y,
        Side::Top | Side::Bottom => source_node_x + source_output.x,
    };
    let local = (mapped - source_origin).clamp(
        0,
        match source_side {
            Side::Left | Side::Right => i32::from(source_output.height).saturating_sub(1),
            Side::Top | Side::Bottom => i32::from(source_output.width).saturating_sub(1),
        },
    );
    let width = i32::from(source_output.width.max(17));
    let height = i32::from(source_output.height.max(17));
    Some(match target_side {
        Side::Left => (width - 9, local),
        Side::Right => (8, local),
        Side::Top => (local, height - 9),
        Side::Bottom => (local, 8),
    })
}

/// A remote Ctrl+Alt+Del chord transports the SAS intent over the mesh. The
/// local service can only satisfy it when explicitly enabled and both
/// enterprise policy switches allow SendSAS. Arming happens before any await
/// so duplicate frames cannot fire twice.
fn prepare_remote_sas(runtime: &mut Runtime, source: PeerId) -> bool {
    let chord = runtime
        .inbound_held
        .get(&source)
        .is_some_and(|held| sas_chord_held(held.keys()));
    if !chord {
        runtime.input_telemetry.sas_armed.remove(&source);
        return false;
    }
    if !runtime.settings.remote_sas
        || !runtime.settings.allow_admin_windows
        || !runtime.input_telemetry.service_mode
    {
        return false;
    }
    runtime.input_telemetry.sas_armed.insert(source)
}

#[cfg(test)]
pub(super) async fn maybe_send_remote_sas_with(
    runtime: &mut Runtime,
    source: PeerId,
    send: impl FnOnce() -> std::io::Result<()>,
) {
    if !prepare_remote_sas(runtime, source) {
        return;
    }
    if let Err(err) = send_sas_after_release(&runtime.helper, send).await {
        tracing::warn!(%err, "remote Ctrl+Alt+Del was not sent");
    }
}

async fn send_default_remote_sas(runtime: &mut Runtime) {
    if let Err(err) = send_sas_after_release(&runtime.helper, crate::platform::send_sas).await {
        tracing::warn!(%err, "remote Ctrl+Alt+Del was not sent");
    }
}

pub(super) fn next_input_sequence(runtime: &mut Runtime, epoch: u64) -> u64 {
    if runtime.input_telemetry.outbound_seq_epoch != Some(epoch) {
        runtime.input_telemetry.outbound_seq_epoch = Some(epoch);
        runtime.seq = 0;
    }
    runtime.seq = runtime.seq.saturating_add(1);
    runtime.seq
}

pub(super) fn next_pointer_sequence(runtime: &mut Runtime, epoch: u64) -> u64 {
    if runtime.input_telemetry.pointer_seq_epoch != Some(epoch) {
        runtime.input_telemetry.pointer_seq_epoch = Some(epoch);
        runtime.input_telemetry.pointer_seq = 0;
    }
    runtime.input_telemetry.pointer_seq = runtime.input_telemetry.pointer_seq.saturating_add(1);
    runtime.input_telemetry.pointer_seq
}

fn next_local_sequence(runtime: &mut Runtime) -> u64 {
    runtime.input_telemetry.local_seq = runtime.input_telemetry.local_seq.saturating_add(1);
    runtime.input_telemetry.local_seq
}

pub(super) async fn send_local_helper_batch(runtime: &mut Runtime, events: Vec<InputEvent>) {
    let seq = next_local_sequence(runtime);
    send_helper(
        &runtime.helper,
        HelperCommand::Apply(InputBatch {
            epoch: runtime.focus_state.generation,
            seq,
            events,
        }),
    )
    .await;
}

fn absolute_warp_for(
    runtime: &Runtime,
    side: &str,
    along: u16,
    output_id: u16,
    entry: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    if !cfg!(windows) {
        return None;
    }
    let outputs = runtime
        .network
        .layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .outputs()
        .to_vec();
    crate::helper_bridge::physical_absolute_warp_position(side, along, output_id, &outputs, entry)
}

fn peer_is_online(runtime: &Runtime, target: PeerId) -> bool {
    if target == runtime.local || !runtime.network.connected.contains(&target) {
        return false;
    }
    let state = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .topology()
        .is_none_or(|topology| topology.presence(target) == Some(NodePresence::Active))
}

async fn jump_to_peer(runtime: &mut Runtime, target: PeerId) {
    if !peer_is_online(runtime, target) || runtime.pending_lease.is_some() {
        return;
    }
    if runtime
        .outbound_active()
        .is_some_and(|lease| lease.target == target)
        && runtime.leases.outbound().is_some()
    {
        return;
    }
    if runtime.leases.outbound().is_some() {
        runtime.stop_outbound().await;
    }
    let (reply, _drop) = oneshot::channel();
    runtime.on_operate(hex(&target.0), reply).await;
}

pub(super) async fn enable_game_mode(runtime: &mut Runtime) -> Result<(), &'static str> {
    let Some(lease) = runtime
        .outbound_active()
        .filter(|lease| runtime.network.connected.contains(&lease.target))
    else {
        return Err("game mode requires an active outbound target");
    };
    if runtime.network.network_presence != NetworkPresence::Active {
        return Err("game mode is unavailable while away");
    }
    if runtime.input_telemetry.game_mode.enable(lease.target) {
        runtime
            .flush_outbound_pointer(true, lease.target, lease.epoch)
            .await;
        runtime.send_lease_policy(lease.target, lease.epoch).await;
        runtime.refresh_runtime_status();
        tracing::info!(
            target: "limina_node::runtime",
            peer = %hex(&lease.target.0),
            "relative pointer mode enabled"
        );
    }
    Ok(())
}

pub(super) async fn exit_game_mode(runtime: &mut Runtime) {
    let Some(previous) = runtime.input_telemetry.game_mode.disable() else {
        return;
    };
    if let Some(lease) = runtime
        .outbound_active()
        .filter(|lease| lease.target == previous)
    {
        runtime.send_lease_policy(lease.target, lease.epoch).await;
    }
    runtime.refresh_runtime_status();
    tracing::info!(
        target: "limina_node::runtime",
        peer = %hex(&previous.0),
        "relative pointer mode cleared"
    );
}

pub(super) async fn set_game_mode(
    runtime: &mut Runtime,
    enabled: bool,
) -> Result<(), &'static str> {
    if enabled {
        enable_game_mode(runtime).await
    } else {
        exit_game_mode(runtime).await;
        Ok(())
    }
}

async fn execute_action_hotkey(runtime: &mut Runtime, action: limina_proto::HotkeyAction) {
    match action {
        limina_proto::HotkeyAction::JumpPeer { peer_id } => {
            if let Some(target) = parse_peer(&peer_id) {
                jump_to_peer(runtime, target).await;
            }
        }
        limina_proto::HotkeyAction::NextPeer => {
            let online = {
                let state = runtime
                    .network
                    .network_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                crate::action_hotkeys::online_peers(
                    runtime.local,
                    &runtime.network.connected,
                    state.topology(),
                )
            };
            let current = runtime.outbound_active().map(|lease| lease.target);
            if let Some(target) = crate::action_hotkeys::next_peer(&online, current) {
                jump_to_peer(runtime, target).await;
            }
        }
        limina_proto::HotkeyAction::ReturnHome => runtime.reclaim_local_focus().await,
        limina_proto::HotkeyAction::ToggleEdgeSuppress => {
            if runtime.focus_state.focus == runtime.local && runtime.pending_lease.is_none() {
                suppress::toggle_local(runtime, false);
            } else {
                suppress::toggle_remote_target(runtime).await;
            }
        }
        limina_proto::HotkeyAction::ToggleCapture => {
            let (reply, _drop) = oneshot::channel();
            if runtime.session_state.session.capture_intent == CaptureIntent::On {
                runtime.on_capture_off(reply).await;
            } else {
                runtime.on_capture_on(reply).await;
            }
        }
        limina_proto::HotkeyAction::ToggleGameMode => {
            if runtime.input_telemetry.game_mode.is_active() {
                exit_game_mode(runtime).await;
            } else {
                let _ = enable_game_mode(runtime).await;
            }
        }
    }
}

async fn execute_action_hotkeys(runtime: &mut Runtime, actions: Vec<limina_proto::HotkeyAction>) {
    for action in actions {
        execute_action_hotkey(runtime, action).await;
    }
}

pub(super) fn active_inbound_modifiers(runtime: &Runtime, now_ms: u64) -> u8 {
    runtime
        .inbound_held
        .iter()
        .filter(|(peer, _)| {
            runtime
                .leases
                .inbound_for(**peer)
                .is_some_and(|lease| !lease.is_expired(now_ms))
        })
        .fold(0, |mask, (_, held)| {
            mask | limina_node::edge_policy::inbound_modifier_mask(held.keys())
        })
}

impl Runtime {
    pub(super) fn inbound_policy_for(
        &self,
        source: PeerId,
        epoch: u64,
    ) -> Option<PointerLeasePolicy> {
        let now = Self::now_ms();
        let lease = self.leases.inbound_for(source)?;
        if lease.epoch != epoch || lease.is_expired(now) {
            return None;
        }
        self.edge_state.inbound_policy(source, epoch)
    }

    pub(super) fn inbound_policy_for_lease(&self, source: PeerId) -> Option<PointerLeasePolicy> {
        let lease = self.leases.inbound_for(source)?;
        self.inbound_policy_for(source, lease.epoch)
    }

    pub(super) fn operator_pointer_policy(&self, target: PeerId) -> PointerLeasePolicy {
        let mut key_buffer = [0u8; 32];
        let key = peer_scale_key(&target.0, &mut key_buffer);
        let default_milli = (self.settings.pointer_scale * 1000.0)
            .round()
            .clamp(200.0, 5000.0) as u16;
        let pointer_scale_milli = self
            .settings
            .peer_pointer_scales
            .get(key)
            .copied()
            .unwrap_or(default_milli)
            .clamp(200, 5000);
        let policy = PointerLeasePolicy {
            edge_push_px: Some(self.settings.edge_push_px),
            edge_dwell_ms: Some(self.settings.edge_dwell_ms),
            corner_deadzone_px: Some(self.settings.corner_deadzone_px),
            pointer_scale_milli: Some(pointer_scale_milli),
            pause_edge_while_modifier_held: self.settings.pause_edge_while_modifier_held,
            suppress_edges: Some(false),
        };
        crate::game_mode::policy_for_target(
            policy,
            self.input_telemetry.game_mode.is_active_for(target),
        )
    }

    pub(super) async fn send_lease_policy(&self, target: PeerId, epoch: u64) {
        let policy = self.operator_pointer_policy(target);
        self.mesh
            .send(
                target,
                MeshMessage::LeasePolicy {
                    target: hex(&target.0),
                    source: hex(&self.local.0),
                    epoch,
                    edge_push_px: policy.edge_push_px,
                    edge_dwell_ms: policy.edge_dwell_ms,
                    corner_deadzone_px: policy.corner_deadzone_px,
                    pointer_scale_milli: policy.pointer_scale_milli,
                    pause_edge_while_modifier_held: Some(policy.pause_edge_while_modifier_held),
                    suppress_edges: policy.suppress_edges,
                },
            )
            .await;
    }

    pub(super) fn apply_peer_pointer_scale(&mut self, source: PeerId, events: &mut [InputEvent]) {
        // The active lease carries the source-owned multiplier resolved for
        // this target. Use it exclusively so receiver-local settings cannot
        // double-scale the pointer or make source-side changes invisible.
        let leased_milli = self
            .inbound_policy_for_lease(source)
            .map(PointerLeasePolicy::pointer_scale_milli);
        if let Some(1000) = leased_milli {
            return;
        }
        if let Some(milli) = leased_milli {
            let scale = f64::from(milli) / 1000.0;
            let scaler = self.peer_pointer_scalers.entry(source).or_default();
            if (scaler.scale() - scale).abs() > f64::EPSILON {
                scaler.set_scale(scale);
            }
            scaler.apply(events);
            return;
        }
        let mut key_buffer = [0u8; 32];
        let key = peer_scale_key(&source.0, &mut key_buffer);
        let Some(milli) = self.settings.peer_pointer_scales.get(key).copied() else {
            self.pointer_scaler.apply(events);
            return;
        };
        let scale = f64::from(milli) / 1000.0;
        let scaler = self.peer_pointer_scalers.entry(source).or_default();
        if (scaler.scale() - scale).abs() > f64::EPSILON {
            scaler.set_scale(scale);
        }
        scaler.apply(events);
    }

    pub(super) async fn on_edge_dwell(&mut self, token: u64) {
        let Some(pending) = self.edge_state.pending_edge.as_ref() else {
            return;
        };
        if pending.token != token {
            return;
        }
        let Some(pending) = self.edge_state.pending_edge.take() else {
            return;
        };
        let remote = self
            .edge_state
            .pending_remote_dwell
            .take()
            .filter(|(own_token, _, _)| *own_token == token);
        if let Some((_, source, epoch)) = remote {
            let now = Self::now_ms();
            let still_active = self
                .leases
                .inbound_for(source)
                .is_some_and(|lease| lease.epoch == epoch && !lease.is_expired(now));
            if !still_active {
                let _ = pending.reply.send(Reply::coded(
                    ReplyCode::EdgeDwellCancelled,
                    "remote edge dwell lease is no longer active",
                ));
                self.reset_helper_edge_latch(pending.helper_edge);
                return;
            }
        }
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
        lease_epoch: u64,
    ) {
        let entry = claim_entry_edge(side);
        self.edge_state.entry_edge = entry;
        self.edge_state.entry_edge_armed = false;
        self.edge_state.entry_edge_source = entry.map(|_| source);
        self.edge_state.entry_edge_inward_px = 0;
        if let Some(edge) = entry {
            self.edge_state.entry_edges.insert(source, (edge, false));
            self.edge_state.entry_edges_inward.insert(source, 0);
        } else {
            self.edge_state.entry_edges.remove(&source);
            self.edge_state.entry_edges_inward.remove(&source);
        }
        let Some(side) = side else {
            self.edge_state.clear_warp_state();
            return;
        };
        let warp_generation = lease_epoch as u32;
        let duplicate_warp =
            self.edge_state
                .last_warp
                .as_ref()
                .is_some_and(|(at, previous, generation)| {
                    previous == side
                        && *generation == warp_generation
                        && at.elapsed() < Duration::from_millis(40)
                });
        if duplicate_warp {
            self.edge_state.clear_warp_state();
            self.edge_state.edge_suppressed_until =
                Some(Instant::now() + Duration::from_millis(80));
            return;
        }
        self.edge_state.deferred_pointer.clear();
        let workspace = workspace_geometry(&self.network.layout);
        let output = output_rect(&self.network.layout, to_output).unwrap_or(workspace);
        let origin = {
            let state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.topology().and_then(|topology| {
                topology
                    .nodes()
                    .iter()
                    .find(|node| node.peer == self.local)
                    .map(|node| (node.x, node.y))
            })
        };
        let entry = origin.and_then(|(node_x, node_y)| {
            let width = i32::from(output.2.max(17));
            let height = i32::from(output.3.max(17));
            if aligned {
                // Topology positions and output rectangles share one logical
                // canvas; use the exact logical crossing coordinate.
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
                // Unaligned topology positions are advisory; map the
                // normalized along-edge report proportionally on this output.
                let along = i64::from(along.min(1000));
                let proportional = |extent: i32| -> i32 {
                    let mapped = (along * i64::from(extent) / 1000) as i32;
                    mapped.clamp(8, extent - 9)
                };
                match side {
                    "right" => Some((8, proportional(height))),
                    "left" => Some((width - 9, proportional(height))),
                    "top" => Some((proportional(width), height - 9)),
                    "bottom" => Some((proportional(width), 8)),
                    _ => None,
                }
            }
        });
        let warp_epoch = self.focus_state.generation;
        let absolute = absolute_warp_for(self, side, along, to_output, entry);
        let queued = send_helper(
            &self.helper,
            HelperCommand::Warp {
                side: side.to_owned(),
                along,
                generation: warp_generation,
                output,
                workspace,
                entry,
                absolute,
            },
        )
        .await;
        let warp_timeout = self.peer_ack_timeout(source, WARP_PENDING_TIMEOUT);
        self.edge_state
            .arm_warp(warp_generation, warp_epoch, queued, warp_timeout);
        if queued {
            self.edge_state.warp_source = Some(source);
            self.edge_state.last_warp = Some((Instant::now(), side.to_owned(), warp_generation));
            if let Some((x, y)) = entry {
                self.input_telemetry
                    .record_local_cursor(to_output, x, y, output.2, output.3);
            }
        } else {
            tracing::warn!(target: "limina_node::runtime", "warp not queued; cursor stays on the source edge");
        }
        tracing::debug!(target: "limina_node::runtime", peer = %hex(&source.0), side, "inbound warp queued");
    }

    /// Reposition the local cursor when a target returns control through a
    /// real edge using its required exit coordinates.
    pub(super) async fn warp_local_return(
        &mut self,
        target: PeerId,
        side: Side,
        along: u16,
        global_x: i32,
        global_y: i32,
    ) {
        let source_side = side.opposite();
        let selected = {
            let layout = self
                .network
                .layout
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut selected = None;
            for output in layout.outputs() {
                if let Some((peer, to_output)) = layout.resolve(output.id, source_side)
                    && peer == target
                {
                    selected = Some((output.clone(), to_output));
                    break;
                }
            }
            selected
        };
        let source_output = selected.as_ref().map(|(output, _)| output.clone());
        let target_output_id = selected.map(|(_, to_output)| to_output);
        let workspace = workspace_geometry(&self.network.layout);
        let output = source_output
            .as_ref()
            .map(|output| (output.x, output.y, output.width, output.height))
            .unwrap_or(workspace);
        let entry = source_output.as_ref().and_then(|source_output| {
            return_warp_entry(
                self,
                target,
                source_output,
                target_output_id,
                side,
                global_x,
                global_y,
            )
        });
        self.edge_state.deferred_pointer.clear();
        self.edge_state.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        let side = side.as_str().to_owned();
        let warp_generation = self.focus_state.generation as u32;
        let warp_epoch = self.focus_state.generation;
        let output_id = source_output.as_ref().map(|output| output.id).unwrap_or(0);
        let absolute = absolute_warp_for(self, &side, along.min(1000), output_id, entry);
        let queued = send_helper(
            &self.helper,
            HelperCommand::Warp {
                side: side.clone(),
                along: along.min(1000),
                generation: warp_generation,
                output,
                workspace,
                entry,
                absolute,
            },
        )
        .await;
        let warp_timeout = self.peer_ack_timeout(target, WARP_PENDING_TIMEOUT);
        self.edge_state
            .arm_warp(warp_generation, warp_epoch, queued, warp_timeout);
        if queued {
            self.edge_state.warp_source = Some(target);
            self.edge_state.last_warp = Some((Instant::now(), side, warp_generation));
            if let Some((x, y)) = entry
                && let Some(output_id) = target_output_id
                && let Some(output) = source_output.as_ref()
            {
                self.input_telemetry.record_local_cursor(
                    output_id,
                    x,
                    y,
                    output.width,
                    output.height,
                );
            }
        } else {
            tracing::warn!(target: "limina_node::runtime", "return warp not queued; cursor stays on the source edge");
        }
    }

    /// Global workspace position of the pointer on `output`, plus whether the
    /// topology is aligned enough for the target to place the entry precisely.
    pub(super) fn edge_geometry(
        &self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    ) -> (i32, i32, bool) {
        let (node_x, node_y, aligned) = {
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
        let width = i32::from(source_output.2);
        let height = i32::from(source_output.3);
        let raw = position.map(|value| value.max(0));
        let local_x = raw
            .map(|value| value.min(width.saturating_sub(1)))
            .unwrap_or_else(|| i32::from(along.min(1000)) * width / 1000);
        let local_y = raw
            .map(|value| value.min(height.saturating_sub(1)))
            .unwrap_or_else(|| i32::from(along.min(1000)) * height / 1000);
        let (global_x, global_y) = match side {
            Side::Left => (node_x + source_output.0, node_y + source_output.1 + local_y),
            Side::Right => (
                node_x + source_output.0 + width,
                node_y + source_output.1 + local_y,
            ),
            Side::Top => (node_x + source_output.0 + local_x, node_y + source_output.1),
            Side::Bottom => (
                node_x + source_output.0 + local_x,
                node_y + source_output.1 + height,
            ),
        };
        (global_x, global_y, aligned)
    }

    pub(super) async fn on_input_applied(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        seq: u64,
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
        let acknowledged = self.pending_input_ack.as_ref().is_some_and(|pending| {
            pending.peer == peer && pending.epoch == epoch && pending.seq <= seq
        });
        if acknowledged && let Some(pending) = self.pending_input_ack.take() {
            let elapsed_ms = pending
                .sent_at
                .elapsed()
                .as_millis()
                .min(u128::from(u32::MAX)) as u32;
            // Application acknowledgement latency is diagnostic only. Link
            // RTT and timeout estimation come exclusively from mesh Ping/Pong.
            self.input_telemetry.latency.push_back(elapsed_ms);
            if self.input_telemetry.latency.len() > 256 {
                self.input_telemetry.latency.pop_front();
            }
        }
        self.input_telemetry.last_applied = Some((peer, epoch, seq));
    }

    pub(super) async fn on_edge_handoff_probe(
        &mut self,
        output: u16,
        side: Side,
        edge: EdgePosition,
        source: PeerId,
        epoch: u64,
        reply: oneshot::Sender<Reply>,
    ) {
        if self.edge_state.handoff_probe == Some((source, epoch, output, side)) {
            self.edge_state.handoff_probe = None;
        }
        let edge = self
            .edge_state
            .handoff_probe_edge
            .take()
            .filter(|(probe_output, probe_side, _, _)| {
                *probe_output == output && *probe_side == side
            })
            .map(|(_, _, along, position)| EdgePosition { along, position })
            .unwrap_or(edge);
        if std::mem::take(&mut self.edge_state.handoff_probe_cancelled) {
            reject_game_mode_edge(reply);
            return;
        }
        if self.edge_state.suppress.active() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "edge switching is temporarily paused",
            ));
            return;
        }
        if self.network.network_presence != NetworkPresence::Active
            || self
                .edge_state
                .edge_suppressed_until
                .is_some_and(|until| Instant::now() < until)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge crossing expired during the attribution hold",
            ));
            return;
        }
        let Some(resolved) = self.resolve_seam(output, side, edge.position, edge.along) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoPeerOnEdge,
                "no peer on that edge after the attribution hold",
            ));
            return;
        };
        let target = resolved.target;
        let target_output = resolved.target_output;
        if target == self.local || !self.network.connected.contains(&target) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgePeerDisconnected,
                "edge peer is not connected after the attribution hold",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        let Some(lease) = self.leases.inbound_for(source) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
            ));
            return;
        };
        if lease.epoch != epoch || lease.is_expired(now_ms) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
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
        if limina_node::edge_policy::edge_paused_by_modifiers(
            policy.pause_edge_while_modifier_held(),
            self.edge_state.local_modifiers,
            active_inbound_modifiers(self, now_ms),
        ) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "modifier key is down",
            ));
            return;
        }
        let (entry_edge, entry_armed) = self.edge_state.entry_edge_for(lease.source);
        if target_edge_decision(entry_edge, entry_armed, side, lease.source, target)
            != EdgeDecision::RequestHandoff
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
        let along = resolved
            .mapped_coordinate
            .zip(resolved.target_extent)
            .filter(|(_, extent)| *extent > 0.0)
            .map(|(mapped, extent)| ((mapped / extent) * 1000.0).round().clamp(0.0, 1000.0) as u16)
            .unwrap_or(edge.along);
        self.request_target_handoff(
            reply,
            lease,
            target,
            target_output,
            output,
            side,
            along,
            edge.position,
        )
        .await;
    }

    pub(super) async fn apply_capture(&mut self, desired: bool) {
        let enabled = self
            .session_state
            .session
            .session_enabled(self.network.network_presence);
        let was_local_capture = self.session_state.local_capture;
        set_local_capture(
            &self.helper,
            &mut self.session_state.local_capture,
            desired,
            enabled,
        )
        .await;
        if was_local_capture && !self.session_state.local_capture {
            self.session_state.helper_release_grace = true;
        } else if !was_local_capture && self.session_state.local_capture {
            self.session_state.helper_release_grace = false;
        }
    }

    pub(super) fn on_warp_started(&mut self, warp_generation: u32) {
        // Suppress every edge on the target briefly: at a corner the
        // compositor may report the perpendicular edge first, so suppressing
        // only the side opposite the source is not enough. The entry-edge
        // arming rule then decides when a real return is allowed.
        if warp_generation == self.focus_state.generation as u32
            || self.edge_state.warp_generation == Some(warp_generation)
        {
            // Re-arm on the actual helper start as well as queue time: a
            // delayed or reconnected helper can otherwise execute the warp
            // after the initial 80 ms guard has expired.
            self.edge_state.edge_suppressed_until =
                Some(Instant::now() + Duration::from_millis(80));
            let timeout = self
                .edge_state
                .warp_source
                .map_or(WARP_PENDING_TIMEOUT, |source| {
                    self.peer_ack_timeout(source, WARP_PENDING_TIMEOUT)
                });
            self.edge_state
                .refresh_warp_deadline(warp_generation, timeout);
        }
    }

    pub(super) async fn on_edge_prepare(&mut self) {
        // Edge suppression only blocks edge-triggered crossing; manual
        // Operate/TakeFocus remain available.
        let now = Instant::now();
        if self.edge_state.suppress.active()
            || self.edge_state.warp_pending
            || self
                .edge_state
                .edge_suppressed_until
                .is_some_and(|until| now < until)
        {
            return;
        }
        if self
            .edge_state
            .last_edge_prepare_at
            .is_some_and(|last| now.saturating_duration_since(last) < EDGE_PREPARE_COOLDOWN)
        {
            return;
        }
        if self.network.active_network().is_none() || self.network.connected.is_empty() {
            return;
        }
        if self
            .session_state
            .session
            .session_enabled(self.network.network_presence)
            && self.focus_state.focus == self.local
        {
            self.edge_state.last_edge_prepare_at = Some(now);
            tracing::debug!(target: "limina_node::runtime", "edge approach: preparing local devices");
            send_helper(&self.helper, HelperCommand::PrepareLocal).await;
        }
    }

    pub(super) async fn flush_early_pointer(&mut self, source: PeerId, epoch: u64) {
        let expected = epoch;
        let mut early = Vec::new();
        let mut remaining = Vec::new();
        for (candidate, peer, at, events) in std::mem::take(&mut self.edge_state.early_pointer) {
            if candidate == expected && peer == source {
                early.extend(events);
            } else {
                remaining.push((candidate, peer, at, events));
            }
        }
        self.edge_state.early_pointer = remaining;
        if early.is_empty() {
            return;
        }
        self.apply_peer_pointer_scale(source, &mut early);
        if self.edge_state.warp_pending {
            let room = 2048usize.saturating_sub(self.edge_state.deferred_pointer.len());
            self.edge_state
                .deferred_pointer
                .extend(early.into_iter().take(room));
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
        let Some((_, _, width, height)) = output_rect(&self.network.layout, output) else {
            return false;
        };
        let extent = i32::from(match side {
            Side::Left | Side::Right => height,
            Side::Top | Side::Bottom => width,
        });
        let deadzone_px = if self.remote_pointer_attributed() {
            self.edge_state
                .active_inbound_lease_for_edge(&self.leases, Self::now_ms())
                .and_then(|lease| self.inbound_policy_for(lease.source, lease.epoch))
                .map(|policy| policy.corner_deadzone_px(self.settings.corner_deadzone_px))
                .unwrap_or(self.settings.corner_deadzone_px)
        } else {
            self.settings.corner_deadzone_px
        };
        in_corner_deadzone(along, extent, deadzone_px)
    }

    pub(super) async fn on_local_activity(&mut self, key: bool) {
        self.input_telemetry.mark_activity(Self::now_ms());
        if !key {
            // Pointer activity from a local device overrides remote-edge
            // attribution even when it does not preempt the inbound lease.
            self.last_local_pointer_at = Some(Instant::now());
            if self.edge_state.pending_remote_push.is_some() {
                self.cancel_pending_remote_push(Reply::coded(
                    ReplyCode::EdgeDwellCancelled,
                    "local pointer activity",
                ));
            }
            if self.edge_state.pending_remote_dwell.is_some() {
                self.cancel_pending_edge();
            }
        }
        // A local pointer frame that lands while a remote handoff is waiting
        // for its source is ambiguous: the compositor Edge may have come from
        // that local device. Cancel the handoff and take the target local
        // instead of retargeting the source to a screen the user did not aim
        // at. Normal local pointer behavior is unchanged outside this window.
        let pointer_cancels_handoff = !key && self.edge_state.handoff.target.is_pending();
        if self.conflict_mode == limina_config::ConflictMode::BlendConcurrent {
            if pointer_cancels_handoff {
                // A local pointer frame makes a pending retarget ambiguous.
                // Cancel the held bridge reply without revoking the inbound
                // lease, rejecting input as LocalInput, or arming cooldown.
                self.edge_state
                    .reject_target_handoff("local pointer activity");
            }
            return;
        }
        let leases = self.leases.revoke_inbounds_for_local_activity(
            self.conflict_mode,
            key,
            self.conflict_pointer_preempts,
            pointer_cancels_handoff,
            Self::now_ms(),
            self.conflict_cooldown_ms,
        );
        if leases.is_empty() {
            return;
        }
        suppress::clear(self);
        self.edge_state.clear_warp_state();
        self.edge_state.clear_entry_edge();
        self.inbound_held.clear();
        self.input_telemetry.sas_armed.clear();
        self.input_telemetry.lock_armed.clear();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.focus_state.sync_projection(&self.leases);
        self.focus_state.note_focus_transition();
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.clear_rejection();
        for lease in &leases {
            invalidate_input_reorder(self, lease.source);
            self.reject_input(lease.source, lease.epoch, 0, RejectReason::LocalInput)
                .await;
        }
        tracing::info!(target: "limina_node::runtime",
            sources = leases.len(),
            cooldown_ms = self.conflict_cooldown_ms,
            pointer = !key,
            "local input preempted the remote lease"
        );
    }

    pub(super) fn cancel_pending_edge(&mut self) {
        self.edge_state.pending_remote_dwell = None;
        if let Some(pending) = self.edge_state.pending_edge.take() {
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge dwell cancelled",
            ));
            self.reset_helper_edge_latch(pending.helper_edge);
        }
        self.cancel_pending_push(Reply::coded(
            ReplyCode::EdgeDwellCancelled,
            "edge dwell cancelled",
        ));
        self.cancel_pending_remote_push(Reply::coded(
            ReplyCode::EdgeDwellCancelled,
            "edge dwell cancelled",
        ));
    }

    /// A rebound cancel applies to an active dwell, or to a manual/nonzero-dwell
    /// pending lease. A zero-dwell edge claim is already in the network
    /// handshake and must not be torn down by the physical edge bounce.
    pub(super) async fn on_edge_cancel(&mut self) {
        if self.edge_state.helper_edge_held {
            self.edge_state.helper_edge_held = false;
            self.reset_helper_edge_latch(true);
        }
        if self.edge_state.pending_edge.is_some() {
            self.cancel_pending_edge();
        }
        self.cancel_pending_push(Reply::coded(
            ReplyCode::EdgeDwellCancelled,
            "pointer left the edge",
        ));
        self.cancel_pending_remote_push(Reply::coded(
            ReplyCode::EdgeDwellCancelled,
            "pointer left the edge",
        ));
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.cancel_on_edge_cancel)
        {
            self.cancel_pending_lease("edge cancelled").await;
        }
    }

    pub(super) async fn on_warp_completed(&mut self, warp_generation: u32) {
        if !self.edge_state.warp_pending || self.edge_state.warp_generation != Some(warp_generation)
        {
            return;
        }
        self.edge_state.warp_pending = false;
        self.edge_state.warp_generation = None;
        self.edge_state.warp_source = None;
        self.edge_state.warp_deadline = None;
        let warp_epoch = self.edge_state.warp_epoch.take();
        let current_epoch = self.focus_state.generation;
        if warp_epoch != Some(current_epoch) {
            self.edge_state.deferred_pointer.clear();
            return;
        }
        if !self.edge_state.deferred_pointer.is_empty() {
            let events = std::mem::take(&mut self.edge_state.deferred_pointer);
            send_helper(
                &self.helper,
                HelperCommand::ApplyNow(InputBatch {
                    epoch: current_epoch,
                    seq: 0,
                    events,
                }),
            )
            .await;
        }
    }

    pub(super) async fn on_local_key(&mut self, event: InputEvent) {
        let now_ms = Self::now_ms();
        self.input_telemetry.note_activity(&event, now_ms);
        self.edge_state.local_modifiers = limina_node::edge_policy::update_local_modifiers(
            self.edge_state.local_modifiers,
            &event,
        );
        let modifiers_held = limina_node::edge_policy::edge_paused_by_modifiers(
            self.settings.pause_edge_while_modifier_held,
            self.edge_state.local_modifiers,
            active_inbound_modifiers(self, now_ms),
        );
        if self.edge_state.helper_edge_held && !modifiers_held {
            self.edge_state.helper_edge_held = false;
            self.reset_helper_edge_latch(true);
        }
        let now = Instant::now();
        let focus_local = self.focus_state.focus == self.local;
        let lease_active = self.leases.has_active_inbound(Self::now_ms());
        let outcome = self.edge_state.emergency.as_mut().map(|router| {
            router.observe(
                event,
                now,
                self.network.network_presence,
                self.session_state.session.platform_session,
                focus_local,
                lease_active,
            )
        });
        let emergency_handled = outcome.is_some_and(|outcome| outcome != EmergencyOutcome::Ignored);
        match outcome {
            Some(EmergencyOutcome::Reclaimed) => self.trigger_local_emergency().await,
            Some(EmergencyOutcome::Local) => suppress::clear(self),
            Some(EmergencyOutcome::Refused) => {
                tracing::info!(target: "limina_node::runtime", "emergency gesture refused while inactive or rate-limited")
            }
            _ => {}
        }
        if !emergency_handled
            && let Some(action) = observe_action_hotkey(
                &mut self.input_telemetry.action_hotkeys,
                &event,
                emergency_gesture_pending(self.edge_state.emergency.as_ref(), now),
            )
        {
            execute_action_hotkey(self, action).await;
        }
        if self.edge_state.suppress.observe_local_monitor(&event) {
            if self.focus_state.focus == self.local && self.pending_lease.is_none() {
                suppress::toggle_local(self, false);
            } else {
                suppress::toggle_remote_target(self).await;
            }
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
        epoch: u64,
        input_seq: u64,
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
            .session_state
            .session
            .inbound_allowed(self.network.network_presence)
        {
            let reason = self
                .session_state
                .session
                .inbound_reject_reason(self.network.network_presence);
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        if events.len() > 512 || !inbound_input_allowed(&events) {
            self.reject_input(peer, epoch, input_seq, RejectReason::InvalidInput)
                .await;
            return;
        }
        self.input_telemetry.note_events(&events, Self::now_ms());
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound_for(source) else {
            let reason = if self.leases.inbounds().is_empty() {
                RejectReason::NoLease
            } else {
                RejectReason::SourceMismatch
            };
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        };
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, input_seq, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch != epoch {
            self.reject_input(peer, epoch, input_seq, RejectReason::NoLease)
                .await;
            return;
        }
        ensure_input_reorder_epoch(self, source, epoch, input_seq);
        let result = self
            .last_input
            .get_mut(&source)
            .expect("input state inserted")
            .reorder
            .receive_lane1(epoch, input_seq, events);
        if let Err(err) = result {
            if !matches!(err, lw::WireReject::StaleEpoch) {
                self.reject_input(peer, epoch, input_seq, RejectReason::InvalidInput)
                    .await;
            }
            return;
        }
        for (seq, events) in drain_input_reorder(self, source) {
            apply_inbound_frame(self, peer, source, epoch, seq, events).await;
        }
    }

    pub(super) async fn on_input_batch(&mut self, events: Vec<InputEvent>) {
        for event in events {
            self.on_input_event(event).await;
        }
    }

    pub(super) async fn on_input_event(&mut self, event: InputEvent) {
        // Helper frames lack capture timestamps; bounded batching limits clock compression.
        let now_ms = Self::now_ms();
        self.input_telemetry.note_activity(&event, now_ms);
        let shake_triggered = self.settings.shake_to_locate
            && self.input_telemetry.observe_shake_event(&event, now_ms);
        if event.kind == 2 && self.edge_state.pending_edge.is_some() {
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
        let mut events = std::mem::take(&mut self.pending);
        if shake_triggered {
            super::visual::shake_locate(self).await;
        }
        if self.edge_state.handoff.pending.is_some() {
            // Physical input during a retarget belongs to neither the old nor
            // the new target yet. Keep it ordered and bounded; the commit or
            // abort path replays it to whichever target wins.
            push_handoff_events(&mut self.edge_state.handoff.buffer, events);
            return;
        }
        if !self
            .session_state
            .session
            .session_enabled(self.network.network_presence)
        {
            return;
        }
        if self.session_state.session.capture_intent != CaptureIntent::On {
            if suppress::filter_local_events(self, &mut events) {
                suppress::toggle_local(self, false);
            }
            let actions = filter_action_hotkeys(
                &mut self.input_telemetry.action_hotkeys,
                &mut events,
                emergency_gesture_pending(self.edge_state.emergency.as_ref(), Instant::now()),
            );
            if !actions.is_empty() {
                execute_action_hotkeys(self, actions).await;
                if events.is_empty() {
                    return;
                }
                Box::pin(self.on_input_batch(events)).await;
                return;
            }
            if events.is_empty() {
                return;
            }
            send_local_helper_batch(self, events).await;
            return;
        }
        let outbound = self
            .outbound_active()
            .filter(|lease| self.network.connected.contains(&lease.target));
        if outbound.is_none() && self.outbound_active().is_some() {
            // The target vanished without a disconnect event. Never drop
            // physical input silently; return to local consumption.
            self.stop_outbound().await;
        }
        if let Some(lease) = outbound {
            let target = lease.target;
            let lease_epoch = lease.epoch;
            if suppress::filter_local_events(self, &mut events) {
                suppress::toggle_remote_target(self).await;
            }
            let now = Instant::now();
            let lease_active = self.leases.has_active_inbound(Self::now_ms());
            let mut consumed = false;
            let mut reclaimed = false;
            if let Some(router) = self.edge_state.emergency.as_mut() {
                for event in &events {
                    consumed |= router.consumes(event);
                    if router.observe(
                        *event,
                        now,
                        self.network.network_presence,
                        self.session_state.session.platform_session,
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
            let actions = filter_action_hotkeys(
                &mut self.input_telemetry.action_hotkeys,
                &mut events,
                emergency_gesture_pending(self.edge_state.emergency.as_ref(), now),
            );
            if !actions.is_empty() {
                execute_action_hotkeys(self, actions).await;
                if events.is_empty() {
                    return;
                }
                Box::pin(self.on_input_batch(events)).await;
                return;
            }
            if events.is_empty() {
                return;
            }
            self.leases
                .refresh_outbound(target, lease_epoch, Self::now_ms(), LEASE_TTL_MS);
            let pointer_only = pointer_only_events(&events);
            if !pointer_only {
                // A key, button, or wheel frame flushes accumulated motion
                // before the discrete event so wire order is preserved with
                // zero coalescing wait for the discrete input itself.
                self.flush_outbound_pointer(true, target, lease_epoch).await;
            }
            if pointer_only {
                if self.input_telemetry.game_mode.is_active_for(target) {
                    self.input_telemetry.pointer.clear();
                    self.input_telemetry.pointer_owner = None;
                    let seq = next_pointer_sequence(self, lease_epoch);
                    self.mesh
                        .send_pointer(
                            target,
                            InputBatch {
                                epoch: lease_epoch,
                                seq,
                                events,
                            },
                        )
                        .await;
                    return;
                }
                self.queue_outbound_pointer(target, lease_epoch, &events)
                    .await;
                return;
            }
            scale_outbound_scroll(self, target, lease_epoch, &mut events);
            let seq = next_input_sequence(self, lease_epoch);
            if !events.is_empty() {
                self.note_outbound_input(target, lease_epoch, seq);
            }
            self.mesh
                .send(
                    target,
                    MeshMessage::Input {
                        source: hex(&self.local.0),
                        epoch: lease_epoch,
                        seq,
                        events,
                    },
                )
                .await;
            return;
        }
        // Local physical input is never filtered by `blocked_shortcuts`; the
        // filter is applied only when remote events are injected. The explicit
        // edge-suppress toggle is consumed locally so it never reaches a game.
        if suppress::filter_local_events(self, &mut events) {
            suppress::toggle_local(self, false);
        }
        let actions = filter_action_hotkeys(
            &mut self.input_telemetry.action_hotkeys,
            &mut events,
            emergency_gesture_pending(self.edge_state.emergency.as_ref(), Instant::now()),
        );
        if !actions.is_empty() {
            execute_action_hotkeys(self, actions).await;
            if events.is_empty() {
                return;
            }
            Box::pin(self.on_input_batch(events)).await;
            return;
        }
        if events.is_empty() {
            return;
        }
        send_local_helper_batch(self, events).await;
    }

    async fn queue_outbound_pointer(&mut self, target: PeerId, epoch: u64, events: &[InputEvent]) {
        self.input_telemetry.queue_pointer(target, epoch, events);
        self.flush_outbound_pointer(false, target, epoch).await;
    }

    async fn flush_outbound_pointer(&mut self, immediate: bool, target: PeerId, epoch: u64) {
        let Some((owner_target, owner_epoch)) = self.input_telemetry.pointer_owner else {
            self.input_telemetry.pointer.clear();
            return;
        };
        if owner_target != target || owner_epoch != epoch {
            self.input_telemetry.pointer.clear();
            self.input_telemetry.pointer_owner = None;
            return;
        }
        if !self
            .outbound_active()
            .is_some_and(|lease| lease.target == target && lease.epoch == epoch)
            || !self.network.connected.contains(&target)
        {
            self.input_telemetry.pointer.clear();
            self.input_telemetry.pointer_owner = None;
            return;
        }
        let now = Instant::now();
        let events = if immediate {
            self.input_telemetry.pointer.flush_now(now)
        } else {
            self.input_telemetry.pointer.due(now)
        };
        let Some(events) = events else {
            if !self.input_telemetry.pointer.has_pending() {
                self.input_telemetry.pointer_owner = None;
            }
            return;
        };
        let seq = next_pointer_sequence(self, epoch);
        self.mesh
            .send_pointer(target, InputBatch { epoch, seq, events })
            .await;
        if !self.input_telemetry.pointer.has_pending() {
            self.input_telemetry.pointer_owner = None;
        }
    }
}

fn ensure_input_reorder_epoch(runtime: &mut Runtime, source: PeerId, epoch: u64, first_seq: u64) {
    let state = runtime.last_input.entry(source).or_default();
    if state.reorder.active_epoch() == Some(epoch) {
        return;
    }
    if first_seq > 1 {
        let _ = state.reorder.start_epoch_at(epoch, first_seq);
    } else {
        state.reorder.start_epoch(epoch);
    }
}

pub(super) fn start_input_reorder(runtime: &mut Runtime, source: PeerId, epoch: u64) {
    runtime
        .last_input
        .entry(source)
        .or_default()
        .reorder
        .start_epoch(epoch);
}

pub(super) fn invalidate_input_reorder(runtime: &mut Runtime, source: PeerId) {
    if let Some(state) = runtime.last_input.get_mut(&source) {
        state.reorder.invalidate_epoch();
    }
}

fn drain_input_reorder(runtime: &mut Runtime, source: PeerId) -> Vec<(u64, Vec<InputEvent>)> {
    let Some(state) = runtime.last_input.get_mut(&source) else {
        return Vec::new();
    };
    let mut ready = Vec::new();
    state.reorder.drain_ready(|seq, events| {
        ready.push((seq, events.to_vec()));
        true
    });
    ready
}

pub(super) async fn on_input_tail(
    runtime: &mut Runtime,
    peer: PeerId,
    network: &str,
    epoch: u64,
    entries: &[lw::DiscreteTailEntry],
) {
    if entries.is_empty() {
        return;
    }
    let active_matches = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        == Some(network);
    if !active_matches || !runtime.network.connected.contains(&peer) {
        return;
    }
    let syn = InputEvent {
        kind: 0,
        code: 0,
        value: 0,
    };
    if entries.iter().any(|entry| {
        entry.discrete_seq == 0
            || entry.event.kind != 1
            || !(0..=2).contains(&entry.event.value)
            || !inbound_input_allowed(&[entry.event, syn])
    }) {
        return;
    }
    if !runtime
        .session_state
        .session
        .inbound_allowed(runtime.network.network_presence)
    {
        return;
    }
    let now = Runtime::now_ms();
    let Some(lease) = runtime.leases.inbound_for(peer) else {
        return;
    };
    if lease.is_expired(now) || lease.epoch != epoch {
        return;
    }
    let first_seq = entries.first().map_or(1, |entry| entry.discrete_seq);
    ensure_input_reorder_epoch(runtime, peer, lease.epoch, first_seq);
    let receive = runtime
        .last_input
        .get_mut(&peer)
        .expect("input state inserted")
        .reorder
        .receive_tail(lease.epoch, entries);
    if receive.is_err() {
        return;
    }
    for (seq, events) in drain_input_reorder(runtime, peer) {
        apply_inbound_frame(runtime, peer, peer, lease.epoch, seq, events).await;
    }
}

async fn apply_inbound_frame(
    runtime: &mut Runtime,
    peer: PeerId,
    source: PeerId,
    epoch: u64,
    input_seq: u64,
    events: Vec<InputEvent>,
) {
    if events.iter().any(is_pointer_motion) {
        runtime.last_remote_pointer_at = Some(Instant::now());
        runtime.edge_state.last_remote_pointer_source = Some(source);
    }
    let remote_button_pressed_in_batch = events
        .iter()
        .any(|event| event.kind == 1 && limina_input::is_button(event.code) && event.value != 0);
    if remote_button_pressed_in_batch && runtime.edge_state.pending_remote_push.is_some() {
        runtime.cancel_pending_remote_push(Reply::coded(
            ReplyCode::EdgeSuppressed,
            "remote mouse button is down",
        ));
    }
    let remote_dwell_matches = runtime
        .edge_state
        .pending_remote_dwell
        .is_some_and(|(_, owner, own_epoch)| owner == source && own_epoch == epoch);
    if remote_dwell_matches
        && (remote_button_pressed_in_batch || events.iter().any(is_pointer_motion))
    {
        runtime.cancel_pending_edge();
    }
    if runtime
        .observe_remote_push_motion(source, epoch, &events)
        .await
    {
        return;
    }
    runtime
        .leases
        .refresh_inbound(source, epoch, Runtime::now_ms(), LEASE_TTL_MS);
    runtime.clear_rejection();
    let pure_pointer = pure_pointer_batch(&events);
    if !pure_pointer {
        runtime
            .mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&runtime.local.0),
                    source: hex(&source.0),
                    epoch,
                    seq: input_seq,
                },
            )
            .await;
    }
    let mut events = runtime.shortcut_filter.filter(source, &events);
    runtime.apply_peer_pointer_scale(source, &mut events);
    runtime.observe_inbound_motion(source, &events);
    if runtime.edge_state.warp_pending
        && events
            .iter()
            .all(|event| event.kind == 0 || event.kind == 2)
    {
        let room = 2048usize.saturating_sub(runtime.edge_state.deferred_pointer.len());
        runtime
            .edge_state
            .deferred_pointer
            .extend(events.into_iter().take(room));
        return;
    }
    if let Some(state) = runtime.last_input.get_mut(&source) {
        state.last = (epoch, input_seq);
    }
    if !pure_pointer {
        if !runtime.inbound_held.contains_key(&source) {
            runtime.input_telemetry.lock_armed.remove(&source);
        }
        let lock_triggered = lock_chord_trigger(runtime.inbound_held.get(&source), &events);
        runtime.observe_inbound_held(source, &events);
        let remote_buttons_held = runtime
            .inbound_held
            .get(&source)
            .is_some_and(|held| held.buttons().next().is_some());
        if remote_buttons_held && runtime.edge_state.pending_remote_push.is_some() {
            runtime.cancel_pending_remote_push(Reply::coded(
                ReplyCode::EdgeSuppressed,
                "remote mouse button is down",
            ));
        }
        if !remote_buttons_held && runtime.edge_state.helper_edge_held {
            runtime.edge_state.helper_edge_held = false;
            runtime.reset_helper_edge_latch(true);
        }
        let sas_triggered = prepare_remote_sas(runtime, source);
        let chord_held = runtime
            .inbound_held
            .get(&source)
            .is_some_and(lock_chord_held);
        let send_lock = remote_lock_should_send(
            remote_lock_target_is_windows(),
            runtime.session_state.session.platform_session == PlatformSession::Locked,
            &mut runtime.input_telemetry.lock_armed,
            source,
            lock_triggered,
            chord_held,
        );
        let events = runtime.filter_shared_inbound_releases(source, Runtime::now_ms(), events);
        if events.is_empty() {
            if send_lock {
                send_helper(&runtime.helper, HelperCommand::LockWorkstation).await;
            }
            if sas_triggered {
                send_default_remote_sas(runtime).await;
            }
            return;
        }
        send_helper(
            &runtime.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: input_seq,
                events,
            }),
        )
        .await;
        if send_lock {
            send_helper(&runtime.helper, HelperCommand::LockWorkstation).await;
        }
        if sas_triggered {
            send_default_remote_sas(runtime).await;
        }
    } else if !events.is_empty() {
        send_helper(
            &runtime.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: input_seq,
                events,
            }),
        )
        .await;
    }
}

impl Runtime {
    pub(super) async fn on_pointer_flush(&mut self) {
        if let Some((target, epoch)) = self.input_telemetry.pointer_owner {
            self.flush_outbound_pointer(false, target, epoch).await;
        } else {
            self.input_telemetry.pointer.clear();
        }
    }

    pub(super) fn peer_ack_timeout(&self, peer: PeerId, floor: Duration) -> Duration {
        let floor_ms = u64::try_from(floor.as_millis()).unwrap_or(u64::MAX);
        let adaptive = self
            .input_telemetry
            .rtt
            .get(&peer)
            .map_or(floor_ms, |estimator| {
                estimator.ack_timeout_ms(50.0, floor_ms, 3_000)
            });
        Duration::from_millis(adaptive)
    }

    pub(super) fn note_outbound_input(&mut self, peer: PeerId, epoch: u64, seq: u64) {
        if !self
            .session_state
            .session
            .session_enabled(self.network.network_presence)
        {
            self.pending_input_ack = None;
            return;
        }
        // Keep the earliest unacknowledged sequence and its original deadline.
        // Continuous typing must not push the watchdog deadline forward and
        // keep a black-holed target alive indefinitely.
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| pending.peer == peer && pending.epoch == epoch)
        {
            return;
        }
        let sent_at = Instant::now();
        let configured = self.settings.watchdog_timeout_ms;
        let rtt_ms = self
            .input_telemetry
            .rtt
            .get(&peer)
            .map_or(configured, |estimator| {
                estimator
                    .ack_timeout_ms(50.0, configured, 3_000)
                    .max(configured)
            });
        self.pending_input_ack = Some(PendingInputAck {
            peer,
            epoch,
            seq,
            deadline: sent_at + Duration::from_millis(rtt_ms),
            sent_at,
        });
    }

    pub(super) fn buffer_early_pointer(
        &mut self,
        peer: PeerId,
        epoch: u64,
        events: Vec<InputEvent>,
    ) {
        if let Some(entry) = self
            .edge_state
            .early_pointer
            .iter_mut()
            .find(|(candidate, source, _, _)| *candidate == epoch && *source == peer)
        {
            let room = 2048usize.saturating_sub(entry.3.len());
            entry.3.extend(events.into_iter().take(room));
        } else if self.edge_state.early_pointer.len() < 16 {
            self.edge_state
                .early_pointer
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
    pub(super) fn observe_inbound_held(&mut self, source: PeerId, events: &[InputEvent]) {
        let held = self.inbound_held.entry(source).or_default();
        for event in events {
            held.observe(event);
        }
    }

    fn filter_shared_inbound_releases(
        &self,
        source: PeerId,
        now_ms: u64,
        events: Vec<InputEvent>,
    ) -> Vec<InputEvent> {
        let other_codes: std::collections::BTreeSet<u16> = self
            .inbound_held
            .iter()
            .filter(|(peer, _)| {
                **peer != source
                    && self
                        .leases
                        .inbound_for(**peer)
                        .is_some_and(|lease| !lease.is_expired(now_ms))
            })
            .flat_map(|(_, held)| held.keys().chain(held.buttons()))
            .collect();
        if other_codes.is_empty() {
            return events;
        }
        let mut out = Vec::with_capacity(events.len());
        let mut dropped = false;
        for event in events {
            if event.kind == 1 && event.value == 0 && other_codes.contains(&event.code) {
                dropped = true;
                continue;
            }
            out.push(event);
        }
        if dropped && out.iter().all(|event| event.kind == 0) {
            Vec::new()
        } else {
            out
        }
    }

    pub(super) async fn release_inbound_source_input(&mut self, source: PeerId) {
        self.shortcut_filter.remove(source);
        self.input_telemetry.sas_armed.remove(&source);
        self.input_telemetry.lock_armed.remove(&source);
        let Some(held) = self.inbound_held.remove(&source) else {
            return;
        };
        let other_codes: std::collections::BTreeSet<u16> = self
            .inbound_held
            .values()
            .flat_map(|other| other.keys().chain(other.buttons()))
            .collect();
        let mut events: Vec<InputEvent> = held
            .keys()
            .chain(held.buttons())
            .filter(|code| !other_codes.contains(code))
            .map(|code| InputEvent {
                kind: 1,
                code,
                value: 0,
            })
            .collect();
        if events.is_empty() {
            return;
        }
        events.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch: self.focus_state.generation,
                seq: 0,
                events,
            }),
        )
        .await;
    }

    pub(super) fn observe_inbound_motion(&mut self, source: PeerId, events: &[InputEvent]) {
        if let Some((edge, armed)) = self.edge_state.entry_edges.get_mut(&source) {
            if *armed {
                return;
            }
            let edge = *edge;
            let delta = entry_motion_inward(edge, events);
            let total = self
                .edge_state
                .entry_edges_inward
                .entry(source)
                .or_default();
            *total = total.saturating_add(delta).max(0);
            if *total >= ENTRY_EDGE_ARM_DISTANCE_PX {
                *armed = true;
                if self.edge_state.entry_edge_source == Some(source) {
                    self.edge_state.entry_edge_armed = true;
                }
            }
            return;
        }
        if self.edge_state.entry_edge_armed {
            return;
        }
        let Some(edge) = self.edge_state.entry_edge else {
            return;
        };
        let delta = entry_motion_inward(edge, events);
        self.edge_state.entry_edge_inward_px = self
            .edge_state
            .entry_edge_inward_px
            .saturating_add(delta)
            .max(0);
        if self.edge_state.entry_edge_inward_px >= ENTRY_EDGE_ARM_DISTANCE_PX {
            self.edge_state.entry_edge_armed = true;
        }
    }

    pub(super) async fn on_pointer(
        &mut self,
        peer: PeerId,
        network: &str,
        epoch: u64,
        pointer_seq: u64,
        events: Vec<InputEvent>,
    ) {
        let active_matches = self.network.active_network() == Some(network);
        if !active_matches || !self.network.connected.contains(&peer) {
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
            self.reject_input(peer, epoch, pointer_seq, reason).await;
            return;
        }
        if events.len() > 64
            || events
                .iter()
                .any(|event| !(event.kind == 0 || (event.kind == 2 && matches!(event.code, 0 | 1))))
        {
            self.reject_input(peer, epoch, pointer_seq, RejectReason::InvalidInput)
                .await;
            return;
        }
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound_for(peer) else {
            if self.leases.inbounds().is_empty()
                || self.conflict_mode == limina_config::ConflictMode::BlendConcurrent
            {
                self.buffer_early_pointer(peer, epoch, events);
            } else {
                self.reject_input(peer, epoch, pointer_seq, RejectReason::SourceMismatch)
                    .await;
            }
            return;
        };
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, pointer_seq, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch != epoch {
            // Lane 0 pointer datagrams can arrive before the ordered Lane 1
            // claim that establishes the new epoch. Hold them briefly instead
            // of dropping the first motion.
            self.buffer_early_pointer(peer, epoch, events);
            return;
        }
        self.input_telemetry.note_events(&events, now);
        self.last_remote_pointer_at = Some(Instant::now());
        self.edge_state.last_remote_pointer_source = Some(peer);
        let mut events = events;
        if self
            .observe_remote_push_motion(peer, lease.epoch, &events)
            .await
        {
            return;
        }
        self.apply_peer_pointer_scale(peer, &mut events);
        self.observe_inbound_motion(peer, &events);
        self.leases
            .refresh_inbound(peer, lease.epoch, now, LEASE_TTL_MS);
        self.clear_rejection();
        // Lane 0 pointer batches are pure motion/EV_SYN (validated above).
        // They need no Lane 1 InputApplied confirmation, no held-key
        // bookkeeping, and no shared-release filtering; keep this path
        // allocation-free beyond the scaled event vector.
        if self.edge_state.warp_pending {
            let room = 2048usize.saturating_sub(self.edge_state.deferred_pointer.len());
            self.edge_state
                .deferred_pointer
                .extend(events.into_iter().take(room));
            return;
        }
        if events.is_empty() {
            return;
        }
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: pointer_seq,
                events,
            }),
        )
        .await;
    }
}

#[cfg(test)]
mod sas_tests {
    use super::sas_chord_held;

    #[test]
    fn sas_chord_requires_all_three_keys_and_accepts_either_side() {
        assert!(!sas_chord_held([29u16, 56].into_iter()));
        assert!(!sas_chord_held([29u16, 56, 30].into_iter()));
        assert!(sas_chord_held([29u16, 56, 111].into_iter()));
        assert!(sas_chord_held([97u16, 100, 111].into_iter()));
    }

    #[test]
    fn sas_chord_ignores_auto_repeat_and_extra_keys() {
        assert!(sas_chord_held([29u16, 29, 56, 111, 111, 30].into_iter()));
    }
}

#[cfg(test)]
mod lock_tests {
    use crate::helper_bridge::{HelperCommand, HelperHandle};
    use crate::runtime_support::{
        LOCK_KEY_L, LOCK_LEFT_SUPER, LOCK_RIGHT_SUPER, lock_chord_trigger, remote_lock_should_send,
    };
    use limina_input::HeldInput;
    use limina_input::shortcuts::{ShortcutFilter, parse_shortcut};
    use limina_proto::{InputEvent, PeerId};
    use std::collections::HashSet;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    #[test]
    fn win_l_triggers_only_on_first_press_with_win_held() {
        assert!(lock_chord_trigger(
            None,
            &[key(LOCK_LEFT_SUPER, 1), key(LOCK_KEY_L, 1)]
        ));
        assert!(lock_chord_trigger(
            None,
            &[key(LOCK_RIGHT_SUPER, 1), key(LOCK_KEY_L, 1)]
        ));
        assert!(
            !lock_chord_trigger(None, &[key(LOCK_KEY_L, 1), key(LOCK_LEFT_SUPER, 1)]),
            "L pressed before Win is not the chord"
        );
        let mut held = HeldInput::default();
        held.observe(&key(LOCK_LEFT_SUPER, 1));
        assert!(lock_chord_trigger(Some(&held), &[key(LOCK_KEY_L, 1)]));
        held.observe(&key(LOCK_KEY_L, 1));
        assert!(!lock_chord_trigger(Some(&held), &[key(LOCK_KEY_L, 2)]));
        assert!(!lock_chord_trigger(Some(&held), &[key(LOCK_KEY_L, 1)]));
        held.observe(&key(LOCK_KEY_L, 0));
        assert!(lock_chord_trigger(Some(&held), &[key(LOCK_KEY_L, 1)]));
    }

    #[test]
    fn win_l_respects_blocked_shortcuts_after_filter() {
        let events = vec![
            key(LOCK_LEFT_SUPER, 1),
            key(LOCK_KEY_L, 1),
            key(LOCK_KEY_L, 0),
            key(LOCK_LEFT_SUPER, 0),
        ];
        let mut filter = ShortcutFilter::new(vec![parse_shortcut("Super+L").unwrap()]);
        let blocked = filter.filter(&events);
        assert!(!lock_chord_trigger(None, &blocked));

        let mut open = ShortcutFilter::new(Vec::new());
        let forwarded = open.filter(&events);
        assert!(lock_chord_trigger(None, &forwarded));
    }

    #[test]
    fn remote_lock_dedups_per_source_until_chord_released() {
        let source = PeerId([0x51; 16]);
        let other = PeerId([0x52; 16]);
        let mut armed = HashSet::new();
        assert!(remote_lock_should_send(
            true, false, &mut armed, source, true, true
        ));
        assert!(
            !remote_lock_should_send(true, false, &mut armed, source, true, true),
            "held key repeat or duplicate channel must not re-fire"
        );
        assert!(remote_lock_should_send(
            true, false, &mut armed, other, true, true
        ));
        assert!(!remote_lock_should_send(
            true, true, &mut armed, source, true, true
        ));
        assert!(!remote_lock_should_send(
            false, false, &mut armed, source, true, true
        ));
        assert!(!remote_lock_should_send(
            true, false, &mut armed, source, false, false
        ));
        assert!(!armed.contains(&source));
        assert!(
            remote_lock_should_send(true, false, &mut armed, source, true, true),
            "releasing the chord re-arms the source"
        );

        let mut complete = HashSet::new();
        assert!(
            remote_lock_should_send(true, false, &mut complete, source, true, false),
            "a complete Win+L tap in one batch has triggered=true and chord_held=false"
        );
        assert!(
            !remote_lock_should_send(true, false, &mut complete, source, true, false),
            "the complete tap must still dedup until a non-trigger batch releases it"
        );
        assert!(!remote_lock_should_send(
            true,
            false,
            &mut complete,
            source,
            false,
            false
        ));
        assert!(complete.is_empty());
    }

    #[tokio::test]
    async fn send_sas_waits_for_acknowledged_release_before_invoking_send() {
        use super::send_sas_after_release;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::oneshot;

        let (apply, mut apply_rx) = tokio::sync::mpsc::channel(4);
        let (critical, _critical_rx) = tokio::sync::mpsc::channel(8);
        let (warp, _warp_rx) = tokio::sync::mpsc::channel(1);
        let helper = Some(HelperHandle {
            apply,
            critical,
            warp,
            critical_retry: Arc::new(crate::helper_bridge::CriticalRetry::default()),
        });
        let sent = Arc::new(AtomicBool::new(false));
        let sent_flag = Arc::clone(&sent);
        let (seen_tx, seen_rx) = oneshot::channel();
        let (allow_tx, allow_rx) = oneshot::channel();
        let receiver = tokio::spawn(async move {
            let command = apply_rx.recv().await.expect("ReleaseAllAck queued");
            let HelperCommand::ReleaseAllAck(ack) = command else {
                panic!("expected ordered ReleaseAllAck");
            };
            assert!(
                !sent_flag.load(Ordering::Acquire),
                "SendSAS must not run before the helper acknowledges release"
            );
            let _ = seen_tx.send(());
            let _ = allow_rx.await;
            let _ = ack.send(true);
        });
        let send_flag = Arc::clone(&sent);
        let sender = tokio::spawn(async move {
            send_sas_after_release(&helper, move || {
                send_flag.store(true, Ordering::Release);
                Ok(())
            })
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), seen_rx)
            .await
            .expect("helper must receive ReleaseAllAck")
            .expect("seen channel");
        assert!(!sent.load(Ordering::Acquire));
        let _ = allow_tx.send(());
        let result = sender.await.expect("send task");
        assert!(result.is_ok());
        assert!(sent.load(Ordering::Acquire));
        receiver.await.expect("helper receiver");
    }

    #[tokio::test]
    async fn failed_release_ack_prevents_send_sas() {
        use super::send_sas_after_release;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (apply, mut apply_rx) = tokio::sync::mpsc::channel(4);
        let (critical, _critical_rx) = tokio::sync::mpsc::channel(8);
        let (warp, _warp_rx) = tokio::sync::mpsc::channel(1);
        let helper = Some(HelperHandle {
            apply,
            critical,
            warp,
            critical_retry: Arc::new(crate::helper_bridge::CriticalRetry::default()),
        });
        let receiver = tokio::spawn(async move {
            let command = apply_rx.recv().await.expect("ReleaseAllAck queued");
            let HelperCommand::ReleaseAllAck(ack) = command else {
                panic!("expected ordered ReleaseAllAck");
            };
            let _ = ack.send(false);
        });
        let sent = Arc::new(AtomicBool::new(false));
        let send_flag = Arc::clone(&sent);
        let result = send_sas_after_release(&helper, move || {
            send_flag.store(true, Ordering::Release);
            Ok(())
        })
        .await;
        assert!(result.is_err());
        assert!(!sent.load(Ordering::Acquire));
        receiver.await.expect("helper receiver");
    }
}
