use super::*;

use std::time::{Duration, Instant};

use crate::bulk::ClipboardGateState;

use limina_proto::{CLIPBOARD_MAX_BYTES, ClipboardKind, ClipboardOffer};
use tokio::sync::watch;

const CLIPBOARD_ACTIVE_LIMIT: usize = 64;
const CLIPBOARD_INCOMING_LIMIT: usize = 8;
pub(super) const CLIPBOARD_INCOMING_BYTES_LIMIT: usize = CLIPBOARD_MAX_BYTES * 2;
const CLIPBOARD_INCOMING_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
struct ActiveTransferMeta {
    owner: PeerId,
    hash: [u8; 32],
    deadline: Instant,
}

pub(super) struct PendingRemoteClipboard {
    pub(super) owner: PeerId,
    pub(super) offer: ClipboardOffer,
    pub(super) data: Vec<u8>,
    pub(super) deadline: Instant,
}

fn is_text_clipboard_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

pub(super) struct ClipboardCoordinator {
    pub(super) local: PeerId,
    pub(super) mesh: MeshHandle,
    pub(super) enabled: bool,
    pub(super) tx: broadcast::Sender<ClipboardMessage>,
    pub(super) bulk: Arc<crate::bulk::BulkCoordinator>,
    pub(super) dedupe: ClipboardDedupe,
    pub(super) active: HashMap<[u8; 16], PeerId>,
    pub(super) incoming: HashMap<[u8; 16], PendingRemoteClipboard>,
    active_meta: HashMap<[u8; 16], ActiveTransferMeta>,
    gate: watch::Sender<ClipboardGateState>,
    gate_closed: bool,
}

impl ClipboardCoordinator {
    pub(super) fn new(
        local: PeerId,
        mesh: MeshHandle,
        enabled: bool,
        tx: broadcast::Sender<ClipboardMessage>,
        gate: watch::Sender<ClipboardGateState>,
        bulk: Arc<crate::bulk::BulkCoordinator>,
    ) -> Self {
        let gate_closed = !gate.borrow().open;
        Self {
            local,
            mesh,
            enabled,
            tx,
            bulk,
            dedupe: ClipboardDedupe::default(),
            active: HashMap::new(),
            incoming: HashMap::new(),
            active_meta: HashMap::new(),
            gate,
            gate_closed,
        }
    }

    fn remember_transfer(
        &mut self,
        transfer_id: [u8; 16],
        owner: PeerId,
        hash: [u8; 32],
        now: Instant,
    ) {
        if !self.active.contains_key(&transfer_id)
            && self.active.len() >= CLIPBOARD_ACTIVE_LIMIT
            && let Some(oldest) = self.active.keys().next().copied()
        {
            self.forget_transfer(oldest);
        }
        self.active.insert(transfer_id, owner);
        self.active_meta.insert(
            transfer_id,
            ActiveTransferMeta {
                owner,
                hash,
                deadline: now + CLIPBOARD_INCOMING_TTL,
            },
        );
    }

    fn forget_transfer(&mut self, transfer_id: [u8; 16]) {
        self.active.remove(&transfer_id);
        self.incoming.remove(&transfer_id);
        self.active_meta.remove(&transfer_id);
    }

    fn drop_owned_transfer(&mut self, transfer_id: [u8; 16], owner: PeerId) -> bool {
        let owns_active = self.active.get(&transfer_id) == Some(&owner);
        let owns_pending = self
            .incoming
            .get(&transfer_id)
            .is_some_and(|pending| pending.owner == owner);
        let owns_meta = self
            .active_meta
            .get(&transfer_id)
            .is_some_and(|meta| meta.owner == owner);
        if owns_active {
            self.active.remove(&transfer_id);
        }
        if owns_active || owns_pending || owns_meta {
            self.incoming.remove(&transfer_id);
            self.active_meta.remove(&transfer_id);
        }
        owns_active
    }

    fn transfer_hash(&self, transfer_id: &[u8; 16]) -> Option<[u8; 32]> {
        self.incoming
            .get(transfer_id)
            .map(|pending| pending.offer.sha256)
            .or_else(|| self.active_meta.get(transfer_id).map(|meta| meta.hash))
    }

    fn incoming_bytes(&self) -> usize {
        self.incoming
            .values()
            .map(|pending| pending.data.len())
            .fold(0usize, usize::saturating_add)
    }

    /// Discard every in-flight clipboard transfer and its metadata without
    /// broadcasting anything. Returns true when queued egress/subscription
    /// traffic must be purged because the gate transitioned or transfers were
    /// dropped. Dedupe windows are cleared too so a later legitimate capture
    /// of the same payload is not falsely suppressed by pre-gate state.
    pub(super) fn close_for_gate(&mut self) -> bool {
        let had_transfers =
            !self.active.is_empty() || !self.incoming.is_empty() || !self.active_meta.is_empty();
        let was_open = !self.gate_closed;
        self.active.clear();
        self.incoming.clear();
        self.active_meta.clear();
        self.dedupe.clear();
        self.gate_closed = true;
        let notify = was_open || had_transfers;
        if notify {
            self.gate.send_modify(ClipboardGateState::close);
        }
        self.bulk.abort_all(limina_mesh::CLOSE_GATE_CLOSED);
        notify
    }

    pub(super) fn open_gate(&mut self) {
        let state_open = self.gate.borrow().open;
        if self.gate_closed || !state_open {
            self.gate_closed = false;
            if !state_open {
                self.gate.send_modify(ClipboardGateState::open);
            }
        }
    }

    pub(super) fn gate_receiver(&self) -> watch::Receiver<ClipboardGateState> {
        self.gate.subscribe()
    }

    pub(super) fn expire_incoming(&mut self, now: Instant) {
        let mut expired = Vec::new();
        self.incoming.retain(|transfer_id, pending| {
            if now <= pending.deadline {
                true
            } else {
                expired.push((*transfer_id, pending.owner));
                false
            }
        });
        for (transfer_id, owner) in expired {
            if self.active.get(&transfer_id) == Some(&owner) {
                self.active.remove(&transfer_id);
            }
            if self
                .active_meta
                .get(&transfer_id)
                .is_some_and(|meta| meta.owner == owner)
            {
                self.active_meta.remove(&transfer_id);
            }
        }
        let mut expired_active = Vec::new();
        self.active_meta.retain(|transfer_id, meta| {
            if now <= meta.deadline {
                true
            } else {
                expired_active.push((*transfer_id, meta.owner));
                false
            }
        });
        for (transfer_id, owner) in expired_active {
            if self.active.get(&transfer_id) == Some(&owner) {
                self.active.remove(&transfer_id);
            }
            if self
                .incoming
                .get(&transfer_id)
                .is_some_and(|pending| pending.owner == owner)
            {
                self.incoming.remove(&transfer_id);
            }
        }
    }

    pub(super) async fn on_local(&mut self, message: ClipboardMessage) {
        let Some(message) = self.prepare_local(message, Instant::now()) else {
            return;
        };
        self.mesh
            .broadcast(MeshMessage::Clipboard { message })
            .await;
    }

    fn prepare_local(
        &mut self,
        mut message: ClipboardMessage,
        now: Instant,
    ) -> Option<ClipboardMessage> {
        if !self.enabled {
            return None;
        }
        self.open_gate();
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_transfer(transfer_id, self.local);
            tracing::warn!(target: "limina_node::runtime", "rejecting invalid local clipboard payload");
            return None;
        }
        match &mut message {
            ClipboardMessage::Offer(offer) => {
                if clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    self.drop_owned_transfer(offer.transfer_id, self.local);
                    tracing::warn!(target: "limina_node::runtime", "dropping local clipboard offer with password-manager MIME");
                    return None;
                }
                // The local bridge is not authoritative for its own peer id.
                offer.origin = self.local;
                if self.active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", "dropping duplicate local clipboard offer");
                    return None;
                }
                if !self.dedupe.observe_at(offer, now) {
                    return None;
                }
                let transfer_id = offer.transfer_id;
                let hash = offer.sha256;
                self.remember_transfer(transfer_id, self.local, hash, now);
                self.incoming.remove(&transfer_id);
            }
            ClipboardMessage::Chunk(chunk)
                if self.active.get(&chunk.transfer_id) != Some(&self.local) =>
            {
                return None;
            }
            ClipboardMessage::Complete { transfer_id } => {
                if self.active.get(transfer_id) != Some(&self.local) {
                    return None;
                }
                let hash = self.transfer_hash(transfer_id);
                self.forget_transfer(*transfer_id);
                if let Some(hash) = hash {
                    self.dedupe.note_echo_for_transfer(*transfer_id, hash, now);
                }
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                // A local bridge may cancel an inbound remote transfer after
                // its assembly times out; Cancel carries no payload.
                if !self.active.contains_key(transfer_id) {
                    return None;
                }
                let hash = self.transfer_hash(transfer_id);
                self.forget_transfer(*transfer_id);
                if let Some(hash) = hash {
                    self.dedupe.forget_echo_for_transfer(*transfer_id, hash);
                }
            }
            ClipboardMessage::Chunk(_) => {}
        }
        Some(message)
    }

    pub(super) async fn on_remote(&mut self, peer: PeerId, message: ClipboardMessage) {
        let Some(message) = self.process_remote(peer, message, Instant::now()) else {
            return;
        };
        // Do not relay a remote clipboard back into the mesh: the bridge only
        // applies it locally, and the hash latch prevents a copy loop.
        let _ = self.tx.send(message);
    }

    fn process_remote(
        &mut self,
        peer: PeerId,
        message: ClipboardMessage,
        now: Instant,
    ) -> Option<ClipboardMessage> {
        if !self.enabled {
            return None;
        }
        self.open_gate();
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_transfer(transfer_id, peer);
            tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid remote clipboard payload");
            return None;
        }
        self.expire_incoming(now);
        match &message {
            ClipboardMessage::Offer(offer) => {
                if offer.origin != peer
                    || clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid clipboard offer");
                    self.drop_owned_transfer(offer.transfer_id, peer);
                    return None;
                }
                if self.active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping duplicate clipboard offer for active transfer");
                    return None;
                }
                if !self.dedupe.observe_at(offer, now) {
                    return None;
                }
                self.remember_transfer(offer.transfer_id, peer, offer.sha256, now);
                self.incoming.remove(&offer.transfer_id);
                if offer.kind == ClipboardKind::Text
                    && offer.files.is_empty()
                    && is_text_clipboard_mime(&offer.mime)
                    && offer.total > 0
                {
                    if self.incoming.len() >= CLIPBOARD_INCOMING_LIMIT
                        && let Some(oldest) = self.incoming.keys().next().copied()
                    {
                        self.forget_transfer(oldest);
                    }
                    self.incoming.insert(
                        offer.transfer_id,
                        PendingRemoteClipboard {
                            owner: peer,
                            offer: offer.clone(),
                            data: Vec::new(),
                            deadline: now + CLIPBOARD_INCOMING_TTL,
                        },
                    );
                }
            }
            ClipboardMessage::Chunk(chunk) => {
                if self.active.get(&chunk.transfer_id) != Some(&peer) {
                    return None;
                }
                let incoming_bytes = self.incoming_bytes();
                let mut invalid = false;
                if let Some(pending) = self.incoming.get_mut(&chunk.transfer_id) {
                    if pending.owner != peer || now > pending.deadline {
                        invalid = true;
                    } else {
                        let expected = pending.data.len();
                        let next = expected.checked_add(chunk.data.len());
                        let other_bytes = incoming_bytes.saturating_sub(expected);
                        if chunk.offset as usize != expected
                            || next.is_none_or(|next| {
                                next > pending.offer.total as usize
                                    || next > CLIPBOARD_MAX_BYTES
                                    || other_bytes.saturating_add(next)
                                        > CLIPBOARD_INCOMING_BYTES_LIMIT
                            })
                        {
                            invalid = true;
                        } else if let Some(next) = next {
                            pending.data.reserve(next - expected);
                            pending.data.extend_from_slice(&chunk.data);
                        }
                    }
                }
                if invalid {
                    self.forget_transfer(chunk.transfer_id);
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid or out-of-order clipboard chunk");
                    return None;
                }
            }
            ClipboardMessage::Complete { transfer_id } => {
                if self.active.get(transfer_id) != Some(&peer) {
                    return None;
                }
                let hash = self.transfer_hash(transfer_id);
                self.forget_transfer(*transfer_id);
                if let Some(hash) = hash {
                    self.dedupe.note_echo_for_transfer(*transfer_id, hash, now);
                }
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                let owned_inbound = self.active.get(transfer_id) == Some(&peer);
                let owned_outbound = self.active.get(transfer_id) == Some(&self.local);
                if !owned_inbound && !owned_outbound {
                    return None;
                }
                let hash = self.transfer_hash(transfer_id);
                self.forget_transfer(*transfer_id);
                if let Some(hash) = hash {
                    self.dedupe.forget_echo_for_transfer(*transfer_id, hash);
                }
            }
        }
        Some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use limina_config::{Identity, PeerStore};
    use limina_mesh::start as start_mesh;
    use tokio::sync::{broadcast, mpsc};

    async fn test_coordinator() -> (
        ClipboardCoordinator,
        tempfile::TempDir,
        mpsc::Receiver<limina_mesh::MeshEvent>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let identity = Arc::new(Identity::load_or_create(&config_dir).expect("identity"));
        let local = identity.peer_id();
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let (mesh_tx, mesh_rx) = mpsc::channel(64);
        let mesh = start_mesh(
            identity,
            "clipboard-test".to_owned(),
            "__inactive__".to_owned(),
            store,
            "127.0.0.1:0".parse().expect("listen address"),
            None,
            mesh_tx,
        )
        .await
        .expect("mesh starts on loopback");
        let (tx, _rx) = broadcast::channel(16);
        let (gate, _gate_rx) = watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let coordinator = ClipboardCoordinator::new(local, mesh, true, tx, gate, bulk);
        (coordinator, dir, mesh_rx)
    }

    fn clipboard_offer(
        id: [u8; 16],
        origin: PeerId,
        kind: ClipboardKind,
        hash: [u8; 32],
    ) -> ClipboardMessage {
        let (mime, mimes) = match kind {
            ClipboardKind::Text => ("text/plain", vec!["text/plain".to_owned()]),
            ClipboardKind::Image => ("image/png", vec!["image/png".to_owned()]),
            ClipboardKind::Files => ("text/uri-list", vec!["text/uri-list".to_owned()]),
        };
        ClipboardMessage::Offer(ClipboardOffer {
            transfer_id: id,
            origin,
            kind,
            mime: mime.to_owned(),
            mimes,
            total: 4,
            sha256: hash,
            files: Vec::new(),
        })
    }

    #[tokio::test]
    async fn slow_image_complete_refreshes_echo_and_suppresses_local_echo() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let local = coordinator.local;
        let peer = PeerId([0x91; 16]);
        let image_id = [0x31; 16];
        let echo_id = [0x32; 16];
        let hash = [0xab; 32];
        let start = Instant::now();

        let offer = clipboard_offer(image_id, peer, ClipboardKind::Image, hash);
        assert!(matches!(
            coordinator.process_remote(peer, offer, start),
            Some(ClipboardMessage::Offer(_))
        ));
        let chunk = ClipboardMessage::Chunk(limina_proto::ClipboardChunk {
            transfer_id: image_id,
            offset: 0,
            data: vec![1, 2, 3, 4],
        });
        assert!(
            coordinator
                .process_remote(peer, chunk, start + Duration::from_secs(3))
                .is_some()
        );
        assert!(
            coordinator
                .process_remote(
                    peer,
                    ClipboardMessage::Complete {
                        transfer_id: image_id,
                    },
                    start + Duration::from_secs(3),
                )
                .is_some()
        );
        assert!(!coordinator.active.contains_key(&image_id));
        assert!(!coordinator.active_meta.contains_key(&image_id));

        let echo = clipboard_offer(echo_id, local, ClipboardKind::Image, hash);
        assert!(
            coordinator
                .prepare_local(echo, start + Duration::from_millis(3200))
                .is_none(),
            "immediate local echo after slow image completion must not broadcast"
        );
        assert!(!coordinator.active.contains_key(&echo_id));
        assert!(!coordinator.active_meta.contains_key(&echo_id));
    }

    #[tokio::test]
    async fn expired_active_metadata_drops_image_and_files_transfers() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let peer = PeerId([0x92; 16]);
        let image_id = [0x41; 16];
        let files_id = [0x42; 16];
        let start = Instant::now();

        for (id, kind, hash) in [
            (image_id, ClipboardKind::Image, [0x11; 32]),
            (files_id, ClipboardKind::Files, [0x22; 32]),
        ] {
            let offer = clipboard_offer(id, peer, kind, hash);
            assert!(
                coordinator.process_remote(peer, offer, start).is_some(),
                "valid {kind:?} offer must activate"
            );
            assert!(coordinator.active.contains_key(&id));
            assert!(coordinator.active_meta.contains_key(&id));
        }

        let later = start + Duration::from_secs(31);
        coordinator.expire_incoming(later);
        assert!(!coordinator.active.contains_key(&image_id));
        assert!(!coordinator.active.contains_key(&files_id));
        assert!(coordinator.active_meta.is_empty());
        assert!(coordinator.incoming.is_empty());

        for id in [image_id, files_id] {
            assert!(
                coordinator
                    .process_remote(peer, ClipboardMessage::Complete { transfer_id: id }, later)
                    .is_none(),
                "late completion for expired metadata must be dropped"
            );
        }
        assert!(coordinator.active_meta.is_empty());
    }

    #[tokio::test]
    async fn slow_local_files_complete_refreshes_echo_window() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let local = coordinator.local;
        let id = [0x51; 16];
        let echo_id = [0x52; 16];
        let hash = [0x33; 32];
        let start = Instant::now();

        let offer = clipboard_offer(id, local, ClipboardKind::Files, hash);
        assert!(matches!(
            coordinator.prepare_local(offer, start),
            Some(ClipboardMessage::Offer(_))
        ));
        assert!(
            coordinator
                .prepare_local(
                    ClipboardMessage::Complete { transfer_id: id },
                    start + Duration::from_secs(3),
                )
                .is_some()
        );
        assert!(!coordinator.active.contains_key(&id));

        let echo = clipboard_offer(echo_id, local, ClipboardKind::Files, hash);
        assert!(
            coordinator
                .prepare_local(echo, start + Duration::from_millis(3200))
                .is_none(),
            "slow local completion must refresh echo protection for files too"
        );
        assert!(!coordinator.active.contains_key(&echo_id));
    }

    #[tokio::test]
    async fn cancel_allows_retry_offer_with_fresh_transfer_id_same_hash() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let local = coordinator.local;
        let peer = PeerId([0x93; 16]);
        let old_id = [0x61; 16];
        let new_id = [0x62; 16];
        let hash = [0x44; 32];
        let start = Instant::now();

        let offer = clipboard_offer(old_id, peer, ClipboardKind::Image, hash);
        assert!(coordinator.process_remote(peer, offer, start).is_some());
        assert!(
            coordinator
                .process_remote(
                    peer,
                    ClipboardMessage::Cancel {
                        transfer_id: old_id,
                        reason: "retry".to_owned(),
                    },
                    start + Duration::from_millis(10),
                )
                .is_some()
        );
        let retry = clipboard_offer(new_id, peer, ClipboardKind::Image, hash);
        assert!(
            coordinator
                .process_remote(peer, retry, start + Duration::from_millis(20))
                .is_some(),
            "retry offer after cancel must not be dropped by the old echo window"
        );
        assert!(coordinator.active.contains_key(&new_id));

        let local_old = [0x63; 16];
        let local_new = [0x64; 16];
        let local_hash = [0x45; 32];
        let offer = clipboard_offer(local_old, local, ClipboardKind::Image, local_hash);
        assert!(coordinator.prepare_local(offer, start).is_some());
        assert!(
            coordinator
                .prepare_local(
                    ClipboardMessage::Cancel {
                        transfer_id: local_old,
                        reason: "retry".to_owned(),
                    },
                    start + Duration::from_millis(10),
                )
                .is_some()
        );
        let retry = clipboard_offer(local_new, local, ClipboardKind::Image, local_hash);
        assert!(
            coordinator
                .prepare_local(retry, start + Duration::from_millis(20))
                .is_some(),
            "local retry after cancel must use a fresh transfer id and succeed"
        );
        assert!(coordinator.active.contains_key(&local_new));
    }

    #[tokio::test]
    async fn gate_clear_resets_dedupe_and_advances_gate_watch() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let local = coordinator.local;
        let mut gate_rx = coordinator.gate.subscribe();
        let first_id = [0x71; 16];
        let second_id = [0x72; 16];
        let hash = [0x5a; 32];
        let start = Instant::now();
        let offer = clipboard_offer(first_id, local, ClipboardKind::Text, hash);
        assert!(coordinator.prepare_local(offer, start).is_some());
        coordinator.close_for_gate();
        assert!(gate_rx.has_changed().unwrap_or(false));
        let _ = gate_rx.borrow_and_update();
        // Dedupe was cleared: the same payload is accepted again after the
        // gate reopen rather than being suppressed as a stale echo.
        let retry = clipboard_offer(second_id, local, ClipboardKind::Text, hash);
        assert!(
            coordinator
                .prepare_local(retry, start + Duration::from_millis(10))
                .is_some(),
            "gate clear must reset dedupe windows"
        );
    }

    #[tokio::test]
    async fn prepare_local_and_remote_publish_open_gate_state() {
        let (mut coordinator, _dir, _mesh_rx) = test_coordinator().await;
        let mut gate_rx = coordinator.gate.subscribe();
        coordinator.close_for_gate();
        let _ = gate_rx.borrow_and_update();
        assert!(!gate_rx.borrow().open);
        let local = coordinator.local;
        let offer = clipboard_offer([0x73; 16], local, ClipboardKind::Text, [0x5b; 32]);
        assert!(coordinator.prepare_local(offer, Instant::now()).is_some());
        assert!(gate_rx.has_changed().unwrap_or(false));
        assert!(gate_rx.borrow_and_update().open);

        coordinator.close_for_gate();
        let _ = gate_rx.borrow_and_update();
        let peer = PeerId([0x74; 16]);
        let remote = clipboard_offer([0x75; 16], peer, ClipboardKind::Text, [0x5c; 32]);
        assert!(
            coordinator
                .process_remote(peer, remote, Instant::now())
                .is_some()
        );
        assert!(gate_rx.has_changed().unwrap_or(false));
        assert!(gate_rx.borrow_and_update().open);
    }
}
