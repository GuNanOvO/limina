//! Passive visual-cue publication. Cues are carried in the regular status
//! snapshot so every local overlay consumer sees them without another socket
//! or a second control protocol. Disabled settings never touch status.

use super::*;

pub(super) fn publish(runtime: &mut Runtime, cue: limina_ipc::VisualCue) {
    if !runtime.settings.visual_cues || runtime.calibration.active() {
        return;
    }
    publish_any(runtime, cue);
}

fn publish_any(runtime: &mut Runtime, mut cue: limina_ipc::VisualCue) {
    // Runtime-level monotonic counter: expiry clears `status.visual_cue` but
    // must not reset the sequence seen by overlays and status watchers.
    cue.sequence = runtime.shared_status.next_visual_cue_sequence();
    let sequence = cue.sequence;
    let duration_ms = cue.duration_ms;
    let mut status = runtime
        .shared_status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    status.visual_cue = Some(cue);
    drop(status);
    runtime.shared_status.mark_dirty();
    let events = runtime.events_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::from(duration_ms) + 50)).await;
        let _ = events.send(Event::ExpireVisualCue { sequence }).await;
    });
}

pub(super) async fn locate_cursor(runtime: &mut Runtime) {
    if !runtime.settings.visual_cues || runtime.calibration.active() {
        return;
    }
    if !runtime
        .input_telemetry
        .claim_locate_request(Runtime::now_ms())
    {
        return;
    }
    let queried = crate::helper_bridge::query_cursor_position(&runtime.helper).await;
    let (_, outputs) = local_outputs(&runtime.network.layout);
    let point = crate::locate_cursor::resolve_point(
        &outputs,
        queried,
        runtime.input_telemetry.last_local_cursor,
    );
    if queried.is_some() {
        runtime
            .input_telemetry
            .record_resolved_cursor(&outputs, point);
    }
    publish(
        runtime,
        limina_ipc::VisualCue::locate_cursor(0, point.output, point.x, point.y),
    );
}

pub(super) async fn shake_locate(runtime: &mut Runtime) {
    if !runtime.settings.shake_to_locate {
        return;
    }
    let outbound = runtime.outbound_active();
    let target = outbound.map(|lease| lease.target);
    let destination = crate::locate_cursor::destination_for(
        runtime.network.active_network().is_some(),
        target.is_some_and(|peer| runtime.network.connected.contains(&peer)),
        target,
        runtime.focus_state.focus == runtime.local,
        runtime.pending_lease.is_some(),
    );
    match destination {
        crate::locate_cursor::LocateDestination::Peer(peer) => {
            runtime.mesh.send_locate_cursor(peer).await;
        }
        crate::locate_cursor::LocateDestination::Local => locate_cursor(runtime).await,
        crate::locate_cursor::LocateDestination::Skip => {}
    }
}

pub(super) fn identify_local(runtime: &mut Runtime, output: u16) {
    if !runtime.settings.visual_cues {
        return;
    }
    publish(runtime, limina_ipc::VisualCue::identify_screen(0, output));
}

pub(super) async fn identify_target(
    runtime: &mut Runtime,
    target: Option<String>,
    output: u16,
    reply: oneshot::Sender<Reply>,
) {
    if let Some(target) = target {
        let Some(peer) = parse_peer(&target) else {
            let _ = reply.send(Reply::error("invalid device id"));
            return;
        };
        if peer != runtime.local {
            if !runtime.network.connected.contains(&peer) {
                let _ = reply.send(Reply::error("device is not connected"));
                return;
            }
            runtime
                .mesh
                .send(peer, MeshMessage::IdentifyScreen { target, output })
                .await;
            let _ = reply.send(Reply::ok("screen cue sent", None));
            return;
        }
    }
    if !runtime.settings.visual_cues {
        let _ = reply.send(Reply::error("visual cues are disabled"));
        return;
    }
    identify_local(runtime, output);
    let _ = reply.send(Reply::ok("screen cue sent", None));
}
