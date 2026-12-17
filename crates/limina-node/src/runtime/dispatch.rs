//! Top-level runtime event dispatch and periodic output projection.

use super::*;

fn set_local_input_presence(runtime: &mut Runtime, present: Option<bool>) {
    runtime.session_state.local_input_presence = present;
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.local_input_present = present;
    }
    runtime.shared_status.mark_dirty();
}

pub(super) async fn on_control_event(runtime: &mut Runtime, event: Event) {
    match event {
        Event::EdgePrepare => runtime.on_edge_prepare().await,
        Event::LocalActivity { key } => runtime.on_local_activity(key).await,
        Event::LocalKey { event } => runtime.on_local_key(event).await,
        Event::InputDevicesUnavailable => runtime.on_input_devices_unavailable(),
        Event::LogindState(state) => session::on_logind_state(runtime, state).await,
        Event::PrepareForSleep { sleeping, ack } => {
            session::on_prepare_for_sleep(runtime, sleeping).await;
            if let Some(ack) = ack {
                let _ = ack.send(());
            }
        }
        Event::ClipboardLocal { message } => runtime.clipboard.on_local(message).await,
        Event::WarpStarted { generation } => runtime.on_warp_started(generation),
        Event::WarpCompleted { generation } => runtime.on_warp_completed(generation).await,
        Event::Edge {
            output,
            side,
            along,
            reply,
        } => {
            runtime
                .on_edge_command_inner(output, side, along, reply, true)
                .await
        }
        Event::HelperEdge { candidates } => {
            runtime.on_helper_edge(candidates).await;
        }
        Event::HelperConnected => {
            suppress::clear(runtime);
            // A new helper restarts block generations at 1; never treat
            // its first frame as stale from the previous connection.
            set_local_input_presence(runtime, None);
            runtime.session_state.session.clear_kept_continuity();
            runtime.session_state.session.on_helper_connected();
        }
        Event::HelperDisconnected => {
            suppress::clear(runtime);
            // The old helper can no longer report ready for a blocked
            // generation. Drop the high-water mark and re-derive the
            // session instead of staying blocked forever.
            set_local_input_presence(runtime, None);
            runtime.session_state.session.clear_kept_continuity();
            let was_blocked = runtime
                .session_state
                .session
                .on_helper_disconnected(runtime.session_state.target_uid);
            runtime.session_state.capture_block_reason = None;
            runtime.session_state.local_capture = false;
            runtime.pending_input_ack = None;
            if was_blocked {
                runtime.pending.clear();
                runtime.edge_state.deferred_pointer.clear();
            }
            if let Ok(mut status) = runtime.shared_status.lock() {
                status.enabled = runtime.session_state.session.capture_intent == CaptureIntent::On;
                status.capture_effective = false;
                status.capture_block_reason = None;
            }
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
            source,
            epoch,
            reply,
        } => {
            runtime
                .on_edge_handoff_probe(output, side, along, source, epoch, reply)
                .await
        }
        Event::InputPresence { present } => {
            if present == Some(true) && !runtime.settings.remote_unlock_keep_after_unlock {
                // Devices appeared, so an automatic no-device keep is no
                // longer justified. Explicitly configured keep continues
                // until physical input, teardown, or disabling remote unlock.
                runtime.session_state.session.clear_kept_continuity();
            }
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
                runtime.session_state.session.clear_kept_continuity();
            }
            if changed {
                tracing::info!(available, "local input monitor health changed");
            }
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
            // Topology edges are keyed by real output ids. A newly
            // reported id must be projected without waiting for another
            // topology edit, or a 2x2 setup silently loses its edge.
            sync_layout_from_topology(
                &runtime.network.network_state,
                &runtime.network.layout,
                &runtime.network.layout_path,
                &runtime.shared_status,
                runtime.local,
            );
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
                .expect("network state mutex")
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() == Some(id.as_str()) {
                if matches!(
                    runtime.network.network_presence,
                    NetworkPresence::Left | NetworkPresence::Closed
                ) {
                    runtime.session_state.session.clear_kept_continuity();
                    runtime.network.network_presence = NetworkPresence::Active;
                    let _ = runtime
                        .network
                        .network_state
                        .lock()
                        .expect("network state mutex")
                        .set_local_presence(NodePresence::Active);
                    runtime.network.refresh_discovery_announcement();
                    runtime.refresh_runtime_status();
                }
                if runtime.mesh.network() != id {
                    runtime.mesh.set_network(id.clone());
                    runtime.mesh.reconnect();
                    runtime.network.connected.clear();
                }
                refresh_network_status(
                    &runtime.shared_status,
                    &runtime.network.network_state,
                    &runtime.network.peer_store,
                    &runtime.network.connected,
                );
                sync_layout_from_topology(
                    &runtime.network.network_state,
                    &runtime.network.layout,
                    &runtime.network.layout_path,
                    &runtime.shared_status,
                    runtime.local,
                );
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
        Event::Shutdown { reply } => runtime.on_shutdown(reply).await,
        Event::TakeFocus { reply } => runtime.on_take_focus(reply).await,
        Event::Operate { target, reply } => runtime.on_operate(target, reply).await,
        Event::ReleaseTarget { reply } => runtime.on_release_target(reply).await,
    }
}

pub(super) async fn on_outputs_tick(runtime: &mut Runtime) {
    runtime.clipboard.expire_incoming(Instant::now());
    let (revision, outputs) = local_outputs(&runtime.network.layout);
    runtime
        .mesh
        .broadcast(MeshMessage::Outputs {
            peer: hex(&runtime.local.0),
            revision,
            outputs,
        })
        .await;
}
