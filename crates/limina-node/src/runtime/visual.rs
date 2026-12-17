//! Passive visual-cue publication. Cues are carried in the regular status
//! snapshot so every local overlay consumer sees them without another socket
//! or a second control protocol. Disabled settings never touch status.

use super::*;

pub(super) fn publish(runtime: &Runtime, mut cue: limina_ipc::VisualCue) {
    if !runtime.settings.visual_cues {
        return;
    }
    let mut status = runtime
        .shared_status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cue.sequence = status
        .visual_cue
        .as_ref()
        .map_or(1, |previous| previous.sequence.saturating_add(1));
    let sequence = cue.sequence;
    let duration_ms = cue.duration_ms;
    status.visual_cue = Some(cue);
    drop(status);
    runtime.shared_status.mark_dirty();
    let events = runtime.events_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(u64::from(duration_ms) + 50)).await;
        let _ = events.send(Event::ExpireVisualCue { sequence }).await;
    });
}

pub(super) fn identify_local(runtime: &Runtime, output: u16) {
    if !runtime.settings.visual_cues {
        return;
    }
    publish(runtime, limina_ipc::VisualCue::identify_screen(0, output));
}

pub(super) async fn identify_target(
    runtime: &Runtime,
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
            if !runtime
                .network
                .peer_capabilities
                .get(&peer)
                .is_some_and(|caps| caps.iter().any(|cap| cap == limina_mesh::CAP_VISUAL_CUE))
            {
                let _ = reply.send(Reply::error("device does not support visual cues"));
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
