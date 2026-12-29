//! One network-wide calibration session with per-endpoint range ownership.
//!
//! Every seam has two independent sides. An endpoint may only replace the
//! range it owns; the other endpoint's latest revision is preserved. Drafts
//! are transient, bounded, and never persisted directly. Saving converts the
//! combined table to `SeamCalibration` entries in the topology.
use limina_mesh::CalibrationSessionId as SessionId;
use limina_proto::{PeerId, SeamCalibration, SeamEnd, SeamKey, TopologyEdge};
use std::collections::{HashMap, VecDeque};
/// Hard ceiling for the live table. The per-topology ceiling is derived from
/// the current edge count and is usually much smaller.
pub(super) const MAX_DRAFT_ENTRIES: usize = 4096;
const MAX_CLOSED_SESSIONS: usize = 256;
pub(super) const RANGE_MIN: u16 = 0;
pub(super) const RANGE_MAX: u16 = 1000;
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Session {
    pub network: String,
    pub id: SessionId,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SideRange {
    pub start: u16,
    pub end: u16,
    pub revision: u64,
}
impl Default for SideRange {
    fn default() -> Self {
        Self {
            start: RANGE_MIN,
            end: RANGE_MAX,
            revision: 0,
        }
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Draft {
    pub first: SideRange,
    pub second: SideRange,
}
/// Compatibility helper for callers that need the full four-value view.
impl Draft {
    #[cfg(test)]
    pub(super) fn full_range(&self) -> (u16, u16, u16, u16) {
        (
            self.first.start,
            self.first.end,
            self.second.start,
            self.second.end,
        )
    }
}
#[derive(Debug, Clone, Copy)]
pub(super) struct DraftFrame<'a> {
    pub network: &'a str,
    pub id: SessionId,
    pub owner: PeerId,
    pub seam: &'a SeamKey,
    pub start: u16,
    pub end: u16,
    pub revision: u64,
    pub active: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CalibrationStateError {
    SessionActive,
    NoSession,
    SessionMismatch,
    NetworkMismatch,
    SessionClosed,
    UnknownSeam,
    NotSeamEndpoint,
    InvalidRange,
    TableFull,
    StaleRevision,
}
#[derive(Debug, Default)]
pub(super) struct CalibrationState {
    session: Option<Session>,
    drafts: HashMap<SeamKey, Draft>,
    closed: VecDeque<SessionId>,
}
impl CalibrationState {
    pub(super) fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub(super) fn drafts(&self) -> &HashMap<SeamKey, Draft> {
        &self.drafts
    }

    #[cfg(test)]
    pub(super) fn draft(&self, seam: &SeamKey) -> Option<&Draft> {
        self.drafts.get(seam)
    }

    pub(super) fn open(
        &mut self,
        network: impl Into<String>,
        id: SessionId,
        opened_by: PeerId,
    ) -> Result<(), CalibrationStateError> {
        if self.session.is_some() {
            return Err(CalibrationStateError::SessionActive);
        }
        if id.counter == 0 || id.boot == 0 {
            return Err(CalibrationStateError::InvalidRange);
        }
        if self.closed.contains(&id) {
            return Err(CalibrationStateError::SessionClosed);
        }
        if id.opened_by != opened_by {
            return Err(CalibrationStateError::SessionMismatch);
        }
        self.drafts.clear();
        self.session = Some(Session {
            network: network.into(),
            id,
        });
        Ok(())
    }

    /// Insert full-edge default drafts for every seam currently in topology.
    pub(super) fn seed_edges(&mut self, edges: &[TopologyEdge]) {
        if self.session.is_none() {
            return;
        }
        let limit = Self::table_limit(edges.len());
        for edge in edges {
            let Some(key) = seam_key_for_edge(edge) else {
                continue;
            };
            if self.drafts.contains_key(&key) {
                continue;
            }
            if self.drafts.len() >= limit {
                break;
            }
            self.drafts.insert(key, Draft::default());
        }
    }

    /// Load persisted alignments over the full-edge defaults. Stale geometry is
    /// filtered by the runtime before this method is called.
    pub(super) fn seed_calibrations(&mut self, calibrations: &[SeamCalibration]) {
        if self.session.is_none() {
            return;
        }
        for calibration in calibrations {
            let Some(draft) = self.drafts.get_mut(&calibration.key) else {
                continue;
            };
            let normalize = |value: f64, extent: f64| -> Option<u16> {
                if !value.is_finite() || !extent.is_finite() || extent <= 0.0 {
                    return None;
                }
                Some(((value / extent) * 1000.0).round().clamp(0.0, 1000.0) as u16)
            };
            let min_units = |extent: f64| -> u16 {
                let min_px = (extent * 0.1).max(80.0).min(extent);
                ((min_px * 1000.0) / extent).ceil().clamp(1.0, 1000.0) as u16
            };
            let widen = |start: u16, end: u16, min: u16| -> (u16, u16) {
                if end <= start {
                    return (start, end);
                }
                if end - start >= min {
                    return (start, end);
                }
                if start.saturating_add(min) <= 1000 {
                    (start, start + min)
                } else {
                    (1000_u16.saturating_sub(min), 1000)
                }
            };
            let u_extent = calibration
                .geometry
                .first
                .along_extent(calibration.key.first.side);
            let v_extent = calibration
                .geometry
                .second
                .along_extent(calibration.key.second.side);
            let (Some(u0), Some(u1), Some(v0), Some(v1)) = (
                normalize(calibration.u0, u_extent),
                normalize(calibration.u1, u_extent),
                normalize(calibration.v0, v_extent),
                normalize(calibration.v1, v_extent),
            ) else {
                continue;
            };
            if u0 < u1 && v0 < v1 {
                let (u0, u1) = widen(u0, u1, min_units(u_extent));
                let (v0, v1) = widen(v0, v1, min_units(v_extent));
                draft.first.start = u0;
                draft.first.end = u1;
                draft.second.start = v0;
                draft.second.end = v1;
            }
        }
    }

    pub(super) fn close(&mut self) -> Option<Session> {
        let session = self.session.take()?;
        self.drafts.clear();
        if self.closed.len() == MAX_CLOSED_SESSIONS {
            self.closed.pop_front();
        }
        self.closed.push_back(session.id);
        Some(session)
    }

    pub(super) fn is_closed(&self, id: &SessionId) -> bool {
        self.closed.contains(id)
    }

    pub(super) fn table_limit(edge_count: usize) -> usize {
        edge_count.clamp(64, MAX_DRAFT_ENTRIES)
    }

    /// Apply one owner-scoped edit. Only the owner's own endpoint range is
    /// replaced; the sibling endpoint range and revision stay untouched.
    /// Revision-zero seed snapshots preserve revision 0.
    pub(super) fn apply_draft(
        &mut self,
        frame: DraftFrame<'_>,
        edges: &[TopologyEdge],
    ) -> Result<Option<Draft>, CalibrationStateError> {
        if !seam_exists(edges, frame.seam) {
            return Err(CalibrationStateError::UnknownSeam);
        }
        self.apply_draft_inner(frame, edges.len())
    }

    pub(super) fn apply_relay_draft(
        &mut self,
        frame: DraftFrame<'_>,
        edge_count: usize,
    ) -> Result<Option<Draft>, CalibrationStateError> {
        let seam = frame.seam;
        if seam.first.peer == seam.second.peer || seam.first.side.opposite() != seam.second.side {
            return Err(CalibrationStateError::UnknownSeam);
        }
        self.apply_draft_inner(frame, edge_count)
    }

    fn apply_draft_inner(
        &mut self,
        frame: DraftFrame<'_>,
        edge_count: usize,
    ) -> Result<Option<Draft>, CalibrationStateError> {
        let DraftFrame {
            network,
            id,
            owner,
            seam,
            start,
            end,
            revision,
            active,
        } = frame;
        let session = self
            .session
            .as_ref()
            .ok_or(CalibrationStateError::NoSession)?;
        if session.id != id {
            return Err(CalibrationStateError::SessionMismatch);
        }
        if session.network != network {
            return Err(CalibrationStateError::NetworkMismatch);
        }
        if owner != seam.first.peer && owner != seam.second.peer {
            return Err(CalibrationStateError::NotSeamEndpoint);
        }
        if !active {
            return Ok(None);
        }
        if start >= end || end > RANGE_MAX {
            return Err(CalibrationStateError::InvalidRange);
        }
        let existing = self.drafts.get(seam);
        let current_revision = match existing {
            Some(existing) if owner == seam.first.peer => Some(existing.first.revision),
            Some(existing) => Some(existing.second.revision),
            None => None,
        };
        let accepted = current_revision.is_none_or(|current| {
            if revision == 0 {
                current == 0
            } else {
                revision > current
            }
        });
        if !accepted {
            return Err(CalibrationStateError::StaleRevision);
        }
        if existing.is_none() && self.drafts.len() >= Self::table_limit(edge_count) {
            return Err(CalibrationStateError::TableFull);
        }
        let draft = self.drafts.entry(seam.clone()).or_default();
        let side = if owner == seam.first.peer {
            &mut draft.first
        } else {
            &mut draft.second
        };
        side.start = start;
        side.end = end;
        side.revision = if revision == 0 {
            side.revision
        } else {
            revision
        };
        Ok(Some(*draft))
    }

    #[cfg(test)]
    pub(super) fn clear_owner(&mut self, seam: &SeamKey, owner: PeerId) -> bool {
        let Some(draft) = self.drafts.get_mut(seam) else {
            return false;
        };
        if owner == seam.first.peer {
            draft.first = SideRange::default();
            true
        } else if owner == seam.second.peer {
            draft.second = SideRange::default();
            true
        } else {
            false
        }
    }
}

pub(super) fn seam_key_for_edge(edge: &TopologyEdge) -> Option<SeamKey> {
    if edge.from == edge.to {
        return None;
    }
    let side = edge.side;
    let other = side.opposite();
    let from = SeamEnd {
        peer: edge.from,
        output: edge.from_output,
        side,
    };
    let to = SeamEnd {
        peer: edge.to,
        output: edge.to_output,
        side: other,
    };
    Some(SeamKey::new(from, to))
}

fn seam_exists(edges: &[TopologyEdge], seam: &SeamKey) -> bool {
    let direct = edges.iter().any(|edge| {
        edge.from == seam.first.peer
            && edge.from_output == seam.first.output
            && edge.side == seam.first.side
            && edge.to == seam.second.peer
            && edge.to_output == seam.second.output
            && edge.side.opposite() == seam.second.side
    });
    let reverse = edges.iter().any(|edge| {
        edge.from == seam.second.peer
            && edge.from_output == seam.second.output
            && edge.side == seam.second.side
            && edge.to == seam.first.peer
            && edge.to_output == seam.first.output
            && edge.side.opposite() == seam.first.side
    });
    direct || reverse
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{PeerId, SeamEnd, Side, TopologyEdge};

    fn peer(byte: u8) -> PeerId {
        PeerId([byte; 16])
    }

    fn seam() -> SeamKey {
        SeamKey::new(
            SeamEnd {
                peer: peer(1),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: peer(2),
                output: 0,
                side: Side::Left,
            },
        )
    }

    fn edges() -> Vec<TopologyEdge> {
        vec![
            TopologyEdge {
                from: peer(1),
                side: Side::Right,
                to: peer(2),
                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: peer(2),
                side: Side::Left,
                to: peer(1),
                from_output: 0,
                to_output: 0,
            },
        ]
    }

    fn id(counter: u64) -> SessionId {
        SessionId {
            opened_by: peer(1),
            boot: 7,
            counter,
        }
    }

    fn active_state() -> CalibrationState {
        let mut state = CalibrationState::default();
        state.open("net", id(1), peer(1)).expect("open");
        state.seed_edges(&edges());
        state
    }

    fn frame(seam: &SeamKey, owner: PeerId, start: u16, end: u16, revision: u64) -> DraftFrame<'_> {
        DraftFrame {
            network: "net",
            id: id(1),
            owner,
            seam,
            start,
            end,
            revision,
            active: true,
        }
    }

    #[test]
    fn opening_seeds_full_edge_defaults_for_every_seam() {
        let state = active_state();
        let draft = state.draft(&seam()).expect("default draft");
        assert_eq!(draft.first, SideRange::default());
        assert_eq!(draft.second, SideRange::default());
        assert_eq!(draft.full_range(), (0, 1000, 0, 1000));
        assert_eq!(state.drafts().len(), 1);
    }

    #[test]
    fn saved_alignments_seed_exact_normalized_ranges() {
        let mut state = active_state();
        let geometry = limina_proto::GeometryFingerprint {
            network_id: "net".to_owned(),
            first: limina_proto::OutputFingerprint {
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
                scale_milli: 1000,
            },
            second: limina_proto::OutputFingerprint {
                x: 1000,
                y: 0,
                width: 1000,
                height: 1000,
                scale_milli: 1000,
            },
        };
        let calibration =
            SeamCalibration::new(seam(), geometry, 200.0, 800.0, 250.0, 750.0).expect("valid");
        state.seed_calibrations(&[calibration]);
        let draft = state.draft(&seam()).expect("loaded draft");
        assert_eq!(
            draft.full_range(),
            (200, 800, 250, 750),
            "saved ranges reload without an extrapolation reset"
        );
    }

    #[test]
    fn zero_session_identity_is_rejected() {
        let mut state = CalibrationState::default();
        let zero_counter = SessionId {
            opened_by: peer(1),
            boot: 7,
            counter: 0,
        };
        assert_eq!(
            state.open("net", zero_counter, peer(1)),
            Err(CalibrationStateError::InvalidRange)
        );
        let zero_boot = SessionId {
            opened_by: peer(1),
            boot: 0,
            counter: 9,
        };
        assert_eq!(
            state.open("net", zero_boot, peer(1)),
            Err(CalibrationStateError::InvalidRange)
        );
        assert!(state.session().is_none());
    }

    #[test]
    fn saved_minimum_pixel_span_rounds_up_to_remain_savable() {
        let mut state = active_state();
        let geometry = limina_proto::GeometryFingerprint {
            network_id: "net".to_owned(),
            first: limina_proto::OutputFingerprint {
                x: 0,
                y: 0,
                width: 1000,
                height: 768,
                scale_milli: 1000,
            },
            second: limina_proto::OutputFingerprint {
                x: 1000,
                y: 0,
                width: 1000,
                height: 768,
                scale_milli: 1000,
            },
        };
        let calibration =
            SeamCalibration::new(seam(), geometry, 80.0, 160.0, 80.0, 160.0).expect("valid min");
        state.seed_calibrations(&[calibration]);
        let draft = state.draft(&seam()).expect("loaded draft");
        assert!(
            (draft.first.end - draft.first.start) as f64 / 1000.0 * 768.0 >= 80.0,
            "reloaded normalized range must still satisfy the pixel minimum: {draft:?}"
        );
        assert!(
            (draft.second.end - draft.second.start) as f64 / 1000.0 * 768.0 >= 80.0,
            "both sides must preserve the pixel minimum: {draft:?}"
        );
    }

    #[test]
    fn seed_snapshot_updates_ranges_without_blocking_the_first_edit() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), peer(1), 120, 880, 0), &edges())
            .expect("seed snapshot applies at revision zero");
        let seeded = state.draft(&seam()).expect("seeded draft");
        assert_eq!(seeded.full_range(), (120, 880, 0, 1000));
        assert_eq!(seeded.first.revision, 0);
        state
            .apply_draft(frame(&seam(), peer(1), 200, 800, 1), &edges())
            .expect("first real edit at revision 1 must succeed");
        let edited = state.draft(&seam()).expect("edited draft");
        assert_eq!(edited.full_range(), (200, 800, 0, 1000));
        assert_eq!(edited.first.revision, 1);
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(1), 0, 1000, 0), &edges()),
            Err(CalibrationStateError::StaleRevision),
            "a late seed must not overwrite a real edit"
        );
    }

    #[test]
    fn opposite_endpoints_merge_independently_without_overwriting() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), peer(1), 200, 800, 1), &edges())
            .expect("first edit");
        state
            .apply_draft(frame(&seam(), peer(2), 100, 900, 1), &edges())
            .expect("second edit");
        let draft = state.draft(&seam()).expect("merged draft");
        assert_eq!(
            draft.first,
            SideRange {
                start: 200,
                end: 800,
                revision: 1
            }
        );
        assert_eq!(
            draft.second,
            SideRange {
                start: 100,
                end: 900,
                revision: 1
            }
        );
    }

    #[test]
    fn same_owner_stale_or_equal_revision_is_rejected() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), peer(1), 200, 800, 5), &edges())
            .expect("edit");
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(1), 100, 900, 5), &edges()),
            Err(CalibrationStateError::StaleRevision)
        );
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(1), 100, 900, 4), &edges()),
            Err(CalibrationStateError::StaleRevision)
        );
        assert!(
            state
                .apply_draft(frame(&seam(), peer(1), 100, 900, 6), &edges())
                .is_ok()
        );
    }

    #[test]
    fn non_endpoint_cannot_edit_a_seam() {
        let mut state = active_state();
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(3), 10, 900, 1), &edges()),
            Err(CalibrationStateError::NotSeamEndpoint)
        );
    }

    #[test]
    fn malformed_ranges_and_unknown_seams_are_rejected_without_mutation() {
        let mut state = active_state();
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(1), 5, 5, 1), &edges()),
            Err(CalibrationStateError::InvalidRange)
        );
        assert_eq!(
            state.apply_draft(frame(&seam(), peer(1), 0, 1001, 1), &edges()),
            Err(CalibrationStateError::InvalidRange)
        );
        let bad = SeamKey::new(
            SeamEnd {
                peer: peer(1),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: peer(2),
                output: 0,
                side: Side::Right,
            },
        );
        assert_eq!(
            state.apply_draft(frame(&bad, peer(1), 10, 900, 1), &edges()),
            Err(CalibrationStateError::UnknownSeam)
        );
        assert_eq!(state.draft(&seam()).expect("draft"), &Draft::default());
    }

    #[test]
    fn closed_sessions_are_bounded_and_filter_old_frames() {
        let mut state = active_state();
        let first = id(1);
        state.close().expect("close");
        assert!(state.is_closed(&first));
        assert_eq!(
            state.open("net", first, peer(1)),
            Err(CalibrationStateError::SessionClosed)
        );
        for counter in 2..(MAX_CLOSED_SESSIONS as u64 + 32) {
            state.open("net", id(counter), peer(1)).expect("open");
            state.close().expect("close");
        }
        assert!(!state.is_closed(&first));
    }

    #[test]
    fn clear_owner_resets_only_that_endpoints_range() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), peer(1), 200, 800, 2), &edges())
            .expect("first");
        state
            .apply_draft(frame(&seam(), peer(2), 100, 900, 3), &edges())
            .expect("second");
        assert!(state.clear_owner(&seam(), peer(1)));
        assert_eq!(
            state.draft(&seam()).expect("draft").first,
            SideRange::default()
        );
        assert_eq!(
            state.draft(&seam()).expect("draft").second,
            SideRange {
                start: 100,
                end: 900,
                revision: 3
            }
        );
        assert!(!state.clear_owner(&seam(), peer(3)));
    }
}
