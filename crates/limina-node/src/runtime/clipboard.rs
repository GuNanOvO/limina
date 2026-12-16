use super::*;

use std::time::{Duration, Instant};

use limina_proto::{CLIPBOARD_MAX_BYTES, ClipboardKind, ClipboardOffer};

const CLIPBOARD_ACTIVE_LIMIT: usize = 64;
const CLIPBOARD_INCOMING_LIMIT: usize = 8;
pub(super) const CLIPBOARD_INCOMING_BYTES_LIMIT: usize = CLIPBOARD_MAX_BYTES * 2;
const CLIPBOARD_INCOMING_TTL: Duration = Duration::from_secs(30);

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
    pub(super) dedupe: ClipboardDedupe,
    pub(super) active: HashMap<[u8; 16], PeerId>,
    pub(super) incoming: HashMap<[u8; 16], PendingRemoteClipboard>,
}

impl ClipboardCoordinator {
    pub(super) fn new(
        local: PeerId,
        mesh: MeshHandle,
        enabled: bool,
        tx: broadcast::Sender<ClipboardMessage>,
    ) -> Self {
        Self {
            local,
            mesh,
            enabled,
            tx,
            dedupe: ClipboardDedupe::default(),
            active: HashMap::new(),
            incoming: HashMap::new(),
        }
    }

    fn remember_transfer(&mut self, transfer_id: [u8; 16], owner: PeerId) {
        if !self.active.contains_key(&transfer_id) && self.active.len() >= CLIPBOARD_ACTIVE_LIMIT {
            if let Some(oldest) = self.active.keys().next().copied() {
                self.active.remove(&oldest);
                self.incoming.remove(&oldest);
            }
        }
        self.active.insert(transfer_id, owner);
    }

    fn forget_transfer(&mut self, transfer_id: [u8; 16]) {
        self.active.remove(&transfer_id);
        self.incoming.remove(&transfer_id);
    }

    fn drop_owned_transfer(&mut self, transfer_id: [u8; 16], owner: PeerId) -> bool {
        let owns_active = self.active.get(&transfer_id) == Some(&owner);
        let owns_pending = self
            .incoming
            .get(&transfer_id)
            .is_some_and(|pending| pending.owner == owner);
        if owns_active {
            self.active.remove(&transfer_id);
        }
        if owns_active || owns_pending {
            self.incoming.remove(&transfer_id);
        }
        owns_active
    }

    fn incoming_bytes(&self) -> usize {
        self.incoming
            .values()
            .map(|pending| pending.data.len())
            .fold(0usize, usize::saturating_add)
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
        }
    }

    pub(super) async fn on_local(&mut self, mut message: ClipboardMessage) {
        if !self.enabled {
            return;
        }
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_transfer(transfer_id, self.local);
            tracing::warn!(target: "limina_node::runtime", "rejecting invalid local clipboard payload");
            return;
        }
        match &mut message {
            ClipboardMessage::Offer(offer) => {
                if clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    self.drop_owned_transfer(offer.transfer_id, self.local);
                    tracing::warn!(target: "limina_node::runtime", "dropping local clipboard offer with password-manager MIME");
                    return;
                }
                // The local bridge is not authoritative for its own peer id.
                offer.origin = self.local;
                if self.active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", "dropping duplicate local clipboard offer");
                    return;
                }
                if !self.dedupe.observe(offer) {
                    return;
                }
                self.remember_transfer(offer.transfer_id, self.local);
                self.incoming.remove(&offer.transfer_id);
            }
            ClipboardMessage::Chunk(chunk)
                if self.active.get(&chunk.transfer_id) != Some(&self.local) =>
            {
                return;
            }
            ClipboardMessage::Complete { transfer_id }
            | ClipboardMessage::Cancel { transfer_id, .. }
                if self.active.get(transfer_id) == Some(&self.local) =>
            {
                self.forget_transfer(*transfer_id);
            }
            ClipboardMessage::Complete { .. } => return,
            ClipboardMessage::Cancel { transfer_id, .. } => {
                // A local bridge may cancel an inbound remote transfer after
                // its assembly times out; Cancel carries no payload.
                if !self.active.contains_key(transfer_id) {
                    return;
                }
                self.forget_transfer(*transfer_id);
            }
            ClipboardMessage::Chunk(_) => {}
        }
        self.mesh
            .broadcast(MeshMessage::Clipboard { message })
            .await;
    }

    pub(super) async fn on_remote(&mut self, peer: PeerId, message: ClipboardMessage) {
        if !self.enabled {
            return;
        }
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_transfer(transfer_id, peer);
            tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid remote clipboard payload");
            return;
        }
        let now = Instant::now();
        self.expire_incoming(now);
        match &message {
            ClipboardMessage::Offer(offer) => {
                if offer.origin != peer
                    || clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid clipboard offer");
                    self.drop_owned_transfer(offer.transfer_id, peer);
                    return;
                }
                if self.active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping duplicate clipboard offer for active transfer");
                    return;
                }
                if !self.dedupe.observe_at(offer, now) {
                    return;
                }
                self.remember_transfer(offer.transfer_id, peer);
                self.incoming.remove(&offer.transfer_id);
                if offer.kind == ClipboardKind::Text
                    && offer.files.is_empty()
                    && is_text_clipboard_mime(&offer.mime)
                    && offer.total > 0
                {
                    if self.incoming.len() >= CLIPBOARD_INCOMING_LIMIT {
                        if let Some(oldest) = self.incoming.keys().next().copied() {
                            self.forget_transfer(oldest);
                        }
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
                    return;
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
                    return;
                }
            }
            ClipboardMessage::Complete { transfer_id } => {
                if self.active.get(transfer_id) != Some(&peer) {
                    return;
                }
                let pending_hash = self
                    .incoming
                    .get(transfer_id)
                    .map(|pending| pending.offer.sha256);
                if let Some(hash) = pending_hash {
                    self.dedupe.note_echo_at(hash, now);
                }
                self.active.remove(transfer_id);
                self.incoming.remove(transfer_id);
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                let owned_inbound = self.active.get(transfer_id) == Some(&peer);
                let owned_outbound = self.active.get(transfer_id) == Some(&self.local);
                if !owned_inbound && !owned_outbound {
                    return;
                }
                self.forget_transfer(*transfer_id);
            }
        }
        // Do not relay a remote clipboard back into the mesh: the bridge only
        // applies it locally, and the hash latch prevents a copy loop.
        let _ = self.tx.send(message);
    }
}
