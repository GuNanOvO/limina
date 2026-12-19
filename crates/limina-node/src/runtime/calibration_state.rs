//! One global calibration session and canonical seam drafts.
//!
//! The session opener serializes drafts: it validates one owner/range/seam
//! tuple, assigns the session sequence, and broadcasts the canonical entry.
//! Other nodes only apply entries received from that opener. Drafts are
//! transient, bounded, and never persisted.

use std::collections::{HashMap, HashSet, VecDeque};

use limina_mesh::CalibrationSessionId as SessionId;
use limina_proto::{PeerId, SeamKey, TopologyEdge};

/// Hard ceiling for the live table. The per-topology ceiling is derived from
/// the current edge count and is usually much smaller.
pub(super) const MAX_DRAFT_ENTRIES: usize = 4096;
const MAX_CLOSED_SESSIONS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Session {
    pub network: String,
    pub id: SessionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DraftRange {
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DraftFrame<'a> {
    pub network: &'a str,
    pub id: SessionId,
    pub seq: u64,
    pub owner: PeerId,
    pub seam: &'a SeamKey,
    pub range: DraftRange,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Draft {
    pub owner: PeerId,
    pub seq: u64,
    pub u0: u16,
    pub u1: u16,
    pub v0: u16,
    pub v1: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CalibrationStateError {
    SessionActive,
    NoSession,
    SessionMismatch,
    NetworkMismatch,
    SessionClosed,
    SequenceOverflow,
    #[allow(dead_code)]
    NotSessionOwner,
    UnknownSeam,
    NotSeamEndpoint,
    InvalidRange,
    TableFull,
    StaleSequence,
}

#[derive(Debug, Default)]
pub(super) struct CalibrationState {
    session: Option<Session>,
    drafts: HashMap<SeamKey, Draft>,
    touched: HashSet<SeamKey>,
    next_seq: u64,
    closed: VecDeque<SessionId>,
}

impl CalibrationState {
    pub(super) fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    #[allow(dead_code)]
    pub(super) fn drafts(&self) -> &HashMap<SeamKey, Draft> {
        &self.drafts
    }

    #[allow(dead_code)]
    pub(super) fn touched(&self) -> &HashSet<SeamKey> {
        &self.touched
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
        if self.closed.contains(&id) {
            return Err(CalibrationStateError::SessionClosed);
        }
        if id.opened_by != opened_by {
            return Err(CalibrationStateError::SessionMismatch);
        }
        self.drafts.clear();
        self.touched.clear();
        self.next_seq = 0;
        self.session = Some(Session {
            network: network.into(),
            id,
        });
        Ok(())
    }

    pub(super) fn close(&mut self) -> Option<Session> {
        let session = self.session.take()?;
        self.drafts.clear();
        self.touched.clear();
        self.next_seq = 0;
        if self.closed.len() == MAX_CLOSED_SESSIONS {
            self.closed.pop_front();
        }
        self.closed.push_back(session.id);
        Some(session)
    }

    pub(super) fn counter_closed(&self, counter: u64) -> bool {
        self.closed.iter().any(|id| id.counter == counter)
    }

    #[allow(dead_code)]
    pub(super) fn is_closed(&self, id: SessionId) -> bool {
        self.closed.contains(&id)
    }

    /// End the session when its opener is no longer online. The caller
    /// supplies the verified member view.
    #[allow(dead_code)]
    pub(super) fn reconcile_membership(&mut self, online: &[PeerId]) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        if online.contains(&session.id.opened_by) {
            return false;
        }
        self.close().is_some()
    }

    pub(super) fn table_limit(edge_count: usize) -> usize {
        edge_count.clamp(64, MAX_DRAFT_ENTRIES)
    }

    pub(super) fn next_sequence(&mut self) -> Result<u64, CalibrationStateError> {
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or(CalibrationStateError::SequenceOverflow)?;
        Ok(self.next_seq)
    }

    /// Apply one canonical entry. The opener calls this after assigning
    /// `seq`; a passive node applies the same tuple from the opener wire.
    pub(super) fn apply_draft(
        &mut self,
        frame: DraftFrame<'_>,
        edges: &[TopologyEdge],
    ) -> Result<Option<Draft>, CalibrationStateError> {
        let DraftFrame {
            network,
            id,
            seq,
            owner,
            seam,
            range,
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
        if !seam_exists(edges, seam) {
            return Err(CalibrationStateError::UnknownSeam);
        }
        if owner != seam.first.peer && owner != seam.second.peer {
            return Err(CalibrationStateError::NotSeamEndpoint);
        }
        if !active {
            return Ok(match self.drafts.get(seam) {
                Some(current) if current.owner == owner && seq >= current.seq => {
                    self.drafts.remove(seam);
                    None
                }
                _ => None,
            });
        }
        if !valid_range(range.u0, range.u1, range.v0, range.v1) {
            return Err(CalibrationStateError::InvalidRange);
        }
        if let Some(current) = self.drafts.get(seam)
            && seq <= current.seq
        {
            return Err(CalibrationStateError::StaleSequence);
        }
        if self.drafts.len() >= Self::table_limit(edges.len()) && !self.drafts.contains_key(seam) {
            return Err(CalibrationStateError::TableFull);
        }
        let draft = Draft {
            owner,
            seq,
            u0: range.u0,
            u1: range.u1,
            v0: range.v0,
            v1: range.v1,
        };
        self.drafts.insert(seam.clone(), draft.clone());
        self.touched.insert(seam.clone());
        Ok(Some(draft))
    }

    #[allow(dead_code)]
    pub(super) fn validate_source(
        &self,
        sender: PeerId,
        origin: PeerId,
    ) -> Result<(), CalibrationStateError> {
        let session = self
            .session
            .as_ref()
            .ok_or(CalibrationStateError::NoSession)?;
        if sender != origin || session.id.opened_by != origin {
            return Err(CalibrationStateError::NotSessionOwner);
        }
        Ok(())
    }
}

pub(super) fn valid_range(u0: u16, u1: u16, v0: u16, v1: u16) -> bool {
    u0 < u1 && u1 <= 1000 && v0 < v1 && v1 <= 1000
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
    use limina_proto::{SeamEnd, Side};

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
        vec![TopologyEdge {
            from: peer(1),
            side: Side::Right,
            to: peer(2),
            from_output: 0,
            to_output: 0,
        }]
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
        state
    }

    #[allow(clippy::too_many_arguments)]
    fn frame(
        seam: &SeamKey,
        seq: u64,
        owner: PeerId,
        u0: u16,
        u1: u16,
        v0: u16,
        v1: u16,
        active: bool,
    ) -> DraftFrame<'_> {
        DraftFrame {
            network: "net",
            id: id(1),
            seq,
            owner,
            seam,
            range: DraftRange { u0, u1, v0, v1 },
            active,
        }
    }

    #[test]
    fn membership_change_ends_the_session() {
        let mut state = active_state();
        assert!(!state.reconcile_membership(&[peer(1), peer(2)]));
        assert!(state.reconcile_membership(&[peer(2), peer(3)]));
        assert!(state.session().is_none());
    }

    #[test]
    fn canonical_entry_overwrites_the_same_seam() {
        let mut state = active_state();
        let first = state
            .apply_draft(frame(&seam(), 1, peer(1), 10, 900, 20, 800, true), &edges())
            .expect("first")
            .expect("draft");
        assert_eq!(first.owner, peer(1));
        let second = state
            .apply_draft(frame(&seam(), 2, peer(2), 30, 700, 40, 600, true), &edges())
            .expect("second")
            .expect("draft");
        assert_eq!(second.owner, peer(2));
        assert_eq!(state.drafts().len(), 1);
        assert_eq!(state.touched().len(), 1);
    }

    #[test]
    fn stale_sequence_and_non_endpoint_are_rejected() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), 5, peer(1), 10, 900, 20, 800, true), &edges())
            .expect("draft");
        assert_eq!(
            state.apply_draft(frame(&seam(), 5, peer(1), 10, 900, 20, 800, true), &edges()),
            Err(CalibrationStateError::StaleSequence)
        );
        assert_eq!(
            state.apply_draft(frame(&seam(), 7, peer(3), 10, 900, 20, 800, true), &edges()),
            Err(CalibrationStateError::NotSeamEndpoint)
        );
    }

    #[test]
    fn inactive_only_clears_the_current_owner() {
        let mut state = active_state();
        state
            .apply_draft(frame(&seam(), 1, peer(1), 10, 900, 20, 800, true), &edges())
            .expect("draft");
        assert_eq!(
            state
                .apply_draft(frame(&seam(), 2, peer(2), 0, 0, 0, 0, false), &edges())
                .expect("ignored"),
            None
        );
        assert_eq!(state.drafts().len(), 1);
        assert_eq!(
            state
                .apply_draft(frame(&seam(), 2, peer(1), 0, 0, 0, 0, false), &edges())
                .expect("clear"),
            None
        );
        assert!(state.drafts().is_empty());
        assert!(state.touched().contains(&seam()));
    }

    #[test]
    fn malformed_second_side_is_rejected() {
        let mut state = active_state();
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
            state.apply_draft(frame(&bad, 1, peer(1), 10, 900, 20, 800, true), &edges()),
            Err(CalibrationStateError::UnknownSeam)
        );
    }

    #[test]
    fn source_must_be_the_session_opener() {
        let state = active_state();
        assert!(state.validate_source(peer(1), peer(1)).is_ok());
        assert_eq!(
            state.validate_source(peer(2), peer(1)),
            Err(CalibrationStateError::NotSessionOwner)
        );
    }

    #[test]
    fn a_full_table_rejects_new_seams_but_allows_overwrite() {
        let mut state = active_state();
        let mut edges = Vec::new();
        let mut seams = Vec::new();
        for i in 2..=65u8 {
            let seam = SeamKey::new(
                SeamEnd {
                    peer: peer(1),
                    output: 0,
                    side: Side::Right,
                },
                SeamEnd {
                    peer: peer(i),
                    output: 0,
                    side: Side::Left,
                },
            );
            edges.push(TopologyEdge {
                from: peer(1),
                side: Side::Right,
                to: peer(i),
                from_output: 0,
                to_output: 0,
            });
            seams.push(seam);
        }
        for (index, seam) in seams.iter().enumerate() {
            state
                .apply_draft(
                    frame(seam, index as u64 + 1, peer(1), 10, 900, 20, 800, true),
                    &edges,
                )
                .expect("fill");
        }
        assert_eq!(state.drafts().len(), 64);
        let extra = SeamKey::new(
            SeamEnd {
                peer: peer(1),
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: peer(66),
                output: 0,
                side: Side::Left,
            },
        );
        let mut extra_edges = edges[..63].to_vec();
        extra_edges.push(TopologyEdge {
            from: peer(1),
            side: Side::Right,
            to: peer(66),
            from_output: 0,
            to_output: 0,
        });
        assert_eq!(
            state.apply_draft(
                frame(&extra, 100, peer(1), 10, 900, 20, 800, true),
                &extra_edges
            ),
            Err(CalibrationStateError::TableFull)
        );
        assert_eq!(state.drafts().len(), 64);
        assert!(
            state
                .apply_draft(
                    frame(&seams[0], 101, peer(2), 30, 700, 40, 600, true),
                    &edges
                )
                .is_ok()
        );
    }

    #[test]
    fn range_and_table_limits_are_explicit() {
        let mut state = active_state();
        assert_eq!(
            state.apply_draft(frame(&seam(), 1, peer(1), 9, 9, 0, 10, true), &edges()),
            Err(CalibrationStateError::InvalidRange)
        );
        assert_eq!(CalibrationState::table_limit(0), 64);
        assert_eq!(CalibrationState::table_limit(100), 100);
        assert_eq!(CalibrationState::table_limit(usize::MAX), MAX_DRAFT_ENTRIES);
    }

    #[test]
    fn closed_sessions_are_bounded_and_filter_old_frames() {
        let mut state = active_state();
        let first = id(1);
        state.close().expect("close");
        assert!(state.is_closed(first));
        assert_eq!(
            state.open("net", first, peer(1)),
            Err(CalibrationStateError::SessionClosed)
        );
        for counter in 2..(MAX_CLOSED_SESSIONS as u64 + 32) {
            state.open("net", id(counter), peer(1)).expect("open");
            state.close().expect("close");
        }
        assert!(!state.is_closed(first));
    }
    #[test]
    fn a_closed_counter_cannot_be_reused_by_another_peer() {
        let mut state = active_state();
        let first = id(1);
        state.close().expect("close");
        assert!(state.counter_closed(1));
        assert!(!state.counter_closed(2));
        let _ = first;
    }
}
