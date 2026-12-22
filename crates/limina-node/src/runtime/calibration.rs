//! Live, non-persisted seam-calibration sessions.
//!
//! Each seam is edited independently by its two endpoints: an endpoint may
//! only replace its own side range. Every node keeps a complete draft table
//! for local overlay rendering; the session opener relays owner edits and is
//! the only node that commits, resets, or cancels the session.
use super::calibration_state::{CalibrationState, DraftFrame};
use super::*;
use limina_ipc::{
    CalibrationErrorView, CalibrationPointerView, CalibrationSeamDraftView, CalibrationSessionView,
};
use limina_layout::{
    GeometryFingerprint, SeamCalibration, SeamEnd, SeamKey, Topology, TopologyEdge,
};
use limina_mesh::{
    CalibrationCloseAction, CalibrationCloseError, CalibrationClosePhase, CalibrationSessionId,
};

#[derive(Debug, Default)]
pub(super) struct CalibrationCoordinator {
    dragging: Option<u64>,
    global: CalibrationState,
    wire_session: Option<CalibrationSessionId>,
    boot: u64,
    pointer: Option<CalibrationPointerView>,
    pointer_order: u64,
    pointer_seq: HashMap<PeerId, u64>,
    pub(super) pending_local_pointer: Option<CalibrationPointerView>,
    pub(super) pending_local_pointer_at: Option<Instant>,
    pub(super) deferred_pointer: Option<CalibrationPointerView>,
    pending_revision: Option<u64>,
}
impl CalibrationCoordinator {
    fn reset_pointer(&mut self) {
        self.pointer = None;
        self.pointer_order = 0;
        self.pointer_seq.clear();
        self.pending_local_pointer = None;
        self.pending_local_pointer_at = None;
        self.deferred_pointer = None;
    }
}
pub(super) struct LocalDraft {
    pub session: u64,
    pub seam: SeamKey,
    pub start: u16,
    pub end: u16,
    pub revision: u64,
}
pub(super) struct LocalPointer {
    pub session: u64,
    pub output: u16,
    pub x_norm: u16,
    pub y_norm: u16,
}
pub(super) struct GlobalDraft {
    pub peer: PeerId,
    pub network: String,
    pub session: CalibrationSessionId,
    pub seq: u64,
    pub owner: PeerId,
    pub seam: SeamKey,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
    pub active: bool,
}
impl CalibrationCoordinator {
    pub(super) fn session_opened_by(&self) -> Option<PeerId> {
        self.global.session().map(|session| session.id.opened_by)
    }

    pub(super) fn session_network(&self) -> Option<&str> {
        self.global
            .session()
            .map(|session| session.network.as_str())
    }

    pub(super) fn active(&self) -> bool {
        self.global.session().is_some()
    }

    pub(super) fn dragging(&self) -> bool {
        self.dragging.is_some()
    }
}
fn active_network(runtime: &Runtime) -> String {
    runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .unwrap_or_default()
        .to_owned()
}
fn session_order(id: &CalibrationSessionId) -> (u64, u64, [u8; 16]) {
    (id.boot, id.counter, id.opened_by.0)
}
fn seam_sort_key(seam: &SeamKey) -> (u128, u16, u8, u128, u16, u8) {
    let end_key = |end: SeamEnd| {
        (
            u128::from_be_bytes(end.peer.0),
            end.output,
            match end.side {
                Side::Left => 0,
                Side::Right => 1,
                Side::Top => 2,
                Side::Bottom => 3,
            },
        )
    };
    let first = end_key(seam.first);
    let second = end_key(seam.second);
    (first.0, first.1, first.2, second.0, second.1, second.2)
}
fn error_view(err: CalibrationCloseError) -> CalibrationErrorView {
    match err {
        CalibrationCloseError::Conflict => CalibrationErrorView::Conflict,
        CalibrationCloseError::InvalidRange => CalibrationErrorView::InvalidRange,
        CalibrationCloseError::StaleRevision => CalibrationErrorView::StaleRevision,
        CalibrationCloseError::TableFull => CalibrationErrorView::TableFull,
        CalibrationCloseError::GeometryUnavailable => CalibrationErrorView::GeometryUnavailable,
        CalibrationCloseError::NotOwner => CalibrationErrorView::NotOwner,
    }
}
fn output_announce(runtime: &Runtime, end: SeamEnd) -> Option<OutputAnnounce> {
    if end.peer == runtime.local {
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outputs()
            .iter()
            .find(|output| output.id == end.output)
            .cloned()
    } else {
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
}
fn output_known(runtime: &Runtime, peer: PeerId, output: u16) -> bool {
    if peer == runtime.local {
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outputs()
            .iter()
            .any(|candidate| candidate.id == output)
    } else {
        runtime
            .network
            .peer_outputs
            .get(&peer)
            .is_some_and(|(_, outputs)| outputs.iter().any(|candidate| candidate.id == output))
    }
}
fn side_min_units(runtime: &Runtime, end: SeamEnd) -> Option<u16> {
    let output = output_announce(runtime, end)?;
    let extent = match end.side {
        Side::Left | Side::Right => f64::from(output.height),
        Side::Top | Side::Bottom => f64::from(output.width),
    };
    if extent <= 0.0 {
        return None;
    }
    let min_px = (extent * 0.1).max(80.0).min(extent);
    Some(((min_px * 1000.0) / extent).ceil().clamp(1.0, 1000.0) as u16)
}
fn draft_range_valid(
    runtime: &Runtime,
    seam: &SeamKey,
    owner: PeerId,
    start: u16,
    end: u16,
) -> bool {
    if start >= end || end > 1000 {
        return false;
    }
    let end_def = if owner == seam.first.peer {
        seam.first
    } else if owner == seam.second.peer {
        seam.second
    } else {
        return false;
    };
    let Some(min_units) = side_min_units(runtime, end_def) else {
        return true;
    };
    end - start >= min_units
}
fn relay_seam_known(runtime: &Runtime, seam: &SeamKey) -> bool {
    let state = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state
        .topology()
        .is_some_and(|topology| crate::layout_projection::seam_endpoints_active(topology, seam))
}
fn current_saved_calibrations(runtime: &Runtime, network: &str) -> Vec<SeamCalibration> {
    let calibrations: Vec<SeamCalibration> = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .topology()
        .map(|topology| topology.calibrations().to_vec())
        .unwrap_or_default();
    calibrations
        .into_iter()
        .filter(|calibration| {
            let (first, second) = (
                output_announce(runtime, calibration.key.first),
                output_announce(runtime, calibration.key.second),
            );
            match (first, second) {
                (Some(first), Some(second)) => {
                    GeometryFingerprint::new(network.to_owned(), &first, &second)
                        == calibration.geometry
                }
                // Outputs may still be in flight when a session opens. Keep
                // the saved range until authoritative outputs can prove it
                // stale; the opener broadcasts this snapshot to every member.
                _ => true,
            }
        })
        .collect()
}
async fn broadcast_calibration_snapshot(runtime: &mut Runtime, wire: CalibrationSessionId) {
    let network = active_network(runtime);
    let drafts: Vec<(SeamKey, super::calibration_state::Draft)> = runtime
        .calibration
        .global
        .drafts()
        .iter()
        .map(|(seam, draft)| (seam.clone(), *draft))
        .collect();
    for (seam, draft) in drafts {
        for owner in [seam.first.peer, seam.second.peer] {
            runtime
                .mesh
                .broadcast(MeshMessage::CalibrationDraft {
                    network: network.clone(),
                    session: wire,
                    seq: 0,
                    owner,
                    seam: seam.clone(),
                    u0: draft.first.start,
                    u1: draft.first.end,
                    v0: draft.second.start,
                    v1: draft.second.end,
                    active: true,
                })
                .await;
        }
    }
}

pub(super) async fn refresh_after_connectivity(runtime: &mut Runtime) {
    let Some(current) = runtime.calibration.global.session() else {
        return;
    };
    if current.id.opened_by != runtime.local {
        return;
    }
    let session = current.id;
    let network = current.network.clone();
    let edges = runtime.topology_edges();
    let valid_seams: std::collections::HashSet<SeamKey> = edges
        .iter()
        .filter_map(super::calibration_state::seam_key_for_edge)
        .collect();
    let invalid = runtime
        .calibration
        .global
        .drafts()
        .keys()
        .any(|seam| !valid_seams.contains(seam));
    if invalid || valid_seams.is_empty() {
        runtime
            .execute_close_action(session, CalibrationCloseAction::Cancel, runtime.local)
            .await;
        return;
    }
    let missing: Vec<TopologyEdge> = edges
        .into_iter()
        .filter(|edge| {
            super::calibration_state::seam_key_for_edge(edge)
                .is_some_and(|key| !runtime.calibration.global.drafts().contains_key(&key))
        })
        .collect();
    if missing.is_empty() {
        return;
    }
    let missing_keys: std::collections::HashSet<SeamKey> = missing
        .iter()
        .filter_map(super::calibration_state::seam_key_for_edge)
        .collect();
    let saved: Vec<SeamCalibration> = current_saved_calibrations(runtime, &network)
        .into_iter()
        .filter(|calibration| missing_keys.contains(&calibration.key))
        .collect();
    runtime.calibration.global.seed_edges(&missing);
    runtime.calibration.global.seed_calibrations(&saved);
    runtime.publish_calibration_status();
    broadcast_calibration_snapshot(runtime, session).await;
}

fn expire_pending_local_pointer(runtime: &mut Runtime) {
    if runtime
        .calibration
        .pending_local_pointer_at
        .is_some_and(|at| at.elapsed() >= Duration::from_millis(500))
    {
        runtime.calibration.pending_local_pointer = None;
        runtime.calibration.pending_local_pointer_at = None;
        if let Some(deferred) = runtime.calibration.deferred_pointer.take()
            && deferred.seq > runtime.calibration.pointer_order
        {
            runtime.calibration.pointer_order = deferred.seq;
            runtime.calibration.pointer = Some(deferred);
            runtime.publish_calibration_status();
        }
    }
}

fn apply_pointer_broadcast(
    runtime: &mut Runtime,
    view: CalibrationPointerView,
    active: bool,
    local: PeerId,
) {
    expire_pending_local_pointer(runtime);
    let local_hex = hex(&local.0);
    if let Some(pending) = runtime.calibration.pending_local_pointer.as_ref() {
        if view.peer.eq_ignore_ascii_case(&local_hex) {
            let matches_pending = pending.output == view.output
                && pending.x_norm == view.x_norm
                && pending.y_norm == view.y_norm;
            if matches_pending && view.seq > runtime.calibration.pointer_order {
                runtime.calibration.pending_local_pointer = None;
                runtime.calibration.pending_local_pointer_at = None;
                runtime.calibration.pointer_order = view.seq;
                runtime.calibration.pointer = active.then_some(view);
                runtime.publish_calibration_status();
                if let Some(deferred) = runtime.calibration.deferred_pointer.take()
                    && deferred.seq > runtime.calibration.pointer_order
                {
                    runtime.calibration.pointer_order = deferred.seq;
                    runtime.calibration.pointer = Some(deferred);
                    runtime.publish_calibration_status();
                }
            }
            return;
        }
        if view.seq > runtime.calibration.pointer_order
            && runtime
                .calibration
                .deferred_pointer
                .as_ref()
                .is_none_or(|deferred| view.seq > deferred.seq)
        {
            runtime.calibration.deferred_pointer = Some(view);
        }
        return;
    }
    if view.seq <= runtime.calibration.pointer_order {
        return;
    }
    runtime.calibration.pointer_order = view.seq;
    runtime.calibration.pointer = active.then_some(view);
    runtime.publish_calibration_status();
}

fn parse_action(action: &str) -> Option<CalibrationCloseAction> {
    match action {
        "save" => Some(CalibrationCloseAction::Save),
        "reset" => Some(CalibrationCloseAction::Reset),
        "cancel" => Some(CalibrationCloseAction::Cancel),
        _ => None,
    }
}

pub(super) fn gesture(runtime: &mut Runtime, session: u64, dragging: bool) {
    let matches = runtime
        .calibration
        .global
        .session()
        .is_some_and(|current| current.id.counter == session);
    if matches {
        runtime.calibration.dragging = dragging.then_some(session);
    } else if runtime.calibration.dragging == Some(session) {
        runtime.calibration.dragging = None;
    }
}

impl Runtime {
    fn publish_calibration_status(&mut self) {
        let view = self.calibration_session_view();
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_session = view;
        }
    }

    fn calibration_session_view(&self) -> Option<CalibrationSessionView> {
        let current = self.calibration.global.session()?;
        let local = self.local;
        let mut drafts: Vec<CalibrationSeamDraftView> = self
            .calibration
            .global
            .drafts()
            .iter()
            .map(|(key, draft)| {
                let seq = if key.first.peer == local {
                    draft.first.revision
                } else if key.second.peer == local {
                    draft.second.revision
                } else {
                    draft.first.revision.max(draft.second.revision)
                };
                CalibrationSeamDraftView {
                    seam_key: key.clone(),
                    u0: draft.first.start,
                    u1: draft.first.end,
                    v0: draft.second.start,
                    v1: draft.second.end,
                    seq,
                }
            })
            .collect();
        drafts.sort_by_key(|draft| seam_sort_key(&draft.seam_key));
        Some(CalibrationSessionView {
            session_id: current.id.counter,
            opened_by: hex(&current.id.opened_by.0),
            network: current.network.clone(),
            drafts,
            pointer: self.calibration.pointer.clone(),
        })
    }

    fn clear_calibration_error(&mut self) {
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_error = None;
        }
    }

    fn set_calibration_error(&mut self, error: CalibrationErrorView) {
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_error = Some(error);
        }
    }

    fn close_calibration_session(&mut self) {
        self.calibration.global.close();
        self.calibration.wire_session = None;
        self.calibration.dragging = None;
        self.calibration.reset_pointer();
        if let Ok(mut status) = self.shared_status.lock() {
            status.calibration_session = None;
            status.calibration_error = None;
        }
    }

    fn ensure_wire_session(&mut self, session: u64) -> Option<CalibrationSessionId> {
        if session == 0 {
            return None;
        }
        if let Some(current) = self.calibration.global.session()
            && current.id.counter == session
        {
            return Some(current.id);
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
        if self.calibration.boot == 0 {
            self.calibration.boot = 1;
        }
        let id = CalibrationSessionId {
            opened_by: self.local,
            boot: self.calibration.boot,
            counter: session,
        };
        if self.calibration.global.is_closed(&id) {
            return None;
        }
        let network = active_network(self);
        let saved = current_saved_calibrations(self, &network);
        self.calibration.global.open(network, id, self.local).ok()?;
        let edges = self.topology_edges();
        self.calibration.global.seed_edges(&edges);
        self.calibration.global.seed_calibrations(&saved);
        self.calibration.wire_session = Some(id);
        self.calibration.reset_pointer();
        self.calibration.pending_revision = None;
        Some(id)
    }

    pub(super) async fn on_calibration_open(&mut self, session: u64) {
        if session == 0 {
            return;
        }
        if self.calibration.global.session().is_some() {
            self.publish_calibration_status();
            return;
        }
        let Some(wire) = self.ensure_wire_session(session) else {
            return;
        };
        let network = active_network(self);
        self.clear_calibration_error();
        self.publish_calibration_status();
        self.mesh
            .broadcast(MeshMessage::CalibrationOpen {
                network,
                session: wire,
            })
            .await;
        broadcast_calibration_snapshot(self, wire).await;
    }

    pub(super) async fn on_calibration_draft(&mut self, local: LocalDraft) {
        let LocalDraft {
            session,
            seam,
            start,
            end,
            revision,
        } = local;
        if session == 0 || start >= end || end > 1000 || revision == 0 {
            return;
        }
        if !draft_range_valid(self, &seam, self.local, start, end) {
            self.set_calibration_error(CalibrationErrorView::InvalidRange);
            self.publish_calibration_status();
            return;
        }
        let Some(wire) = self.ensure_wire_session(session) else {
            return;
        };
        let network = active_network(self);
        let edges = self.topology_edges();
        let Ok(Some(draft)) = self.calibration.global.apply_draft(
            DraftFrame {
                network: &network,
                id: wire,
                owner: self.local,
                seam: &seam,
                start,
                end,
                revision,
                active: true,
            },
            &edges,
        ) else {
            return;
        };
        self.clear_calibration_error();
        self.publish_calibration_status();
        let message = MeshMessage::CalibrationDraft {
            network,
            session: wire,
            seq: revision,
            owner: self.local,
            seam: seam.clone(),
            u0: draft.first.start,
            u1: draft.first.end,
            v0: draft.second.start,
            v1: draft.second.end,
            active: true,
        };
        if wire.opened_by == self.local {
            self.mesh.broadcast(message).await;
        } else {
            self.mesh.send(wire.opened_by, message).await;
        }
    }

    pub(super) async fn on_calibration_pointer(&mut self, local: LocalPointer) {
        let LocalPointer {
            session,
            output,
            x_norm,
            y_norm,
        } = local;
        if x_norm > 1000 || y_norm > 1000 {
            return;
        }
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id.counter != session || !output_known(self, self.local, output) {
            return;
        }
        let wire = current.id;
        let Some(seq) = self
            .calibration
            .pointer_seq
            .get(&self.local)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
        else {
            return;
        };
        if seq == 0 {
            return;
        }
        self.calibration.pointer_seq.insert(self.local, seq);
        let wire_seq = if wire.opened_by == self.local {
            let Some(order) = self.calibration.pointer_order.checked_add(1) else {
                return;
            };
            self.calibration.pointer_order = order;
            order
        } else {
            seq
        };
        let view = CalibrationPointerView {
            peer: hex(&self.local.0),
            output,
            x_norm,
            y_norm,
            seq: wire_seq,
        };
        if wire.opened_by == self.local {
            self.calibration.pointer = Some(view);
        } else {
            self.calibration.pending_local_pointer = Some(view.clone());
            self.calibration.pending_local_pointer_at = Some(Instant::now());
            self.calibration.pointer = Some(view);
        }
        self.publish_calibration_status();
        let message = MeshMessage::CalibrationPointer {
            network: active_network(self),
            session: wire,
            owner: self.local,
            seq: wire_seq,
            output,
            x_norm,
            y_norm,
            active: true,
        };
        if wire.opened_by == self.local {
            self.mesh.broadcast(message).await;
        } else {
            self.mesh.send(wire.opened_by, message).await;
        }
    }

    pub(super) async fn on_calibration_action(&mut self, session: u64, action: String) {
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id.counter != session {
            return;
        }
        let Some(close) = parse_action(&action) else {
            return;
        };
        if current.id.opened_by == self.local {
            self.execute_close_action(current.id, close, self.local)
                .await;
        } else {
            self.mesh
                .send(
                    current.id.opened_by,
                    MeshMessage::CalibrationClose {
                        network: current.network.clone(),
                        session: current.id,
                        by: self.local,
                        action: close,
                        phase: CalibrationClosePhase::Request,
                        revision: None,
                        error: None,
                    },
                )
                .await;
        }
    }

    async fn execute_close_action(
        &mut self,
        wire: CalibrationSessionId,
        action: CalibrationCloseAction,
        _by: PeerId,
    ) {
        let network = active_network(self);
        let (phase, revision, error) = match action {
            CalibrationCloseAction::Cancel => (CalibrationClosePhase::Cancelled, None, None),
            CalibrationCloseAction::Reset => match self.reset_global_drafts().await {
                Ok(revision) => (CalibrationClosePhase::Reset, Some(revision), None),
                Err(err) => (CalibrationClosePhase::Failed, None, Some(err)),
            },
            CalibrationCloseAction::Save => match self.commit_global_drafts(wire).await {
                Ok(revision) => (CalibrationClosePhase::Committed, Some(revision), None),
                Err(err) => (CalibrationClosePhase::Failed, None, Some(err)),
            },
        };
        self.mesh
            .broadcast(MeshMessage::CalibrationClose {
                network,
                session: wire,
                by: self.local,
                action,
                phase,
                revision,
                error,
            })
            .await;
        if phase == CalibrationClosePhase::Failed {
            self.set_calibration_error(
                error
                    .map(error_view)
                    .unwrap_or(CalibrationErrorView::Unknown),
            );
            self.publish_calibration_status();
        } else {
            if let Some(revision) = revision {
                let local_revision = self
                    .network
                    .network_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .topology()
                    .map(|topology| topology.revision())
                    .unwrap_or(0);
                if local_revision < revision {
                    self.calibration.pending_revision = Some(revision);
                }
            }
            self.close_calibration_session();
        }
    }

    pub(super) async fn on_global_open(
        &mut self,
        peer: PeerId,
        network: String,
        session: CalibrationSessionId,
    ) {
        if session.opened_by != peer || session.counter == 0 || session.boot == 0 {
            return;
        }
        if active_network(self) != network {
            return;
        }
        if self.calibration.global.is_closed(&session) {
            return;
        }
        let replaces_current = if let Some(current) = self.calibration.global.session() {
            if current.id == session {
                return;
            }
            if session_order(&session) <= session_order(&current.id) {
                return;
            }
            true
        } else {
            false
        };
        if replaces_current {
            self.close_calibration_session();
        }
        let saved = current_saved_calibrations(self, &network);
        let edges = self.topology_edges();
        if self.calibration.global.open(network, session, peer).is_ok() {
            self.calibration.global.seed_edges(&edges);
            self.calibration.global.seed_calibrations(&saved);
            self.calibration.wire_session = Some(session);
            self.calibration.dragging = None;
            self.calibration.reset_pointer();
            self.calibration.pending_revision = None;
            self.clear_calibration_error();
            self.publish_calibration_status();
        }
    }

    pub(super) async fn on_global_draft(&mut self, message: GlobalDraft) {
        let GlobalDraft {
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
        } = message;
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || current.network != network {
            return;
        }
        let opener = current.id.opened_by;
        let local_is_opener = self.local == opener;
        if !local_is_opener && peer != opener {
            return;
        }
        if !local_is_opener && owner == self.local && seq != 0 {
            // Our own endpoint is locally authoritative; an opener-forwarded
            // mirror must never rewrite or exhaust our local side revision.
            return;
        }
        if local_is_opener && peer == self.local {
            return;
        }
        if local_is_opener && peer != self.local && owner != peer {
            return;
        }
        let (start, end) = if owner == seam.first.peer {
            (u0, u1)
        } else if owner == seam.second.peer {
            (v0, v1)
        } else {
            return;
        };
        if !draft_range_valid(self, &seam, owner, start, end) {
            return;
        }
        let edges = self.topology_edges();
        let frame = DraftFrame {
            network: &network,
            id: session,
            owner,
            seam: &seam,
            start,
            end,
            revision: seq,
            active,
        };
        let applied = if local_is_opener {
            self.calibration.global.apply_draft(frame, &edges)
        } else if relay_seam_known(self, &seam) {
            self.calibration
                .global
                .apply_relay_draft(frame, edges.len())
        } else {
            return;
        };
        if applied.is_err() {
            return;
        }
        self.publish_calibration_status();
        if local_is_opener {
            self.mesh
                .broadcast(MeshMessage::CalibrationDraft {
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
                .await;
        }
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
        if x_norm > 1000 || y_norm > 1000 || seq == 0 {
            return;
        }
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || current.network != network || !output_known(self, owner, output)
        {
            return;
        }
        let opener = current.id.opened_by;
        let local_is_opener = self.local == opener;
        if local_is_opener {
            if peer != self.local && owner != peer {
                return;
            }
            let last = self
                .calibration
                .pointer_seq
                .get(&owner)
                .copied()
                .unwrap_or(0);
            if seq <= last {
                return;
            }
            self.calibration.pointer_seq.insert(owner, seq);
            let Some(order) = self.calibration.pointer_order.checked_add(1) else {
                return;
            };
            self.calibration.pointer_order = order;
            self.calibration.pointer = active.then_some(CalibrationPointerView {
                peer: hex(&owner.0),
                output,
                x_norm,
                y_norm,
                seq: order,
            });
            self.publish_calibration_status();
            self.mesh
                .broadcast(MeshMessage::CalibrationPointer {
                    network: network.clone(),
                    session,
                    owner,
                    seq: order,
                    output,
                    x_norm,
                    y_norm,
                    active,
                })
                .await;
        } else {
            if peer != opener {
                return;
            }
            let view = CalibrationPointerView {
                peer: hex(&owner.0),
                output,
                x_norm,
                y_norm,
                seq,
            };
            apply_pointer_broadcast(self, view, active, self.local);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn on_global_close(
        &mut self,
        peer: PeerId,
        network: String,
        session: CalibrationSessionId,
        action: CalibrationCloseAction,
        phase: CalibrationClosePhase,
        revision: Option<u64>,
        error: Option<CalibrationCloseError>,
    ) {
        let Some(current) = self.calibration.global.session() else {
            return;
        };
        if current.id != session || current.network != network {
            return;
        }
        match phase {
            CalibrationClosePhase::Request => {
                if current.id.opened_by != self.local {
                    return;
                }
                self.execute_close_action(session, action, peer).await;
            }
            CalibrationClosePhase::Committed
            | CalibrationClosePhase::Reset
            | CalibrationClosePhase::Cancelled => {
                if peer != current.id.opened_by {
                    return;
                }
                if matches!(
                    phase,
                    CalibrationClosePhase::Committed | CalibrationClosePhase::Reset
                ) && let Some(revision) = revision
                {
                    let local_revision = self
                        .network
                        .network_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .topology()
                        .map(|topology| topology.revision())
                        .unwrap_or(0);
                    if local_revision < revision {
                        tracing::info!(
                            local = local_revision,
                            committed = revision,
                            "calibration closed before its saved topology arrived; overlays are cleared"
                        );
                        self.calibration.pending_revision = Some(revision);
                    }
                }
                self.close_calibration_session();
                let _ = error;
            }
            CalibrationClosePhase::Failed => {
                if peer != current.id.opened_by {
                    return;
                }
                self.set_calibration_error(
                    error
                        .map(error_view)
                        .unwrap_or(CalibrationErrorView::Unknown),
                );
                self.publish_calibration_status();
            }
        }
    }

    pub(super) fn note_topology_revision(&mut self, revision: u64) {
        if self
            .calibration
            .pending_revision
            .is_some_and(|pending| revision >= pending)
        {
            self.calibration.pending_revision = None;
        }
    }

    async fn commit_global_drafts(
        &mut self,
        session: CalibrationSessionId,
    ) -> Result<u64, CalibrationCloseError> {
        let network = active_network(self);
        let drafts: Vec<(SeamKey, super::calibration_state::Draft)> = self
            .calibration
            .global
            .drafts()
            .iter()
            .map(|(seam, draft)| (seam.clone(), *draft))
            .collect();
        let announce = {
            let state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(topology) = state.topology() else {
                return Err(CalibrationCloseError::GeometryUnavailable);
            };
            topology.announcement()
        };
        let mut builder =
            Topology::from_announcement(announce).map_err(|_| CalibrationCloseError::Conflict)?;
        let mut calibrations = Vec::with_capacity(drafts.len());
        for (seam, draft) in drafts {
            let (Some(first), Some(second)) = (
                output_announce(self, seam.first),
                output_announce(self, seam.second),
            ) else {
                continue;
            };
            let geometry = GeometryFingerprint::new(network.clone(), &first, &second);
            let u_extent = geometry.first.along_extent(seam.first.side);
            let v_extent = geometry.second.along_extent(seam.second.side);
            let scale = |value: u16, extent: f64| f64::from(value) / 1000.0 * extent;
            let u0 = scale(draft.first.start, u_extent);
            let u1 = scale(draft.first.end, u_extent);
            let v0 = scale(draft.second.start, v_extent);
            let v1 = scale(draft.second.end, v_extent);
            let calibration = SeamCalibration::new(seam.clone(), geometry, u0, u1, v0, v1)
                .map_err(|_| CalibrationCloseError::InvalidRange)?;
            calibrations.push(calibration);
        }
        let edited = builder
            .set_calibrations(self.local, calibrations)
            .map_err(|_| CalibrationCloseError::InvalidRange)?;
        let revision = edited.revision;
        if let Err(err) = self.persist_alignments(&network, &edited).await {
            tracing::warn!(%err, "could not persist alignment.toml; keeping calibration open");
            return Err(CalibrationCloseError::Conflict);
        }
        self.network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace_topology(edited.clone())
            .map_err(|_| CalibrationCloseError::Conflict)?;
        self.mesh
            .broadcast(MeshMessage::Topology {
                network,
                topology: edited,
            })
            .await;
        self.refresh_after_topology();
        let _ = session;
        Ok(revision)
    }

    fn refresh_after_topology(&self) {
        refresh_network_status(
            &self.shared_status,
            &self.network.network_state,
            &self.network.peer_store,
            &self.network.connected,
        );
        sync_layout_from_topology(&self.network, &self.shared_status);
    }

    async fn reset_global_drafts(&mut self) -> Result<u64, CalibrationCloseError> {
        let network = active_network(self);
        let keys: Vec<SeamKey> = self.calibration.global.drafts().keys().cloned().collect();
        let announce = {
            let state = self
                .network
                .network_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .topology()
                .map(Topology::announcement)
                .ok_or(CalibrationCloseError::GeometryUnavailable)?
        };
        let mut builder =
            Topology::from_announcement(announce).map_err(|_| CalibrationCloseError::Conflict)?;
        for key in keys {
            builder
                .clear_calibration(self.local, &key)
                .map_err(|_| CalibrationCloseError::Conflict)?;
        }
        let edited = builder.announcement();
        let revision = edited.revision;
        if let Err(err) = self.persist_alignments(&network, &edited).await {
            tracing::warn!(%err, "could not persist reset alignments");
            return Err(CalibrationCloseError::Conflict);
        }
        self.network
            .network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace_topology(edited.clone())
            .map_err(|_| CalibrationCloseError::Conflict)?;
        self.mesh
            .broadcast(MeshMessage::Topology {
                network,
                topology: edited,
            })
            .await;
        self.refresh_after_topology();
        Ok(revision)
    }

    pub(super) async fn clear_calibration_drafts(&mut self) {
        self.close_calibration_session();
    }
}

impl Runtime {
    fn topology_edges(&self) -> Vec<TopologyEdge> {
        crate::layout_projection::effective_edges_for_runtime(
            self.local,
            &self.network.layout,
            &self.network.network_state,
            &self.network.connected,
            &self.network.peer_outputs,
        )
    }
}
