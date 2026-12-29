//! Top-level runtime event dispatch and periodic output projection.

use super::input::EdgePosition;
use super::*;

fn set_local_input_presence(runtime: &mut Runtime, present: Option<bool>) {
    runtime.session_state.local_input_presence = present;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.local_input_present = present;
    }
    runtime.shared_status.mark_dirty();
}

use crate::clipboard_runtime::{self as clip, enforce_clipboard_gate};

fn next_revision(current: &mut u64) -> u64 {
    let revision = current.saturating_add(1);
    *current = revision;
    revision
}

pub(super) fn next_outputs_revision(runtime: &mut Runtime) -> u64 {
    next_revision(&mut runtime.network.outputs_revision)
}

fn control_event_enforces_clipboard_gate(event: &Event) -> bool {
    matches!(
        event,
        Event::LogindState(_)
            | Event::PrepareForSleep { .. }
            | Event::HelperConnected
            | Event::HelperDisconnected
            | Event::HelperCaptureBlocked { .. }
            | Event::HelperCaptureReady { .. }
            | Event::NetworkPrepared { .. }
            | Event::NetworkCreate { .. }
            | Event::NetworkActivate { .. }
            | Event::NetworkLeave { .. }
            | Event::NetworkClose { .. }
            | Event::NetworkRename { .. }
            | Event::NetworkRemoveMember { .. }
            | Event::PeerPaired { .. }
            | Event::Away { .. }
            | Event::ResumeNetwork { .. }
            | Event::Capture { enabled: false, .. }
            | Event::DirectFileOfferSubscribe { .. }
            | Event::RespondDirectFileOffer { .. }
    )
}

pub(super) async fn on_control_event(runtime: &mut Runtime, event: Event) {
    let enforces_clipboard_gate = control_event_enforces_clipboard_gate(&event);
    match event {
        Event::EdgePrepare => runtime.on_edge_prepare().await,
        Event::LocalActivity { key } => runtime.on_local_activity(key).await,
        Event::LocalKey { event } => runtime.on_local_key(event).await,
        Event::LocalPointerButtons { buttons } => runtime.on_local_pointer_buttons(buttons),
        Event::LocalPointerDelta { dx, dy } => runtime.on_local_pointer_delta(dx, dy).await,
        Event::LocalPointerCapability { available } => {
            runtime.on_local_pointer_capability(available);
        }
        Event::InputDevicesUnavailable => runtime.on_input_devices_unavailable(),
        Event::LogindState(state) => session::on_logind_state(runtime, state).await,
        Event::PrepareForSleep { sleeping, ack } => {
            session::on_prepare_for_sleep(runtime, sleeping).await;
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
        Event::WarpStarted { generation } => runtime.on_warp_started(generation),
        Event::WarpCompleted { generation } => runtime.on_warp_completed(generation).await,
        Event::Edge {
            output,
            side,
            along,
            position,
            reply,
        } => {
            runtime
                .on_edge_command_inner(output, side, along, position, reply, true, false)
                .await
        }
        Event::EdgePosition {
            output,
            side,
            along,
            position,
        } => {
            edge::record_cursor_position(runtime, output, side, along, position);
            crate::edge_position::on_edge_position(
                &mut runtime.edge_state,
                output,
                side,
                along,
                position,
            );
        }
        Event::HelperEdge { candidates } => {
            runtime.on_helper_edge(candidates).await;
        }
        Event::TouchpadPrefsReported {
            tap_to_click,
            natural_scroll,
        } => {
            crate::touchpad_prefs::report_desktop_prefs(
                &runtime.input_telemetry.touchpad_prefs,
                &runtime.helper,
                tap_to_click,
                natural_scroll,
            )
            .await;
        }
        Event::HelperConnected => {
            suppress::clear(runtime);
            runtime.input_telemetry.reset_shake();
            runtime.input_telemetry.clear_local_cursor();
            // A new helper restarts block generations at 1; never treat
            // its first frame as stale from the previous connection.
            set_local_input_presence(runtime, None);
            runtime.session_state.session.on_helper_connected();
            runtime.session_state.helper_release_grace = false;
            runtime.cancel_pending_edge();
            runtime.edge_state.local_buttons = 0;
            runtime.edge_state.local_push_available = false;
            runtime.edge_state.push_tracking_armed = false;
            runtime.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "helper reconnected",
            ));
            runtime.edge_state.clear_transient_input();
            runtime.edge_state.pending_handoff_source = None;
            runtime
                .edge_state
                .handoff
                .target
                .reject("helper reconnected");
            runtime.input_telemetry.input_conflict_warning = None;
            let _ = send_helper(
                &runtime.helper,
                HelperCommand::SetInjectionPolicy(
                    runtime.settings.ignore_third_party_injected_input,
                ),
            )
            .await;
            let idle = runtime
                .shared_status
                .lock()
                .map(|status| status.inhibit_idle_active)
                .unwrap_or(false);
            let _ = send_helper(&runtime.helper, HelperCommand::SetIdleInhibit(idle)).await;
            let _ = send_helper(
                &runtime.helper,
                HelperCommand::SetShakeTracking(runtime.settings.shake_to_locate),
            )
            .await;
            sync_action_side_buttons(&runtime.helper, &runtime.settings.action_hotkeys).await;
            let desired = runtime
                .session_state
                .session
                .capture_desired(runtime.focus_state.focus, runtime.local);
            runtime.apply_capture(desired).await;
            runtime.refresh_runtime_status();
        }
        Event::HelperDisconnected => {
            input::exit_game_mode(runtime).await;
            suppress::clear(runtime);
            runtime.input_telemetry.reset_shake();
            runtime.input_telemetry.clear_local_cursor();
            // The old helper can no longer report ready for a blocked
            // generation. Drop the high-water mark and re-derive the
            // session instead of staying blocked forever.
            set_local_input_presence(runtime, None);
            runtime
                .session_state
                .session
                .on_helper_disconnected(runtime.session_state.target_uid);
            runtime.session_state.capture_block_reason = None;
            runtime.session_state.local_capture = false;
            runtime.session_state.helper_release_grace = false;
            runtime.pending_input_ack = None;
            runtime.pending.clear();
            runtime.cancel_pending_edge();
            runtime.edge_state.local_buttons = 0;
            runtime.edge_state.local_push_available = false;
            runtime.edge_state.push_tracking_armed = false;
            runtime.cancel_pending_push(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "helper disconnected",
            ));
            runtime.abort_handoff("helper disconnected", false).await;
            runtime.edge_state.clear_transient_input();
            runtime.edge_state.pending_handoff_source = None;
            runtime
                .edge_state
                .handoff
                .target
                .reject("helper disconnected");
            if let Some(pending) = runtime.pending_lease.take() {
                runtime
                    .leases
                    .clear_outbound_if(pending.target, pending.epoch);
                runtime
                    .mesh
                    .send(
                        pending.target,
                        MeshMessage::LeaseRelease {
                            target: hex(&pending.target.0),
                            source: hex(&runtime.local.0),
                            epoch: pending.epoch,
                        },
                    )
                    .await;
                let _ = pending.reply.send(Reply::coded(
                    ReplyCode::CaptureSuspended,
                    "helper disconnected",
                ));
                #[cfg(test)]
                runtime
                    .released_outbounds
                    .push((pending.target, pending.epoch));
            }
            if let Some(lease) = runtime.leases.clear_outbound() {
                runtime
                    .mesh
                    .send(
                        lease.target,
                        MeshMessage::LeaseRelease {
                            target: hex(&lease.target.0),
                            source: hex(&runtime.local.0),
                            epoch: lease.epoch,
                        },
                    )
                    .await;
                #[cfg(test)]
                runtime.released_outbounds.push((lease.target, lease.epoch));
            }
            let inbounds = runtime.leases.clear_inbounds();
            for lease in &inbounds {
                super::input::invalidate_input_reorder(runtime, lease.source);
            }
            runtime.leases.clear_leases();
            runtime.inbound_held.clear();
            runtime.input_telemetry.sas_armed.clear();
            runtime.input_telemetry.lock_armed.clear();
            runtime.shortcut_filter.reset();
            runtime.edge_state.clear_entry_edge();
            runtime.focus_state.sync_projection(&runtime.leases);
            runtime
                .reject_inbound_leases(inbounds, RejectReason::SessionUnavailable)
                .await;
            runtime.input_telemetry.rdp_session_active = false;
            runtime.input_telemetry.input_conflict_warning = None;
            runtime.refresh_runtime_status();
        }
        Event::HelperSessionInfo { rdp_session_active } => {
            runtime.input_telemetry.rdp_session_active = rdp_session_active;
            runtime.refresh_runtime_status();
        }
        Event::HelperInputConflict { active } => {
            if active {
                runtime.input_telemetry.input_conflict_warning = Some(
                    "Injected input conflict detected; input returned to this device.".to_owned(),
                );
                runtime.reclaim_local_focus().await;
            } else {
                runtime.input_telemetry.input_conflict_warning = None;
            }
            runtime.refresh_runtime_status();
        }
        Event::HelperCaptureBlocked { reason, generation } => {
            session::helper_capture_blocked(runtime, reason, generation).await;
        }
        Event::HelperCaptureReady { generation } => {
            session::helper_capture_ready(runtime, generation).await;
        }
        Event::EdgeHandoffProbe {
            output,
            side,
            along,
            position,
            source,
            epoch,
            reply,
        } => {
            runtime
                .on_edge_handoff_probe(
                    output,
                    side,
                    EdgePosition { along, position },
                    source,
                    epoch,
                    reply,
                )
                .await
        }
        Event::InputPresence { present } => {
            if runtime.session_state.local_input_presence != present {
                set_local_input_presence(runtime, present);
                tracing::info!(?present, "helper local input presence changed");
            }
        }
        Event::LocalMonitor { available } => {
            let changed = runtime.session_state.local_monitor_available != available;
            runtime.session_state.local_monitor_available = available;
            if !available {
                set_local_input_presence(runtime, None);
                runtime.on_local_pointer_capability(false);
            }
            if changed {
                tracing::info!(available, "local input monitor health changed");
            }
        }
        Event::CalibrationOpen { session } => {
            runtime.on_calibration_open(session).await;
        }
        Event::CalibrationDraft {
            session,
            seam,
            start,
            end,
            revision,
        } => {
            runtime
                .on_calibration_draft(calibration::LocalDraft {
                    session,
                    seam,
                    start,
                    end,
                    revision,
                })
                .await;
        }
        Event::CalibrationPointer {
            session,
            output,
            x_norm,
            y_norm,
        } => {
            runtime
                .on_calibration_pointer(calibration::LocalPointer {
                    session,
                    output,
                    x_norm,
                    y_norm,
                })
                .await;
        }
        Event::CalibrationGesture { session, dragging } => {
            calibration::gesture(runtime, session, dragging);
        }
        Event::CalibrationAction { session, action } => {
            runtime.on_calibration_action(session, action).await;
        }
        Event::IdentifyScreen {
            target,
            output,
            reply,
        } => visual::identify_target(runtime, target, output, reply).await,
        Event::SetEdgeSuppress { suppressed, reply } => {
            suppress::set_explicit(runtime, suppressed, false);
            let state = if suppressed { "paused" } else { "resumed" };
            let _ = reply.send(Reply::ok(format!("edge switching {state}"), None));
        }
        Event::SetGameMode { enabled, reply } => {
            let response = match input::set_game_mode(runtime, enabled).await {
                Ok(()) => {
                    let state = if enabled { "enabled" } else { "disabled" };
                    Reply::ok(format!("game mode {state}"), None)
                }
                Err(message) => Reply::coded(ReplyCode::CaptureSuspended, message),
            };
            let _ = reply.send(response);
        }
        Event::ExpireVisualCue { sequence } => {
            let mut cleared = false;
            if let Ok(mut status) = runtime.shared_status.lock()
                && status
                    .visual_cue
                    .as_ref()
                    .is_some_and(|cue| cue.sequence == sequence)
            {
                status.visual_cue = None;
                cleared = true;
            }
            if cleared {
                runtime.shared_status.mark_dirty();
            }
        }
        Event::HelperMetrics(metrics) => {
            if let Ok(mut status) = runtime.shared_status.lock() {
                status.helper_metrics = Some(metrics);
            }
            runtime.shared_status.mark_dirty();
        }
        Event::UpdateSettings { patch, reply } => runtime.on_update_settings(patch, reply).await,
        Event::EdgeDwell { token } => runtime.on_edge_dwell(token).await,
        Event::EdgeCancel => runtime.on_edge_cancel().await,
        Event::OutputsReported { revision, outputs } => {
            on_outputs_reported(runtime, revision, outputs).await;
        }
        Event::PairDone => runtime.mesh.reload(),
        Event::PeerPaired {
            peer,
            network,
            inviter,
        } => runtime.on_peer_paired(peer, network, inviter).await,
        Event::NetworkPrepared { id } => {
            let active = runtime
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() == Some(id.as_str()) {
                if matches!(
                    runtime.network.network_presence,
                    NetworkPresence::Left | NetworkPresence::Closed
                ) {
                    runtime.network.network_presence = NetworkPresence::Active;
                    let _ = runtime
                        .network
                        .network_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_local_presence(NodePresence::Active);
                    runtime.network.refresh_discovery_announcement();
                    runtime.refresh_runtime_status();
                }
                if runtime.mesh.network() != id {
                    runtime.mesh.set_network(id.clone());
                    runtime.mesh.reconnect();
                    runtime.network.clear_connected();
                }
                runtime.network.sync_active_network();
                refresh_network_status_for(runtime);
                sync_layout_from_topology(&runtime.network, &runtime.shared_status);
            }
        }
        Event::NetworkCreate { name, reply } => runtime.on_network_create(name, reply).await,
        Event::NetworkActivate { id, reply } => runtime.on_network_activate(id, reply).await,
        Event::NetworkLeave { network, reply } => runtime.on_network_leave(network, reply).await,
        Event::NetworkClose { network, reply } => runtime.on_network_close(network, reply).await,
        Event::NetworkRename { id, name, reply } => {
            runtime.on_network_rename(id, name, reply).await
        }
        Event::NetworkRemoveMember {
            network_id,
            peer_id,
            reply,
        } => super::network::remove_member(runtime, network_id, peer_id, reply).await,
        Event::SetDeviceName { name, reply } => runtime.on_set_device_name(name, reply).await,
        Event::SetPeerPinnedAddress {
            peer_id,
            address,
            reply,
        } => super::network::on_set_peer_pinned_address(runtime, peer_id, address, reply).await,
        Event::Away { reply } => runtime.on_away(reply).await,
        Event::ResumeNetwork { reply } => runtime.on_resume_network(reply).await,
        Event::SetTopology {
            topology,
            expected_network_id,
            expected_revision,
            reply,
        } => {
            runtime
                .on_set_topology(topology, expected_network_id, expected_revision, reply)
                .await
        }
        Event::Reconnect { reply } => runtime.on_reconnect(reply).await,
        Event::Capture {
            enabled: false,
            reply,
        } => runtime.on_capture_off(reply).await,
        Event::Capture {
            enabled: true,
            reply,
        } => runtime.on_capture_on(reply).await,
        Event::PrepareQuit { reply } => session::prepare_quit(runtime, reply).await,
        Event::Shutdown { reply } => runtime.on_shutdown(reply).await,
        Event::ClipboardLocalAnnounce { announce, reply } => {
            clip::on_local_announce(runtime, announce, reply).await
        }
        Event::ClipboardLocalRevoke { revoke, reply } => {
            clip::on_local_revoke(runtime, revoke, reply).await
        }
        Event::ClipboardPendingOffer { pending, reply } => {
            clip::on_pending_offer(runtime, pending, reply)
        }
        Event::ClipboardAcceptOffer { offer_id, reply } => {
            clip::on_accept_offer(runtime, offer_id, reply)
        }
        Event::ClipboardDeclineOffer { offer_id, reply } => {
            clip::on_decline_offer(runtime, offer_id, reply)
        }
        Event::ClipboardTransferProgress { progress, reply } => {
            clip::on_transfer_progress(runtime, progress, reply)
        }
        Event::DirectFileOfferSubscribe {
            target_peer,
            offer_id,
            file_summary,
            events,
            reply,
        } => {
            crate::direct_send::on_subscribe(
                runtime,
                target_peer,
                offer_id,
                file_summary,
                events,
                reply,
            )
            .await
        }
        Event::RespondDirectFileOffer {
            offer_id,
            accepted,
            reason,
            reply,
        } => crate::direct_send::on_respond(runtime, offer_id, accepted, reason, reply).await,
        Event::TakeFocus { reply } => runtime.on_take_focus(reply).await,
        Event::Operate { target, reply } => runtime.on_operate(target, reply).await,
        Event::ReleaseTarget { reply } => runtime.on_release_target(reply).await,
    }
    if enforces_clipboard_gate {
        enforce_clipboard_gate(runtime).await;
    }
}

async fn on_outputs_reported(
    runtime: &mut Runtime,
    _reported_revision: u64,
    outputs: Vec<OutputAnnounce>,
) {
    let mut warning = None;
    let mut graph_changed = false;
    {
        let mut graph = runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if graph.outputs() != outputs.as_slice() {
            let output_ids: std::collections::HashSet<u16> =
                outputs.iter().map(|output| output.id).collect();
            let old_edges = graph.edges().to_vec();
            let retained: Vec<_> = old_edges
                .iter()
                .filter(|edge| output_ids.contains(&edge.from_output))
                .cloned()
                .collect();
            if old_edges.len() > retained.len() {
                warning = Some(
                    "display geometry changed and removed one or more layout edges".to_owned(),
                );
            }
            match graph.set(outputs.clone(), retained) {
                Ok(()) => {
                    graph_changed = true;
                    let announcement = graph.announcement();
                    if let Ok(mut status) = runtime.shared_status.lock() {
                        status.layout_revision = Some(announcement.revision);
                        status.layout = Some(announcement);
                    }
                }
                Err(err) => {
                    warning = Some(format!("reported display outputs rejected: {err:?}"));
                    tracing::warn!(?err, "helper-reported outputs rejected");
                }
            }
        }
    }
    if graph_changed {
        // Only a real graph/geometry change invalidates cursor paths and
        // leases. Harmless WM_DISPLAYCHANGE notifications (HDR, colour
        // profile, wake) keep the active input lease intact.
        runtime.cancel_pending_edge();
        runtime.edge_state.clear_warp_state();
        runtime.edge_state.early_pointer.clear();
        runtime.edge_state.pending_handoff_source = None;
        runtime
            .edge_state
            .handoff
            .target
            .reject("display geometry changed");
        runtime.release_all_leases(RejectReason::Unreachable).await;
    }
    // Topology edges are keyed by real output ids. A newly reported id must
    // be projected without waiting for another topology edit; a successful
    // projection also clears a stale layout warning once seams are valid.
    sync_layout_from_topology(&runtime.network, &runtime.shared_status);
    let topology_mismatch = {
        let graph = runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = runtime
            .network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.topology().is_some_and(|topology| {
            crate::layout_projection::project(
                topology,
                runtime.local,
                graph.outputs(),
                &runtime.network.connected,
                &runtime.network.peer_outputs,
            )
            .unresolved_warning
        })
    };
    if topology_mismatch {
        warning.get_or_insert_with(|| {
            "reported display geometry does not match the current topology".to_owned()
        });
    }
    let revision = next_outputs_revision(runtime);
    runtime
        .network
        .peer_outputs
        .insert(runtime.local, (revision, outputs.clone()));
    publish_peer_outputs(&runtime.shared_status, &runtime.network.peer_outputs);
    runtime
        .mesh
        .broadcast(MeshMessage::Outputs {
            peer: hex(&runtime.local.0),
            revision,
            outputs,
        })
        .await;
    if let Some(warning) = warning.as_deref() {
        tracing::warn!(%warning, "display geometry change warning");
    }
    if let Ok(mut status) = runtime.shared_status.lock()
        && let Some(warning) = warning
    {
        status.layout_warning = Some(warning);
    }
    runtime.shared_status.mark_dirty();
}

pub(super) async fn on_outputs_tick(runtime: &mut Runtime) {
    let (_layout_revision, outputs) = local_outputs(&runtime.network.layout);
    if runtime
        .network
        .peer_outputs
        .get(&runtime.local)
        .is_some_and(|(_, existing)| existing == &outputs)
    {
        return;
    }
    let revision = next_outputs_revision(runtime);
    runtime
        .network
        .peer_outputs
        .insert(runtime.local, (revision, outputs.clone()));
    publish_peer_outputs(&runtime.shared_status, &runtime.network.peer_outputs);
    runtime
        .mesh
        .broadcast(MeshMessage::Outputs {
            peer: hex(&runtime.local.0),
            revision,
            outputs,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard_runtime::clipboard_gate_allowed;

    #[test]
    fn clipboard_gate_requires_every_precondition() {
        let presences = [
            NetworkPresence::Active,
            NetworkPresence::Away,
            NetworkPresence::Left,
            NetworkPresence::Closed,
        ];
        let sessions = [
            PlatformSession::Allowed,
            PlatformSession::Locked,
            PlatformSession::Inactive,
            PlatformSession::Unknown,
            PlatformSession::Blocked,
        ];
        for presence in presences {
            for session in sessions {
                for logind_lockdown in [false, true] {
                    for sleeping in [false, true] {
                        let expected = presence == NetworkPresence::Active
                            && session == PlatformSession::Allowed
                            && !logind_lockdown
                            && !sleeping;
                        assert_eq!(
                            clipboard_gate_allowed(presence, session, logind_lockdown, sleeping),
                            expected,
                            "presence={presence:?} session={session:?} \
                             logind_lockdown={logind_lockdown} sleeping={sleeping}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn clipboard_gate_is_rechecked_after_state_changing_control_events() {
        let reply = || -> oneshot::Sender<Reply> { oneshot::channel().0 };
        let enforced = [
            Event::LogindState(LogindState::default()),
            Event::PrepareForSleep {
                sleeping: true,
                ack: None,
            },
            Event::HelperConnected,
            Event::HelperDisconnected,
            Event::HelperCaptureBlocked {
                reason: "integrity".to_owned(),
                generation: 1,
            },
            Event::HelperCaptureReady { generation: 1 },
            Event::NetworkPrepared {
                id: "network".to_owned(),
            },
            Event::NetworkCreate {
                name: None,
                reply: reply(),
            },
            Event::NetworkActivate {
                id: "network".to_owned(),
                reply: reply(),
            },
            Event::NetworkLeave {
                network: "network".to_owned(),
                reply: reply(),
            },
            Event::NetworkClose {
                network: "network".to_owned(),
                reply: reply(),
            },
            Event::NetworkRename {
                id: "network".to_owned(),
                name: "renamed".to_owned(),
                reply: reply(),
            },
            Event::NetworkRemoveMember {
                network_id: "network".to_owned(),
                peer_id: "peer".to_owned(),
                reply: reply(),
            },
            Event::PeerPaired {
                peer: PeerId([0x11; 16]),
                network: "network".to_owned(),
                inviter: false,
            },
            Event::Away { reply: reply() },
            Event::ResumeNetwork { reply: reply() },
            Event::Capture {
                enabled: false,
                reply: reply(),
            },
        ];
        for (index, event) in enforced.iter().enumerate() {
            assert!(
                control_event_enforces_clipboard_gate(event),
                "expected clipboard gate recheck after enforced event {index}"
            );
        }

        let not_enforced = [
            Event::EdgePrepare,
            Event::LocalActivity { key: false },
            Event::PairDone,
            Event::WarpStarted { generation: 1 },
            Event::ExpireVisualCue { sequence: 1 },
            Event::Capture {
                enabled: true,
                reply: reply(),
            },
        ];
        for (index, event) in not_enforced.iter().enumerate() {
            assert!(
                !control_event_enforces_clipboard_gate(event),
                "unrelated event {index} must not force clipboard gate churn"
            );
        }
    }

    #[test]
    fn outputs_report_warning_respects_hidden_outputs() {
        use std::collections::{HashMap, HashSet};

        fn outputs_topology_unresolved(
            topology: &limina_layout::Topology,
            local: limina_proto::PeerId,
            graph_outputs: &[limina_proto::OutputAnnounce],
            connected: &HashSet<limina_proto::PeerId>,
            peer_outputs: &HashMap<limina_proto::PeerId, (u64, Vec<limina_proto::OutputAnnounce>)>,
        ) -> bool {
            crate::layout_projection::project(
                topology,
                local,
                graph_outputs,
                connected,
                peer_outputs,
            )
            .unresolved_warning
        }

        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(remote, "remote").expect("remote");
        let output = |id: u16| limina_proto::OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let connected: HashSet<_> = [remote].into_iter().collect();
        let mut peer_outputs = HashMap::new();
        peer_outputs.insert(remote, (1, vec![output(0)]));
        let graph_outputs = vec![output(0)];

        topology
            .set_hidden_outputs(local, local, &[0])
            .expect("hide local")
            .expect("changed");
        topology
            .set_hidden_outputs(local, remote, &[0])
            .expect("hide remote")
            .expect("changed");
        assert!(!outputs_topology_unresolved(
            &topology,
            local,
            &graph_outputs,
            &connected,
            &peer_outputs,
        ));

        topology
            .set_hidden_outputs(local, local, &[])
            .expect("show local")
            .expect("changed");
        assert!(!outputs_topology_unresolved(
            &topology,
            local,
            &graph_outputs,
            &connected,
            &peer_outputs,
        ));

        topology
            .set_hidden_outputs(local, remote, &[])
            .expect("show remote")
            .expect("changed");
        assert!(outputs_topology_unresolved(
            &topology,
            local,
            &graph_outputs,
            &connected,
            &peer_outputs,
        ));

        let mut multi_outputs = HashMap::new();
        multi_outputs.insert(remote, (1, vec![output(0)]));
        topology
            .set_hidden_outputs(local, local, &[0])
            .expect("hide multi primary")
            .expect("changed");
        assert!(outputs_topology_unresolved(
            &topology,
            local,
            &[output(0), output(1)],
            &connected,
            &multi_outputs,
        ));
    }

    #[test]
    fn outputs_revisions_increment_monotonically_and_saturate() {
        let mut revision = 0u64;
        assert_eq!(next_revision(&mut revision), 1);
        assert_eq!(revision, 1);
        assert_eq!(next_revision(&mut revision), 2);
        assert_eq!(revision, 2);

        revision = u64::MAX - 1;
        assert_eq!(next_revision(&mut revision), u64::MAX);
        assert_eq!(revision, u64::MAX);
        assert_eq!(
            next_revision(&mut revision),
            u64::MAX,
            "revision must saturate instead of wrapping below peer watermarks"
        );
        assert_eq!(revision, u64::MAX);
    }
}
