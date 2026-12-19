//! Live seam-calibration drafts.
//!
//! A draft is deliberately transient: the editor owns the committed
//! `alignment.toml` record, while this coordinator only relays normalized
//! ranges and a cursor over the authenticated mesh. It never writes settings
//! and never grants input or focus.

use super::*;

use limina_ipc::{VisualCalibration, VisualCue};
use limina_layout::{GeometryFingerprint, SeamCalibration, SeamEnd, SeamKey, Topology};
use limina_mesh::{
    CalibrationCloseAction, CalibrationCloseError, CalibrationClosePhase, CalibrationSessionId,
};

use super::calibration_state::{CalibrationState, DraftFrame, DraftRange};

#[derive(Debug, Default)]
pub(super) struct CalibrationCoordinator {
    local: Option<LocalPreview>,
    peers: HashMap<PeerId, (u64, u64)>,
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

#[derive(Debug, Clone)]
struct LocalPreview {
    session: u64,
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

fn output_announce(runtime: &Runtime, end: SeamEnd) -> Option<limina_proto::OutputAnnounce> {
    if end.peer == runtime.local {
        return runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .outputs()
            .iter()
            .find(|output| output.id == end.output)
            .cloned();
    }
    runtime
        .network
        .peer_outputs
        .get(&end.peer)
        .and_then(|(_, outputs)| {
            outputs
                .iter()
                .find(|output| output.id == end.output)
                .cloned()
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

pub(super) fn gesture(runtime: &mut Runtime, session: u64, dragging: bool) {
    runtime.calibration.dragging = dragging.then_some(session);
}

pub(super) async fn action(runtime: &mut Runtime, session: u64, action: String) {
    if let Some(wire) = runtime.calibration.wire_session
        && wire.counter == session
    {
        let close = match action.as_str() {
            "save" => Some(CalibrationCloseAction::Save),
            "reset" => Some(CalibrationCloseAction::Reset),
            "cancel" => Some(CalibrationCloseAction::Cancel),
            _ => None,
        };
        if let Some(close) = close {
            let local = runtime.local;
            runtime
                .on_global_close(local, wire, close, CalibrationClosePhase::Request)
                .await;
        }
        return;
    }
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
        let opener = self
            .calibration
            .global
            .session()
            .map(|known| known.id.opened_by);
        if let Some(opener) = opener
            && opener != self.local
        {
            self.mesh
                .send(
                    opener,
                    MeshMessage::CalibrationDraft {
                        network,
                        session: wire,
                        seq: 0,
                        owner: self.local,
                        seam: seam.clone(),
                        u0,
                        u1,
                        v0,
                        v1,
                        active: true,
                    },
                )
                .await;
            self.calibration.local = Some(LocalPreview {
                session,
                seam: seam.clone(),
                u0,
                u1,
                v0,
                v1,
                cursor: cursor.map(|cursor| cursor.min(1000)),
            });
            self.publish_calibration(&seam);
            return;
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
        let Some(_other) = peer_end(self, &seam) else {
            return;
        };
        let previous = self.calibration.local.clone();
        let stored_cursor = wire_cursor.or_else(|| {
            previous
                .as_ref()
                .filter(|prev| prev.session == session && prev.seam == seam)
                .and_then(|prev| prev.cursor)
        });
        self.calibration.local = Some(LocalPreview {
            session,
            seam: seam.clone(),
            u0,
            u1,
            v0,
            v1,
            cursor: stored_cursor,
        });
        let _ = previous;
        self.publish_calibration(&seam);
    }

    async fn commit_global_drafts(
        &mut self,
        _session: &CalibrationSessionId,
    ) -> Result<u64, CalibrationCloseError> {
        let network = active_network(self);
        let drafts: Vec<(SeamKey, DraftRange)> = {
            let state = self.calibration.global.drafts();
            state
                .iter()
                .map(|(seam, draft)| {
                    (
                        seam.clone(),
                        DraftRange {
                            u0: draft.u0,
                            u1: draft.u1,
                            v0: draft.v0,
                            v1: draft.v1,
                        },
                    )
                })
                .collect()
        };
        let announce = {
            let state = self
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let Some(topology) = state.topology() else {
                return Err(CalibrationCloseError::GeometryUnavailable);
            };
            topology.announcement()
        };
        let mut builder =
            Topology::from_announcement(announce).map_err(|_| CalibrationCloseError::Conflict)?;
        let mut calibrations = Vec::with_capacity(drafts.len());
        for (seam, range) in drafts {
            let (Some(first), Some(second)) = (
                output_announce(self, seam.first),
                output_announce(self, seam.second),
            ) else {
                return Err(CalibrationCloseError::GeometryUnavailable);
            };
            let geometry = GeometryFingerprint::new(network.clone(), &first, &second);
            let u_extent = geometry.first.along_extent(seam.first.side);
            let v_extent = geometry.second.along_extent(seam.second.side);
            let scale = |value: u16, extent: f64| f64::from(value) / 1000.0 * extent;
            calibrations.push(
                SeamCalibration::new(
                    seam.clone(),
                    geometry,
                    scale(range.u0, u_extent),
                    scale(range.u1, u_extent),
                    scale(range.v0, v_extent),
                    scale(range.v1, v_extent),
                )
                .map_err(|_| CalibrationCloseError::InvalidRange)?,
            );
        }
        let edited = builder
            .set_calibrations(self.local, calibrations)
            .map_err(|_| CalibrationCloseError::InvalidRange)?;
        let revision = edited.revision;
        if let Err(err) = self.persist_alignments(&network, &edited) {
            tracing::warn!(%err, "could not persist alignment.toml; keeping calibration open");
            return Err(CalibrationCloseError::Conflict);
        }
        self.network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(edited.clone())
            .map_err(|_| CalibrationCloseError::Conflict)?;
        self.mesh
            .broadcast(MeshMessage::Topology {
                network,
                topology: edited,
            })
            .await;
        Ok(revision)
    }

    pub(super) async fn clear_calibration_drafts(&mut self) {
        self.calibration.peers.clear();
        let Some(_preview) = self.calibration.local.take() else {
            self.calibration.dragging = None;
            visual::clear_calibration(self);
            return;
        };
        self.calibration.dragging = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_request = None;
        }
        visual::clear_calibration(self);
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
        self.calibration.local = Some(LocalPreview {
            cursor: Some(cursor),
            ..preview.clone()
        });
        self.publish_calibration(&preview.seam);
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
        let canonical = opener == Some(peer);
        let reassign = opener == Some(self.local) && peer != self.local;
        if (!canonical && !reassign)
            || owner != peer
            || (canonical && self.calibration.global.validate_source(peer, peer).is_err())
        {
            return;
        }
        let seq = if reassign {
            match self.calibration.global.next_sequence() {
                Ok(seq) => seq,
                Err(_) => return,
            }
        } else {
            seq
        };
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
        if reassign {
            self.mesh
                .broadcast(MeshMessage::CalibrationDraft {
                    network: network.clone(),
                    session,
                    seq,
                    owner,
                    seam: seam.clone(),
                    u0,
                    u1,
                    v0,
                    v1,
                    active,
                })
                .await;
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
        if x_norm > 1000 || y_norm > 1000 {
            return;
        }
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || current.network != network {
            return;
        }
        let relayed = owner != peer;
        if relayed && peer != current.id.opened_by {
            return;
        }
        let outputs_known = self
            .network
            .peer_outputs
            .get(&owner)
            .is_some_and(|(_, outputs)| outputs.iter().any(|candidate| candidate.id == output));
        if !outputs_known {
            return;
        }
        if self.local == current.id.opened_by && peer != self.local {
            self.mesh
                .broadcast(MeshMessage::CalibrationPointer {
                    network: network.clone(),
                    session,
                    owner,
                    seq,
                    output,
                    x_norm,
                    y_norm,
                    active,
                })
                .await;
        }
        let now = Instant::now();
        if let Some(last) = self.calibration.last_pointer.get(&owner)
            && now.duration_since(*last) < Duration::from_millis(33)
        {
            return;
        }
        self.calibration.last_pointer.insert(owner, now);
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_pointer = active.then_some(limina_ipc::CalibrationPointerView {
                peer: hex(&owner.0),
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
        if current.id != session {
            return;
        }
        if peer != session.opened_by && phase != CalibrationClosePhase::Request {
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
                if peer != session.opened_by && self.local != session.opened_by {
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
                let (phase, revision, error) = match action {
                    CalibrationCloseAction::Cancel => {
                        (CalibrationClosePhase::Cancelled, None, None)
                    }
                    CalibrationCloseAction::Reset => (CalibrationClosePhase::Reset, None, None),
                    CalibrationCloseAction::Save => match self.commit_global_drafts(&session).await
                    {
                        Ok(revision) => (CalibrationClosePhase::Committed, Some(revision), None),
                        Err(err) => (CalibrationClosePhase::Failed, None, Some(err)),
                    },
                };
                self.mesh
                    .broadcast(MeshMessage::CalibrationClose {
                        network: active_network(self),
                        session,
                        by: self.local,
                        action,
                        phase,
                        revision,
                        error,
                    })
                    .await;
                if phase != CalibrationClosePhase::Failed {
                    self.calibration.global.close();
                    self.calibration.wire_session = None;
                    self.calibration.local = None;
                    self.calibration.dragging = None;
                    self.calibration.last_pointer.clear();
                    if let Ok(mut status) = self.shared_status.lock() {
                        status.calibration_pointer = None;
                    }
                    visual::clear_calibration(self);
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

    #[test]
    fn normalized_ranges_are_monotonic_and_bounded() {
        assert!(valid_range(0, 1000, 100, 900));
        assert!(!valid_range(5, 5, 0, 1000));
        assert!(!valid_range(0, 1001, 0, 1000));
        assert!(!valid_range(0, 1000, 900, 100));
    }
}
