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

//! Bulk Lane 3/4 rendezvous and self-delimited IPC/QUIC relay.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_ipc::{BulkStreamRole, ControlReadHalf, ControlWriteHalf, Reply};
use limina_mesh::{
    BulkStream, CLOSE_GATE_CLOSED, CLOSE_POLICY_DENIED, CLOSE_PROTOCOL_VIOLATION,
    CLOSE_QUOTA_OR_SPACE, CLOSE_USER_CANCELLED, MeshHandle,
};
use limina_proto::PeerId;
use limina_proto::wire as lw;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};

pub(crate) const BULK_RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const BULK_IO_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

type PromoteResult =
    Result<(PendingServe, watch::Receiver<Option<u32>>), (&'static str, Option<Box<PendingServe>>)>;
pub(crate) const BULK_RENDEZVOUS_LIMIT: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClipboardGateState {
    pub(crate) epoch: u64,
    pub(crate) open: bool,
}

impl ClipboardGateState {
    pub(crate) const fn closed() -> Self {
        Self {
            epoch: 0,
            open: false,
        }
    }

    #[cfg(test)]
    pub(crate) const fn opened() -> Self {
        Self {
            epoch: 0,
            open: true,
        }
    }

    pub(crate) fn close(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.open = false;
    }

    pub(crate) fn open(&mut self) {
        self.open = true;
    }
}

pub(crate) async fn wait_gate_closed(
    gate: &mut watch::Receiver<ClipboardGateState>,
    gate_epoch: u64,
) {
    loop {
        let state = *gate.borrow();
        if !state.open || state.epoch != gate_epoch {
            return;
        }
        if gate.changed().await.is_err() {
            return;
        }
    }
}

async fn wait_cancel(cancel: &mut watch::Receiver<Option<u32>>) -> u32 {
    loop {
        if let Some(code) = *cancel.borrow() {
            return code;
        }
        if cancel.changed().await.is_err() {
            return CLOSE_USER_CANCELLED;
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BulkServeNotice {
    pub(crate) transfer_id: [u8; 16],
    pub(crate) peer_id: PeerId,
    pub(crate) offer_id: [u8; 16],
    pub(crate) lane: u8,
    pub(crate) meta_cbor: Vec<u8>,
    pub(crate) lz4_allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BulkRoute {
    Clipboard,
    Direct,
}

struct PendingServe {
    route: BulkRoute,
    peer_id: PeerId,
    offer_id: [u8; 16],
    lane: u8,
    meta: Vec<u8>,
    stream: BulkStream,
    lz4_allowed: bool,
    expires_at: Instant,
}

struct ActiveBulk {
    route: BulkRoute,
    cancel: watch::Sender<Option<u32>>,
    peer_id: PeerId,
    offer_id: [u8; 16],
}

type ActiveAbortTarget = ([u8; 16], [u8; 16], PeerId, watch::Sender<Option<u32>>);

struct PendingRouteRegistration {
    route: BulkRoute,
    peer_id: PeerId,
    offer_id: [u8; 16],
    lane: u8,
    meta: Vec<u8>,
    stream: BulkStream,
    gate: watch::Receiver<ClipboardGateState>,
    broadcast: bool,
}

pub(crate) enum BulkUpgradeDirection {
    ServeOffer { lane: u8, meta: Vec<u8> },
    FetchFromPeer { lane: u8, meta: Vec<u8> },
}

pub(crate) struct BulkUpgrade {
    pub(crate) reply: Reply,
    pub(crate) transfer_id: [u8; 16],
    pub(crate) offer_id: [u8; 16],
    pub(crate) max_bytes: u64,
    pub(crate) direction: BulkUpgradeDirection,
    pub(crate) stream: BulkStream,
    pub(crate) cancel: watch::Receiver<Option<u32>>,
    pub(crate) gate_epoch: u64,
    pub(crate) lz4_allowed: bool,
    pub(crate) route: BulkRoute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectBulkEvent {
    Opened {
        offer_id: [u8; 16],
    },
    Finished {
        offer_id: [u8; 16],
        transfer_id: [u8; 16],
        served: bool,
        ok: bool,
    },
}

type DirectBulkHook = Arc<dyn Fn(DirectBulkEvent) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub(crate) enum RejectKind {
    PolicyDenied,
    GateClosed,
    NoSubscriber,
    QuotaExceeded,
    OfferExpired,
}

pub(crate) struct BulkCoordinator {
    mesh: Option<MeshHandle>,
    pending: Mutex<HashMap<[u8; 16], PendingServe>>,
    active: Mutex<HashMap<[u8; 16], ActiveBulk>>,
    serve_tx: broadcast::Sender<BulkServeNotice>,
    direct_hooks: Mutex<Vec<DirectBulkHook>>,
}

impl BulkCoordinator {
    pub(crate) fn new(mesh: Option<MeshHandle>) -> Self {
        let (serve_tx, _) = broadcast::channel(64);
        Self {
            mesh,
            pending: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            serve_tx,
            direct_hooks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn register_direct_hook(&self, hook: DirectBulkHook) {
        self.direct_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(hook);
    }

    pub(crate) fn notify_direct_event(&self, event: DirectBulkEvent) {
        let hooks = self
            .direct_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for hook in hooks {
            hook(event);
        }
    }

    pub(crate) fn notify_direct_finished(
        &self,
        offer_id: [u8; 16],
        transfer_id: [u8; 16],
        served: bool,
        ok: bool,
    ) {
        self.notify_direct_event(DirectBulkEvent::Finished {
            offer_id,
            transfer_id,
            served,
            ok,
        });
    }

    pub(crate) fn has_direct_streams_for_offer(&self, offer_id: [u8; 16]) -> bool {
        let active = self.lock_active();
        if active
            .values()
            .any(|entry| entry.route == BulkRoute::Direct && entry.offer_id == offer_id)
        {
            return true;
        }
        let pending = self.lock_pending();
        pending
            .values()
            .any(|entry| entry.route == BulkRoute::Direct && entry.offer_id == offer_id)
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<BulkServeNotice> {
        self.serve_tx.subscribe()
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        self.serve_tx.receiver_count() > 0
    }

    #[cfg(test)]
    pub(crate) fn publish_test_notice(&self, notice: BulkServeNotice) {
        let _ = self.serve_tx.send(notice);
    }

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 16], PendingServe>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 16], ActiveBulk>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn spawn_abort(stream: BulkStream, code: u32) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                stream.abort(code).await;
            });
        }
    }

    fn clean_expired(&self) -> Vec<PendingServe> {
        let now = Instant::now();
        let mut guard = self.lock_pending();
        let expired: Vec<[u8; 16]> = guard
            .iter()
            .filter(|(_, pending)| pending.expires_at <= now)
            .map(|(id, _)| *id)
            .collect();
        expired
            .into_iter()
            .filter_map(|id| guard.remove(&id))
            .collect()
    }

    fn register_pending_route(
        self: &Arc<Self>,
        registration: PendingRouteRegistration,
    ) -> Result<BulkServeNotice, (RejectKind, &'static str)> {
        let PendingRouteRegistration {
            route,
            peer_id,
            offer_id,
            lane,
            meta,
            stream,
            gate,
            broadcast,
        } = registration;
        let gate_closed = match route {
            BulkRoute::Clipboard => "clipboard gate is closed",
            BulkRoute::Direct => "direct file gate is closed",
        };
        let lz4_allowed = stream.capabilities() & lw::CAP_LZ4_CHUNK != 0;
        if !gate.borrow().open {
            return Err((RejectKind::GateClosed, gate_closed));
        }
        for expired in self.clean_expired() {
            Self::spawn_abort(expired.stream, CLOSE_POLICY_DENIED);
        }
        let mut transfer_id = [0u8; 16];
        {
            let active = self.lock_active();
            let mut pending = self.lock_pending();
            if pending.len() >= BULK_RENDEZVOUS_LIMIT {
                return Err((RejectKind::QuotaExceeded, "bulk rendezvous table full"));
            }
            let mut unique = false;
            for _ in 0..8 {
                if getrandom::getrandom(&mut transfer_id).is_err() {
                    return Err((RejectKind::PolicyDenied, "bulk random source unavailable"));
                }
                if !pending.contains_key(&transfer_id) && !active.contains_key(&transfer_id) {
                    unique = true;
                    break;
                }
            }
            if !unique {
                return Err((RejectKind::PolicyDenied, "bulk transfer id unavailable"));
            }
            pending.insert(
                transfer_id,
                PendingServe {
                    route,
                    peer_id,
                    offer_id,
                    lane,
                    meta: meta.clone(),
                    stream,
                    lz4_allowed,
                    expires_at: Instant::now() + BULK_RENDEZVOUS_TIMEOUT,
                },
            );
            if !gate.borrow().open {
                pending.remove(&transfer_id);
                return Err((RejectKind::GateClosed, gate_closed));
            }
        }
        let notice = BulkServeNotice {
            transfer_id,
            peer_id,
            offer_id,
            lane,
            meta_cbor: meta,
            lz4_allowed,
        };
        if broadcast && self.serve_tx.send(notice.clone()).is_err() {
            self.lock_pending().remove(&transfer_id);
            return Err((RejectKind::NoSubscriber, "no local clipboard subscriber"));
        }
        let bulk = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(BULK_RENDEZVOUS_TIMEOUT).await;
            bulk.expire_pending(transfer_id).await;
        });
        Ok(notice)
    }

    fn register_pending(
        self: &Arc<Self>,
        peer_id: PeerId,
        offer_id: [u8; 16],
        lane: u8,
        meta: Vec<u8>,
        stream: BulkStream,
        gate: &watch::Receiver<ClipboardGateState>,
    ) -> Result<[u8; 16], (RejectKind, &'static str)> {
        self.register_pending_route(PendingRouteRegistration {
            route: BulkRoute::Clipboard,
            peer_id,
            offer_id,
            lane,
            meta,
            stream,
            gate: gate.clone(),
            broadcast: true,
        })
        .map(|notice| notice.transfer_id)
    }

    pub(crate) fn register_pending_direct(
        self: &Arc<Self>,
        peer_id: PeerId,
        offer_id: [u8; 16],
        lane: u8,
        meta: Vec<u8>,
        stream: BulkStream,
        gate: &watch::Receiver<ClipboardGateState>,
    ) -> Result<BulkServeNotice, (RejectKind, &'static str)> {
        let result = self.register_pending_route(PendingRouteRegistration {
            route: BulkRoute::Direct,
            peer_id,
            offer_id,
            lane,
            meta,
            stream,
            gate: gate.clone(),
            broadcast: false,
        });
        if result.is_ok() {
            self.notify_direct_event(DirectBulkEvent::Opened { offer_id });
        }
        result
    }

    async fn expire_pending(&self, transfer_id: [u8; 16]) {
        let pending = self.lock_pending().remove(&transfer_id);
        let Some(pending) = pending else {
            return;
        };
        reject_incoming(
            pending.stream,
            pending.lane,
            &pending.meta,
            RejectKind::PolicyDenied,
            "bulk rendezvous timed out",
        )
        .await;
    }

    fn promote_serve(
        &self,
        route: BulkRoute,
        transfer_id: [u8; 16],
        offer_id: [u8; 16],
    ) -> PromoteResult {
        let mut active = self.lock_active();
        let mut pending = self.lock_pending();
        let Some(existing) = pending.get(&transfer_id) else {
            return Err(("unknown bulk transfer", None));
        };
        if existing.route != route {
            return Err(("bulk offer route mismatch", None));
        }
        if existing.offer_id != offer_id {
            return Err(("bulk offer mismatch", None));
        }
        if active.contains_key(&transfer_id) {
            return Err(("bulk transfer already exists", None));
        }
        if Instant::now() > existing.expires_at {
            let expired = pending.remove(&transfer_id).map(Box::new);
            return Err(("bulk rendezvous expired", expired));
        }
        let Some(pending_entry) = pending.remove(&transfer_id) else {
            return Err(("unknown bulk transfer", None));
        };
        let (cancel_tx, cancel_rx) = watch::channel(None);
        active.insert(
            transfer_id,
            ActiveBulk {
                route: pending_entry.route,
                cancel: cancel_tx,
                peer_id: pending_entry.peer_id,
                offer_id: pending_entry.offer_id,
            },
        );
        Ok((pending_entry, cancel_rx))
    }

    fn insert_active(
        &self,
        route: BulkRoute,
        transfer_id: [u8; 16],
        peer_id: PeerId,
        offer_id: [u8; 16],
    ) -> Result<watch::Receiver<Option<u32>>, &'static str> {
        let mut active = self.lock_active();
        if active.contains_key(&transfer_id) || self.lock_pending().contains_key(&transfer_id) {
            return Err("bulk transfer already exists");
        }
        let (cancel_tx, cancel_rx) = watch::channel(None);
        active.insert(
            transfer_id,
            ActiveBulk {
                route,
                cancel: cancel_tx,
                peer_id,
                offer_id,
            },
        );
        Ok(cancel_rx)
    }

    pub(crate) fn remove_active(&self, transfer_id: [u8; 16]) {
        self.lock_active().remove(&transfer_id);
    }

    pub(crate) async fn prepare_open(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
        gate: watch::Receiver<ClipboardGateState>,
    ) -> Result<BulkUpgrade, &'static str> {
        self.prepare_open_route(BulkRoute::Clipboard, transfer_id, role, max_bytes, gate)
            .await
    }

    pub(crate) async fn prepare_open_direct(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
        gate: watch::Receiver<ClipboardGateState>,
    ) -> Result<BulkUpgrade, &'static str> {
        self.prepare_open_route(BulkRoute::Direct, transfer_id, role, max_bytes, gate)
            .await
    }

    async fn prepare_open_route(
        &self,
        route: BulkRoute,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
        gate: watch::Receiver<ClipboardGateState>,
    ) -> Result<BulkUpgrade, &'static str> {
        let gate_closed = match route {
            BulkRoute::Clipboard => "clipboard gate is closed",
            BulkRoute::Direct => "direct file gate is closed",
        };
        let gate_state = *gate.borrow();
        if !gate_state.open {
            return Err(gate_closed);
        }
        let gate_epoch = gate_state.epoch;
        match role {
            BulkStreamRole::ServeOffer { offer_id } => {
                let (pending, cancel) = match self.promote_serve(route, transfer_id, offer_id) {
                    Ok(value) => value,
                    Err((message, Some(expired))) => {
                        let PendingServe {
                            stream, lane, meta, ..
                        } = *expired;
                        reject_incoming(
                            stream,
                            lane,
                            &meta,
                            RejectKind::PolicyDenied,
                            "bulk rendezvous timed out",
                        )
                        .await;
                        return Err(message);
                    }
                    Err((message, None)) => return Err(message),
                };
                if route == BulkRoute::Direct {
                    self.notify_direct_event(DirectBulkEvent::Opened { offer_id });
                }
                Ok(BulkUpgrade {
                    reply: Reply::ok("bulk stream ready", None),
                    transfer_id,
                    offer_id,
                    max_bytes,
                    direction: BulkUpgradeDirection::ServeOffer {
                        lane: pending.lane,
                        meta: pending.meta,
                    },
                    stream: pending.stream,
                    cancel,
                    gate_epoch,
                    lz4_allowed: pending.lz4_allowed,
                    route,
                })
            }
            BulkStreamRole::FetchFromPeer {
                peer_id,
                offer_id,
                lane,
                meta_cbor,
            } => {
                if route == BulkRoute::Direct && lane != 4 {
                    return Err("direct file streams use lane 4");
                }
                if meta_cbor.len() > lw::MAX_STREAM_META_LEN {
                    return Err("bulk metadata too large");
                }
                let header_offer = match lane {
                    3 => lw::ClipboardFetchHeader::decode_meta(&meta_cbor)
                        .ok()
                        .map(|header| header.offer_id),
                    4 => lw::BulkFetchHeader::decode_meta(&meta_cbor)
                        .ok()
                        .map(|header| header.offer_id),
                    _ => None,
                };
                if header_offer != Some(offer_id) {
                    return Err("invalid bulk metadata");
                }
                let mut cancel = self.insert_active(route, transfer_id, peer_id, offer_id)?;
                if route == BulkRoute::Direct {
                    self.notify_direct_event(DirectBulkEvent::Opened { offer_id });
                }
                let Some(mesh) = self.mesh.as_ref() else {
                    self.remove_active(transfer_id);
                    return Err("mesh is unavailable");
                };
                let mut gate_watch = gate.clone();
                let opened = tokio::select! {
                    result = tokio::time::timeout(
                        BULK_RENDEZVOUS_TIMEOUT,
                        mesh.open_bulk_stream(peer_id, lane, meta_cbor.clone()),
                    ) => match result {
                        Ok(result) => result,
                        Err(_) => {
                            self.remove_active(transfer_id);
                            return Err("bulk stream open timed out");
                        }
                    },
                    _ = wait_cancel(&mut cancel) => {
                        self.remove_active(transfer_id);
                        return Err("bulk transfer cancelled");
                    }
                    _ = wait_gate_closed(&mut gate_watch, gate_epoch) => {
                        self.remove_active(transfer_id);
                        return Err(gate_closed);
                    }
                };
                let stream = match opened {
                    Ok(stream) => stream,
                    Err(err) => {
                        self.remove_active(transfer_id);
                        tracing::debug!(%err, "bulk fetch open failed");
                        return Err("bulk stream open failed");
                    }
                };
                let state = *gate.borrow();
                if !state.open || state.epoch != gate_epoch {
                    self.remove_active(transfer_id);
                    stream.abort(CLOSE_GATE_CLOSED).await;
                    return Err(gate_closed);
                }
                let pending_cancel = *cancel.borrow();
                if let Some(code) = pending_cancel {
                    self.remove_active(transfer_id);
                    stream.abort(code).await;
                    return Err("bulk transfer cancelled");
                }
                if stream.finish_send().await.is_err() {
                    self.remove_active(transfer_id);
                    stream.abort(CLOSE_USER_CANCELLED).await;
                    return Err("bulk stream request failed");
                }
                Ok(BulkUpgrade {
                    reply: Reply::ok("bulk stream ready", None),
                    transfer_id,
                    offer_id,
                    max_bytes,
                    direction: BulkUpgradeDirection::FetchFromPeer {
                        lane,
                        meta: meta_cbor,
                    },
                    lz4_allowed: stream.capabilities() & lw::CAP_LZ4_CHUNK != 0,
                    stream,
                    cancel,
                    gate_epoch,
                    route,
                })
            }
        }
    }

    pub(crate) async fn cancel_transfer(&self, transfer_id: [u8; 16], code: u32) {
        let (sender, pending) = {
            let active = self.lock_active();
            let mut pending = self.lock_pending();
            if let Some(entry) = active.get(&transfer_id) {
                (Some(entry.cancel.clone()), None)
            } else {
                (None, pending.remove(&transfer_id))
            }
        };
        if let Some(sender) = sender {
            let _ = sender.send(Some(code));
            return;
        }
        if let Some(pending) = pending {
            let detail = match pending.route {
                BulkRoute::Clipboard => "local clipboard proxy declined bulk stream",
                BulkRoute::Direct => "local direct sender declined bulk stream",
            };
            reject_incoming(
                pending.stream,
                pending.lane,
                &pending.meta,
                RejectKind::NoSubscriber,
                detail,
            )
            .await;
        }
    }

    pub(crate) fn transfer_info(
        &self,
        transfer_id: [u8; 16],
    ) -> Option<(BulkRoute, [u8; 16], PeerId)> {
        if let Some(entry) = self.lock_pending().get(&transfer_id) {
            return Some((entry.route, entry.offer_id, entry.peer_id));
        }
        let active = self.lock_active();
        active
            .get(&transfer_id)
            .map(|entry| (entry.route, entry.offer_id, entry.peer_id))
    }

    pub(crate) fn abort_all(&self, code: u32) {
        let _ = self.abort_matching_route(BulkRoute::Clipboard, None, None, code);
    }

    pub(crate) fn abort_all_direct(&self, code: u32) -> Vec<([u8; 16], [u8; 16], PeerId)> {
        self.abort_matching_route(BulkRoute::Direct, None, None, code)
    }

    pub(crate) fn abort_offer(&self, offer_id: [u8; 16], code: u32) {
        let _ = self.abort_matching_route(BulkRoute::Clipboard, Some(offer_id), None, code);
    }

    pub(crate) fn abort_peer_offer(&self, peer_id: PeerId, offer_id: [u8; 16], code: u32) {
        let _ =
            self.abort_matching_route(BulkRoute::Clipboard, Some(offer_id), Some(peer_id), code);
    }

    pub(crate) fn abort_direct_offer(
        &self,
        offer_id: [u8; 16],
        code: u32,
    ) -> Vec<([u8; 16], [u8; 16], PeerId)> {
        self.abort_matching_route(BulkRoute::Direct, Some(offer_id), None, code)
    }

    pub(crate) fn abort_direct_peer(
        &self,
        peer_id: PeerId,
        code: u32,
    ) -> Vec<([u8; 16], [u8; 16], PeerId)> {
        self.abort_matching_route(BulkRoute::Direct, None, Some(peer_id), code)
    }

    fn abort_matching_route(
        &self,
        route: BulkRoute,
        offer_id: Option<[u8; 16]>,
        peer: Option<PeerId>,
        code: u32,
    ) -> Vec<([u8; 16], [u8; 16], PeerId)> {
        let pending: Vec<([u8; 16], PendingServe)> = {
            let mut guard = self.lock_pending();
            let keys: Vec<[u8; 16]> = guard
                .iter()
                .filter(|(_, entry)| {
                    entry.route == route
                        && offer_id.is_none_or(|id| entry.offer_id == id)
                        && peer.is_none_or(|peer| entry.peer_id == peer)
                })
                .map(|(key, _)| *key)
                .collect();
            keys.into_iter()
                .filter_map(|key| guard.remove(&key).map(|entry| (key, entry)))
                .collect()
        };
        let mut affected = Vec::new();
        for (transfer_id, entry) in pending {
            affected.push((transfer_id, entry.offer_id, entry.peer_id));
            Self::spawn_abort(entry.stream, code);
        }
        let active: Vec<ActiveAbortTarget> = self
            .lock_active()
            .iter()
            .filter(|(_, entry)| {
                entry.route == route
                    && offer_id.is_none_or(|id| entry.offer_id == id)
                    && peer.is_none_or(|peer| entry.peer_id == peer)
            })
            .map(|(transfer_id, entry)| {
                (
                    *transfer_id,
                    entry.offer_id,
                    entry.peer_id,
                    entry.cancel.clone(),
                )
            })
            .collect();
        for (transfer_id, offer_id, peer_id, sender) in active {
            affected.push((transfer_id, offer_id, peer_id));
            let _ = sender.send(Some(code));
        }
        affected
    }
}

pub(crate) struct IncomingBulk {
    pub(crate) peer_id: PeerId,
    pub(crate) lane: u8,
    pub(crate) offer_id: [u8; 16],
    pub(crate) meta: Vec<u8>,
    pub(crate) stream: BulkStream,
}

pub(crate) async fn handle_incoming(
    incoming: IncomingBulk,
    clipboard_enabled: bool,
    gate: watch::Receiver<ClipboardGateState>,
    bulk: &Arc<BulkCoordinator>,
) {
    let IncomingBulk {
        peer_id,
        lane,
        offer_id,
        meta,
        stream,
    } = incoming;
    let gate_open = gate.borrow().open;
    let rejection = if !clipboard_enabled {
        Some((RejectKind::PolicyDenied, "clipboard sharing is disabled"))
    } else if !gate_open {
        Some((RejectKind::GateClosed, "clipboard gate is closed"))
    } else if !bulk.has_subscribers() {
        Some((RejectKind::NoSubscriber, "no local clipboard subscriber"))
    } else {
        None
    };
    if let Some((kind, detail)) = rejection {
        reject_incoming(stream, lane, &meta, kind, detail).await;
        return;
    }
    let passthrough = stream.clone();
    if let Err((kind, detail)) =
        bulk.register_pending(peer_id, offer_id, lane, meta.clone(), passthrough, &gate)
    {
        reject_incoming(stream, lane, &meta, kind, detail).await;
    }
}

pub(crate) async fn reject_incoming(
    stream: BulkStream,
    lane: u8,
    meta: &[u8],
    kind: RejectKind,
    detail: &str,
) {
    let bytes = match lane {
        3 => lw::ClipboardFetchHeader::decode_meta(meta)
            .ok()
            .and_then(|header| {
                let code = match kind {
                    RejectKind::GateClosed => lw::ClipboardRejectCode::GateClosed,
                    RejectKind::NoSubscriber => lw::ClipboardRejectCode::NoSubscriber,
                    RejectKind::OfferExpired => lw::ClipboardRejectCode::OfferExpired,
                    RejectKind::PolicyDenied | RejectKind::QuotaExceeded => {
                        lw::ClipboardRejectCode::PolicyDenied
                    }
                };
                lw::encode_clipboard_reply(
                    &lw::ClipboardFetchReply::Rejected {
                        code,
                        detail: detail.to_owned(),
                    },
                    &header,
                )
                .ok()
            }),
        4 => lw::BulkFetchHeader::decode_meta(meta)
            .ok()
            .and_then(|header| {
                let code = match kind {
                    RejectKind::GateClosed => lw::BulkRejectCode::GateClosed,
                    RejectKind::NoSubscriber => lw::BulkRejectCode::NoSubscriber,
                    RejectKind::OfferExpired => lw::BulkRejectCode::OfferExpired,
                    RejectKind::PolicyDenied => lw::BulkRejectCode::PolicyDenied,
                    RejectKind::QuotaExceeded => lw::BulkRejectCode::QuotaExceeded,
                };
                lw::encode_bulk_reply(
                    &lw::BulkFetchReply::Rejected {
                        code,
                        detail: detail.to_owned(),
                    },
                    &header,
                )
                .ok()
            }),
        _ => None,
    };
    if let Some(bytes) = bytes {
        let _ = stream.write_all(&bytes).await;
        let _ = stream.finish_send().await;
    }
    let close_code = match kind {
        RejectKind::GateClosed => CLOSE_GATE_CLOSED,
        RejectKind::QuotaExceeded => CLOSE_QUOTA_OR_SPACE,
        RejectKind::PolicyDenied | RejectKind::NoSubscriber | RejectKind::OfferExpired => {
            CLOSE_POLICY_DENIED
        }
    };
    stream.stop_recv(close_code).await;
}

trait BulkSource {
    async fn read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, u32>;
}

trait BulkSink {
    async fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), u32>;
    async fn finish(&mut self) -> Result<(), u32>;
}

struct IpcSource {
    read: ControlReadHalf,
}

impl BulkSource for IpcSource {
    async fn read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, u32> {
        match self.read.read(buf).await {
            Ok(0) | Err(_) => Err(CLOSE_USER_CANCELLED),
            Ok(n) => Ok(Some(n)),
        }
    }
}

struct MeshSource<'a> {
    stream: &'a BulkStream,
}

impl BulkSource for MeshSource<'_> {
    async fn read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, u32> {
        self.stream
            .read(buf)
            .await
            .map_err(|_| CLOSE_PROTOCOL_VIOLATION)
    }
}

struct IpcSink {
    write: ControlWriteHalf,
}

impl BulkSink for IpcSink {
    async fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), u32> {
        self.write
            .write_all(bytes)
            .await
            .map_err(|_| CLOSE_USER_CANCELLED)
    }

    async fn finish(&mut self) -> Result<(), u32> {
        self.write.flush().await.map_err(|_| CLOSE_USER_CANCELLED)
    }
}

struct MeshSink<'a> {
    stream: &'a BulkStream,
}

impl BulkSink for MeshSink<'_> {
    async fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), u32> {
        self.stream
            .write_all(bytes)
            .await
            .map_err(|_| CLOSE_PROTOCOL_VIOLATION)
    }

    async fn finish(&mut self) -> Result<(), u32> {
        self.stream
            .finish_send()
            .await
            .map_err(|_| CLOSE_PROTOCOL_VIOLATION)
    }
}

struct RelayCancel {
    cancel: watch::Receiver<Option<u32>>,
    gate: watch::Receiver<ClipboardGateState>,
    gate_epoch: u64,
}

impl RelayCancel {
    async fn run<T, F: Future<Output = T>>(&mut self, future: F) -> Result<T, u32> {
        let cancel_now = *self.cancel.borrow();
        if let Some(code) = cancel_now {
            return Err(code);
        }
        let gate_now = *self.gate.borrow();
        if !gate_now.open || gate_now.epoch != self.gate_epoch {
            return Err(CLOSE_GATE_CLOSED);
        }
        tokio::select! {
            value = future => Ok(value),
            code = wait_cancel(&mut self.cancel) => Err(code),
            _ = wait_gate_closed(&mut self.gate, self.gate_epoch) => Err(CLOSE_GATE_CLOSED),
        }
    }
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32, u32> {
    let end = offset.checked_add(4).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    let slice = bytes.get(offset..end).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    let array: [u8; 4] = slice.try_into().map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    Ok(u32::from_be_bytes(array))
}

async fn read_exact_bytes<S: BulkSource>(
    source: &mut S,
    buf: &mut [u8],
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    read_exact_bytes_idle(source, buf, cancel, BULK_IO_IDLE_TIMEOUT).await
}

async fn read_exact_bytes_idle<S: BulkSource>(
    source: &mut S,
    buf: &mut [u8],
    cancel: &mut RelayCancel,
    idle: Duration,
) -> Result<(), u32> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let slice = buf.get_mut(offset..).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
        let read = cancel
            .run(async {
                tokio::time::timeout(idle, source.read_some(slice))
                    .await
                    .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?
            })
            .await??;
        match read {
            Some(0) | None => return Err(CLOSE_PROTOCOL_VIOLATION),
            Some(n) => {
                if n > slice.len() {
                    return Err(CLOSE_PROTOCOL_VIOLATION);
                }
                offset = offset.checked_add(n).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
            }
        }
    }
    Ok(())
}

async fn write_bytes<T: BulkSink>(
    sink: &mut T,
    bytes: &[u8],
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    write_bytes_idle(sink, bytes, cancel, BULK_IO_IDLE_TIMEOUT).await
}

async fn write_bytes_idle<T: BulkSink>(
    sink: &mut T,
    bytes: &[u8],
    cancel: &mut RelayCancel,
    idle: Duration,
) -> Result<(), u32> {
    cancel
        .run(async {
            tokio::time::timeout(idle, sink.write_all_bytes(bytes))
                .await
                .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?
        })
        .await?
}

async fn finish_sink<T: BulkSink>(sink: &mut T, cancel: &mut RelayCancel) -> Result<(), u32> {
    finish_sink_idle(sink, cancel, BULK_IO_IDLE_TIMEOUT).await
}

async fn finish_sink_idle<T: BulkSink>(
    sink: &mut T,
    cancel: &mut RelayCancel,
    idle: Duration,
) -> Result<(), u32> {
    cancel
        .run(async {
            tokio::time::timeout(idle, sink.finish())
                .await
                .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?
        })
        .await?
}

async fn copy_exact_data<S: BulkSource, T: BulkSink>(
    source: &mut S,
    sink: &mut T,
    remaining: u64,
    hasher: &mut Option<lw::StreamHasher>,
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    let mut remaining = remaining;
    let mut buffer = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let take_u64 = remaining.min(u64::try_from(buffer.len()).unwrap_or(65536));
        let take = usize::try_from(take_u64).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
        let slice = buffer.get_mut(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
        read_exact_bytes(source, slice, cancel).await?;
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(slice).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
        }
        write_bytes(sink, slice, cancel).await?;
        remaining = remaining
            .checked_sub(take_u64)
            .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    }
    Ok(())
}

async fn read_reply_frame<S: BulkSource>(
    source: &mut S,
    cancel: &mut RelayCancel,
) -> Result<Vec<u8>, u32> {
    let mut len_buf = [0u8; 2];
    read_exact_bytes(source, &mut len_buf, cancel).await?;
    let len = u16::from_be_bytes(len_buf);
    if len == 0 || usize::from(len) > lw::MAX_REPLY_HEADER_BYTES {
        return Err(CLOSE_PROTOCOL_VIOLATION);
    }
    let total = 2usize
        .checked_add(usize::from(len))
        .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    let mut frame = vec![0u8; total];
    let prefix = frame.get_mut(..2).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    prefix.copy_from_slice(&len_buf);
    let body = frame.get_mut(2..).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
    read_exact_bytes(source, body, cancel).await?;
    Ok(frame)
}

async fn relay_clipboard<S: BulkSource, T: BulkSink>(
    source: &mut S,
    sink: &mut T,
    meta: &[u8],
    max_bytes: u64,
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    let header =
        lw::ClipboardFetchHeader::decode_meta(meta).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    let frame = read_reply_frame(source, cancel).await?;
    let (reply, rest) =
        lw::decode_clipboard_reply(&frame, &header).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    if !rest.is_empty() {
        return Err(CLOSE_PROTOCOL_VIOLATION);
    }
    if let lw::ClipboardFetchReply::Ok { total_bytes } = &reply {
        if *total_bytes > header.max_bytes.min(lw::MAX_CLIPBOARD_STREAM_BYTES) {
            return Err(CLOSE_PROTOCOL_VIOLATION);
        }
        if max_bytes != 0 && *total_bytes > max_bytes {
            return Err(CLOSE_QUOTA_OR_SPACE);
        }
    }
    write_bytes(sink, &frame, cancel).await?;
    if let lw::ClipboardFetchReply::Ok { total_bytes } = reply {
        let mut hasher = Some(lw::StreamHasher::new(total_bytes));
        copy_exact_data(source, sink, total_bytes, &mut hasher, cancel).await?;
        let mut digest = [0u8; 32];
        read_exact_bytes(source, &mut digest, cancel).await?;
        let hasher = hasher.take().ok_or(CLOSE_PROTOCOL_VIOLATION)?;
        hasher
            .verify(&digest)
            .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
        write_bytes(sink, &digest, cancel).await?;
    }
    finish_sink(sink, cancel).await
}

async fn relay_bulk<S: BulkSource, T: BulkSink>(
    source: &mut S,
    sink: &mut T,
    meta: &[u8],
    max_bytes: u64,
    lz4_allowed: bool,
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    let header = lw::BulkFetchHeader::decode_meta(meta).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    let frame = read_reply_frame(source, cancel).await?;
    let (reply, rest) =
        lw::decode_bulk_reply(&frame, &header).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
    if !rest.is_empty() {
        return Err(CLOSE_PROTOCOL_VIOLATION);
    }
    if let lw::BulkFetchReply::Ok { total_bytes } = &reply {
        match header.mode {
            lw::BulkFetchMode::ManifestOnly => {
                if max_bytes != 0 && *total_bytes > max_bytes {
                    return Err(CLOSE_QUOTA_OR_SPACE);
                }
            }
            lw::BulkFetchMode::FileRange { start_offset, .. } => {
                let expected = total_bytes
                    .checked_sub(start_offset)
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                if max_bytes != 0 && expected > max_bytes {
                    return Err(CLOSE_QUOTA_OR_SPACE);
                }
            }
        }
    }
    write_bytes(sink, &frame, cancel).await?;
    if let lw::BulkFetchReply::Ok { total_bytes } = reply {
        match header.mode {
            lw::BulkFetchMode::ManifestOnly => {
                if max_bytes != 0 && total_bytes > max_bytes {
                    return Err(CLOSE_QUOTA_OR_SPACE);
                }
                let mut manifest_head = [0u8; 9];
                read_exact_bytes(source, &mut manifest_head, cancel).await?;
                let flags = manifest_head
                    .first()
                    .copied()
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                if flags & !0x01 != 0 || (flags & 0x01 != 0 && !lz4_allowed) {
                    return Err(CLOSE_PROTOCOL_VIOLATION);
                }
                let uncompressed_len = read_be_u32(&manifest_head, 1)?;
                let payload_len = read_be_u32(&manifest_head, 5)?;
                if uncompressed_len == 0
                    || uncompressed_len > lw::MAX_MANIFEST_UNCOMPRESSED_BYTES
                    || payload_len == 0
                    || payload_len > lw::MAX_MANIFEST_COMPRESSED_BYTES
                {
                    return Err(CLOSE_PROTOCOL_VIOLATION);
                }
                if u64::from(uncompressed_len) != total_bytes {
                    return Err(CLOSE_PROTOCOL_VIOLATION);
                }
                if max_bytes != 0 && u64::from(uncompressed_len) > max_bytes {
                    return Err(CLOSE_QUOTA_OR_SPACE);
                }
                let total = 9usize
                    .checked_add(
                        usize::try_from(payload_len).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?,
                    )
                    .and_then(|n| n.checked_add(32))
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                let mut manifest_frame = vec![0u8; total];
                let head_slot = manifest_frame
                    .get_mut(..9)
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                head_slot.copy_from_slice(&manifest_head);
                let body = manifest_frame
                    .get_mut(9..)
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                read_exact_bytes(source, body, cancel).await?;
                let (manifest, _) = lw::decode_manifest_only(&manifest_frame)
                    .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
                if manifest.offer_id != header.offer_id {
                    return Err(CLOSE_PROTOCOL_VIOLATION);
                }
                write_bytes(sink, &manifest_frame, cancel).await?;
            }
            lw::BulkFetchMode::FileRange {
                file_index: _,
                start_offset,
            } => {
                let expected = total_bytes
                    .checked_sub(start_offset)
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                if max_bytes != 0 && expected > max_bytes {
                    return Err(CLOSE_QUOTA_OR_SPACE);
                }
                let mut received = 0u64;
                loop {
                    let mut head = [0u8; 9];
                    read_exact_bytes(source, &mut head, cancel).await?;
                    let flags = head.get(4).copied().ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    if flags & !0x03 != 0 || (flags & 0x01 != 0 && !lz4_allowed) {
                        return Err(CLOSE_PROTOCOL_VIOLATION);
                    }
                    let payload_len = read_be_u32(&head, 0)?;
                    let uncompressed_len = read_be_u32(&head, 5)?;
                    if payload_len > lw::MAX_FILE_CHUNK_BYTES
                        || uncompressed_len > lw::MAX_FILE_CHUNK_BYTES
                    {
                        return Err(CLOSE_PROTOCOL_VIOLATION);
                    }
                    let final_chunk = flags & 0x02 != 0;
                    let total = 9usize
                        .checked_add(
                            usize::try_from(payload_len).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?,
                        )
                        .and_then(|n| n.checked_add(if final_chunk { 32 } else { 0 }))
                        .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    let mut chunk_frame = vec![0u8; total];
                    let head_slot = chunk_frame.get_mut(..9).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    head_slot.copy_from_slice(&head);
                    let body = chunk_frame.get_mut(9..).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    read_exact_bytes(source, body, cancel).await?;
                    // Frame, length, and compression-header checks stay in the
                    // relay; the receiving worker verifies the payload digest.
                    let chunk = lw::decode_file_range_chunk(&chunk_frame)
                        .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
                    let next_received = received
                        .checked_add(u64::from(chunk.uncompressed_len))
                        .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    if next_received > expected {
                        return Err(CLOSE_PROTOCOL_VIOLATION);
                    }
                    if chunk.final_chunk && next_received != expected {
                        return Err(CLOSE_PROTOCOL_VIOLATION);
                    }
                    write_bytes(sink, &chunk_frame, cancel).await?;
                    received = next_received;
                    if chunk.final_chunk {
                        break;
                    }
                }
            }
        }
    }
    finish_sink(sink, cancel).await
}

async fn relay_response<S: BulkSource, T: BulkSink>(
    source: &mut S,
    sink: &mut T,
    lane: u8,
    meta: &[u8],
    max_bytes: u64,
    lz4_allowed: bool,
    cancel: &mut RelayCancel,
) -> Result<(), u32> {
    match lane {
        3 => relay_clipboard(source, sink, meta, max_bytes, cancel).await,
        4 => relay_bulk(source, sink, meta, max_bytes, lz4_allowed, cancel).await,
        _ => Err(CLOSE_PROTOCOL_VIOLATION),
    }
}

pub(crate) async fn run_upgrade(
    read: ControlReadHalf,
    write: ControlWriteHalf,
    upgrade: BulkUpgrade,
    gate: watch::Receiver<ClipboardGateState>,
    bulk: Arc<BulkCoordinator>,
) -> std::io::Result<()> {
    let BulkUpgrade {
        transfer_id,
        offer_id,
        max_bytes,
        direction,
        stream,
        cancel,
        gate_epoch,
        lz4_allowed,
        route,
        ..
    } = upgrade;
    let served = matches!(&direction, BulkUpgradeDirection::ServeOffer { .. });
    let gate_now = *gate.borrow();
    let cancel_now = *cancel.borrow();
    if !gate_now.open || gate_now.epoch != gate_epoch {
        if route == BulkRoute::Direct {
            bulk.notify_direct_finished(offer_id, transfer_id, served, false);
        }
        stream.abort(CLOSE_GATE_CLOSED).await;
        bulk.remove_active(transfer_id);
        return Ok(());
    }
    if let Some(code) = cancel_now {
        if route == BulkRoute::Direct {
            bulk.notify_direct_finished(offer_id, transfer_id, served, false);
        }
        stream.abort(code).await;
        bulk.remove_active(transfer_id);
        return Ok(());
    }
    let mut relay_cancel = RelayCancel {
        cancel,
        gate,
        gate_epoch,
    };
    let result = match direction {
        BulkUpgradeDirection::ServeOffer { lane, meta } => {
            let mut source = IpcSource { read };
            let mut sink = MeshSink { stream: &stream };
            relay_response(
                &mut source,
                &mut sink,
                lane,
                &meta,
                max_bytes,
                lz4_allowed,
                &mut relay_cancel,
            )
            .await
        }
        BulkUpgradeDirection::FetchFromPeer { lane, meta } => {
            let mut source = MeshSource { stream: &stream };
            let mut sink = IpcSink { write };
            relay_response(
                &mut source,
                &mut sink,
                lane,
                &meta,
                max_bytes,
                lz4_allowed,
                &mut relay_cancel,
            )
            .await
        }
    };
    let ok = result.is_ok();
    if route == BulkRoute::Direct {
        bulk.notify_direct_finished(offer_id, transfer_id, served, ok);
    }
    if let Err(code) = result {
        tracing::debug!(code, "bulk relay aborted");
        stream.abort(code).await;
    }
    bulk.remove_active(transfer_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_config::{Identity, PeerRecord, PeerStore};
    use limina_mesh::{MeshEvent, start as start_mesh};
    use limina_proto::wire as lw;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    struct MeshPair {
        a_mesh: MeshHandle,
        b_mesh: MeshHandle,
        a_peer: PeerId,
        b_peer: PeerId,
        b_events: mpsc::Receiver<MeshEvent>,
        _a_dir: tempfile::TempDir,
        _b_dir: tempfile::TempDir,
    }

    fn reserve_udp() -> SocketAddr {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve udp");
        socket.local_addr().expect("udp address")
    }

    async fn wait_connected(events: &mut mpsc::Receiver<MeshEvent>, peer: PeerId) {
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("mesh connection timed out"),
                event = events.recv() => match event {
                    Some(MeshEvent::Connected { peer: got, .. }) if got == peer => return,
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                },
            }
        }
    }

    async fn connected_meshes() -> MeshPair {
        let a_dir = tempfile::tempdir().expect("a dir");
        let b_dir = tempfile::tempdir().expect("b dir");
        let a_identity = Identity::load_or_create(a_dir.path()).expect("a identity");
        let b_identity = Identity::load_or_create(b_dir.path()).expect("b identity");
        let a_peer = a_identity.peer_id();
        let b_peer = b_identity.peer_id();
        let a_addr = reserve_udp();
        let b_addr = reserve_udp();
        let a_record = PeerRecord::new_with_cert(a_peer, "a", a_identity.tls().cert_der().to_vec())
            .expect("a record")
            .with_address(a_addr.to_string())
            .expect("a address")
            .with_network("net")
            .expect("a network");
        let b_record = PeerRecord::new_with_cert(b_peer, "b", b_identity.tls().cert_der().to_vec())
            .expect("b record")
            .with_address(b_addr.to_string())
            .expect("b address")
            .with_network("net")
            .expect("b network");
        let a_store = Arc::new(Mutex::new(
            PeerStore::load(a_dir.path().join("peers.toml")).expect("a store"),
        ));
        a_store
            .lock()
            .expect("a store")
            .upsert(b_record)
            .expect("upsert b");
        let b_store = Arc::new(Mutex::new(
            PeerStore::load(b_dir.path().join("peers.toml")).expect("b store"),
        ));
        b_store
            .lock()
            .expect("b store")
            .upsert(a_record)
            .expect("upsert a");
        let (a_tx, mut a_events) = mpsc::channel(128);
        let (b_tx, mut b_events) = mpsc::channel(128);
        let a_mesh = start_mesh(
            Arc::new(a_identity),
            "a".to_owned(),
            "net".to_owned(),
            a_store,
            a_addr,
            Some(a_addr.port()),
            a_tx,
        )
        .await
        .expect("a mesh");
        let b_mesh = start_mesh(
            Arc::new(b_identity),
            "b".to_owned(),
            "net".to_owned(),
            b_store,
            b_addr,
            Some(b_addr.port()),
            b_tx,
        )
        .await
        .expect("b mesh");
        wait_connected(&mut a_events, b_peer).await;
        wait_connected(&mut b_events, a_peer).await;
        MeshPair {
            a_mesh,
            b_mesh,
            a_peer,
            b_peer,
            b_events,
            _a_dir: a_dir,
            _b_dir: b_dir,
        }
    }

    async fn wait_incoming(
        events: &mut mpsc::Receiver<MeshEvent>,
        lane: u8,
    ) -> (PeerId, [u8; 16], Vec<u8>, BulkStream) {
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("incoming lane {lane} timed out"),
                event = events.recv() => match event {
                    Some(MeshEvent::IncomingBulk {
                        peer,
                        lane: got_lane,
                        offer_id,
                        meta,
                        stream,
                        ..
                    }) if got_lane == lane => return (peer, offer_id, meta, stream),
                    Some(_) => {}
                    None => panic!("mesh events closed"),
                },
            }
        }
    }

    fn open_gate_rx() -> watch::Receiver<ClipboardGateState> {
        watch::channel(ClipboardGateState::opened()).1
    }

    fn closed_gate_rx() -> watch::Receiver<ClipboardGateState> {
        watch::channel(ClipboardGateState::closed()).1
    }

    async fn ipc_halves() -> (
        tempfile::TempDir,
        ControlReadHalf,
        ControlWriteHalf,
        ControlReadHalf,
        ControlWriteHalf,
    ) {
        let dir = tempfile::tempdir().expect("ipc dir");
        let path = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&path)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&path)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        let (server_read, server_write) = connection.into_split();
        let (client_read, client_write) = client.into_split();
        (dir, server_read, server_write, client_read, client_write)
    }

    async fn read_stream_to_end(stream: &BulkStream) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            match tokio::time::timeout(Duration::from_secs(20), stream.read(&mut buffer)).await {
                Ok(Ok(Some(read))) => {
                    let slice = buffer.get(..read).expect("buffer slice");
                    out.extend_from_slice(slice);
                }
                Ok(Ok(None)) => break,
                other => panic!("stream read failed: {other:?}"),
            }
        }
        out
    }

    #[tokio::test]
    async fn serve_offer_rendezvous_relays_lane3_response() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let mut notices = bulk_b.subscribe();
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x31; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 4096,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 3, meta.clone())
            .await
            .expect("open lane 3");
        a_stream.finish_send().await.expect("finish request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 3).await;
        assert_eq!(peer, pair.a_peer);
        assert_eq!(offer_id, header.offer_id);
        assert_eq!(event_meta, meta);
        handle_incoming(
            IncomingBulk {
                peer_id: pair.a_peer,
                lane: 3,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            open_gate_rx(),
            &bulk_b,
        )
        .await;
        let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
            .await
            .expect("notice timeout")
            .expect("notice");
        assert_eq!(notice.peer_id, pair.a_peer);
        assert_eq!(notice.offer_id, header.offer_id);
        assert_ne!(notice.transfer_id, [0u8; 16]);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let upgrade = bulk_b
            .prepare_open(
                notice.transfer_id,
                BulkStreamRole::ServeOffer { offer_id },
                4096,
                gate_rx.clone(),
            )
            .await
            .expect("prepare serve offer");
        let (_ipc_dir, server_read, server_write, _client_read, mut client_write) =
            ipc_halves().await;
        let task = tokio::spawn(run_upgrade(
            server_read,
            server_write,
            upgrade,
            gate_rx,
            bulk_b.clone(),
        ));
        let data = b"clipboard-payload";
        let reply_bytes = lw::encode_clipboard_reply(
            &lw::ClipboardFetchReply::Ok {
                total_bytes: data.len() as u64,
            },
            &header,
        )
        .expect("reply");
        let mut expected = reply_bytes;
        expected.extend_from_slice(data);
        expected.extend_from_slice(&lw::blake3_digest(data));
        client_write
            .write_all(&expected)
            .await
            .expect("write response");
        client_write.flush().await.expect("flush response");
        // The local IPC connection stays fully open: relay completion must
        // come from the self-delimited protocol boundary, not a half-close.
        task.await.expect("relay task").expect("relay result");
        drop(client_write);
        let mut received = vec![0u8; expected.len()];
        a_stream
            .read_exact(&mut received)
            .await
            .expect("read response");
        assert_eq!(received, expected);
        assert!(bulk_b.lock_active().is_empty());
    }

    #[tokio::test]
    async fn direct_serve_route_does_not_broadcast_or_abort_clipboard_routes() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let mut clipboard_notices = bulk_b.subscribe();
        let offer_id = [0x51; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta.clone())
            .await
            .expect("open lane 4");
        a_stream.finish_send().await.expect("finish request");
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(peer, pair.a_peer);
        assert_eq!(incoming_offer, offer_id);
        assert_eq!(incoming_meta, meta);
        let notice = bulk_b
            .register_pending_direct(
                pair.a_peer,
                offer_id,
                4,
                meta.clone(),
                b_stream,
                &open_gate_rx(),
            )
            .expect("register direct pending");
        assert!(
            clipboard_notices.try_recv().is_err(),
            "direct serve must not notify clipboard subscribers"
        );
        assert_eq!(
            bulk_b.transfer_info(notice.transfer_id),
            Some((BulkRoute::Direct, offer_id, pair.a_peer))
        );
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        assert_eq!(
            bulk_b
                .prepare_open(
                    notice.transfer_id,
                    BulkStreamRole::ServeOffer { offer_id },
                    4096,
                    gate_rx.clone(),
                )
                .await
                .err(),
            Some("bulk offer route mismatch")
        );
        bulk_b.abort_offer(offer_id, CLOSE_USER_CANCELLED);
        assert_eq!(
            bulk_b.transfer_info(notice.transfer_id),
            Some((BulkRoute::Direct, offer_id, pair.a_peer)),
            "clipboard abort must not touch direct rendezvous"
        );
        let mut upgrade = bulk_b
            .prepare_open_direct(
                notice.transfer_id,
                BulkStreamRole::ServeOffer { offer_id },
                4096,
                gate_rx,
            )
            .await
            .expect("promote direct serve");
        assert_eq!(upgrade.route, BulkRoute::Direct);
        bulk_b.abort_all(CLOSE_USER_CANCELLED);
        assert!(
            upgrade.cancel.borrow().is_none(),
            "clipboard abort-all must not cancel direct active transfer"
        );
        bulk_b.abort_direct_offer(offer_id, CLOSE_USER_CANCELLED);
        assert_eq!(
            *upgrade.cancel.borrow_and_update(),
            Some(CLOSE_USER_CANCELLED),
            "direct abort must cancel direct active transfer"
        );
        bulk_b.remove_active(notice.transfer_id);
        assert!(bulk_b.transfer_info(notice.transfer_id).is_none());
        assert!(bulk_b.lock_active().is_empty());
    }

    #[tokio::test]
    async fn direct_sender_serve_stream_routes_to_sender_not_clipboard() {
        use limina_ipc::DirectFileEvent;
        use limina_proto::{DirectFileDecision, FileOfferSummary};

        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let mut clipboard_notices = bulk_b.subscribe();
        let offer_id = [0x61; 16];
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let direct = crate::direct_send::DirectSendCoordinator::new(
            pair.b_peer,
            None,
            status,
            bulk_b.clone(),
        );
        direct.enforce_gate(true).await;
        let (events_tx, mut events_rx) = mpsc::channel(8);
        direct
            .start_sender(
                pair.a_peer,
                offer_id,
                FileOfferSummary {
                    entries: 1,
                    total_bytes: 5,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
                events_tx,
            )
            .await
            .expect("start direct sender");
        direct
            .handle_decision(
                pair.a_peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        assert!(matches!(
            events_rx.try_recv().expect("decision event"),
            DirectFileEvent::Decision { accepted: true, .. }
        ));

        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta.clone())
            .await
            .expect("open lane 4");
        a_stream.finish_send().await.expect("finish request");
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(peer, pair.a_peer);
        assert_eq!(incoming_offer, offer_id);
        assert_eq!(incoming_meta, meta);
        direct
            .handle_incoming_stream(peer, 4, incoming_offer, incoming_meta, b_stream)
            .await;
        let DirectFileEvent::ServeStream {
            transfer_id,
            offer_id: routed_offer,
            lane,
            meta_cbor,
            ..
        } = events_rx.try_recv().expect("serve stream event")
        else {
            panic!("expected ServeStream direct event");
        };
        assert_eq!(routed_offer, offer_id);
        assert_eq!(lane, 4);
        assert_eq!(meta_cbor, meta);
        assert!(
            clipboard_notices.try_recv().is_err(),
            "direct serve must not reach clipboard subscribers"
        );

        let upgrade = direct
            .open_bulk(transfer_id, BulkStreamRole::ServeOffer { offer_id }, 4096)
            .await
            .expect("open direct serve")
            .expect("direct route upgrade");
        assert_eq!(upgrade.route, BulkRoute::Direct);
        drop(upgrade);
        bulk_b.remove_active(transfer_id);
        direct.unregister_sender(offer_id);
        assert!(direct.pending_views().is_empty());
        assert!(bulk_b.transfer_info(transfer_id).is_none());
    }

    #[tokio::test]
    async fn direct_serve_stream_finished_waits_for_relay_and_survives_eof() {
        use limina_ipc::DirectFileEvent;
        use limina_proto::{DirectFileDecision, FileOfferSummary};

        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let direct = crate::direct_send::DirectSendCoordinator::new(
            pair.b_peer,
            None,
            status,
            bulk_b.clone(),
        );
        direct.enforce_gate(true).await;
        let offer_id = [0x81; 16];
        let summary = FileOfferSummary {
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            preview_names: vec!["a.txt".to_owned()],
        };
        let (events_tx, mut events_rx) = mpsc::channel(8);
        direct
            .start_sender(pair.a_peer, offer_id, summary, events_tx)
            .await
            .expect("start sender");
        let guard = direct.sender_guard(offer_id);
        direct
            .handle_decision(
                pair.a_peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        assert!(matches!(
            events_rx.try_recv().expect("decision"),
            DirectFileEvent::Decision { accepted: true, .. }
        ));
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta.clone())
            .await
            .expect("open lane 4");
        a_stream.finish_send().await.expect("finish request");
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        direct
            .handle_incoming_stream(peer, 4, incoming_offer, incoming_meta, b_stream)
            .await;
        let DirectFileEvent::ServeStream { transfer_id, .. } =
            events_rx.try_recv().expect("serve stream")
        else {
            panic!("expected ServeStream");
        };
        let upgrade = direct
            .open_bulk(
                transfer_id,
                BulkStreamRole::ServeOffer { offer_id },
                1024 * 1024,
            )
            .await
            .expect("open serve")
            .expect("direct serve upgrade");
        let (_dir, server_read, server_write, _client_read, mut client_write) = ipc_halves().await;
        let relay = tokio::spawn(run_upgrade(
            server_read,
            server_write,
            upgrade,
            direct.gate_receiver(),
            bulk_b.clone(),
        ));
        let manifest = lw::BulkManifest {
            offer_id,
            entries: vec![lw::BulkEntry {
                rel_path: "a.txt".to_owned(),
                entry_kind: lw::BulkEntryKind::File,
                size: 5,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let encoded = lw::encode_manifest_only(&manifest, false).expect("manifest");
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: u64::from(encoded.uncompressed_len),
            },
            &header,
        )
        .expect("reply");
        let mut expected = reply.clone();
        expected.extend_from_slice(&encoded.bytes);
        client_write.write_all(&reply).await.expect("write reply");
        client_write.flush().await.expect("flush reply");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events_rx.try_recv().is_err(),
            "StreamFinished must wait for the relay to finish"
        );
        client_write
            .write_all(&encoded.bytes)
            .await
            .expect("write manifest");
        client_write.flush().await.expect("flush manifest");
        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .expect("stream finished timeout")
            .expect("stream finished event");
        assert!(matches!(
            event,
            DirectFileEvent::StreamFinished {
                transfer_id: got,
                ok: true,
            } if got == transfer_id
        ));
        drop(guard);
        let mut received = vec![0u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), a_stream.read_exact(&mut received))
            .await
            .expect("remote read timeout")
            .expect("remote read");
        assert_eq!(
            received, expected,
            "EOF cleanup must not truncate the stream"
        );
        relay.await.expect("relay task").expect("relay result");
        assert!(bulk_b.transfer_info(transfer_id).is_none());
    }

    #[tokio::test]
    async fn active_direct_stream_prevents_accepted_ttl_expiry_until_idle() {
        use limina_ipc::DirectFileEvent;
        use limina_proto::{DirectFileDecision, FileOfferSummary};

        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let direct = crate::direct_send::DirectSendCoordinator::new_with_timings(
            pair.b_peer,
            None,
            status,
            bulk_b.clone(),
            Duration::from_secs(60),
            Duration::from_millis(60),
        );
        direct.enforce_gate(true).await;
        let offer_id = [0x82; 16];
        let (events_tx, mut events_rx) = mpsc::channel(8);
        direct
            .start_sender(
                pair.a_peer,
                offer_id,
                FileOfferSummary {
                    entries: 1,
                    total_bytes: 5,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
                events_tx,
            )
            .await
            .expect("start sender");
        direct
            .handle_decision(
                pair.a_peer,
                DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        let _ = events_rx.try_recv();
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta)
            .await
            .expect("open lane 4");
        a_stream.finish_send().await.expect("finish request");
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        direct
            .handle_incoming_stream(peer, 4, incoming_offer, incoming_meta, b_stream)
            .await;
        let DirectFileEvent::ServeStream { transfer_id, .. } =
            events_rx.try_recv().expect("serve stream")
        else {
            panic!("expected ServeStream");
        };
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(
            direct.is_outgoing_target(pair.a_peer, offer_id),
            "active direct stream must keep accepted offer alive"
        );
        assert_eq!(
            bulk_b.transfer_info(transfer_id),
            Some((BulkRoute::Direct, offer_id, pair.a_peer))
        );
        bulk_b.abort_direct_offer(offer_id, CLOSE_USER_CANCELLED);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while direct.is_outgoing_target(pair.a_peer, offer_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "idle accepted offer must expire"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn direct_fetch_route_requires_accepted_offer_and_stays_off_clipboard() {
        use limina_ipc::DirectFileReceiveEvent;
        use limina_proto::{DirectFileOffer, FileOfferSummary};

        let mut pair = connected_meshes().await;
        let bulk_a = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let mut clipboard_notices = bulk_a.subscribe();
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let direct = crate::direct_send::DirectSendCoordinator::new(
            pair.a_peer,
            Some(pair.a_mesh.clone()),
            status,
            bulk_a.clone(),
        );
        direct.enforce_gate(true).await;
        let offer_id = [0x71; 16];
        let offer = DirectFileOffer {
            offer_id,
            origin: pair.b_peer,
            file_summary: FileOfferSummary {
                entries: 1,
                total_bytes: 5,
                skipped_symlinks: 0,
                preview_names: Vec::new(),
            },
        };
        direct
            .handle_offer(pair.b_peer, offer.clone(), "remote".to_owned(), true, false)
            .await;
        let mut receive_events = direct.subscribe_receive();
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let transfer_id = [0x72; 16];
        let role = BulkStreamRole::FetchFromPeer {
            peer_id: pair.b_peer,
            offer_id,
            lane: 4,
            meta_cbor: meta.clone(),
        };
        assert!(matches!(
            direct
                .open_bulk(transfer_id, role.clone(), 1024 * 1024)
                .await,
            Err("direct file offer is not accepted")
        ));
        assert!(bulk_a.transfer_info(transfer_id).is_none());
        assert!(clipboard_notices.try_recv().is_err());

        direct
            .respond_offer(offer_id, true, None, true)
            .await
            .expect("accept direct offer");
        assert!(matches!(
            receive_events.try_recv(),
            Ok(DirectFileReceiveEvent::DownloadGranted { offer }) if offer.offer_id == offer_id
        ));
        let upgrade = direct
            .open_bulk(transfer_id, role, 1024 * 1024)
            .await
            .expect("open direct fetch")
            .expect("direct fetch route");
        assert_eq!(upgrade.route, BulkRoute::Direct);
        assert_eq!(
            bulk_a.transfer_info(transfer_id),
            Some((BulkRoute::Direct, offer_id, pair.b_peer))
        );
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(peer, pair.a_peer);
        assert_eq!(incoming_offer, offer_id);
        assert_eq!(incoming_meta, meta);
        assert!(clipboard_notices.try_recv().is_err());
        upgrade.stream.abort(CLOSE_USER_CANCELLED).await;
        b_stream.abort(CLOSE_USER_CANCELLED).await;
        bulk_a.remove_active(transfer_id);
        assert!(bulk_a.transfer_info(transfer_id).is_none());
    }

    #[tokio::test]
    async fn fetch_from_peer_relays_lane4_manifest() {
        let mut pair = connected_meshes().await;
        let bulk_a = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let offer_id = [0x41; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let transfer_id = [0x42; 16];
        let upgrade = bulk_a
            .prepare_open(
                transfer_id,
                BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta.clone(),
                },
                1024 * 1024,
                gate_rx.clone(),
            )
            .await
            .expect("prepare fetch");
        let (peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(peer, pair.a_peer);
        assert_eq!(incoming_offer, offer_id);
        assert_eq!(incoming_meta, meta);
        let manifest = lw::BulkManifest {
            offer_id,
            entries: vec![lw::BulkEntry {
                rel_path: "hello.txt".to_owned(),
                entry_kind: lw::BulkEntryKind::File,
                size: 5,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let encoded = lw::encode_manifest_only(&manifest, false).expect("manifest");
        let reply_bytes = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: u64::from(encoded.uncompressed_len),
            },
            &header,
        )
        .expect("reply");
        let mut expected = reply_bytes;
        expected.extend_from_slice(&encoded.bytes);
        let (_ipc_dir, server_read, server_write, mut client_read, _client_write) =
            ipc_halves().await;
        let task = tokio::spawn(run_upgrade(
            server_read,
            server_write,
            upgrade,
            gate_rx,
            bulk_a.clone(),
        ));
        b_stream
            .write_all(&expected)
            .await
            .expect("write manifest response");
        b_stream.finish_send().await.expect("finish response");
        let mut received = vec![0u8; expected.len()];
        client_read
            .read_exact(&mut received)
            .await
            .expect("read local binary");
        assert_eq!(received, expected);
        task.await.expect("relay task").expect("relay result");
        assert!(bulk_a.lock_active().is_empty());
    }

    #[tokio::test]
    async fn incoming_stream_rejects_without_subscriber_or_when_gate_closed() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let header = lw::BulkFetchHeader {
            offer_id: [0x51; 16],
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta.clone())
            .await
            .expect("open lane 4");
        a_stream.finish_send().await.expect("finish request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 4).await;
        handle_incoming(
            IncomingBulk {
                peer_id: peer,
                lane: 4,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            open_gate_rx(),
            &bulk_b,
        )
        .await;
        let raw = read_stream_to_end(&a_stream).await;
        let (decoded, rest) = lw::decode_bulk_reply(&raw, &header).expect("decode rejected reply");
        assert!(rest.is_empty());
        assert!(matches!(
            decoded,
            lw::BulkFetchReply::Rejected {
                code: lw::BulkRejectCode::NoSubscriber,
                ..
            }
        ));

        let _keep_subscriber = bulk_b.subscribe();
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 4, meta.clone())
            .await
            .expect("open second lane 4");
        a_stream.finish_send().await.expect("finish second request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 4).await;
        handle_incoming(
            IncomingBulk {
                peer_id: peer,
                lane: 4,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            closed_gate_rx(),
            &bulk_b,
        )
        .await;
        let raw = read_stream_to_end(&a_stream).await;
        let (decoded, rest) = lw::decode_bulk_reply(&raw, &header).expect("decode gate reply");
        assert!(rest.is_empty());
        assert!(matches!(
            decoded,
            lw::BulkFetchReply::Rejected {
                code: lw::BulkRejectCode::GateClosed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cancel_and_gate_close_abort_active_streams_promptly() {
        let mut pair = connected_meshes().await;
        let bulk_a = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let offer_id = [0x61; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let (gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let transfer_id = [0x62; 16];
        let upgrade = bulk_a
            .prepare_open(
                transfer_id,
                BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta.clone(),
                },
                1024 * 1024,
                gate_rx.clone(),
            )
            .await
            .expect("prepare fetch");
        let _incoming = wait_incoming(&mut pair.b_events, 4).await;
        let (_ipc_dir, server_read, server_write, _client_read, _client_write) = ipc_halves().await;
        let task = tokio::spawn(run_upgrade(
            server_read,
            server_write,
            upgrade,
            gate_rx.clone(),
            bulk_a.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = Instant::now();
        bulk_a
            .cancel_transfer(transfer_id, CLOSE_USER_CANCELLED)
            .await;
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("cancelled relay timeout")
            .expect("relay join")
            .expect("relay result");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "cancel relay cleanup took {:?}",
            started.elapsed()
        );
        assert!(bulk_a.lock_active().is_empty());

        let transfer_id = [0x63; 16];
        let upgrade = bulk_a
            .prepare_open(
                transfer_id,
                BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta.clone(),
                },
                1024 * 1024,
                gate_rx.clone(),
            )
            .await
            .expect("prepare second fetch");
        let _incoming = wait_incoming(&mut pair.b_events, 4).await;
        let (_ipc_dir, server_read, server_write, _client_read, _client_write) = ipc_halves().await;
        let task = tokio::spawn(run_upgrade(
            server_read,
            server_write,
            upgrade,
            gate_rx,
            bulk_a.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = Instant::now();
        gate_tx.send_modify(ClipboardGateState::close);
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("gate-close relay timeout")
            .expect("relay join")
            .expect("relay result");
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "gate-close relay cleanup took {:?}",
            started.elapsed()
        );
        assert!(bulk_a.lock_active().is_empty());
    }

    #[tokio::test]
    async fn rendezvous_times_out_after_fifteen_seconds() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let _subscriber = bulk_b.subscribe();
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x71; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 3, meta.clone())
            .await
            .expect("open lane 3");
        a_stream.finish_send().await.expect("finish request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 3).await;
        handle_incoming(
            IncomingBulk {
                peer_id: peer,
                lane: 3,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            open_gate_rx(),
            &bulk_b,
        )
        .await;
        let raw = tokio::time::timeout(Duration::from_secs(18), read_stream_to_end(&a_stream))
            .await
            .expect("timeout rejection missing");
        let (decoded, _) =
            lw::decode_clipboard_reply(&raw, &header).expect("decode timeout rejection");
        assert!(matches!(
            decoded,
            lw::ClipboardFetchReply::Rejected {
                code: lw::ClipboardRejectCode::PolicyDenied,
                ..
            }
        ));
        assert!(bulk_b.lock_pending().is_empty());
    }

    struct BytesSource {
        bytes: Vec<u8>,
        pos: usize,
    }

    impl BulkSource for BytesSource {
        async fn read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, u32> {
            if self.pos >= self.bytes.len() {
                return Ok(None);
            }
            let available = self.bytes.get(self.pos..).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
            let take = available.len().min(buf.len());
            let src = available.get(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
            let dst = buf.get_mut(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
            dst.copy_from_slice(src);
            self.pos = self.pos.saturating_add(take);
            Ok(Some(take))
        }
    }

    fn file_range_stream(
        header: &lw::BulkFetchHeader,
        total_bytes: u64,
        data: &[u8],
        digest: [u8; 32],
    ) -> Vec<u8> {
        let reply =
            lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, header).expect("reply");
        let mut stream = reply;
        let chunk_size = usize::try_from(lw::MAX_FILE_CHUNK_BYTES).expect("chunk size");
        let mut offset = 0usize;
        loop {
            let end = offset.saturating_add(chunk_size).min(data.len());
            let slice = data.get(offset..end).expect("slice");
            let final_chunk = end >= data.len();
            let chunk = lw::FileRangeChunk::from_data(
                slice,
                final_chunk,
                final_chunk.then_some(digest),
                false,
            )
            .expect("chunk");
            stream.extend_from_slice(&lw::encode_file_range_chunk(&chunk).expect("frame"));
            if final_chunk {
                break;
            }
            offset = end;
        }
        stream
    }

    #[tokio::test]
    async fn file_range_relay_forwards_valid_frames_and_rejects_truncated_stream() {
        let data: Vec<u8> = (0..200_000u32)
            .map(|index| u8::try_from(index % 251).unwrap_or(0))
            .collect();
        let digest = lw::blake3_digest(&data);
        let offer_id = [0x92; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::FileRange {
                file_index: 0,
                start_offset: 0,
            },
        };
        let meta = header.encode_meta().expect("meta");
        let total_bytes = u64::try_from(data.len()).expect("len");
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let stream = file_range_stream(&header, total_bytes, &data, digest);
        let mut source = BytesSource {
            bytes: stream.clone(),
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        relay_bulk(&mut source, &mut sink, &meta, 0, false, &mut cancel)
            .await
            .expect("valid file range");
        assert_eq!(sink.total, u64::try_from(stream.len()).expect("len"));

        let mut corrupted = stream.clone();
        let corrupted_len = u64::try_from(corrupted.len()).expect("len");
        let last = corrupted.len().saturating_sub(1);
        if let Some(slot) = corrupted.get_mut(last) {
            *slot ^= 0x80;
        }
        let mut source = BytesSource {
            bytes: corrupted,
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        relay_bulk(&mut source, &mut sink, &meta, 0, false, &mut cancel)
            .await
            .expect("structurally valid final chunk is forwarded");
        assert_eq!(
            sink.total, corrupted_len,
            "digest verification belongs to the receiving worker"
        );

        let mut truncated = stream;
        truncated.pop();
        let mut source = BytesSource {
            bytes: truncated,
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        let error = relay_bulk(&mut source, &mut sink, &meta, 0, false, &mut cancel)
            .await
            .expect_err("truncated final chunk must fail");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
    }

    #[tokio::test]
    async fn malformed_compression_chunk_is_rejected_before_forwarding() {
        let offer_id = [0x95; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::FileRange {
                file_index: 0,
                start_offset: 0,
            },
        };
        let meta = header.encode_meta().expect("meta");
        let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes: 4096 }, &header)
            .expect("reply");
        let reply_len = u64::try_from(reply.len()).expect("reply len");
        let mut stream = reply;
        let payload = [0u8; 8];
        // Flags mark compressed+final, declared payload smaller than
        // uncompressed length, but the LZ4 block header is invalid.
        stream.extend_from_slice(&(u32::try_from(payload.len()).expect("len")).to_be_bytes());
        stream.push(0x03);
        stream.extend_from_slice(&4096u32.to_be_bytes());
        stream.extend_from_slice(&payload);
        stream.extend_from_slice(&[0u8; 32]);
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let mut source = BytesSource {
            bytes: stream,
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        let error = relay_bulk(&mut source, &mut sink, &meta, 0, true, &mut cancel)
            .await
            .expect_err("malformed compression header must fail");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
        assert_eq!(sink.total, reply_len);
    }

    #[tokio::test]
    async fn compressed_lane4_requires_lz4_capability() {
        let data = vec![0x33u8; 4096];
        let digest = lw::blake3_digest(&data);
        let offer_id = [0x9a; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::FileRange {
                file_index: 0,
                start_offset: 0,
            },
        };
        let meta = header.encode_meta().expect("meta");
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: u64::try_from(data.len()).expect("len"),
            },
            &header,
        )
        .expect("reply");
        let chunk = lw::FileRangeChunk::from_data(&data, true, Some(digest), true)
            .expect("compressed chunk");
        let mut stream = reply;
        stream.extend_from_slice(&lw::encode_file_range_chunk(&chunk).expect("frame"));
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let mut source = BytesSource {
            bytes: stream.clone(),
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        let error = relay_bulk(&mut source, &mut sink, &meta, 0, false, &mut cancel)
            .await
            .expect_err("compressed chunk without capability must fail");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
        let mut source = BytesSource {
            bytes: stream,
            pos: 0,
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        relay_bulk(&mut source, &mut sink, &meta, 0, true, &mut cancel)
            .await
            .expect("compressed chunk with capability");
    }

    #[tokio::test]
    async fn manifest_offer_mismatch_is_rejected() {
        let header = lw::BulkFetchHeader {
            offer_id: [0x93; 16],
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let manifest = lw::BulkManifest {
            offer_id: [0x94; 16],
            entries: Vec::new(),
            skipped_symlinks: 0,
        };
        let encoded = lw::encode_manifest_only(&manifest, false).expect("manifest");
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: u64::from(encoded.uncompressed_len),
            },
            &header,
        )
        .expect("reply");
        let mut bytes = reply;
        bytes.extend_from_slice(&encoded.bytes);
        let mut source = BytesSource { bytes, pos: 0 };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let error = relay_bulk(&mut source, &mut sink, &meta, 0, false, &mut cancel)
            .await
            .expect_err("offer mismatch must fail");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
    }

    async fn spawn_control(
        bulk: Arc<BulkCoordinator>,
        gate_rx: watch::Receiver<ClipboardGateState>,
    ) -> (
        tempfile::TempDir,
        limina_ipc::ControlClient,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        use limina_config::{NetworkStore, PeerStore};
        use limina_ipc::{PeerIdentity, Status};
        use limina_layout::Layout;
        use limina_node::network::NetworkState;

        let dir = tempfile::tempdir().expect("control dir");
        let identity = Arc::new(Identity::load_or_create(dir.path()).expect("identity"));
        let local = identity.peer_id();
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let network_state = Arc::new(Mutex::new(
            NetworkState::load(
                NetworkStore::load(dir.path().join("networks.toml")).expect("network store"),
                local,
            )
            .expect("network state"),
        ));
        let status = Arc::new(crate::status_feed::StatusFeed::new(Status::default()));
        let direct = crate::direct_send::DirectSendCoordinator::new(
            local,
            None,
            status.clone(),
            bulk.clone(),
        );
        let (events_tx, _events_rx) = mpsc::channel(8);
        let pairing = Arc::new(crate::pairing::PairingService {
            identity,
            store,
            status,
            local,
            default_listen: "127.0.0.1:0".to_owned(),
            session_port: 0,
            task: Arc::new(Mutex::new(None)),
            events: events_tx.clone(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks: network_state,
            local_name: Arc::new(Mutex::new("Desk".to_owned())),
            discovery_announcement: None,
            connect_cancel: Arc::new(Mutex::new(None)),
            install_token: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: Duration::from_secs(120),
            audit: None,
        });
        let path = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&path)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&path)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        let (clipboard_events, _) = tokio::sync::broadcast::channel(8);
        let deps = crate::control::ControlDeps {
            clipboard_gate: gate_rx,
            clipboard_events,
            direct,
            bulk,
            shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let task = tokio::spawn(crate::control::handle_control(
            connection,
            Arc::new(crate::status_feed::StatusFeed::new(Status::default())),
            Arc::new(Mutex::new(Layout::default())),
            pairing,
            events_tx,
            deps,
            PeerIdentity::default(),
            false,
            None,
        ));
        (dir, client, task)
    }

    #[tokio::test]
    async fn control_open_bulk_stream_upgrades_and_preserves_binary_bytes() {
        let mut pair = connected_meshes().await;
        let bulk = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let (_dir, mut client, control_task) = spawn_control(bulk.clone(), gate_rx).await;
        let hello = client.handshake("test").await.expect("hello");
        assert!(hello.ok);
        let offer_id = [0x81; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let transfer_id = [0x82; 16];
        client
            .write_json_line(&limina_ipc::Command::OpenBulkStream {
                transfer_id,
                role: BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta,
                },
                max_bytes: 1024 * 1024,
            })
            .await
            .expect("write open bulk");
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("reply line") > 0);
        let reply: Reply = serde_json::from_str(line.trim()).expect("reply json");
        assert!(reply.ok, "open bulk rejected: {}", reply.message);
        let (_peer, incoming_offer, _incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(incoming_offer, offer_id);
        let manifest = lw::BulkManifest {
            offer_id,
            entries: Vec::new(),
            skipped_symlinks: 0,
        };
        let encoded = lw::encode_manifest_only(&manifest, false).expect("manifest");
        let reply_bytes = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: u64::from(encoded.uncompressed_len),
            },
            &header,
        )
        .expect("bulk reply");
        let mut expected = reply_bytes;
        expected.extend_from_slice(&encoded.bytes);
        b_stream
            .write_all(&expected)
            .await
            .expect("write manifest response");
        b_stream.finish_send().await.expect("finish response");
        let (mut read, _write) = client.into_split();
        let mut received = vec![0u8; expected.len()];
        read.read_exact(&mut received).await.expect("read binary");
        assert_eq!(received, expected);
        control_task
            .await
            .expect("control task")
            .expect("control result");
    }

    #[tokio::test]
    async fn control_fetch_file_range_relays_chunks_without_half_close() {
        const CHUNK_BYTES: usize = 64 * 1024;
        const CHUNKS: usize = 4;
        let mut pair = connected_meshes().await;
        let bulk = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let (_dir, mut client, control_task) = spawn_control(bulk.clone(), gate_rx).await;
        let hello = client.handshake("test").await.expect("hello");
        assert!(hello.ok);
        let offer_id = [0x83; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::FileRange {
                file_index: 0,
                start_offset: 0,
            },
        };
        let meta = header.encode_meta().expect("meta");
        let total = (CHUNK_BYTES * CHUNKS) as u64;
        client
            .write_json_line(&limina_ipc::Command::OpenBulkStream {
                transfer_id: [0x84; 16],
                role: BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta.clone(),
                },
                max_bytes: total,
            })
            .await
            .expect("write open bulk");
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("reply line") > 0);
        let reply: Reply = serde_json::from_str(line.trim()).expect("reply json");
        assert!(reply.ok, "open bulk rejected: {}", reply.message);
        let (_peer, incoming_offer, incoming_meta, b_stream) =
            wait_incoming(&mut pair.b_events, 4).await;
        assert_eq!(incoming_offer, offer_id);
        assert_eq!(incoming_meta, meta);
        let block = vec![0x6b; CHUNK_BYTES];
        let mut hasher = lw::StreamHasher::new(total);
        for _ in 0..CHUNKS {
            hasher.update(&block).expect("hash source");
        }
        let digest = hasher.finalize();
        let mut expected =
            lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes: total }, &header)
                .expect("bulk reply");
        for index in 0..CHUNKS {
            let final_chunk = index + 1 == CHUNKS;
            let chunk = lw::FileRangeChunk::from_data(
                &block,
                final_chunk,
                final_chunk.then_some(digest),
                false,
            )
            .expect("file range chunk");
            expected.extend_from_slice(&lw::encode_file_range_chunk(&chunk).expect("encode chunk"));
        }
        let wire = expected.clone();
        let writer = tokio::spawn(async move {
            b_stream.write_all(&wire).await.expect("write response");
            b_stream.finish_send().await.expect("finish response");
            b_stream
        });
        let (mut read, _write) = client.into_split();
        let mut received = vec![0u8; expected.len()];
        read.read_exact(&mut received).await.expect("read binary");
        assert_eq!(received, expected);
        writer.await.expect("writer task");
        control_task
            .await
            .expect("control task")
            .expect("control result");
    }

    struct FileRangeSource {
        prefix: Vec<u8>,
        prefix_pos: usize,
        pending: Vec<u8>,
        pending_pos: usize,
        chunks_total: u64,
        chunk_index: u64,
        digest: [u8; 32],
    }

    impl BulkSource for FileRangeSource {
        async fn read_some(&mut self, buf: &mut [u8]) -> Result<Option<usize>, u32> {
            loop {
                if self.prefix_pos < self.prefix.len() {
                    let available = self
                        .prefix
                        .get(self.prefix_pos..)
                        .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    let take = available.len().min(buf.len());
                    let src = available.get(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    let dst = buf.get_mut(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    dst.copy_from_slice(src);
                    self.prefix_pos = self.prefix_pos.saturating_add(take);
                    return Ok(Some(take));
                }
                if self.pending_pos < self.pending.len() {
                    let available = self
                        .pending
                        .get(self.pending_pos..)
                        .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    let take = available.len().min(buf.len());
                    let src = available.get(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    let dst = buf.get_mut(..take).ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                    dst.copy_from_slice(src);
                    self.pending_pos = self.pending_pos.saturating_add(take);
                    return Ok(Some(take));
                }
                if self.chunk_index >= self.chunks_total {
                    return Ok(None);
                }
                let final_chunk = self.chunk_index + 1 == self.chunks_total;
                let payload = vec![0x5a; usize::try_from(lw::MAX_FILE_CHUNK_BYTES).unwrap_or(0)];
                let chunk = lw::FileRangeChunk::from_data(
                    &payload,
                    final_chunk,
                    final_chunk.then_some(self.digest),
                    false,
                )
                .map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
                self.pending =
                    lw::encode_file_range_chunk(&chunk).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?;
                self.pending_pos = 0;
                self.chunk_index = self.chunk_index.saturating_add(1);
            }
        }
    }

    struct CountingSink {
        total: u64,
        max_write: usize,
    }

    impl BulkSink for CountingSink {
        async fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), u32> {
            self.total = self
                .total
                .checked_add(u64::try_from(bytes.len()).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?)
                .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
            self.max_write = self.max_write.max(bytes.len());
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), u32> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn lane4_file_range_relay_streams_500_mib_with_bounded_buffers() {
        const TRANSFER_BYTES: u64 = 500 * 1024 * 1024;
        let chunk_size = usize::try_from(lw::MAX_FILE_CHUNK_BYTES).expect("chunk size");
        let chunks = TRANSFER_BYTES / u64::try_from(chunk_size).expect("chunk size u64");
        assert_eq!(
            chunks * u64::try_from(chunk_size).expect("chunk size u64"),
            TRANSFER_BYTES
        );
        let start_offset = 1u64;
        let file_size = TRANSFER_BYTES + start_offset;
        let offer_id = [0x91; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::FileRange {
                file_index: 0,
                start_offset,
            },
        };
        let meta = header.encode_meta().expect("meta");
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: file_size,
            },
            &header,
        )
        .expect("reply");
        let mut source = FileRangeSource {
            prefix: reply.clone(),
            prefix_pos: 0,
            pending: Vec::new(),
            pending_pos: 0,
            chunks_total: chunks,
            chunk_index: 0,
            digest: [0; 32],
        };
        let mut sink = CountingSink {
            total: 0,
            max_write: 0,
        };
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let started = Instant::now();
        relay_bulk(
            &mut source,
            &mut sink,
            &meta,
            TRANSFER_BYTES,
            false,
            &mut cancel,
        )
        .await
        .expect("500 MiB relay");
        let expected = u64::try_from(reply.len()).expect("reply len")
            + chunks * (9 + u64::try_from(chunk_size).expect("chunk size u64"))
            + 32;
        assert_eq!(sink.total, expected, "relay byte count mismatch");
        assert!(
            sink.max_write < 2 * 1024 * 1024,
            "relay write buffer grew to {} bytes",
            sink.max_write
        );
        println!(
            "lane4 500MiB relay: bytes={} max_write={} elapsed={:.2}s",
            sink.total,
            sink.max_write,
            started.elapsed().as_secs_f64()
        );
    }

    #[tokio::test]
    async fn fetch_rejects_closed_gate_before_opening_remote_stream() {
        let mut pair = connected_meshes().await;
        let bulk_a = Arc::new(BulkCoordinator::new(Some(pair.a_mesh.clone())));
        let offer_id = [0x97; 16];
        let header = lw::BulkFetchHeader {
            offer_id,
            mode: lw::BulkFetchMode::ManifestOnly,
        };
        let meta = header.encode_meta().expect("meta");
        let error = bulk_a
            .prepare_open(
                [0x98; 16],
                BulkStreamRole::FetchFromPeer {
                    peer_id: pair.b_peer,
                    offer_id,
                    lane: 4,
                    meta_cbor: meta,
                },
                1024,
                closed_gate_rx(),
            )
            .await
            .err()
            .expect("closed gate must reject");
        assert_eq!(error, "clipboard gate is closed");
        assert!(bulk_a.lock_active().is_empty());
        let unexpected = tokio::time::timeout(Duration::from_millis(150), async {
            loop {
                match pair.b_events.recv().await {
                    Some(MeshEvent::IncomingBulk { .. }) => return,
                    Some(_) => {}
                    None => return,
                }
            }
        })
        .await;
        assert!(
            unexpected.is_err(),
            "closed gate must not open a remote stream"
        );
    }

    #[tokio::test]
    async fn cancel_pending_serve_aborts_inbound_stream() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let mut notices = bulk_b.subscribe();
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x95; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 3, meta.clone())
            .await
            .expect("open lane 3");
        a_stream.finish_send().await.expect("finish request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 3).await;
        handle_incoming(
            IncomingBulk {
                peer_id: peer,
                lane: 3,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            open_gate_rx(),
            &bulk_b,
        )
        .await;
        let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
            .await
            .expect("notice timeout")
            .expect("notice");
        bulk_b
            .cancel_transfer(notice.transfer_id, CLOSE_USER_CANCELLED)
            .await;
        assert!(bulk_b.lock_pending().is_empty());
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        assert!(
            bulk_b
                .prepare_open(
                    notice.transfer_id,
                    BulkStreamRole::ServeOffer { offer_id },
                    1024,
                    gate_rx,
                )
                .await
                .is_err()
        );
        let raw = read_stream_to_end(&a_stream).await;
        let (decoded, rest) =
            lw::decode_clipboard_reply(&raw, &header).expect("decode decline reply");
        assert!(rest.is_empty());
        assert!(matches!(
            decoded,
            lw::ClipboardFetchReply::Rejected {
                code: lw::ClipboardRejectCode::NoSubscriber,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn control_serve_offer_upgrade_streams_response_without_half_close() {
        let mut pair = connected_meshes().await;
        let bulk_b = Arc::new(BulkCoordinator::new(Some(pair.b_mesh.clone())));
        let mut notices = bulk_b.subscribe();
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x96; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 4096,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let a_stream = pair
            .a_mesh
            .open_bulk_stream(pair.b_peer, 3, meta.clone())
            .await
            .expect("open lane 3");
        a_stream.finish_send().await.expect("finish request");
        let (peer, offer_id, event_meta, b_stream) = wait_incoming(&mut pair.b_events, 3).await;
        handle_incoming(
            IncomingBulk {
                peer_id: peer,
                lane: 3,
                offer_id,
                meta: event_meta,
                stream: b_stream,
            },
            true,
            open_gate_rx(),
            &bulk_b,
        )
        .await;
        let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
            .await
            .expect("notice timeout")
            .expect("notice");
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let (_dir, mut client, control_task) = spawn_control(bulk_b, gate_rx).await;
        let hello = client.handshake("test").await.expect("hello");
        assert!(hello.ok);
        client
            .write_json_line(&limina_ipc::Command::OpenBulkStream {
                transfer_id: notice.transfer_id,
                role: BulkStreamRole::ServeOffer { offer_id },
                max_bytes: 4096,
            })
            .await
            .expect("write serve offer");
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("reply line") > 0);
        let reply: Reply = serde_json::from_str(line.trim()).expect("reply json");
        assert!(reply.ok, "serve offer rejected: {}", reply.message);
        let (mut _client_read, mut client_write) = client.into_split();
        let data = b"served-bytes";
        let reply_bytes = lw::encode_clipboard_reply(
            &lw::ClipboardFetchReply::Ok {
                total_bytes: data.len() as u64,
            },
            &header,
        )
        .expect("reply");
        let mut expected = reply_bytes;
        expected.extend_from_slice(data);
        expected.extend_from_slice(&lw::blake3_digest(data));
        client_write
            .write_all(&expected)
            .await
            .expect("write response");
        client_write.flush().await.expect("flush response");
        control_task
            .await
            .expect("control task")
            .expect("control result");
        drop(client_write);
        let mut received = vec![0u8; expected.len()];
        a_stream
            .read_exact(&mut received)
            .await
            .expect("read response");
        assert_eq!(received, expected);
    }

    #[tokio::test]
    async fn clipboard_relay_rejects_tampered_digest_without_finishing_sink() {
        struct TrackingSink {
            total: u64,
            finished: bool,
        }
        impl BulkSink for TrackingSink {
            async fn write_all_bytes(&mut self, bytes: &[u8]) -> Result<(), u32> {
                self.total = self
                    .total
                    .checked_add(u64::try_from(bytes.len()).map_err(|_| CLOSE_PROTOCOL_VIOLATION)?)
                    .ok_or(CLOSE_PROTOCOL_VIOLATION)?;
                Ok(())
            }
            async fn finish(&mut self) -> Result<(), u32> {
                self.finished = true;
                Ok(())
            }
        }
        let header = lw::ClipboardFetchHeader {
            offer_id: [0x9b; 16],
            requested_mime: "text/plain".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let data = b"clipboard payload bytes";
        let reply = lw::encode_clipboard_reply(
            &lw::ClipboardFetchReply::Ok {
                total_bytes: u64::try_from(data.len()).expect("len"),
            },
            &header,
        )
        .expect("reply");
        let mut stream = reply.clone();
        stream.extend_from_slice(data);
        let digest = lw::blake3_digest(data);
        let digest_offset = stream.len();
        stream.extend_from_slice(&digest);
        if let Some(byte) = stream.get_mut(digest_offset) {
            *byte ^= 0x80;
        }
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let mut source = BytesSource {
            bytes: stream.clone(),
            pos: 0,
        };
        let mut sink = TrackingSink {
            total: 0,
            finished: false,
        };
        let error = relay_response(&mut source, &mut sink, 3, &meta, 1024, false, &mut cancel)
            .await
            .expect_err("tampered clipboard digest must fail");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
        assert!(
            !sink.finished,
            "tampered stream must not finish the local sink"
        );
        assert_eq!(
            sink.total,
            u64::try_from(reply.len() + data.len()).expect("forwarded len"),
            "only reply and payload may be forwarded before digest verification"
        );
    }

    struct StallSource;

    impl BulkSource for StallSource {
        async fn read_some(&mut self, _buf: &mut [u8]) -> Result<Option<usize>, u32> {
            std::future::pending().await
        }
    }

    struct StallSink;

    impl BulkSink for StallSink {
        async fn write_all_bytes(&mut self, _bytes: &[u8]) -> Result<(), u32> {
            std::future::pending().await
        }

        async fn finish(&mut self) -> Result<(), u32> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn relay_io_idle_timeout_and_cancellable_finish() {
        let mut source = StallSource;
        let mut sink = StallSink;
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let mut byte = [0u8; 1];
        let error = tokio::time::timeout(
            Duration::from_millis(500),
            read_exact_bytes_idle(
                &mut source,
                &mut byte,
                &mut cancel,
                Duration::from_millis(20),
            ),
        )
        .await
        .expect("idle timeout must fire")
        .expect_err("stalled source must time out");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);
        let error = tokio::time::timeout(
            Duration::from_millis(500),
            write_bytes_idle(&mut sink, &byte, &mut cancel, Duration::from_millis(20)),
        )
        .await
        .expect("idle timeout must fire")
        .expect_err("stalled sink must time out");
        assert_eq!(error, CLOSE_PROTOCOL_VIOLATION);

        let (gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let close_gate = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            gate_tx.send_modify(ClipboardGateState::close);
        };
        let finish = finish_sink(&mut sink, &mut cancel);
        let (result, ()) = tokio::join!(finish, close_gate);
        assert_eq!(
            result.expect_err("gate close must cancel finish"),
            CLOSE_GATE_CLOSED
        );
    }

    #[tokio::test]
    async fn relay_cancel_checks_pending_cancel_and_gate_epoch() {
        let (_cancel_tx, cancel_rx) = watch::channel(None);
        let (gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        gate_tx.send_modify(ClipboardGateState::close);
        gate_tx.send_modify(ClipboardGateState::open);
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            cancel.run(std::future::pending::<()>()),
        )
        .await
        .expect("epoch mismatch must abort immediately");
        assert_eq!(result.expect_err("epoch changed"), CLOSE_GATE_CLOSED);

        let (_cancel_tx, cancel_rx) = watch::channel(Some(CLOSE_USER_CANCELLED));
        let (_gate_tx, gate_rx) = watch::channel(ClipboardGateState::opened());
        let mut cancel = RelayCancel {
            cancel: cancel_rx,
            gate: gate_rx,
            gate_epoch: 0,
        };
        let result = cancel
            .run(std::future::pending::<()>())
            .await
            .expect_err("pre-set cancel must abort");
        assert_eq!(result, CLOSE_USER_CANCELLED);
    }

    #[tokio::test]
    async fn ipc_source_clean_eof_maps_to_user_cancelled() {
        let (_dir, server_read, _server_write, client_read, client_write) = ipc_halves().await;
        drop(client_write);
        drop(client_read);
        let mut source = IpcSource { read: server_read };
        let mut buf = [0u8; 16];
        let error = source
            .read_some(&mut buf)
            .await
            .expect_err("clean EOF is a local cancellation");
        assert_eq!(error, CLOSE_USER_CANCELLED);
    }
}
