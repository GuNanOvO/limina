//! Explicit direct file/folder offer routing, separate from clipboard state.
//!
//! All direct-send state lives here so the Runtime struct and method budget
//! stay fixed. Incoming offers are projected into status and streamed to
//! receiver workers, while sender subscriptions receive decisions and
//! per-transfer serve requests routed by offer id.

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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_ipc::{
    BulkStreamRole, DirectFileEvent, DirectFileReceiveEvent, PendingDirectOffer, Reply,
};
use limina_mesh::{
    BulkStream, CLOSE_GATE_CLOSED, CLOSE_POLICY_DENIED, CLOSE_USER_CANCELLED, MeshHandle,
    MeshMessage,
};
use limina_node::hex;
use limina_node::input_state::NetworkPresence;
use limina_proto::wire as lw;
use limina_proto::{DirectFileDecision, DirectFileOffer, FileOfferSummary, PeerId};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::bulk::{
    BulkCoordinator, BulkRoute, BulkUpgrade, ClipboardGateState, DirectBulkEvent, RejectKind,
    reject_incoming,
};
use crate::runtime::Runtime;
use crate::status_feed::StatusFeed;

pub(crate) const PENDING_DIRECT_OFFER_LIMIT: usize = 32;
pub(crate) const OUTGOING_DIRECT_OFFER_LIMIT: usize = 16;
pub(crate) const DIRECT_OFFER_TTL: Duration = Duration::from_secs(60);
pub(crate) const DIRECT_ACCEPTED_TTL: Duration = Duration::from_secs(300);
pub(crate) const DIRECT_EVENT_CHANNEL_CAPACITY: usize = 64;
const DIRECT_RECEIVE_CHANNEL_CAPACITY: usize = 64;
const ACCEPTED_DIRECT_OFFER_LIMIT: usize = 32;
const KNOWN_DIRECT_OFFER_LIMIT: usize = 512;
const DIRECT_REPLAY_LIMIT: usize = 64;
const DIRECT_FETCH_ACCEPT_WAIT: Duration = Duration::from_millis(300);
const MAX_SIZE_REASON: &str = "file offer exceeds receiver size limit";

const TIMEOUT_REASON: &str = "direct file offer timed out";
const GATE_CLOSED_REASON: &str = "direct file gate is closed";
const TOO_MANY_PENDING_REASON: &str = "too many pending direct offers";
const CONFLICT_REASON: &str = "direct offer id conflict";
const PEER_DISCONNECTED_REASON: &str = "peer disconnected";

struct PendingIncoming {
    view: PendingDirectOffer,
    origin: PeerId,
    summary: FileOfferSummary,
    expires_at: Instant,
}

struct AcceptedIncoming {
    origin: PeerId,
    summary: FileOfferSummary,
    view: PendingDirectOffer,
    max_bytes: u64,
    expires_at: Instant,
}

struct OutgoingOffer {
    target: PeerId,
    summary: FileOfferSummary,
    events: mpsc::Sender<DirectFileEvent>,
    decision: watch::Sender<bool>,
    expires_at: Instant,
    accepted: bool,
}

#[derive(Default)]
struct KnownOfferIds {
    ids: HashSet<[u8; 16]>,
    order: VecDeque<[u8; 16]>,
}

impl KnownOfferIds {
    fn insert(&mut self, offer_id: [u8; 16]) {
        if !self.ids.insert(offer_id) {
            return;
        }
        self.order.push_back(offer_id);
        while self.ids.len() > KNOWN_DIRECT_OFFER_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.ids.remove(&oldest);
        }
    }

    fn contains(&self, offer_id: &[u8; 16]) -> bool {
        self.ids.contains(offer_id)
    }
}

struct DirectState {
    gate_open: bool,
    pending_incoming: HashMap<[u8; 16], PendingIncoming>,
    accepted_incoming: HashMap<[u8; 16], AcceptedIncoming>,
    outgoing: HashMap<[u8; 16], OutgoingOffer>,
    known_offer_ids: KnownOfferIds,
}

struct DirectSendInner {
    local: PeerId,
    mesh: Option<MeshHandle>,
    status: Arc<StatusFeed>,
    bulk: Arc<BulkCoordinator>,
    state: Mutex<DirectState>,
    receive_events: broadcast::Sender<DirectFileReceiveEvent>,
    gate: watch::Sender<ClipboardGateState>,
    pending_ttl: Duration,
    accepted_ttl: Duration,
    #[cfg(test)]
    sent: Mutex<Vec<(PeerId, MeshMessage)>>,
}

impl DirectSendInner {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, DirectState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn send(&self, target: PeerId, message: MeshMessage) {
        #[cfg(test)]
        self.sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((target, message.clone()));
        if let Some(mesh) = &self.mesh {
            mesh.send(target, message).await;
        }
    }

    fn emit_receive(&self, event: DirectFileReceiveEvent) {
        let _ = self.receive_events.send(event);
    }

    fn pending_views_for(state: &DirectState) -> Vec<PendingDirectOffer> {
        let mut views: Vec<PendingDirectOffer> = state
            .pending_incoming
            .values()
            .map(|pending| pending.view.clone())
            .collect();
        views.sort_by_key(|left| left.offer_id);
        views
    }
}

#[derive(Clone)]
pub(crate) struct DirectSendCoordinator {
    inner: Arc<DirectSendInner>,
}

pub(crate) enum DirectFetchAuth {
    Unknown,
    Expired,
    Rejected,
    Accepted { max_bytes: u64 },
}

pub(crate) struct SenderSubscriptionGuard {
    direct: DirectSendCoordinator,
    offer_id: [u8; 16],
}

impl Drop for SenderSubscriptionGuard {
    fn drop(&mut self) {
        self.direct.unregister_sender(self.offer_id);
    }
}

fn accepted_max_bytes(summary: &FileOfferSummary) -> u64 {
    summary
        .total_bytes
        .saturating_add(u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES))
}

fn deliver_sender_event(events: &mpsc::Sender<DirectFileEvent>, event: DirectFileEvent) -> bool {
    match events.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!("direct file sender event queue full");
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

fn pending_views_from_coordinator(direct: &DirectSendCoordinator) -> Vec<PendingDirectOffer> {
    let state = direct.inner.lock_state();
    DirectSendInner::pending_views_for(&state)
}

fn replay_key(event: &DirectFileReceiveEvent) -> (u8, [u8; 16]) {
    match event {
        DirectFileReceiveEvent::Offer { offer } => (0, offer.offer_id),
        DirectFileReceiveEvent::DownloadGranted { offer } => (1, offer.offer_id),
        DirectFileReceiveEvent::Revoke { offer_id } => (2, *offer_id),
        DirectFileReceiveEvent::Shutdown => (3, [0u8; 16]),
    }
}

fn remember_offer_id(state: &mut DirectState, offer_id: [u8; 16]) {
    state.known_offer_ids.insert(offer_id);
}

fn refresh_activity(inner: &DirectSendInner, offer_id: [u8; 16]) {
    let now = Instant::now();
    let mut state = inner.lock_state();
    if let Some(entry) = state.outgoing.get_mut(&offer_id)
        && entry.accepted
    {
        entry.expires_at = now + inner.accepted_ttl;
    }
    if let Some(entry) = state.accepted_incoming.get_mut(&offer_id) {
        entry.expires_at = now + inner.accepted_ttl;
    }
}

fn on_direct_bulk_event(inner: &Arc<DirectSendInner>, event: DirectBulkEvent) {
    match event {
        DirectBulkEvent::Opened { offer_id } => refresh_activity(inner, offer_id),
        DirectBulkEvent::Finished {
            offer_id,
            transfer_id,
            served,
            ok,
        } => {
            if served {
                let events = {
                    let state = inner.lock_state();
                    state
                        .outgoing
                        .get(&offer_id)
                        .map(|entry| entry.events.clone())
                };
                if let Some(events) = events {
                    let _ = deliver_sender_event(
                        &events,
                        DirectFileEvent::StreamFinished { transfer_id, ok },
                    );
                }
            }
            refresh_activity(inner, offer_id);
        }
    }
}

impl DirectSendCoordinator {
    pub(crate) fn new(
        local: PeerId,
        mesh: Option<MeshHandle>,
        status: Arc<StatusFeed>,
        bulk: Arc<BulkCoordinator>,
    ) -> Self {
        Self::with_timings(
            local,
            mesh,
            status,
            bulk,
            DIRECT_OFFER_TTL,
            DIRECT_ACCEPTED_TTL,
        )
    }

    fn with_timings(
        local: PeerId,
        mesh: Option<MeshHandle>,
        status: Arc<StatusFeed>,
        bulk: Arc<BulkCoordinator>,
        pending_ttl: Duration,
        accepted_ttl: Duration,
    ) -> Self {
        let (receive_events, _) = broadcast::channel(DIRECT_RECEIVE_CHANNEL_CAPACITY);
        let (gate, _) = watch::channel(ClipboardGateState::closed());
        let inner = Arc::new(DirectSendInner {
            local,
            mesh,
            status,
            bulk: bulk.clone(),
            state: Mutex::new(DirectState {
                gate_open: false,
                pending_incoming: HashMap::new(),
                accepted_incoming: HashMap::new(),
                outgoing: HashMap::new(),
                known_offer_ids: KnownOfferIds::default(),
            }),
            receive_events,
            gate,
            pending_ttl,
            accepted_ttl,
            #[cfg(test)]
            sent: Mutex::new(Vec::new()),
        });
        let weak = Arc::downgrade(&inner);
        bulk.register_direct_hook(Arc::new(move |event| {
            if let Some(inner) = weak.upgrade() {
                on_direct_bulk_event(&inner, event);
            }
        }));
        Self { inner }
    }

    #[cfg(test)]
    pub(crate) fn new_with_timings(
        local: PeerId,
        mesh: Option<MeshHandle>,
        status: Arc<StatusFeed>,
        bulk: Arc<BulkCoordinator>,
        pending_ttl: Duration,
        accepted_ttl: Duration,
    ) -> Self {
        Self::with_timings(local, mesh, status, bulk, pending_ttl, accepted_ttl)
    }

    pub(crate) fn local(&self) -> PeerId {
        self.inner.local
    }

    pub(crate) fn mesh_handle(&self) -> Option<MeshHandle> {
        self.inner.mesh.clone()
    }

    pub(crate) fn gate_receiver(&self) -> watch::Receiver<ClipboardGateState> {
        self.inner.gate.subscribe()
    }

    pub(crate) fn subscribe_receive(&self) -> broadcast::Receiver<DirectFileReceiveEvent> {
        self.inner.receive_events.subscribe()
    }

    pub(crate) fn subscribe_receive_with_replay(
        &self,
    ) -> (
        broadcast::Receiver<DirectFileReceiveEvent>,
        Vec<DirectFileReceiveEvent>,
    ) {
        let receiver = self.subscribe_receive();
        let now = Instant::now();
        let mut replay = Vec::new();
        {
            let state = self.inner.lock_state();
            for pending in state.pending_incoming.values() {
                if now < pending.expires_at {
                    replay.push(DirectFileReceiveEvent::Offer {
                        offer: pending.view.clone(),
                    });
                }
            }
            for accepted in state.accepted_incoming.values() {
                if now < accepted.expires_at {
                    replay.push(DirectFileReceiveEvent::DownloadGranted {
                        offer: accepted.view.clone(),
                    });
                }
            }
        }
        replay.sort_by_key(replay_key);
        replay.truncate(DIRECT_REPLAY_LIMIT);
        (receiver, replay)
    }

    pub(crate) fn offer_id_in_use(&self, offer_id: &[u8; 16]) -> bool {
        let state = self.inner.lock_state();
        state.outgoing.contains_key(offer_id)
            || state.pending_incoming.contains_key(offer_id)
            || state.accepted_incoming.contains_key(offer_id)
    }

    pub(crate) fn is_known_offer_id(&self, offer_id: &[u8; 16]) -> bool {
        if self.offer_id_in_use(offer_id) {
            return true;
        }
        let state = self.inner.lock_state();
        state.known_offer_ids.contains(offer_id)
    }

    pub(crate) fn pending_views(&self) -> Vec<PendingDirectOffer> {
        pending_views_from_coordinator(self)
    }

    pub(crate) fn sender_guard(&self, offer_id: [u8; 16]) -> SenderSubscriptionGuard {
        SenderSubscriptionGuard {
            direct: self.clone(),
            offer_id,
        }
    }

    #[cfg(test)]
    pub(crate) fn take_sent(&self) -> Vec<(PeerId, MeshMessage)> {
        std::mem::take(
            &mut *self
                .inner
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn project_status(&self) {
        let views = self.pending_views();
        if let Ok(mut status) = self.inner.status.lock() {
            status.pending_direct_offers = views;
        }
        self.inner.status.mark_dirty();
    }

    pub(crate) fn unregister_sender(&self, offer_id: [u8; 16]) {
        let removed = {
            let mut state = self.inner.lock_state();
            state.outgoing.remove(&offer_id).is_some()
        };
        if removed {
            let _ = self
                .inner
                .bulk
                .abort_direct_offer(offer_id, CLOSE_USER_CANCELLED);
        }
    }

    fn spawn_pending_expiry(&self, offer_id: [u8; 16]) {
        let inner = Arc::clone(&self.inner);
        let delay = inner.pending_ttl;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(delay).await;
                expire_pending(inner, offer_id).await;
            });
        }
    }

    fn spawn_outgoing_expiry(&self, offer_id: [u8; 16], delay: Duration) {
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                expire_outgoing(inner, offer_id, delay).await;
            });
        }
    }

    fn spawn_accepted_expiry(&self, offer_id: [u8; 16], delay: Duration) {
        let inner = Arc::clone(&self.inner);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                expire_accepted(inner, offer_id, delay).await;
            });
        }
    }

    pub(crate) async fn start_sender(
        &self,
        target: PeerId,
        offer_id: [u8; 16],
        summary: FileOfferSummary,
        events: mpsc::Sender<DirectFileEvent>,
    ) -> Result<(), &'static str> {
        if offer_id == [0u8; 16] || !summary.validate() {
            return Err("invalid direct file offer");
        }
        if target == self.inner.local {
            return Err("cannot send a direct file offer to this device");
        }
        let now = Instant::now();
        {
            let mut state = self.inner.lock_state();
            if state.outgoing.len() >= OUTGOING_DIRECT_OFFER_LIMIT {
                return Err("too many outgoing direct offers");
            }
            if state.outgoing.contains_key(&offer_id)
                || state.pending_incoming.contains_key(&offer_id)
                || state.accepted_incoming.contains_key(&offer_id)
            {
                return Err("direct file offer id is already in use");
            }
            remember_offer_id(&mut state, offer_id);
            state.outgoing.insert(
                offer_id,
                OutgoingOffer {
                    target,
                    summary: summary.clone(),
                    events,
                    decision: watch::channel(false).0,
                    expires_at: now + self.inner.pending_ttl,
                    accepted: false,
                },
            );
        }
        self.inner
            .send(
                target,
                MeshMessage::DirectFileOffer {
                    offer: DirectFileOffer {
                        offer_id,
                        origin: self.inner.local,
                        file_summary: summary,
                    },
                },
            )
            .await;
        self.spawn_outgoing_expiry(offer_id, self.inner.pending_ttl);
        Ok(())
    }

    pub(crate) async fn handle_decision(&self, peer: PeerId, decision: DirectFileDecision) {
        if !decision.validate() {
            tracing::debug!("ignoring invalid direct file decision");
            return;
        }
        let now = Instant::now();
        enum Action {
            Accepted(mpsc::Sender<DirectFileEvent>),
            Declined(mpsc::Sender<DirectFileEvent>),
            Expired(mpsc::Sender<DirectFileEvent>),
        }
        let action = {
            let mut state = self.inner.lock_state();
            let Some(entry) = state.outgoing.get(&decision.offer_id) else {
                return;
            };
            if entry.target != peer || !entry.summary.validate() {
                tracing::debug!(
                    peer = %hex(&peer.0),
                    "dropping direct file decision from unexpected peer"
                );
                return;
            }
            if now >= entry.expires_at {
                state
                    .outgoing
                    .remove(&decision.offer_id)
                    .map(|entry| Action::Expired(entry.events))
            } else if decision.accepted {
                let Some(entry) = state.outgoing.get_mut(&decision.offer_id) else {
                    return;
                };
                if entry.accepted {
                    tracing::debug!(
                        offer_id = %hex(&decision.offer_id),
                        "ignoring duplicate accepted direct file decision"
                    );
                    return;
                }
                entry.accepted = true;
                entry.expires_at = now + self.inner.accepted_ttl;
                entry.decision.send_replace(true);
                Some(Action::Accepted(entry.events.clone()))
            } else {
                state
                    .outgoing
                    .remove(&decision.offer_id)
                    .map(|entry| Action::Declined(entry.events))
            }
        };
        let Some(action) = action else {
            return;
        };
        match action {
            Action::Accepted(events) => {
                let delivered = deliver_sender_event(
                    &events,
                    DirectFileEvent::Decision {
                        offer_id: decision.offer_id,
                        accepted: true,
                        reason: decision.reason,
                    },
                );
                if delivered {
                    self.spawn_outgoing_expiry(decision.offer_id, self.inner.accepted_ttl);
                } else {
                    self.unregister_sender(decision.offer_id);
                }
            }
            Action::Declined(events) => {
                let _ = deliver_sender_event(
                    &events,
                    DirectFileEvent::Decision {
                        offer_id: decision.offer_id,
                        accepted: false,
                        reason: decision.reason,
                    },
                );
                let _ = self
                    .inner
                    .bulk
                    .abort_direct_offer(decision.offer_id, CLOSE_POLICY_DENIED);
            }
            Action::Expired(events) => {
                let _ = deliver_sender_event(
                    &events,
                    DirectFileEvent::Decision {
                        offer_id: decision.offer_id,
                        accepted: false,
                        reason: Some(TIMEOUT_REASON.to_owned()),
                    },
                );
                let _ = self
                    .inner
                    .bulk
                    .abort_direct_offer(decision.offer_id, CLOSE_POLICY_DENIED);
            }
        }
    }

    async fn reject_offer(&self, peer: PeerId, offer_id: [u8; 16], reason: &str) {
        let decision = DirectFileDecision {
            offer_id,
            accepted: false,
            reason: Some(reason.to_owned()),
        };
        if decision.validate() {
            self.inner
                .send(peer, MeshMessage::DirectFileDecision { decision })
                .await;
        }
    }

    pub(crate) async fn handle_offer(
        &self,
        peer: PeerId,
        offer: DirectFileOffer,
        peer_name: String,
        gate_allowed: bool,
        clipboard_conflict: bool,
    ) {
        if !offer.validate_from(peer) {
            tracing::debug!(
                peer = %hex(&peer.0),
                "dropping invalid or mismatched direct file offer"
            );
            return;
        }
        if !gate_allowed {
            tracing::debug!(
                peer = %hex(&peer.0),
                offer_id = %hex(&offer.offer_id),
                "dropping direct file offer while gate is closed"
            );
            return;
        }
        if clipboard_conflict {
            self.reject_offer(peer, offer.offer_id, CONFLICT_REASON)
                .await;
            return;
        }
        let now = Instant::now();
        enum OfferAction {
            Duplicate,
            Reject(&'static str),
            Insert(PendingDirectOffer),
        }
        let action = {
            let mut state = self.inner.lock_state();
            let duplicate = state
                .pending_incoming
                .get(&offer.offer_id)
                .is_some_and(|existing| existing.origin == peer);
            if duplicate {
                OfferAction::Duplicate
            } else if state.pending_incoming.contains_key(&offer.offer_id)
                || state.accepted_incoming.contains_key(&offer.offer_id)
                || state.outgoing.contains_key(&offer.offer_id)
            {
                OfferAction::Reject(CONFLICT_REASON)
            } else if state.pending_incoming.len() >= PENDING_DIRECT_OFFER_LIMIT {
                OfferAction::Reject(TOO_MANY_PENDING_REASON)
            } else {
                let view = PendingDirectOffer {
                    offer_id: offer.offer_id,
                    peer_id: peer,
                    peer_name,
                    entries: offer.file_summary.entries,
                    total_bytes: offer.file_summary.total_bytes,
                    skipped_symlinks: offer.file_summary.skipped_symlinks,
                    names: offer.file_summary.preview_names.clone(),
                };
                remember_offer_id(&mut state, offer.offer_id);
                state.pending_incoming.insert(
                    offer.offer_id,
                    PendingIncoming {
                        view: view.clone(),
                        origin: peer,
                        summary: offer.file_summary,
                        expires_at: now + self.inner.pending_ttl,
                    },
                );
                OfferAction::Insert(view)
            }
        };
        match action {
            OfferAction::Duplicate => {}
            OfferAction::Reject(reason) => {
                self.reject_offer(peer, offer.offer_id, reason).await;
            }
            OfferAction::Insert(view) => {
                self.inner
                    .emit_receive(DirectFileReceiveEvent::Offer { offer: view });
                self.project_status();
                self.spawn_pending_expiry(offer.offer_id);
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn respond_offer(
        &self,
        offer_id: [u8; 16],
        accepted: bool,
        reason: Option<String>,
        gate_allowed: bool,
    ) -> Result<(), &'static str> {
        self.respond_offer_with_limit(offer_id, accepted, reason, gate_allowed, u64::MAX)
            .await
    }

    pub(crate) async fn respond_offer_with_limit(
        &self,
        offer_id: [u8; 16],
        accepted: bool,
        reason: Option<String>,
        gate_allowed: bool,
        max_total_bytes: u64,
    ) -> Result<(), &'static str> {
        let decision = DirectFileDecision {
            offer_id,
            accepted,
            reason: reason.clone(),
        };
        if !decision.validate() {
            return Err("invalid direct file decision");
        }
        if !gate_allowed {
            return Err(GATE_CLOSED_REASON);
        }
        let now = Instant::now();
        enum RespondAction {
            Proceed(PendingIncoming),
            Expired(PendingIncoming),
            TooLarge(PendingIncoming),
        }
        let action = {
            let mut state = self.inner.lock_state();
            let Some(pending) = state.pending_incoming.get(&offer_id) else {
                return Err("unknown or expired direct file offer");
            };
            if now >= pending.expires_at {
                state
                    .pending_incoming
                    .remove(&offer_id)
                    .map(RespondAction::Expired)
            } else if accepted && max_total_bytes != 0 && pending.view.total_bytes > max_total_bytes
            {
                state
                    .pending_incoming
                    .remove(&offer_id)
                    .map(RespondAction::TooLarge)
            } else if accepted && state.accepted_incoming.len() >= ACCEPTED_DIRECT_OFFER_LIMIT {
                return Err("too many accepted direct offers");
            } else {
                let pending = state.pending_incoming.remove(&offer_id);
                if accepted && let Some(pending) = pending.as_ref() {
                    state.accepted_incoming.insert(
                        offer_id,
                        AcceptedIncoming {
                            origin: pending.origin,
                            summary: pending.summary.clone(),
                            view: pending.view.clone(),
                            max_bytes: accepted_max_bytes(&pending.summary),
                            expires_at: now + self.inner.accepted_ttl,
                        },
                    );
                }
                pending.map(RespondAction::Proceed)
            }
        };
        let Some(action) = action else {
            return Err("unknown or expired direct file offer");
        };
        match action {
            RespondAction::Expired(pending) => {
                self.project_status();
                self.inner
                    .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
                let timeout = DirectFileDecision {
                    offer_id,
                    accepted: false,
                    reason: Some(TIMEOUT_REASON.to_owned()),
                };
                if timeout.validate() {
                    self.inner
                        .send(
                            pending.origin,
                            MeshMessage::DirectFileDecision { decision: timeout },
                        )
                        .await;
                }
                Err("direct file offer expired")
            }
            RespondAction::TooLarge(pending) => {
                self.project_status();
                self.inner
                    .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
                let decline = DirectFileDecision {
                    offer_id,
                    accepted: false,
                    reason: Some(MAX_SIZE_REASON.to_owned()),
                };
                if decline.validate() {
                    self.inner
                        .send(
                            pending.origin,
                            MeshMessage::DirectFileDecision { decision: decline },
                        )
                        .await;
                }
                Err("direct file offer exceeds the configured maximum transfer size")
            }
            RespondAction::Proceed(pending) => {
                self.inner
                    .send(pending.origin, MeshMessage::DirectFileDecision { decision })
                    .await;
                self.project_status();
                if accepted {
                    self.inner
                        .emit_receive(DirectFileReceiveEvent::DownloadGranted {
                            offer: pending.view.clone(),
                        });
                    self.spawn_accepted_expiry(offer_id, self.inner.accepted_ttl);
                } else {
                    self.inner
                        .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
                }
                Ok(())
            }
        }
    }

    pub(crate) fn fetch_auth(&self, peer_id: PeerId, offer_id: [u8; 16]) -> DirectFetchAuth {
        let active = self.inner.bulk.has_direct_streams_for_offer(offer_id);
        let now = Instant::now();
        let mut state = self.inner.lock_state();
        if let Some(accepted) = state.accepted_incoming.get(&offer_id) {
            if accepted.origin != peer_id || !accepted.summary.validate() {
                return DirectFetchAuth::Rejected;
            }
            let (max_bytes, expires_at) = (accepted.max_bytes, accepted.expires_at);
            if now >= expires_at {
                if !active {
                    return DirectFetchAuth::Expired;
                }
                if let Some(entry) = state.accepted_incoming.get_mut(&offer_id) {
                    entry.expires_at = now + self.inner.accepted_ttl;
                }
            }
            return DirectFetchAuth::Accepted { max_bytes };
        }
        if state.pending_incoming.contains_key(&offer_id) || state.outgoing.contains_key(&offer_id)
        {
            return DirectFetchAuth::Rejected;
        }
        if state.known_offer_ids.contains(&offer_id) {
            return DirectFetchAuth::Expired;
        }
        DirectFetchAuth::Unknown
    }

    #[cfg(test)]
    pub(crate) fn is_outgoing_target(&self, peer: PeerId, offer_id: [u8; 16]) -> bool {
        let state = self.inner.lock_state();
        state
            .outgoing
            .get(&offer_id)
            .is_some_and(|entry| entry.target == peer)
    }

    pub(crate) async fn open_bulk(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    ) -> Result<Option<BulkUpgrade>, &'static str> {
        match role.clone() {
            BulkStreamRole::ServeOffer { .. } => {
                let Some((route, _, _)) = self.inner.bulk.transfer_info(transfer_id) else {
                    return Ok(None);
                };
                if route != BulkRoute::Direct {
                    return Ok(None);
                }
                let upgrade = self
                    .inner
                    .bulk
                    .prepare_open_direct(transfer_id, role, max_bytes, self.gate_receiver())
                    .await?;
                Ok(Some(upgrade))
            }
            BulkStreamRole::FetchFromPeer {
                peer_id,
                offer_id,
                lane,
                ..
            } => {
                if lane != 4 {
                    return Ok(None);
                }
                match self.fetch_auth(peer_id, offer_id) {
                    DirectFetchAuth::Unknown => Ok(None),
                    DirectFetchAuth::Expired => Err("direct file offer expired"),
                    DirectFetchAuth::Rejected => Err("direct file offer is not accepted"),
                    DirectFetchAuth::Accepted { max_bytes: allowed } => {
                        if max_bytes != 0 && max_bytes > allowed {
                            return Err("bulk stream exceeds accepted direct offer size");
                        }
                        let effective = if max_bytes == 0 { allowed } else { max_bytes };
                        let upgrade = self
                            .inner
                            .bulk
                            .prepare_open_direct(transfer_id, role, effective, self.gate_receiver())
                            .await?;
                        Ok(Some(upgrade))
                    }
                }
            }
        }
    }

    pub(crate) fn notify_transfer_cancelled(&self, offer_id: [u8; 16], transfer_id: [u8; 16]) {
        let events = {
            let state = self.inner.lock_state();
            state
                .outgoing
                .get(&offer_id)
                .map(|entry| entry.events.clone())
        };
        if let Some(events) = events {
            let _ =
                deliver_sender_event(&events, DirectFileEvent::TransferCancelled { transfer_id });
        }
    }

    async fn authorize_outgoing_fetch(
        &self,
        peer: PeerId,
        offer_id: [u8; 16],
    ) -> Result<mpsc::Sender<DirectFileEvent>, (RejectKind, &'static str)> {
        enum Step {
            Allowed(mpsc::Sender<DirectFileEvent>),
            Rejected(RejectKind, &'static str),
            Wait {
                signal: watch::Receiver<bool>,
                remaining: Duration,
            },
        }
        let wait_deadline = Instant::now() + DIRECT_FETCH_ACCEPT_WAIT;
        loop {
            let now = Instant::now();
            let active = self.inner.bulk.has_direct_streams_for_offer(offer_id);
            let step = {
                let mut state = self.inner.lock_state();
                match state.outgoing.get_mut(&offer_id) {
                    None => Step::Rejected(RejectKind::OfferExpired, "direct file offer expired"),
                    Some(entry) if entry.target != peer => {
                        Step::Rejected(RejectKind::PolicyDenied, "direct file offer peer mismatch")
                    }
                    Some(entry) if !entry.summary.validate() => {
                        Step::Rejected(RejectKind::PolicyDenied, "invalid direct file offer")
                    }
                    Some(entry) if entry.accepted => {
                        if now >= entry.expires_at && !active {
                            Step::Rejected(RejectKind::OfferExpired, "direct file offer expired")
                        } else {
                            if now >= entry.expires_at {
                                entry.expires_at = now + self.inner.accepted_ttl;
                            }
                            Step::Allowed(entry.events.clone())
                        }
                    }
                    Some(entry) => {
                        let deadline = wait_deadline.min(entry.expires_at);
                        let remaining = deadline.saturating_duration_since(now);
                        if remaining.is_zero() {
                            if now >= entry.expires_at {
                                Step::Rejected(
                                    RejectKind::OfferExpired,
                                    "direct file offer expired",
                                )
                            } else {
                                Step::Rejected(
                                    RejectKind::PolicyDenied,
                                    "direct file offer was not accepted",
                                )
                            }
                        } else {
                            Step::Wait {
                                signal: entry.decision.subscribe(),
                                remaining,
                            }
                        }
                    }
                }
            };
            match step {
                Step::Allowed(events) => return Ok(events),
                Step::Rejected(kind, detail) => return Err((kind, detail)),
                Step::Wait {
                    mut signal,
                    remaining,
                } => {
                    let _ = tokio::time::timeout(remaining, signal.changed()).await;
                }
            }
        }
    }

    pub(crate) async fn handle_incoming_stream(
        &self,
        peer: PeerId,
        lane: u8,
        offer_id: [u8; 16],
        meta: Vec<u8>,
        stream: BulkStream,
    ) {
        if lane != 4 {
            reject_incoming(
                stream,
                lane,
                &meta,
                RejectKind::PolicyDenied,
                "direct file streams use lane 4",
            )
            .await;
            return;
        }
        let header = match lw::BulkFetchHeader::decode_meta(&meta) {
            Ok(header) => header,
            Err(_) => {
                reject_incoming(
                    stream,
                    lane,
                    &meta,
                    RejectKind::PolicyDenied,
                    "invalid direct file request",
                )
                .await;
                return;
            }
        };
        if header.offer_id != offer_id {
            reject_incoming(
                stream,
                lane,
                &meta,
                RejectKind::PolicyDenied,
                "direct file offer mismatch",
            )
            .await;
            return;
        }
        let events = match self.authorize_outgoing_fetch(peer, offer_id).await {
            Ok(events) => events,
            Err((kind, detail)) => {
                reject_incoming(stream, lane, &meta, kind, detail).await;
                return;
            }
        };
        let passthrough = stream.clone();
        let gate = self.gate_receiver();
        match self.inner.bulk.register_pending_direct(
            peer,
            offer_id,
            lane,
            meta.clone(),
            passthrough,
            &gate,
        ) {
            Ok(notice) => {
                let event = DirectFileEvent::ServeStream {
                    transfer_id: notice.transfer_id,
                    offer_id: notice.offer_id,
                    lane: notice.lane,
                    meta_cbor: notice.meta_cbor,
                    lz4_allowed: notice.lz4_allowed,
                };
                if !deliver_sender_event(&events, event) {
                    self.inner
                        .bulk
                        .cancel_transfer(notice.transfer_id, CLOSE_USER_CANCELLED)
                        .await;
                    self.unregister_sender(offer_id);
                }
            }
            Err((kind, detail)) => {
                reject_incoming(stream, lane, &meta, kind, detail).await;
            }
        }
    }

    pub(crate) async fn enforce_gate(&self, allowed: bool) {
        if allowed {
            let changed = {
                let mut state = self.inner.lock_state();
                if state.gate_open {
                    false
                } else {
                    state.gate_open = true;
                    true
                }
            };
            if changed {
                self.inner.gate.send_modify(ClipboardGateState::open);
            }
            return;
        }
        let (was_open, pending, accepted, outgoing) = {
            let mut state = self.inner.lock_state();
            let was_open = state.gate_open;
            state.gate_open = false;
            if !was_open
                && state.pending_incoming.is_empty()
                && state.accepted_incoming.is_empty()
                && state.outgoing.is_empty()
            {
                return;
            }
            (
                was_open,
                std::mem::take(&mut state.pending_incoming),
                std::mem::take(&mut state.accepted_incoming),
                std::mem::take(&mut state.outgoing),
            )
        };
        if was_open {
            self.inner.gate.send_modify(ClipboardGateState::close);
        }
        let aborted = self.inner.bulk.abort_all_direct(CLOSE_GATE_CLOSED);
        let outgoing_txs: HashMap<[u8; 16], mpsc::Sender<DirectFileEvent>> = outgoing
            .iter()
            .map(|(offer_id, entry)| (*offer_id, entry.events.clone()))
            .collect();
        for (transfer_id, offer_id, _) in aborted {
            if let Some(events) = outgoing_txs.get(&offer_id) {
                let _ = deliver_sender_event(
                    events,
                    DirectFileEvent::TransferCancelled { transfer_id },
                );
            }
        }
        for (offer_id, entry) in outgoing {
            let _ = deliver_sender_event(
                &entry.events,
                DirectFileEvent::Decision {
                    offer_id,
                    accepted: false,
                    reason: Some(GATE_CLOSED_REASON.to_owned()),
                },
            );
        }
        for (offer_id, _pending) in pending {
            self.inner
                .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
        }
        for (offer_id, _) in accepted {
            self.inner
                .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
        }
        self.project_status();
    }

    pub(crate) async fn on_peer_disconnected(&self, peer: PeerId) {
        let (pending, accepted, outgoing) = {
            let mut state = self.inner.lock_state();
            let pending: Vec<([u8; 16], PendingIncoming)> = state
                .pending_incoming
                .iter()
                .filter(|(_, entry)| entry.origin == peer)
                .map(|(offer_id, _)| *offer_id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|offer_id| {
                    state
                        .pending_incoming
                        .remove(&offer_id)
                        .map(|entry| (offer_id, entry))
                })
                .collect();
            let accepted: Vec<[u8; 16]> = state
                .accepted_incoming
                .iter()
                .filter(|(_, entry)| entry.origin == peer)
                .map(|(offer_id, _)| *offer_id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter(|offer_id| state.accepted_incoming.remove(offer_id).is_some())
                .collect();
            let outgoing: Vec<([u8; 16], OutgoingOffer)> = state
                .outgoing
                .iter()
                .filter(|(_, entry)| entry.target == peer)
                .map(|(offer_id, _)| *offer_id)
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|offer_id| {
                    state
                        .outgoing
                        .remove(&offer_id)
                        .map(|entry| (offer_id, entry))
                })
                .collect();
            (pending, accepted, outgoing)
        };
        let aborted = self
            .inner
            .bulk
            .abort_direct_peer(peer, CLOSE_USER_CANCELLED);
        let outgoing_txs: HashMap<[u8; 16], mpsc::Sender<DirectFileEvent>> = outgoing
            .iter()
            .map(|(offer_id, entry)| (*offer_id, entry.events.clone()))
            .collect();
        for (transfer_id, offer_id, _) in aborted {
            if let Some(events) = outgoing_txs.get(&offer_id) {
                let _ = deliver_sender_event(
                    events,
                    DirectFileEvent::TransferCancelled { transfer_id },
                );
            }
        }
        for (offer_id, _) in pending {
            self.inner
                .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
        }
        for offer_id in accepted {
            self.inner
                .emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
        }
        for (offer_id, entry) in outgoing {
            let _ = deliver_sender_event(
                &entry.events,
                DirectFileEvent::Decision {
                    offer_id,
                    accepted: false,
                    reason: Some(PEER_DISCONNECTED_REASON.to_owned()),
                },
            );
        }
        self.project_status();
    }
}

async fn expire_pending(inner: Arc<DirectSendInner>, offer_id: [u8; 16]) {
    let now = Instant::now();
    let pending = {
        let mut state = inner.lock_state();
        match state.pending_incoming.get(&offer_id) {
            Some(pending) if now >= pending.expires_at => state.pending_incoming.remove(&offer_id),
            _ => None,
        }
    };
    let Some(pending) = pending else {
        return;
    };
    inner.emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
    let views = {
        let state = inner.lock_state();
        DirectSendInner::pending_views_for(&state)
    };
    if let Ok(mut status) = inner.status.lock() {
        status.pending_direct_offers = views;
    }
    inner.status.mark_dirty();
    let decision = DirectFileDecision {
        offer_id,
        accepted: false,
        reason: Some(TIMEOUT_REASON.to_owned()),
    };
    if decision.validate() {
        inner
            .send(pending.origin, MeshMessage::DirectFileDecision { decision })
            .await;
    }
}

async fn expire_accepted(inner: Arc<DirectSendInner>, offer_id: [u8; 16], mut wait: Duration) {
    enum Step {
        Wait(Duration),
        Expired,
        Gone,
    }
    loop {
        tokio::time::sleep(wait).await;
        let now = Instant::now();
        let step = {
            let mut state = inner.lock_state();
            let Some(entry) = state.accepted_incoming.get(&offer_id) else {
                return;
            };
            let expires_at = entry.expires_at;
            if inner.bulk.has_direct_streams_for_offer(offer_id) {
                let ttl = inner.accepted_ttl;
                if let Some(entry) = state.accepted_incoming.get_mut(&offer_id) {
                    entry.expires_at = now + ttl;
                }
                Step::Wait(ttl)
            } else if now < expires_at {
                Step::Wait(expires_at.saturating_duration_since(now))
            } else if state.accepted_incoming.remove(&offer_id).is_some() {
                Step::Expired
            } else {
                Step::Gone
            }
        };
        match step {
            Step::Wait(delay) => wait = delay,
            Step::Expired => {
                inner.emit_receive(DirectFileReceiveEvent::Revoke { offer_id });
                let _ = inner.bulk.abort_direct_offer(offer_id, CLOSE_POLICY_DENIED);
                return;
            }
            Step::Gone => return,
        }
    }
}

async fn expire_outgoing(inner: Arc<DirectSendInner>, offer_id: [u8; 16], mut wait: Duration) {
    enum Step {
        Wait(Duration),
        Removed(OutgoingOffer),
        Gone,
    }
    loop {
        tokio::time::sleep(wait).await;
        let now = Instant::now();
        let step = {
            let mut state = inner.lock_state();
            let Some(entry) = state.outgoing.get(&offer_id) else {
                return;
            };
            let expires_at = entry.expires_at;
            if inner.bulk.has_direct_streams_for_offer(offer_id) {
                let ttl = inner.accepted_ttl;
                if let Some(entry) = state.outgoing.get_mut(&offer_id) {
                    entry.expires_at = now + ttl;
                }
                Step::Wait(ttl)
            } else if now < expires_at {
                Step::Wait(expires_at.saturating_duration_since(now))
            } else if let Some(entry) = state.outgoing.remove(&offer_id) {
                Step::Removed(entry)
            } else {
                Step::Gone
            }
        };
        match step {
            Step::Wait(delay) => wait = delay,
            Step::Gone => return,
            Step::Removed(entry) => {
                if !entry.accepted {
                    let _ = deliver_sender_event(
                        &entry.events,
                        DirectFileEvent::Decision {
                            offer_id,
                            accepted: false,
                            reason: Some(TIMEOUT_REASON.to_owned()),
                        },
                    );
                }
                let aborted = inner.bulk.abort_direct_offer(offer_id, CLOSE_POLICY_DENIED);
                for (transfer_id, _, _) in aborted {
                    let _ = deliver_sender_event(
                        &entry.events,
                        DirectFileEvent::TransferCancelled { transfer_id },
                    );
                }
                return;
            }
        }
    }
}

/// Hard safety gate for explicit direct sends, independent of clipboard mode.
pub(crate) fn gate_allowed(runtime: &Runtime) -> bool {
    crate::clipboard_runtime::clipboard_allowed(runtime)
}

pub(crate) async fn enforce_gate(runtime: &Runtime) {
    runtime
        .clipboard
        .direct
        .enforce_gate(gate_allowed(runtime))
        .await;
}

fn peer_name(runtime: &Runtime, peer: PeerId) -> String {
    let active = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .map(ToOwned::to_owned);
    if let Some(active) = active
        && let Ok(store) = runtime.network.peer_store.lock()
        && let Some(record) = store.get_in(&active, peer)
    {
        return record.name.clone();
    }
    hex(&peer.0)
}

pub(crate) async fn on_offer(runtime: &Runtime, peer: PeerId, offer: DirectFileOffer) {
    if !offer.validate_from(peer) {
        tracing::debug!(peer = %hex(&peer.0), "dropping invalid direct file offer");
        return;
    }
    let allowed = gate_allowed(runtime);
    let conflict = runtime.clipboard.offer_id_in_use(&offer.offer_id);
    let name = peer_name(runtime, peer);
    runtime
        .clipboard
        .direct
        .handle_offer(peer, offer, name, allowed, conflict)
        .await;
}

pub(crate) async fn on_decision(runtime: &Runtime, peer: PeerId, decision: DirectFileDecision) {
    runtime
        .clipboard
        .direct
        .handle_decision(peer, decision)
        .await;
}

pub(crate) async fn on_subscribe(
    runtime: &Runtime,
    target_peer: String,
    offer_id: [u8; 16],
    file_summary: FileOfferSummary,
    events: mpsc::Sender<DirectFileEvent>,
    reply: oneshot::Sender<Reply>,
) {
    let Some(target) = parse_target(&target_peer) else {
        let _ = reply.send(Reply::error("invalid target peer id"));
        return;
    };
    if let Err(err) = subscribe_reply(runtime, target, offer_id, &file_summary, &events).await {
        let _ = reply.send(Reply::error(err));
        return;
    }
    let response = match runtime
        .clipboard
        .direct
        .start_sender(target, offer_id, file_summary, events)
        .await
    {
        Ok(()) => {
            Reply::ok("direct file offer subscribed", None).with_param("offer_id", hex(&offer_id))
        }
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

fn parse_target(target: &str) -> Option<PeerId> {
    limina_proto::parse_peer_id_hex(target)
}

async fn subscribe_reply(
    runtime: &Runtime,
    target: PeerId,
    offer_id: [u8; 16],
    file_summary: &FileOfferSummary,
    events: &mpsc::Sender<DirectFileEvent>,
) -> Result<(), &'static str> {
    if target == runtime.clipboard.direct.local() {
        return Err("cannot send a direct file offer to this device");
    }
    if offer_id == [0u8; 16] || !file_summary.validate() {
        return Err("invalid direct file offer");
    }
    let active = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .is_some();
    if !active || runtime.network.network_presence != NetworkPresence::Active {
        return Err("no active network");
    }
    if !runtime.network.connected.contains(&target) {
        return Err("target peer is not connected");
    }
    if !gate_allowed(runtime) {
        return Err(GATE_CLOSED_REASON);
    }
    if events.is_closed() {
        return Err("direct file sender subscription is closed");
    }
    if runtime.clipboard.offer_id_in_use(&offer_id) {
        return Err("direct file offer conflicts with an active clipboard offer");
    }
    let mesh = runtime
        .clipboard
        .direct
        .mesh_handle()
        .ok_or("mesh is unavailable")?;
    if !mesh
        .peer_supports_capability(target, lw::CAP_DIRECT_SEND_V1)
        .await
        || !mesh
            .peer_supports_capability(target, lw::CAP_FILES_BULK_V1)
            .await
    {
        return Err("peer does not support direct file sending");
    }
    Ok(())
}

fn receiver_max_bytes(runtime: &Runtime) -> u64 {
    let mib = runtime.settings.clipboard_max_file_mib;
    let mib = if mib == 0 {
        limina_proto::CLIPBOARD_MAX_FILE_MIB_DEFAULT
    } else {
        mib
    };
    u64::from(mib).saturating_mul(1024 * 1024)
}

pub(crate) async fn on_respond(
    runtime: &Runtime,
    offer_id: [u8; 16],
    accepted: bool,
    reason: Option<String>,
    reply: oneshot::Sender<Reply>,
) {
    let response = match runtime
        .clipboard
        .direct
        .respond_offer_with_limit(
            offer_id,
            accepted,
            reason,
            gate_allowed(runtime),
            receiver_max_bytes(runtime),
        )
        .await
    {
        Ok(()) => Reply::ok(
            if accepted {
                "direct file offer accepted"
            } else {
                "direct file offer declined"
            },
            None,
        )
        .with_param("offer_id", hex(&offer_id)),
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) async fn on_peer_disconnected(runtime: &Runtime, peer: PeerId) {
    runtime.clipboard.direct.on_peer_disconnected(peer).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::Status;

    fn summary() -> FileOfferSummary {
        FileOfferSummary {
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            preview_names: vec!["a.bin".to_owned()],
        }
    }

    fn offer(peer: PeerId, offer_id: [u8; 16]) -> DirectFileOffer {
        DirectFileOffer {
            offer_id,
            origin: peer,
            file_summary: summary(),
        }
    }

    fn coordinator(
        pending_ttl: Duration,
        accepted_ttl: Duration,
    ) -> (
        DirectSendCoordinator,
        Arc<StatusFeed>,
        Arc<BulkCoordinator>,
        broadcast::Receiver<DirectFileReceiveEvent>,
    ) {
        let local = PeerId([0x11; 16]);
        let status = Arc::new(StatusFeed::new(Status::default()));
        let bulk = Arc::new(BulkCoordinator::new(None));
        let direct = DirectSendCoordinator::new_with_timings(
            local,
            None,
            status.clone(),
            bulk.clone(),
            pending_ttl,
            accepted_ttl,
        );
        let rx = direct.subscribe_receive();
        (direct, status, bulk, rx)
    }

    #[tokio::test]
    async fn receiver_accept_grants_download_and_binds_fetch_peer() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x22; 16]);
        let other = PeerId([0x23; 16]);
        let offer_id = [0x31; 16];
        direct.enforce_gate(true).await;
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        let event = rx.try_recv().expect("offer event");
        let DirectFileReceiveEvent::Offer { offer: view } = event else {
            panic!("expected direct offer event");
        };
        assert_eq!(view.offer_id, offer_id);
        assert_eq!(view.peer_id, peer);
        assert_eq!(view.peer_name, "desk");
        assert_eq!(status.snapshot().pending_direct_offers, vec![view.clone()]);
        direct.take_sent();

        direct
            .respond_offer(offer_id, true, None, true)
            .await
            .expect("accept offer");
        assert!(matches!(
            rx.try_recv().expect("grant event"),
            DirectFileReceiveEvent::DownloadGranted { offer } if offer.offer_id == offer_id
        ));
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    MeshMessage::DirectFileDecision { decision }
                        if decision.offer_id == offer_id && decision.accepted
                )
        }));
        assert!(matches!(
            direct.fetch_auth(peer, offer_id),
            DirectFetchAuth::Accepted { max_bytes }
                if max_bytes >= summary().total_bytes
        ));
        assert!(matches!(
            direct.fetch_auth(other, offer_id),
            DirectFetchAuth::Rejected
        ));
        assert!(matches!(
            direct.respond_offer(offer_id, true, None, true).await,
            Err("unknown or expired direct file offer")
        ));
    }

    #[tokio::test]
    async fn receiver_decline_duplicate_conflict_and_table_bound() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x24; 16]);
        let other = PeerId([0x25; 16]);
        let offer_id = [0x32; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        let _ = rx.try_recv();
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        assert!(
            rx.try_recv().is_err(),
            "duplicate offer must be deduplicated"
        );
        direct.take_sent();
        direct
            .handle_offer(
                other,
                offer(other, offer_id),
                "other".to_owned(),
                true,
                false,
            )
            .await;
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(direct.take_sent().iter().any(|(target, message)| {
            *target == other
                && matches!(
                    message,
                    MeshMessage::DirectFileDecision { decision } if !decision.accepted
                )
        }));
        assert_eq!(status.snapshot().pending_direct_offers.len(), 1);

        direct
            .respond_offer(offer_id, false, Some("declined".to_owned()), true)
            .await
            .expect("decline");
        assert!(matches!(
            rx.try_recv().expect("revoke event"),
            DirectFileReceiveEvent::Revoke { offer_id: got } if got == offer_id
        ));
        assert!(status.snapshot().pending_direct_offers.is_empty());

        for index in 0..PENDING_DIRECT_OFFER_LIMIT {
            let mut id = [0u8; 16];
            id[0] = u8::try_from(index + 1).unwrap_or(0xff);
            direct
                .handle_offer(peer, offer(peer, id), "desk".to_owned(), true, false)
                .await;
            let _ = rx.try_recv();
        }
        assert_eq!(
            status.snapshot().pending_direct_offers.len(),
            PENDING_DIRECT_OFFER_LIMIT
        );
        direct.take_sent();
        direct
            .handle_offer(
                peer,
                offer(peer, [0x7f; 16]),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        assert!(rx.try_recv().is_err());
        assert!(direct.take_sent().iter().any(|(_, message)| matches!(
            message,
            MeshMessage::DirectFileDecision { decision }
                if !decision.accepted
                    && decision.reason.as_deref() == Some(TOO_MANY_PENDING_REASON)
        )));
    }

    #[tokio::test]
    async fn gate_closed_drops_offer_silently_and_blocks_accept_and_stream() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x26; 16]);
        let offer_id = [0x33; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), false, false)
            .await;
        assert!(rx.try_recv().is_err());
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(
            direct.take_sent().is_empty(),
            "closed gate must not reply with a state oracle"
        );

        direct.enforce_gate(true).await;
        direct
            .handle_offer(
                peer,
                offer(peer, [0x34; 16]),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        let _ = rx.try_recv();
        assert_eq!(
            direct.respond_offer([0x34; 16], true, None, false).await,
            Err(GATE_CLOSED_REASON)
        );
        direct
            .respond_offer([0x34; 16], true, None, true)
            .await
            .expect("accept while gate open");
        assert!(matches!(
            direct.fetch_auth(peer, [0x34; 16]),
            DirectFetchAuth::Accepted { .. }
        ));
        direct.take_sent();
        direct.enforce_gate(false).await;
        assert!(!matches!(
            direct.fetch_auth(peer, [0x34; 16]),
            DirectFetchAuth::Accepted { .. }
        ));
        assert!(
            direct.take_sent().is_empty(),
            "closing the gate must not send a network decision for pending offers"
        );
    }

    #[tokio::test]
    async fn pending_offer_expiry_revokes_and_rejects() {
        let (direct, status, _bulk, mut rx) =
            coordinator(Duration::from_millis(30), Duration::from_secs(1));
        let peer = PeerId([0x27; 16]);
        let offer_id = [0x35; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        assert!(matches!(
            rx.recv().await.expect("offer"),
            DirectFileReceiveEvent::Offer { .. }
        ));
        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("expiry timeout")
            .expect("expiry event");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Revoke { offer_id: got } if got == offer_id
        ));
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    MeshMessage::DirectFileDecision { decision }
                        if !decision.accepted
                            && decision.reason.as_deref() == Some(TIMEOUT_REASON)
                )
        }));
    }

    #[tokio::test]
    async fn sender_decision_routing_ignores_wrong_peer_and_times_out() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_millis(30), Duration::from_secs(1));
        let peer = PeerId([0x28; 16]);
        let other = PeerId([0x29; 16]);
        let offer_id = [0x36; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        assert!(direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    MeshMessage::DirectFileOffer { offer }
                        if offer.offer_id == offer_id && offer.origin == PeerId([0x11; 16])
                )
        }));
        direct
            .handle_decision(
                other,
                DirectFileDecision {
                    offer_id,
                    accepted: false,
                    reason: None,
                },
            )
            .await;
        assert!(events.try_recv().is_err(), "wrong peer decision dropped");
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("timeout event timeout")
            .expect("timeout event");
        assert!(matches!(
            event,
            DirectFileEvent::Decision {
                offer_id: got,
                accepted: false,
                reason: Some(reason),
            } if got == offer_id && reason == TIMEOUT_REASON
        ));
    }

    #[tokio::test]
    async fn sender_accept_keeps_offer_and_decline_cleans_up() {
        let (direct, _status, _bulk, _rx) = coordinator(DIRECT_OFFER_TTL, Duration::from_secs(1));
        let peer = PeerId([0x2a; 16]);
        let offer_id = [0x37; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        direct.take_sent();
        direct
            .handle_decision(
                peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        assert!(matches!(
            events.try_recv().expect("accepted decision"),
            DirectFileEvent::Decision { accepted: true, .. }
        ));
        assert!(direct.is_outgoing_target(peer, offer_id));
        assert!(!direct.is_outgoing_target(PeerId([0x2b; 16]), offer_id));

        let declined_id = [0x38; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, declined_id, summary(), tx)
            .await
            .expect("start sender");
        direct
            .handle_decision(
                peer,
                DirectFileDecision {
                    offer_id: declined_id,
                    accepted: false,
                    reason: Some("no".to_owned()),
                },
            )
            .await;
        assert!(matches!(
            events.try_recv().expect("declined decision"),
            DirectFileEvent::Decision { accepted: false, reason: Some(reason), .. }
                if reason == "no"
        ));
        assert!(!direct.is_outgoing_target(peer, declined_id));
    }

    #[tokio::test]
    async fn sender_guard_and_gate_close_clear_offers_and_notify() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x2c; 16]);
        let offer_id = [0x39; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        let guard = direct.sender_guard(offer_id);
        drop(guard);
        assert!(!direct.is_outgoing_target(peer, offer_id));
        direct
            .handle_decision(
                peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        assert!(events.try_recv().is_err());

        let offered_id = [0x3a; 16];
        let incoming_id = [0x3d; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offered_id, summary(), tx)
            .await
            .expect("start sender");
        direct
            .handle_offer(
                peer,
                offer(peer, incoming_id),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        let _ = rx.try_recv();
        direct.enforce_gate(true).await;
        direct.take_sent();
        direct.enforce_gate(false).await;
        assert!(!direct.gate_receiver().borrow().open);
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(DirectFileReceiveEvent::Revoke { offer_id }) if offer_id == incoming_id
        ));
        let event = events.try_recv().expect("gate close sender event");
        assert!(matches!(
            event,
            DirectFileEvent::Decision {
                offer_id,
                accepted: false,
                reason: Some(reason),
            } if offer_id == offered_id && reason == GATE_CLOSED_REASON
        ));
        assert!(
            direct.take_sent().is_empty(),
            "gate close must silently revoke pending incoming offers"
        );
    }

    #[tokio::test]
    async fn peer_disconnect_clears_both_sides() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x2d; 16]);
        let offered_id = [0x3b; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offered_id, summary(), tx)
            .await
            .expect("start sender");
        direct
            .handle_offer(
                peer,
                offer(peer, [0x3c; 16]),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        let _ = rx.try_recv();
        direct.on_peer_disconnected(peer).await;
        assert!(!direct.is_outgoing_target(peer, offered_id));
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(DirectFileReceiveEvent::Revoke { offer_id }) if offer_id == [0x3c; 16]
        ));
        assert!(matches!(
            events.try_recv().expect("disconnect decision"),
            DirectFileEvent::Decision {
                offer_id,
                accepted: false,
                reason: Some(reason),
            } if offer_id == offered_id && reason == PEER_DISCONNECTED_REASON
        ));
    }

    #[tokio::test]
    async fn receiver_rejects_oversized_offer_without_accepting() {
        let (direct, status, _bulk, mut rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x2e; 16]);
        let offer_id = [0x3e; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        let _ = rx.try_recv();
        direct.take_sent();
        let err = direct
            .respond_offer_with_limit(offer_id, true, None, true, 4)
            .await
            .expect_err("oversized offer must be rejected");
        assert!(err.contains("maximum"));
        assert!(matches!(
            rx.try_recv(),
            Ok(DirectFileReceiveEvent::Revoke { offer_id: got }) if got == offer_id
        ));
        assert!(status.snapshot().pending_direct_offers.is_empty());
        assert!(direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    MeshMessage::DirectFileDecision { decision }
                        if decision.offer_id == offer_id
                            && !decision.accepted
                            && decision.reason.as_deref() == Some(MAX_SIZE_REASON)
                )
        }));
        assert!(!matches!(
            direct.fetch_auth(peer, offer_id),
            DirectFetchAuth::Accepted { .. }
        ));
    }

    #[tokio::test]
    async fn expired_accepted_fetch_never_falls_back_to_unknown() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_secs(1), Duration::from_millis(30));
        let peer = PeerId([0x2f; 16]);
        let offer_id = [0x3f; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        direct
            .respond_offer(offer_id, true, None, true)
            .await
            .expect("accept");
        let meta = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        }
        .encode_meta()
        .expect("meta");
        tokio::time::sleep(Duration::from_millis(120)).await;
        match direct
            .open_bulk(
                [0x91; 16],
                BulkStreamRole::FetchFromPeer {
                    peer_id: peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta,
                },
                1024,
            )
            .await
        {
            Err(err) => assert_eq!(err, "direct file offer expired"),
            Ok(_) => panic!("expired accepted direct offer must not fall back"),
        }
        let unknown_id = [0xa2; 16];
        let unknown_meta = lw::BulkFetchHeader {
            offer_id: unknown_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        }
        .encode_meta()
        .expect("unknown meta");
        assert!(matches!(
            direct
                .open_bulk(
                    [0x92; 16],
                    BulkStreamRole::FetchFromPeer {
                        peer_id: peer,
                        offer_id: unknown_id,
                        lane: 4,
                        meta_cbor: unknown_meta,
                    },
                    1024,
                )
                .await,
            Ok(None)
        ));
    }

    #[tokio::test]
    async fn accepted_idle_offer_expires_and_revokes() {
        let (direct, _status, _bulk, mut rx) =
            coordinator(Duration::from_secs(1), Duration::from_millis(40));
        let peer = PeerId([0x30; 16]);
        let offer_id = [0x40; 16];
        direct
            .handle_offer(peer, offer(peer, offer_id), "desk".to_owned(), true, false)
            .await;
        let _ = rx.try_recv();
        direct
            .respond_offer(offer_id, true, None, true)
            .await
            .expect("accept");
        assert!(matches!(
            rx.try_recv(),
            Ok(DirectFileReceiveEvent::DownloadGranted { offer }) if offer.offer_id == offer_id
        ));
        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("expiry timeout")
            .expect("expiry event");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Revoke { offer_id: got } if got == offer_id
        ));
        assert!(!matches!(
            direct.fetch_auth(peer, offer_id),
            DirectFetchAuth::Accepted { .. }
        ));
    }

    #[tokio::test]
    async fn receive_subscribe_replays_pending_and_accepted_grants() {
        let (direct, _status, _bulk, _rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x31; 16]);
        let pending_id = [0x41; 16];
        let accepted_id = [0x42; 16];
        direct
            .handle_offer(
                peer,
                offer(peer, pending_id),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        direct
            .handle_offer(
                peer,
                offer(peer, accepted_id),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        direct
            .respond_offer(accepted_id, true, None, true)
            .await
            .expect("accept");
        let (_live, replay) = direct.subscribe_receive_with_replay();
        assert_eq!(replay.len(), 2);
        assert!(replay.iter().any(|event| matches!(
            event,
            DirectFileReceiveEvent::Offer { offer } if offer.offer_id == pending_id
        )));
        assert!(replay.iter().any(|event| matches!(
            event,
            DirectFileReceiveEvent::DownloadGranted { offer } if offer.offer_id == accepted_id
        )));
    }

    #[tokio::test]
    async fn offer_id_in_use_covers_outgoing_pending_and_accepted() {
        let (direct, _status, _bulk, _rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let peer = PeerId([0x32; 16]);
        let outgoing_id = [0x43; 16];
        let pending_id = [0x44; 16];
        let accepted_id = [0x45; 16];
        assert!(!direct.offer_id_in_use(&outgoing_id));
        let (tx, _events) = mpsc::channel(4);
        direct
            .start_sender(peer, outgoing_id, summary(), tx)
            .await
            .expect("sender");
        assert!(direct.offer_id_in_use(&outgoing_id));
        assert!(direct.is_known_offer_id(&outgoing_id));
        direct
            .handle_offer(
                peer,
                offer(peer, pending_id),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        assert!(direct.offer_id_in_use(&pending_id));
        direct
            .handle_offer(
                peer,
                offer(peer, accepted_id),
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        direct
            .respond_offer(accepted_id, true, None, true)
            .await
            .expect("accept");
        assert!(direct.offer_id_in_use(&accepted_id));
        assert!(!direct.is_known_offer_id(&[0x46; 16]));
    }

    #[tokio::test]
    async fn duplicate_accepted_decision_is_ignored_without_ttl_refresh() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_secs(5), Duration::from_millis(800));
        let peer = PeerId([0x33; 16]);
        let offer_id = [0x47; 16];
        let (tx, mut events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        let accepted = DirectFileDecision {
            offer_id,
            accepted: true,
            reason: None,
        };
        direct.handle_decision(peer, accepted.clone()).await;
        assert!(matches!(
            events.try_recv().expect("first accepted decision"),
            DirectFileEvent::Decision { offer_id: got, accepted: true, .. } if got == offer_id
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        direct.handle_decision(peer, accepted).await;
        assert!(
            events.try_recv().is_err(),
            "duplicate accepted decision must not emit another event"
        );
        let next = tokio::time::timeout(Duration::from_millis(600), events.recv())
            .await
            .expect("original accepted ttl must still expire");
        assert!(
            next.is_none(),
            "duplicate accepted decision must not refresh expiry or emit another event"
        );
        assert!(!direct.is_outgoing_target(peer, offer_id));
    }

    #[test]
    fn known_offer_ids_evict_in_fifo_order_not_lexicographic() {
        let (direct, _status, _bulk, _rx) = coordinator(DIRECT_OFFER_TTL, DIRECT_ACCEPTED_TTL);
        let target = [0xff; 16];
        {
            let mut state = direct.inner.lock_state();
            remember_offer_id(&mut state, target);
            for index in 0..KNOWN_DIRECT_OFFER_LIMIT {
                let mut id = [0x01; 16];
                id[1] = u8::try_from(index / 256).unwrap_or(0xff);
                id[2] = u8::try_from(index % 256).unwrap_or(0xff);
                remember_offer_id(&mut state, id);
            }
        }
        assert!(
            !direct.is_known_offer_id(&target),
            "oldest insertion must be evicted first"
        );
        assert!(
            direct.is_known_offer_id(&[0x01; 16]),
            "lexicographically smallest newer id must survive"
        );
    }

    #[tokio::test]
    async fn sender_fetch_waits_for_accepted_decision() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_secs(5), Duration::from_secs(5));
        let peer = PeerId([0x34; 16]);
        let offer_id = [0x48; 16];
        let (tx, _events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        let fetch_direct = direct.clone();
        let fetch =
            tokio::spawn(
                async move { fetch_direct.authorize_outgoing_fetch(peer, offer_id).await },
            );
        tokio::time::sleep(Duration::from_millis(20)).await;
        direct
            .handle_decision(
                peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        let result = tokio::time::timeout(Duration::from_secs(1), fetch)
            .await
            .expect("fetch wait must be bounded")
            .expect("fetch task");
        assert!(
            result.is_ok(),
            "fetch must accept after the decision arrives"
        );
    }

    #[tokio::test]
    async fn sender_fetch_rejects_after_bounded_decision_wait_timeout() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_secs(5), Duration::from_secs(5));
        let peer = PeerId([0x35; 16]);
        let offer_id = [0x49; 16];
        let (tx, _events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        let started = Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            direct.authorize_outgoing_fetch(peer, offer_id),
        )
        .await
        .expect("fetch wait must never hang")
        .expect_err("unaccepted outgoing offer must reject");
        assert!(matches!(
            err,
            (
                RejectKind::PolicyDenied,
                "direct file offer was not accepted"
            )
        ));
        assert!(
            started.elapsed()
                >= DIRECT_FETCH_ACCEPT_WAIT.saturating_sub(Duration::from_millis(100)),
            "rejection must wait for the bounded decision window"
        );
        direct.on_peer_disconnected(peer).await;
        assert!(!direct.is_outgoing_target(peer, offer_id));
    }

    #[tokio::test]
    async fn sender_fetch_wait_cancels_when_offer_disappears() {
        let (direct, _status, _bulk, _rx) =
            coordinator(Duration::from_secs(5), Duration::from_secs(5));
        let peer = PeerId([0x36; 16]);
        let offer_id = [0x4a; 16];
        let (tx, _events) = mpsc::channel(8);
        direct
            .start_sender(peer, offer_id, summary(), tx)
            .await
            .expect("start sender");
        let fetch_direct = direct.clone();
        let fetch =
            tokio::spawn(
                async move { fetch_direct.authorize_outgoing_fetch(peer, offer_id).await },
            );
        tokio::time::sleep(Duration::from_millis(20)).await;
        direct.unregister_sender(offer_id);
        let err = tokio::time::timeout(Duration::from_millis(200), fetch)
            .await
            .expect("cancellation must not hang")
            .expect("fetch task")
            .expect_err("unregistered offer must reject");
        assert!(matches!(
            err,
            (RejectKind::OfferExpired, "direct file offer expired")
        ));
    }
}
