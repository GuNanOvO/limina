//! Live seam-calibration drafts.
//!
//! A draft is deliberately transient: the editor owns the committed
//! `alignment.toml` record, while this coordinator only relays normalized
//! ranges and a cursor over the authenticated mesh. It never writes settings
//! and never grants input or focus.

use super::*;

use limina_ipc::{VisualCalibration, VisualCue};
use limina_layout::{SeamEnd, SeamKey};
use limina_mesh::{CalibrationCloseAction, CalibrationClosePhase, CalibrationSessionId};

use super::calibration_state::{CalibrationState, DraftFrame, DraftRange};

#[derive(Debug, Default)]
pub(super) struct CalibrationCoordinator {
    local: Option<LocalPreview>,
    peers: HashMap<PeerId, (u64, u64)>,
    next_seq: u64,
    dragging: Option<u64>,
    global: CalibrationState,
    wire_session: Option<CalibrationSessionId>,
    boot: u64,
    last_pointer: HashMap<PeerId, Instant>,
}

pub(super) struct PreviewDraft {
    pub session: u64,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub cursor: Option<u16>,
    pub x_norm: Option<u16>,
    pub y_norm: Option<u16>,
}

pub(super) struct RemotePreview {
    pub network: String,
    pub session: u64,
    pub seq: u64,
    pub owner: String,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub cursor: Option<u16>,
    pub active: bool,
}

#[derive(Debug, Clone)]
struct LocalPreview {
    session: u64,
    seq: u64,
    seam: SeamKey,
    u0: u16,
    u1: u16,
    v0: u16,
    v1: u16,
    cursor: Option<u16>,
}

impl CalibrationCoordinator {
    pub(super) fn active(&self) -> bool {
        self.local.is_some()
    }

    pub(super) fn local_session(&self) -> Option<u64> {
        self.local.as_ref().map(|preview| preview.session)
    }

    pub(super) fn dragging(&self) -> bool {
        self.dragging.is_some()
    }

    pub(super) fn stop_local(&mut self) {
        self.local = None;
        self.dragging = None;
    }
}

fn valid_range(u0: u16, u1: u16, v0: u16, v1: u16) -> bool {
    u0 < u1 && u1 <= 1000 && v0 < v1 && v1 <= 1000
}

fn seam_exists(runtime: &Runtime, seam: &SeamKey) -> bool {
    let state = runtime
        .network
        .network_state
        .lock()
        .expect("network state mutex");
    let Some(topology) = state.topology() else {
        return false;
    };
    topology.edges().iter().any(|edge| {
        (edge.from == seam.first.peer
            && edge.from_output == seam.first.output
            && edge.side == seam.first.side
            && edge.to == seam.second.peer
            && edge.to_output == seam.second.output
            && edge.side.opposite() == seam.second.side)
            || (edge.from == seam.second.peer
                && edge.from_output == seam.second.output
                && edge.side == seam.second.side
                && edge.to == seam.first.peer
                && edge.to_output == seam.first.output
                && edge.side.opposite() == seam.first.side)
    })
}

fn output_extent(runtime: &Runtime, end: SeamEnd) -> Option<u16> {
    let layout = runtime.network.layout.lock().expect("layout mutex");
    let output = layout.outputs().iter().find(|output| {
        output.id == end.output
            && (end.peer == runtime.local
                || runtime
                    .network
                    .peer_outputs
                    .get(&end.peer)
                    .is_some_and(|(_, outputs)| {
                        outputs.iter().any(|candidate| candidate.id == end.output)
                    }))
    })?;
    Some(match end.side {
        Side::Left | Side::Right => output.height,
        Side::Top | Side::Bottom => output.width,
    })
}

fn local_end(runtime: &Runtime, seam: &SeamKey) -> Option<SeamEnd> {
    if seam.first.peer == runtime.local {
        Some(seam.first)
    } else if seam.second.peer == runtime.local {
        Some(seam.second)
    } else {
        None
    }
}

fn peer_end(runtime: &Runtime, seam: &SeamKey) -> Option<SeamEnd> {
    if seam.first.peer == runtime.local {
        Some(seam.second)
    } else if seam.second.peer == runtime.local {
        Some(seam.first)
    } else {
        None
    }
}

fn active_network(runtime: &Runtime) -> String {
    runtime
        .network
        .network_state
        .lock()
        .expect("network state mutex")
        .active()
        .unwrap_or_default()
        .to_owned()
}

fn mapped_cursor(
    seam: &SeamKey,
    owner: PeerId,
    u0: u16,
    u1: u16,
    v0: u16,
    v1: u16,
    cursor: u16,
) -> Option<u16> {
    let (source_start, source_end, target_start, target_end) = if owner == seam.first.peer {
        (f64::from(u0), f64::from(u1), f64::from(v0), f64::from(v1))
    } else if owner == seam.second.peer {
        (f64::from(v0), f64::from(v1), f64::from(u0), f64::from(u1))
    } else {
        return None;
    };
    if source_end <= source_start || cursor > 1000 {
        return None;
    }
    let t = (f64::from(cursor) - source_start) / (source_end - source_start);
    let mapped = target_start + t * (target_end - target_start);
    if !(-0.5..=1000.5).contains(&mapped) {
        return None;
    }
    Some(mapped.round().clamp(0.0, 1000.0) as u16)
}

#[cfg(test)]
fn preview_cursor(
    current: Option<&LocalPreview>,
    session: u64,
    seam: &SeamKey,
    cursor: Option<u16>,
) -> Option<u16> {
    if let Some(cursor) = cursor {
        return Some(cursor.min(1000));
    }
    current
        .filter(|preview| preview.session == session && &preview.seam == seam)
        .and_then(|preview| preview.cursor)
}

pub(super) fn gesture(runtime: &mut Runtime, session: u64, dragging: bool) {
    runtime.calibration.dragging = dragging.then_some(session);
}

pub(super) async fn action(runtime: &mut Runtime, session: u64, action: String) {
    let peer = runtime
        .calibration
        .local
        .as_ref()
        .filter(|preview| preview.session == session)
        .and_then(|preview| peer_end(runtime, &preview.seam).map(|end| end.peer))
        .or_else(|| {
            runtime
                .calibration
                .peers
                .iter()
                .find(|(_, (known_session, _))| *known_session == session)
                .map(|(peer, _)| *peer)
        });
    let Some(peer) = peer else {
        return;
    };
    runtime
        .mesh
        .send(
            peer,
            MeshMessage::CalibrationAction {
                network: active_network(runtime),
                session,
                action,
            },
        )
        .await;
}

impl Runtime {
    fn publish_calibration(&mut self, seam: &SeamKey) -> Option<VisualCue> {
        let local = local_end(self, seam)?;
        let preview = self.calibration.local.as_ref()?;
        let (start, end, peer_start, peer_end) = if local.peer == seam.first.peer {
            (preview.u0, preview.u1, preview.v0, preview.v1)
        } else {
            (preview.v0, preview.v1, preview.u0, preview.u1)
        };
        let cue = VisualCue::calibration(
            0,
            local.output,
            local.side,
            VisualCalibration {
                session: preview.session,
                start: start.min(1000),
                end: end.min(1000),
                cursor: preview.cursor,
                peer_start: Some(peer_start),
                peer_end: Some(peer_end),
            },
        );
        visual::publish_calibration(self, cue.clone());
        Some(cue)
    }

    pub(super) async fn on_calibration_preview(&mut self, draft: PreviewDraft) {
        let PreviewDraft {
            session,
            seam,
            u0,
            u1,
            v0,
            v1,
            cursor,
            x_norm,
            y_norm,
        } = draft;
        if session == 0 || !valid_range(u0, u1, v0, v1) || !seam_exists(self, &seam) {
            return;
        }
        let network = active_network(self);
        let opened = self.calibration.global.session().is_none();
        let Some(wire) = self.wire_session(session) else {
            return;
        };
        if opened {
            self.mesh
                .broadcast(MeshMessage::CalibrationOpen {
                    network: network.clone(),
                    session: wire,
                })
                .await;
        }
        let edges = self.topology_edges();
        let Ok(global_seq) = self.calibration.global.next_sequence() else {
            return;
        };
        if self
            .calibration
            .global
            .apply_draft(
                DraftFrame {
                    network: &network,
                    id: wire,
                    seq: global_seq,
                    owner: self.local,
                    seam: &seam,
                    range: DraftRange { u0, u1, v0, v1 },
                    active: true,
                },
                &edges,
            )
            .is_err()
        {
            return;
        }
        self.mesh
            .broadcast(MeshMessage::CalibrationDraft {
                network: network.clone(),
                session: wire,
                seq: global_seq,
                owner: self.local,
                seam: seam.clone(),
                u0,
                u1,
                v0,
                v1,
                active: true,
            })
            .await;
        if let (Some(x_norm), Some(y_norm), Some(local)) = (x_norm, y_norm, local_end(self, &seam))
            && x_norm <= 1000
            && y_norm <= 1000
        {
            self.mesh
                .broadcast(MeshMessage::CalibrationPointer {
                    network,
                    session: wire,
                    owner: self.local,
                    seq: global_seq,
                    output: local.output,
                    x_norm,
                    y_norm,
                    active: true,
                })
                .await;
        }
        let wire_cursor = cursor.map(|cursor| cursor.min(1000));
        let Some(other) = peer_end(self, &seam) else {
            return;
        };
        let previous = self.calibration.local.clone();
        let stored_cursor = wire_cursor.or_else(|| {
            previous
                .as_ref()
                .filter(|prev| prev.session == session && prev.seam == seam)
                .and_then(|prev| prev.cursor)
        });
        self.calibration.next_seq = self.calibration.next_seq.saturating_add(1);
        let seq = self.calibration.next_seq;
        self.calibration.local = Some(LocalPreview {
            session,
            seq,
            seam: seam.clone(),
            u0,
            u1,
            v0,
            v1,
            cursor: stored_cursor,
        });
        let network = active_network(self);
        if let Some(prev) = previous
            && let Some(prev_other) = peer_end(self, &prev.seam)
            && prev_other.peer != other.peer
        {
            self.mesh
                .send(
                    prev_other.peer,
                    MeshMessage::CalibrationPreview {
                        network: network.clone(),
                        session: prev.session,
                        seq: prev.seq.saturating_add(1),
                        owner: hex(&self.local.0),
                        seam: prev.seam,
                        u0: prev.u0,
                        u1: prev.u1,
                        v0: prev.v0,
                        v1: prev.v1,
                        cursor: None,
                        active: false,
                    },
                )
                .await;
        }
        self.publish_calibration(&seam);
        self.mesh
            .send(
                other.peer,
                MeshMessage::CalibrationPreview {
                    network,
                    session,
                    seq,
                    owner: hex(&self.local.0),
                    seam,
                    u0,
                    u1,
                    v0,
                    v1,
                    cursor: wire_cursor,
                    active: true,
                },
            )
            .await;
    }

    pub(super) async fn clear_calibration_drafts(&mut self) {
        self.calibration.peers.clear();
        let Some(preview) = self.calibration.local.take() else {
            self.calibration.dragging = None;
            visual::clear_calibration(self);
            return;
        };
        self.calibration.dragging = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_request = None;
        }
        visual::clear_calibration(self);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session: preview.session,
                        seq: preview.seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: None,
                        active: false,
                    },
                )
                .await;
        }
    }

    pub(super) async fn on_calibration_end(&mut self, session: u64) {
        let mut cleared_peer = false;
        self.calibration.peers.retain(|_, (known_session, _)| {
            let keep = *known_session != session;
            if !keep {
                cleared_peer = true;
            }
            keep
        });
        if let Ok(mut status) = self.shared_status.lock()
            && status
                .calibration_request
                .as_ref()
                .is_some_and(|req| req.session == session)
        {
            status.calibration_request = None;
        }
        let Some(preview) = self.calibration.local.take() else {
            self.calibration.dragging = None;
            if cleared_peer {
                visual::clear_calibration(self);
            }
            return;
        };
        if preview.session != session {
            self.calibration.local = Some(preview);
            if cleared_peer {
                visual::clear_calibration(self);
            }
            return;
        }
        self.calibration.dragging = None;
        visual::clear_calibration(self);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session,
                        seq: preview.seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: None,
                        active: false,
                    },
                )
                .await;
        }
    }

    pub(super) async fn on_remote_calibration(&mut self, peer: PeerId, preview: RemotePreview) {
        let RemotePreview {
            network,
            session,
            seq,
            owner,
            seam,
            u0,
            u1,
            v0,
            v1,
            cursor,
            active,
        } = preview;
        if owner != hex(&peer.0) || session == 0 {
            return;
        }
        if !active {
            if let Some((known_session, _)) = self.calibration.peers.get(&peer)
                && *known_session == session
            {
                self.calibration.peers.remove(&peer);
                visual::clear_calibration(self);
            }
            if self
                .calibration
                .local
                .as_ref()
                .is_some_and(|preview| preview.session == session)
            {
                self.calibration.local = None;
                self.calibration.dragging = None;
                if let Ok(mut status) = self.shared_status.lock()
                    && status.calibration_request.is_none()
                {
                    status.calibration_request = Some(limina_ipc::CalibrationRequest {
                        session,
                        action: "cancel".to_owned(),
                    });
                }
                visual::clear_calibration(self);
                self.shared_status.mark_dirty();
            }
            return;
        }
        if !valid_range(u0, u1, v0, v1) || !seam_exists(self, &seam) {
            return;
        }
        if self
            .calibration
            .peers
            .get(&peer)
            .is_some_and(|(known_session, known_seq)| {
                *known_session == session && seq <= *known_seq
            })
        {
            return;
        }
        let network_id = self
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .unwrap_or_default()
            .to_owned();
        if network_id != network {
            return;
        }
        let Some(local) = local_end(self, &seam) else {
            return;
        };
        let local_cursor =
            cursor.and_then(|cursor| mapped_cursor(&seam, peer, u0, u1, v0, v1, cursor));
        if let Some(local_preview) = self.calibration.local.as_mut()
            && local_preview.session == session
            && local_preview.seam == seam
            && cursor.is_some()
        {
            local_preview.cursor = local_cursor;
        }
        let (start, end, peer_start, peer_end) = if local.peer == seam.first.peer {
            (u0, u1, v0, v1)
        } else {
            (v0, v1, u0, u1)
        };
        let cue = VisualCue::calibration(
            0,
            local.output,
            local.side,
            VisualCalibration {
                session,
                start,
                end,
                cursor: local_cursor,
                peer_start: Some(peer_start),
                peer_end: Some(peer_end),
            },
        );
        visual::publish_calibration(self, cue);
        self.calibration.peers.insert(peer, (session, seq));
    }

    pub(super) async fn on_calibration_cursor(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    ) {
        let Some(preview) = self.calibration.local.clone() else {
            return;
        };
        let Some(local) = local_end(self, &preview.seam) else {
            return;
        };
        if local.output != output || local.side != side {
            return;
        }
        let Some(extent) = output_extent(self, local) else {
            return;
        };
        let cursor = position
            .and_then(|position| u16::try_from(position.max(0)).ok())
            .map(|position| {
                let extent = i32::from(extent.max(1));
                ((i32::from(position) * 1000) / extent).clamp(0, 1000) as u16
            })
            .unwrap_or(along.min(1000));
        if preview.cursor == Some(cursor) {
            return;
        }
        self.calibration.next_seq = self.calibration.next_seq.saturating_add(1);
        let seq = self.calibration.next_seq;
        self.calibration.local = Some(LocalPreview {
            seq,
            cursor: Some(cursor),
            ..preview.clone()
        });
        self.publish_calibration(&preview.seam);
        if let Some(other) = peer_end(self, &preview.seam) {
            let network = active_network(self);
            self.mesh
                .send(
                    other.peer,
                    MeshMessage::CalibrationPreview {
                        network,
                        session: preview.session,
                        seq,
                        owner: hex(&self.local.0),
                        seam: preview.seam,
                        u0: preview.u0,
                        u1: preview.u1,
                        v0: preview.v0,
                        v1: preview.v1,
                        cursor: Some(cursor),
                        active: true,
                    },
                )
                .await;
        }
    }
}

impl Runtime {
    fn topology_edges(&self) -> Vec<limina_proto::TopologyEdge> {
        self.network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .map(|topology| topology.edges().to_vec())
            .unwrap_or_default()
    }

    fn wire_session(&mut self, session: u64) -> Option<CalibrationSessionId> {
        if let Some(id) = self.calibration.wire_session
            && id.counter == session
        {
            return Some(id);
        }
        if self.calibration.global.session().is_some() {
            return None;
        }
        if self.calibration.boot == 0 {
            self.calibration.boot = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos() as u64)
                .unwrap_or(1);
        }
        let id = CalibrationSessionId {
            opened_by: self.local,
            boot: self.calibration.boot,
            counter: session,
        };
        self.calibration
            .global
            .open(active_network(self), id, self.local)
            .ok()?;
        self.calibration.wire_session = Some(id);
        Some(id)
    }

    pub(super) async fn on_global_open(
        &mut self,
        peer: PeerId,
        network: String,
        session: CalibrationSessionId,
    ) {
        if session.opened_by != peer {
            return;
        }
        if active_network(self) != network {
            return;
        }
        if self.calibration.global.session().is_some() {
            return;
        }
        if self.calibration.global.open(network, session, peer).is_ok() {
            self.calibration.wire_session = Some(session);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_global_draft(
        &mut self,
        peer: PeerId,
        network: String,
        session: CalibrationSessionId,
        seq: u64,
        owner: PeerId,
        seam: SeamKey,
        u0: u16,
        u1: u16,
        v0: u16,
        v1: u16,
        active: bool,
    ) {
        let opener = self
            .calibration
            .global
            .session()
            .map(|known| known.id.opened_by);
        if opener != Some(peer)
            || self.calibration.global.validate_source(peer, peer).is_err()
            || owner != peer
        {
            return;
        }
        let edges = self.topology_edges();
        if self
            .calibration
            .global
            .apply_draft(
                DraftFrame {
                    network: &network,
                    id: session,
                    seq,
                    owner,
                    seam: &seam,
                    range: DraftRange { u0, u1, v0, v1 },
                    active,
                },
                &edges,
            )
            .is_err()
        {
            return;
        }
        let Some(local) = local_end(self, &seam) else {
            return;
        };
        if !active {
            visual::clear_calibration(self);
            return;
        }
        let (start, end, peer_start, peer_end) = if local.peer == seam.first.peer {
            (u0, u1, v0, v1)
        } else {
            (v0, v1, u0, u1)
        };
        let cue = VisualCue::calibration(
            0,
            local.output,
            local.side,
            VisualCalibration {
                session: session.counter,
                start,
                end,
                cursor: None,
                peer_start: Some(peer_start),
                peer_end: Some(peer_end),
            },
        );
        visual::publish_calibration(self, cue);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_global_pointer(
        &mut self,
        peer: PeerId,
        network: String,
        session: CalibrationSessionId,
        owner: PeerId,
        seq: u64,
        output: u16,
        x_norm: u16,
        y_norm: u16,
        active: bool,
    ) {
        if owner != peer || x_norm > 1000 || y_norm > 1000 {
            return;
        }
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || current.network != network {
            return;
        }
        let outputs_known = self
            .network
            .peer_outputs
            .get(&peer)
            .is_some_and(|(_, outputs)| outputs.iter().any(|candidate| candidate.id == output));
        if !outputs_known {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.calibration.last_pointer.get(&peer)
            && now.duration_since(*last) < Duration::from_millis(33)
        {
            return;
        }
        self.calibration.last_pointer.insert(peer, now);
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_pointer = active.then_some(limina_ipc::CalibrationPointerView {
                peer: hex(&peer.0),
                output,
                x_norm,
                y_norm,
                seq,
            });
        }
        self.shared_status.mark_dirty();
    }

    pub(super) async fn on_global_close(
        &mut self,
        peer: PeerId,
        session: CalibrationSessionId,
        action: CalibrationCloseAction,
        phase: CalibrationClosePhase,
    ) {
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || peer != session.opened_by {
            return;
        }
        match phase {
            CalibrationClosePhase::Committed
            | CalibrationClosePhase::Reset
            | CalibrationClosePhase::Cancelled => {
                self.calibration.global.close();
                self.calibration.wire_session = None;
                self.calibration.local = None;
                self.calibration.dragging = None;
                visual::clear_calibration(self);
                let _ = action;
            }
            CalibrationClosePhase::Request => {
                if peer != session.opened_by {
                    self.mesh
                        .send(
                            session.opened_by,
                            MeshMessage::CalibrationClose {
                                network: active_network(self),
                                session,
                                by: peer,
                                action,
                                phase: CalibrationClosePhase::Request,
                                revision: None,
                                error: None,
                            },
                        )
                        .await;
                    return;
                }
                if action == CalibrationCloseAction::Cancel {
                    self.mesh
                        .broadcast(MeshMessage::CalibrationClose {
                            network: active_network(self),
                            session,
                            by: self.local,
                            action,
                            phase: CalibrationClosePhase::Cancelled,
                            revision: None,
                            error: None,
                        })
                        .await;
                    self.calibration.global.close();
                    self.calibration.wire_session = None;
                    self.calibration.local = None;
                    self.calibration.dragging = None;
                    visual::clear_calibration(self);
                } else if let Ok(mut status) = self.shared_status.lock() {
                    status.calibration_request = Some(limina_ipc::CalibrationRequest {
                        session: session.counter,
                        action: match action {
                            CalibrationCloseAction::Save => "save",
                            CalibrationCloseAction::Reset => "reset",
                            CalibrationCloseAction::Cancel => "cancel",
                        }
                        .to_owned(),
                    });
                }
                self.shared_status.mark_dirty();
            }
            CalibrationClosePhase::Failed => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seam() -> SeamKey {
        SeamKey::new(
            SeamEnd {
                peer: PeerId([1; 16]),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: PeerId([2; 16]),
                output: 1,
                side: Side::Left,
            },
        )
    }

    #[test]
    fn normalized_ranges_are_monotonic_and_bounded() {
        assert!(valid_range(0, 1000, 100, 900));
        assert!(!valid_range(5, 5, 0, 1000));
        assert!(!valid_range(0, 1001, 0, 1000));
        assert!(!valid_range(0, 1000, 900, 100));
    }

    #[test]
    fn heartbeat_keeps_the_last_cursor_until_the_seam_or_session_changes() {
        let seam = seam();
        let current = LocalPreview {
            session: 7,
            seq: 3,
            seam: seam.clone(),
            u0: 0,
            u1: 1000,
            v0: 0,
            v1: 1000,
            cursor: Some(420),
        };
        assert_eq!(preview_cursor(Some(&current), 7, &seam, None), Some(420));
        assert_eq!(preview_cursor(Some(&current), 8, &seam, None), None);
        assert_eq!(
            preview_cursor(Some(&current), 7, &seam, Some(1200)),
            Some(1000)
        );
    }

    #[test]
    fn cursor_maps_across_both_seam_directions() {
        let seam = seam();
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 200, 800, 0, 1000, 500),
            Some(500)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.second.peer, 200, 800, 0, 1000, 500),
            Some(500)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 0, 1000, 200, 800, 0),
            Some(200)
        );
        assert_eq!(
            mapped_cursor(&seam, seam.first.peer, 0, 1000, 200, 800, 1000),
            Some(800)
        );
        assert_eq!(
            mapped_cursor(&seam, PeerId([3; 16]), 0, 1000, 0, 1000, 500),
            None
        );
    }
}
