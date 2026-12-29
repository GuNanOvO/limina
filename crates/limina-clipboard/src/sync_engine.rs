//! Platform-independent clipboard tier selection and FocusArrival state
//! machine shared by Linux and Windows workers.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use limina_ipc::Status;
use limina_proto::{ClipboardAnnounce, ClipboardMode};

use crate::loop_guard::{ContentFingerprints, LoopGuard, OfferHistory, RECENT_SUPERSEDED_WINDOW};

pub const FOCUS_DWELL: Duration = Duration::from_millis(250);
pub const FILE_AUTO_FRESHNESS: Duration = Duration::from_secs(5 * 60);
pub const TIER1A_SINGLE_BYTES: u64 = 2 * 1024 * 1024;
pub const TIER1A_DUAL_BYTES: u64 = 4 * 1024 * 1024;
const AUTO_SMALL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SEEN_OFFERS: usize = 128;
const MIB: u64 = 1024 * 1024;

/// How an announcement should be handled after focus and mode filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferTier {
    /// Inline text/HTML/image (`<= 2 MiB`, or `<= 4 MiB` with one peer).
    Inline,
    /// Larger inline content requiring FocusArrival + 250ms dwell.
    FocusDwell,
    /// File/folder offer within the automatic threshold; cancelled when focus leaves.
    AutoFiles,
    /// User-confirmed file/folder offer that survives focus changes and local captures.
    ConfirmedFiles,
}

impl OfferTier {
    pub fn is_files(self) -> bool {
        matches!(self, Self::AutoFiles | Self::ConfirmedFiles)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncActionKind {
    Fetch,
    Confirm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncAction {
    pub tier: OfferTier,
    pub kind: SyncActionKind,
    pub announce: ClipboardAnnounce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTick {
    Idle,
    Armed,
    Ready,
    Cancelled,
}

/// True when this node has no active outbound lease controlling another
/// machine (local or inbound focus is on this node).
pub fn local_holds_focus(status: &Status) -> bool {
    status
        .outbound
        .as_ref()
        .is_none_or(|lease| lease.state != "active")
}

fn active_inbounds(status: &Status) -> impl Iterator<Item = (&str, u64)> {
    status
        .inbounds
        .iter()
        .filter(|lease| lease.state == "active")
        .map(|lease| (lease.source.as_str(), lease.epoch))
}

fn has_new_inbound(prev: &Status, curr: &Status) -> bool {
    let previous: Vec<(&str, u64)> = active_inbounds(prev).collect();
    active_inbounds(curr).any(|entry| !previous.contains(&entry))
}

/// Cursor arrival at this node: either a new active inbound lease (cross-in /
/// relay) or the active outbound lease returning to `None` (homecoming).
pub fn cursor_arrived_local(prev: &Status, curr: &Status) -> bool {
    if !local_holds_focus(curr) {
        return false;
    }
    if prev
        .outbound
        .as_ref()
        .is_some_and(|lease| lease.state == "active")
        && curr.outbound.is_none()
    {
        return true;
    }
    if has_new_inbound(prev, curr) {
        return true;
    }
    // Returning from a local focus state into a node-local focus via a
    // cleared outbound lease also counts when the previous snapshot still
    // held a non-none active lease state.
    !local_holds_focus(prev) && local_holds_focus(curr)
}

/// Classify an announcement into a tier after applying mode and validation.
pub fn classify_offer(
    announce: &ClipboardAnnounce,
    mode: ClipboardMode,
    connected_peers: usize,
    auto_file_mib: u32,
) -> Option<OfferTier> {
    announce.visible_in_mode(mode)?;
    let _ = auto_file_mib;
    if announce.has_files() {
        Some(OfferTier::AutoFiles)
    } else {
        let inline_limit = if connected_peers == 1 {
            TIER1A_DUAL_BYTES
        } else {
            TIER1A_SINGLE_BYTES
        };
        if announce.total_bytes <= inline_limit {
            Some(OfferTier::Inline)
        } else {
            Some(OfferTier::FocusDwell)
        }
    }
}

pub fn files_require_confirmation(announce: &ClipboardAnnounce, auto_file_mib: u32) -> bool {
    auto_file_mib == 0 || announce.total_bytes > u64::from(auto_file_mib).saturating_mul(MIB)
}

/// Inputs for evaluating one announcement against the current node state.
#[derive(Debug, Clone, Copy)]
pub struct OfferContext<'a> {
    pub now: Instant,
    pub status: &'a Status,
    pub connected_peers: usize,
    pub mode: ClipboardMode,
    pub auto_file_mib: u32,
}

/// FocusArrival + 250ms dwell and automatic-fetch decision state.
#[derive(Debug, Default)]
pub struct SyncEngine {
    holding: bool,
    dwell_deadline: Option<Instant>,
    ready: bool,
    pending_arrival: bool,
    arrived_ready: bool,
    consumed: OfferHistory,
    seen: VecDeque<([u8; 16], Instant)>,
}

impl SyncEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn holding(&self) -> bool {
        self.holding
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    /// True only after a real cursor arrival has completed its dwell, so a
    /// passively idle target node never raises a confirmation prompt early.
    pub fn confirm_ready(&self) -> bool {
        self.ready && self.arrived_ready
    }

    pub fn consumed(&self) -> &OfferHistory {
        &self.consumed
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.dwell_deadline
    }

    pub fn mark_declined(&mut self, offer_id: [u8; 16]) {
        self.consumed.record(offer_id);
    }

    pub fn mark_consumed(&mut self, offer_id: [u8; 16]) {
        self.consumed.record(offer_id);
    }

    fn prune_seen(&mut self, now: Instant) {
        while self.seen.front().is_some_and(|(_, seen_at)| {
            now.saturating_duration_since(*seen_at) > FILE_AUTO_FRESHNESS
        }) {
            self.seen.pop_front();
        }
        while self.seen.len() > MAX_SEEN_OFFERS {
            self.seen.pop_front();
        }
    }

    fn note_seen(&mut self, offer_id: [u8; 16], now: Instant) {
        self.prune_seen(now);
        if !self.seen.iter().any(|(id, _)| *id == offer_id) {
            if self.seen.len() >= MAX_SEEN_OFFERS {
                self.seen.pop_front();
            }
            self.seen.push_back((offer_id, now));
        }
    }

    fn first_seen(&self, offer_id: [u8; 16]) -> Option<Instant> {
        self.seen
            .iter()
            .find(|(id, _)| *id == offer_id)
            .map(|(_, at)| *at)
    }

    /// Feed consecutive status snapshots. Returns the focus transition for
    /// this tick and arms/cancels the 250ms dwell timer.
    pub fn update_status(
        &mut self,
        prev: Option<&Status>,
        curr: &Status,
        now: Instant,
    ) -> FocusTick {
        let holding_now = local_holds_focus(curr);
        let arrived = match prev {
            Some(previous) => cursor_arrived_local(previous, curr),
            None => holding_now,
        };
        let real_arrival = prev.is_some() && arrived;
        let was_active = self.holding || self.ready || self.dwell_deadline.is_some();
        self.holding = holding_now;
        if !holding_now {
            let cancelled = was_active;
            self.dwell_deadline = None;
            self.ready = false;
            self.pending_arrival = false;
            self.arrived_ready = false;
            return if cancelled {
                FocusTick::Cancelled
            } else {
                FocusTick::Idle
            };
        }
        if !arrived
            && self.arrived_ready
            && prev.is_some_and(|previous| active_inbounds(previous).next().is_some())
            && active_inbounds(curr).next().is_none()
        {
            self.arrived_ready = false;
        }
        if arrived {
            self.dwell_deadline = Some(now + FOCUS_DWELL);
            self.ready = false;
            self.pending_arrival = real_arrival;
            self.arrived_ready = false;
            return FocusTick::Armed;
        }
        if self.dwell_deadline.is_some() {
            FocusTick::Armed
        } else if self.ready {
            FocusTick::Ready
        } else {
            FocusTick::Idle
        }
    }

    /// Advance the dwell timer. Call periodically (and when focus leaves).
    pub fn poll(&mut self, curr: &Status, now: Instant) -> FocusTick {
        if !local_holds_focus(curr) {
            let was_active = self.holding || self.ready || self.dwell_deadline.is_some();
            self.holding = false;
            self.dwell_deadline = None;
            self.ready = false;
            self.pending_arrival = false;
            self.arrived_ready = false;
            return if was_active {
                FocusTick::Cancelled
            } else {
                FocusTick::Idle
            };
        }
        self.holding = true;
        let Some(deadline) = self.dwell_deadline else {
            return if self.ready {
                FocusTick::Ready
            } else {
                FocusTick::Idle
            };
        };
        if now < deadline {
            return FocusTick::Armed;
        }
        self.dwell_deadline = None;
        self.ready = true;
        if self.pending_arrival {
            self.pending_arrival = false;
            self.arrived_ready = true;
        }
        FocusTick::Ready
    }

    /// Decide whether a newly seen announcement should be acted on now.
    pub fn consider_offer(
        &mut self,
        announce: &ClipboardAnnounce,
        context: &OfferContext<'_>,
        guard: &LoopGuard,
        fingerprints: Option<&ContentFingerprints>,
    ) -> Option<SyncAction> {
        let OfferContext {
            now,
            status,
            connected_peers,
            mode,
            auto_file_mib,
        } = *context;
        if !announce.validate() || self.consumed.contains(announce.offer_id) {
            return None;
        }
        if fingerprints.is_some_and(|fingerprints| guard.is_echo(fingerprints, now)) {
            self.consumed.record(announce.offer_id);
            return None;
        }
        let tier = classify_offer(announce, mode, connected_peers, auto_file_mib)?;
        if announce.has_files() && tier == OfferTier::AutoFiles {
            if files_require_confirmation(announce, auto_file_mib) {
                if !(self.confirm_ready() && local_holds_focus(status)) {
                    return None;
                }
                return Some(SyncAction {
                    tier,
                    kind: SyncActionKind::Confirm,
                    announce: announce.clone(),
                });
            }
            if let Some(seen_at) = self.first_seen(announce.offer_id) {
                if now.saturating_duration_since(seen_at) > FILE_AUTO_FRESHNESS {
                    return None;
                }
            } else {
                self.note_seen(announce.offer_id, now);
            }
            let small_fast_lane = announce.total_bytes <= AUTO_SMALL_FILE_BYTES;
            if !((self.ready || small_fast_lane) && local_holds_focus(status)) {
                return None;
            }
            return Some(SyncAction {
                tier,
                kind: SyncActionKind::Fetch,
                announce: announce.clone(),
            });
        }
        match tier {
            OfferTier::Inline => Some(SyncAction {
                tier,
                kind: SyncActionKind::Fetch,
                announce: announce.clone(),
            }),
            OfferTier::FocusDwell => {
                if !(self.ready && local_holds_focus(status)) {
                    return None;
                }
                Some(SyncAction {
                    tier,
                    kind: SyncActionKind::Fetch,
                    announce: announce.clone(),
                })
            }
            OfferTier::AutoFiles | OfferTier::ConfirmedFiles => None,
        }
    }
}

pub fn recent_superseded_window() -> Duration {
    RECENT_SUPERSEDED_WINDOW
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::{LeaseView, Status};
    use limina_proto::{
        CLIPBOARD_HAS_FILES, CLIPBOARD_HAS_IMAGE, CLIPBOARD_HAS_TEXT, ClipboardMode,
        FileOfferSummary, IMAGE_PNG_MIME, PeerId, TEXT_PLAIN_MIME,
    };

    fn lease(source: &str, epoch: u64, state: &str) -> LeaseView {
        LeaseView {
            target: "00".repeat(16),
            source: source.to_owned(),
            epoch,
            remaining_ms: 1000,
            policy: "local_priority".to_owned(),
            state: state.to_owned(),
        }
    }

    fn status(outbound: Option<LeaseView>, inbounds: Vec<LeaseView>) -> Status {
        Status {
            outbound,
            inbounds,
            ..Status::default()
        }
    }

    fn text_announce(bytes: u64) -> ClipboardAnnounce {
        ClipboardAnnounce {
            offer_id: [7; 16],
            origin: PeerId([1; 16]),
            seq: 1,
            content_hash: [3; 32],
            total_bytes: bytes,
            kind_flags: CLIPBOARD_HAS_TEXT,
            formats: vec![TEXT_PLAIN_MIME.to_owned()],
            file_summary: None,
        }
    }

    fn file_announce(bytes: u64) -> ClipboardAnnounce {
        ClipboardAnnounce {
            offer_id: [8; 16],
            origin: PeerId([1; 16]),
            seq: 1,
            content_hash: [4; 32],
            total_bytes: bytes,
            kind_flags: CLIPBOARD_HAS_FILES,
            formats: vec![limina_proto::FILES_MIME.to_owned()],
            file_summary: Some(FileOfferSummary {
                entries: 1,
                total_bytes: bytes,
                skipped_symlinks: 0,
                preview_names: vec!["file.bin".to_owned()],
            }),
        }
    }

    #[test]
    fn cross_in_arrival_arms_dwell_and_becomes_ready_after_250ms() {
        let local = status(None, Vec::new());
        let remote = status(None, vec![lease("02", 1, "active")]);
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        assert_eq!(
            engine.update_status(Some(&local), &remote, t0),
            FocusTick::Armed
        );
        assert_eq!(
            engine.poll(&remote, t0 + Duration::from_millis(249)),
            FocusTick::Armed
        );
        assert_eq!(
            engine.poll(&remote, t0 + Duration::from_millis(250)),
            FocusTick::Ready
        );
        assert!(engine.ready());
    }

    #[test]
    fn initial_local_focus_arms_dwell_and_becomes_ready() {
        let local = status(None, Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        assert_eq!(engine.update_status(None, &local, t0), FocusTick::Armed);
        let large = text_announce(TIER1A_DUAL_BYTES + 1);
        let guard = LoopGuard::new();
        assert!(
            engine
                .consider_offer(
                    &large,
                    &OfferContext {
                        now: t0,
                        status: &local,
                        connected_peers: 1,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        assert_eq!(
            engine.poll(&local, t0 + Duration::from_millis(249)),
            FocusTick::Armed
        );
        assert_eq!(engine.poll(&local, t0 + FOCUS_DWELL), FocusTick::Ready);
        assert!(engine.ready());
        let action = engine
            .consider_offer(
                &large,
                &OfferContext {
                    now: t0 + FOCUS_DWELL,
                    status: &local,
                    connected_peers: 1,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("large offer fetches after startup dwell");
        assert_eq!(action.tier, OfferTier::FocusDwell);
        assert_eq!(action.kind, SyncActionKind::Fetch);
    }

    #[test]
    fn initial_remote_focus_does_not_arm_dwell() {
        let remote = status(Some(lease("02", 4, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        assert_eq!(engine.update_status(None, &remote, t0), FocusTick::Idle);
        assert_eq!(
            engine.poll(&remote, t0 + Duration::from_secs(1)),
            FocusTick::Idle
        );
        assert!(!engine.ready());
    }

    #[test]
    fn homecoming_with_empty_inbounds_counts_as_arrival() {
        let remote = status(Some(lease("02", 4, "active")), Vec::new());
        let home = status(None, Vec::new());
        assert!(!local_holds_focus(&remote));
        assert!(cursor_arrived_local(&remote, &home));
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        assert_eq!(
            engine.update_status(Some(&remote), &home, t0),
            FocusTick::Armed
        );
    }

    #[test]
    fn leaving_before_dwell_cancels_and_never_becomes_ready() {
        let local = status(None, Vec::new());
        let remote = status(None, vec![lease("02", 1, "active")]);
        let left = status(Some(lease("02", 1, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        engine.update_status(Some(&local), &remote, t0);
        assert_eq!(
            engine.update_status(Some(&remote), &left, t0 + Duration::from_millis(100)),
            FocusTick::Cancelled
        );
        assert_eq!(
            engine.poll(&left, t0 + Duration::from_millis(400)),
            FocusTick::Idle
        );
    }

    #[test]
    fn tier1a_small_text_fetches_immediately_and_large_requires_dwell() {
        let idle = status(Some(lease("02", 4, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        let guard = LoopGuard::new();
        let small = text_announce(1024);
        let action = engine
            .consider_offer(
                &small,
                &OfferContext {
                    now: t0,
                    status: &idle,
                    connected_peers: 2,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("immediate inline");
        assert_eq!(action.kind, SyncActionKind::Fetch);
        assert_eq!(action.tier, OfferTier::Inline);

        let large = ClipboardAnnounce {
            offer_id: [9; 16],
            total_bytes: TIER1A_SINGLE_BYTES + 1,
            kind_flags: CLIPBOARD_HAS_IMAGE,
            formats: vec![IMAGE_PNG_MIME.to_owned()],
            ..text_announce(1)
        };
        assert!(
            engine
                .consider_offer(
                    &large,
                    &OfferContext {
                        now: t0,
                        status: &idle,
                        connected_peers: 2,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        assert_eq!(
            classify_offer(&large, ClipboardMode::All, 2, 64),
            Some(OfferTier::FocusDwell)
        );

        let dual = ClipboardAnnounce {
            offer_id: [10; 16],
            total_bytes: TIER1A_DUAL_BYTES,
            ..large
        };
        assert_eq!(
            classify_offer(&dual, ClipboardMode::All, 1, 64),
            Some(OfferTier::Inline)
        );
        assert_eq!(
            classify_offer(&dual, ClipboardMode::All, 2, 64),
            Some(OfferTier::FocusDwell)
        );
    }

    #[test]
    fn three_node_relay_does_not_restrict_to_inbound_source() {
        let local = status(None, Vec::new());
        let inbound_c = status(None, vec![lease("03", 5, "active")]);
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        engine.update_status(Some(&local), &inbound_c, t0);
        engine.poll(&inbound_c, t0 + FOCUS_DWELL);
        let guard = LoopGuard::new();
        let mut announce = text_announce(TIER1A_SINGLE_BYTES + 1);
        announce.origin = PeerId([0xaa; 16]); // copy source A != inbound source C
        let action = engine
            .consider_offer(
                &announce,
                &OfferContext {
                    now: t0 + FOCUS_DWELL,
                    status: &inbound_c,
                    connected_peers: 3,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("relay offer accepted");
        assert_eq!(action.kind, SyncActionKind::Fetch);
    }

    #[test]
    fn file_tier_auto_vs_confirmation_and_freshness() {
        assert_eq!(
            classify_offer(&file_announce(1024), ClipboardMode::TextAndImage, 2, 64),
            None
        );
        let auto = file_announce(64 * MIB);
        assert_eq!(
            classify_offer(&auto, ClipboardMode::All, 2, 64),
            Some(OfferTier::AutoFiles)
        );
        let big = file_announce(64 * MIB + 1);
        assert_eq!(
            classify_offer(&big, ClipboardMode::All, 2, 64),
            Some(OfferTier::AutoFiles)
        );
        let holding = status(None, Vec::new());
        let not_holding = status(Some(lease("02", 1, "active")), Vec::new());
        let local = status(None, Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        engine.update_status(Some(&local), &holding, t0);
        // Not ready and not holding: no file action.
        let guard = LoopGuard::new();
        assert!(
            engine
                .consider_offer(
                    &big,
                    &OfferContext {
                        now: t0,
                        status: &not_holding,
                        connected_peers: 2,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        engine.update_status(Some(&not_holding), &holding, t0);
        engine.poll(&holding, t0 + FOCUS_DWELL);
        let confirm = engine
            .consider_offer(
                &big,
                &OfferContext {
                    now: t0 + FOCUS_DWELL,
                    status: &holding,
                    connected_peers: 2,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("confirm");
        assert_eq!(confirm.kind, SyncActionKind::Confirm);
        let mut auto_engine = SyncEngine::new();
        let t1 = Instant::now();
        auto_engine.update_status(Some(&not_holding), &holding, t1);
        auto_engine.poll(&holding, t1 + FOCUS_DWELL);
        let fetch = auto_engine
            .consider_offer(
                &auto,
                &OfferContext {
                    now: t1 + FOCUS_DWELL,
                    status: &holding,
                    connected_peers: 2,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("auto");
        assert_eq!(fetch.kind, SyncActionKind::Fetch);
        let mut stale_engine = SyncEngine::new();
        let t2 = Instant::now();
        let fresh_offer = ClipboardAnnounce {
            offer_id: [0x51; 16],
            ..auto.clone()
        };
        stale_engine.update_status(Some(&not_holding), &holding, t2);
        stale_engine.poll(&holding, t2 + FOCUS_DWELL);
        assert!(
            stale_engine
                .consider_offer(
                    &fresh_offer,
                    &OfferContext {
                        now: t2 + FOCUS_DWELL,
                        status: &holding,
                        connected_peers: 2,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_some()
        );
        let later = ClipboardAnnounce {
            offer_id: [0x52; 16],
            ..auto
        };
        // First observation starts freshness; a second observation after the
        // 5 minute window is ignored.
        stale_engine.consider_offer(
            &later,
            &OfferContext {
                now: t2,
                status: &not_holding,
                connected_peers: 2,
                mode: ClipboardMode::All,
                auto_file_mib: 64,
            },
            &guard,
            None,
        );
        assert!(
            stale_engine
                .consider_offer(
                    &later,
                    &OfferContext {
                        now: t2 + FILE_AUTO_FRESHNESS + Duration::from_secs(1),
                        status: &holding,
                        connected_peers: 2,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
    }

    #[test]
    fn echo_fingerprint_marks_offer_consumed() {
        let status = status(None, Vec::new());
        let mut engine = SyncEngine::new();
        let mut guard = LoopGuard::new();
        let t0 = Instant::now();
        guard.observe_local(ContentFingerprints::text("same"), t0);
        let announce = text_announce(4);
        assert!(
            engine
                .consider_offer(
                    &announce,
                    &OfferContext {
                        now: t0,
                        status: &status,
                        connected_peers: 2,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    Some(&ContentFingerprints::text("same")),
                )
                .is_none()
        );
        assert!(engine.consumed().contains(announce.offer_id));
    }

    #[test]
    fn confirm_waits_for_ready_dwell_even_with_single_peer() {
        let holding = status(None, Vec::new());
        let away = status(Some(lease("02", 1, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let guard = LoopGuard::new();
        let big = file_announce(200 * MIB);
        let t0 = Instant::now();
        assert!(
            engine
                .consider_offer(
                    &big,
                    &OfferContext {
                        now: t0,
                        status: &holding,
                        connected_peers: 1,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        assert_eq!(
            engine.update_status(Some(&away), &holding, t0),
            FocusTick::Armed
        );
        assert!(
            engine
                .consider_offer(
                    &big,
                    &OfferContext {
                        now: t0 + FOCUS_DWELL,
                        status: &holding,
                        connected_peers: 1,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        assert_eq!(engine.poll(&holding, t0 + FOCUS_DWELL), FocusTick::Ready);
        assert!(engine.confirm_ready());
        let action = engine
            .consider_offer(
                &big,
                &OfferContext {
                    now: t0 + FOCUS_DWELL,
                    status: &holding,
                    connected_peers: 1,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("confirm after dwell");
        assert_eq!(action.kind, SyncActionKind::Confirm);
    }

    #[test]
    fn small_auto_file_uses_fast_lane_without_dwell() {
        let local = status(None, Vec::new());
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        let guard = LoopGuard::new();
        let small = file_announce(1024);
        let action = engine
            .consider_offer(
                &small,
                &OfferContext {
                    now: t0,
                    status: &local,
                    connected_peers: 1,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("small auto file fetches immediately");
        assert_eq!(action.tier, OfferTier::AutoFiles);
        assert_eq!(action.kind, SyncActionKind::Fetch);
        let large = file_announce(8 * MIB);
        assert!(
            engine
                .consider_offer(
                    &large,
                    &OfferContext {
                        now: t0,
                        status: &local,
                        connected_peers: 1,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
    }

    #[test]
    fn inbound_lease_end_resets_confirmed_arrival_state() {
        let local = status(None, Vec::new());
        let inbound = status(None, vec![lease("02", 1, "active")]);
        let mut engine = SyncEngine::new();
        let t0 = Instant::now();
        assert_eq!(
            engine.update_status(Some(&local), &inbound, t0),
            FocusTick::Armed
        );
        assert_eq!(engine.poll(&inbound, t0 + FOCUS_DWELL), FocusTick::Ready);
        assert!(engine.confirm_ready());
        assert_eq!(
            engine.update_status(
                Some(&inbound),
                &local,
                t0 + FOCUS_DWELL + Duration::from_millis(1)
            ),
            FocusTick::Ready
        );
        assert!(!engine.confirm_ready());
    }

    #[test]
    fn passive_idle_target_defers_confirm_until_real_arrival() {
        let holding = status(None, Vec::new());
        let away = status(Some(lease("02", 1, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let guard = LoopGuard::new();
        let big = file_announce(200 * MIB);
        let t0 = Instant::now();
        engine.update_status(None, &holding, t0);
        engine.poll(&holding, t0 + FOCUS_DWELL);
        assert!(engine.ready());
        assert!(!engine.confirm_ready());
        assert!(
            engine
                .consider_offer(
                    &big,
                    &OfferContext {
                        now: t0 + FOCUS_DWELL,
                        status: &holding,
                        connected_peers: 1,
                        mode: ClipboardMode::All,
                        auto_file_mib: 64,
                    },
                    &guard,
                    None,
                )
                .is_none()
        );
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(
            engine.update_status(Some(&away), &holding, t1),
            FocusTick::Armed
        );
        assert_eq!(engine.poll(&holding, t1 + FOCUS_DWELL), FocusTick::Ready);
        let action = engine
            .consider_offer(
                &big,
                &OfferContext {
                    now: t1 + FOCUS_DWELL,
                    status: &holding,
                    connected_peers: 1,
                    mode: ClipboardMode::All,
                    auto_file_mib: 64,
                },
                &guard,
                None,
            )
            .expect("confirm after crossing into the target");
        assert_eq!(action.kind, SyncActionKind::Confirm);
    }

    #[test]
    fn confirm_remains_retryable_until_caller_marks_consumed() {
        let holding = status(None, Vec::new());
        let away = status(Some(lease("02", 1, "active")), Vec::new());
        let mut engine = SyncEngine::new();
        let guard = LoopGuard::new();
        let big = file_announce(200 * MIB);
        let t0 = Instant::now();
        engine.update_status(Some(&away), &holding, t0);
        engine.poll(&holding, t0 + FOCUS_DWELL);
        let ctx = OfferContext {
            now: t0 + FOCUS_DWELL,
            status: &holding,
            connected_peers: 1,
            mode: ClipboardMode::All,
            auto_file_mib: 64,
        };
        let first = engine
            .consider_offer(&big, &ctx, &guard, None)
            .expect("first");
        assert_eq!(first.kind, SyncActionKind::Confirm);
        assert!(!engine.consumed().contains(big.offer_id));
        let second = engine
            .consider_offer(&big, &ctx, &guard, None)
            .expect("retry");
        assert_eq!(second.kind, SyncActionKind::Confirm);
        engine.mark_consumed(big.offer_id);
        assert!(engine.consumed().contains(big.offer_id));
        assert!(engine.consider_offer(&big, &ctx, &guard, None).is_none());
    }
}
