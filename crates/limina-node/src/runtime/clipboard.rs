use super::*;

use std::time::{Duration, Instant};

use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardKind, ClipboardOffer,
};
use sha2::{Digest, Sha256};

const CLIPBOARD_ACTIVE_LIMIT: usize = 64;
const CLIPBOARD_INCOMING_LIMIT: usize = 8;
pub(super) const CLIPBOARD_INCOMING_BYTES_LIMIT: usize = CLIPBOARD_MAX_BYTES * 2;
const CLIPBOARD_INCOMING_TTL: Duration = Duration::from_secs(30);
pub(super) const CLIPBOARD_APPLIED_TTL: Duration = Duration::from_secs(3);
const CLIPBOARD_APPLIED_HASH_LIMIT: usize = 64;

pub(super) struct PendingRemoteClipboard {
    pub(super) owner: PeerId,
    pub(super) offer: ClipboardOffer,
    pub(super) data: Vec<u8>,
    pub(super) deadline: Instant,
}

fn clipboard_sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn is_text_clipboard_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

impl Runtime {
    fn remember_clipboard_transfer(&mut self, transfer_id: [u8; 16], owner: PeerId) {
        if !self.clipboard_active.contains_key(&transfer_id)
            && self.clipboard_active.len() >= CLIPBOARD_ACTIVE_LIMIT
        {
            if let Some(oldest) = self.clipboard_active.keys().next().copied() {
                self.clipboard_active.remove(&oldest);
                self.clipboard_incoming.remove(&oldest);
            }
        }
        self.clipboard_active.insert(transfer_id, owner);
    }

    fn forget_clipboard_transfer(&mut self, transfer_id: [u8; 16]) {
        self.clipboard_active.remove(&transfer_id);
        self.clipboard_incoming.remove(&transfer_id);
    }

    fn drop_owned_clipboard_transfer(&mut self, transfer_id: [u8; 16], owner: PeerId) -> bool {
        let owns_active = self.clipboard_active.get(&transfer_id) == Some(&owner);
        let owns_pending = self
            .clipboard_incoming
            .get(&transfer_id)
            .is_some_and(|pending| pending.owner == owner);
        if owns_active {
            self.clipboard_active.remove(&transfer_id);
        }
        if owns_active || owns_pending {
            self.clipboard_incoming.remove(&transfer_id);
        }
        owns_active
    }

    fn incoming_clipboard_bytes(&self) -> usize {
        self.clipboard_incoming
            .values()
            .map(|pending| pending.data.len())
            .fold(0usize, usize::saturating_add)
    }

    fn expire_applied_clipboard_hashes(&mut self, now: Instant) {
        while self.clipboard_applied.front().is_some_and(|(_, recorded)| {
            now.saturating_duration_since(*recorded) >= CLIPBOARD_APPLIED_TTL
        }) {
            self.clipboard_applied.pop_front();
        }
    }

    fn remember_applied_clipboard_hash(&mut self, hash: [u8; 32]) {
        let now = Instant::now();
        self.expire_applied_clipboard_hashes(now);
        self.clipboard_applied.retain(|(seen, _)| *seen != hash);
        if self.clipboard_applied.len() >= CLIPBOARD_APPLIED_HASH_LIMIT {
            self.clipboard_applied.pop_front();
        }
        self.clipboard_applied.push_back((hash, now));
    }

    fn take_applied_clipboard_hash(&mut self, hash: &[u8; 32]) -> bool {
        self.expire_applied_clipboard_hashes(Instant::now());
        let Some(index) = self
            .clipboard_applied
            .iter()
            .position(|(seen, _)| seen == hash)
        else {
            return false;
        };
        self.clipboard_applied.remove(index);
        true
    }

    pub(super) fn expire_clipboard_incoming(&mut self, now: Instant) {
        let mut expired = Vec::new();
        self.clipboard_incoming.retain(|transfer_id, pending| {
            if now <= pending.deadline {
                true
            } else {
                expired.push((*transfer_id, pending.owner));
                false
            }
        });
        for (transfer_id, owner) in expired {
            if self.clipboard_active.get(&transfer_id) == Some(&owner) {
                self.clipboard_active.remove(&transfer_id);
            }
        }
    }

    async fn write_remote_text_to_helper(&mut self, pending: PendingRemoteClipboard) {
        if pending.data.len() != pending.offer.total as usize
            || clipboard_sha256(&pending.data) != pending.offer.sha256
        {
            tracing::warn!(target: "limina_node::runtime", "dropping invalid remote clipboard text");
            return;
        }
        let Ok(text) = String::from_utf8(pending.data) else {
            tracing::warn!(target: "limina_node::runtime", "dropping non-UTF-8 remote clipboard text");
            return;
        };
        if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
            return;
        }
        if cfg!(windows) {
            return;
        }
        if !send_helper(&self.helper, HelperCommand::ClipboardWrite(text)).await {
            tracing::warn!(target: "limina_node::runtime", "no helper available for remote clipboard text");
            return;
        }
        self.remember_applied_clipboard_hash(pending.offer.sha256);
    }

    /// Forward text captured by a helper into the normal mesh clipboard
    /// transfer path. Text just applied from a remote peer is suppressed once
    /// within the short echo window so the helper's clipboard notification
    /// does not echo back, while a later deliberate re-copy still syncs.
    pub(super) async fn on_helper_clipboard_text(&mut self, text: String) -> bool {
        if !self.clipboard_enabled {
            return false;
        }
        if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
            tracing::warn!(target: "limina_node::runtime", "rejecting invalid helper clipboard text");
            return false;
        }
        self.expire_clipboard_incoming(Instant::now());
        let bytes = text.as_bytes();
        let digest = clipboard_sha256(bytes);
        if self.take_applied_clipboard_hash(&digest) {
            return false;
        }
        let mut offer = None;
        for _ in 0..8 {
            let mut transfer_id = [0u8; 16];
            if getrandom::getrandom(&mut transfer_id).is_err() {
                return false;
            }
            if self.clipboard_active.contains_key(&transfer_id) {
                continue;
            }
            let candidate = ClipboardOffer {
                transfer_id,
                origin: self.local,
                kind: ClipboardKind::Text,
                mime: "text/plain;charset=utf-8".to_owned(),
                mimes: vec![
                    "text/plain;charset=utf-8".to_owned(),
                    "UTF8_STRING".to_owned(),
                    "text/plain".to_owned(),
                ],
                total: bytes.len() as u32,
                sha256: digest,
                files: Vec::new(),
            };
            if !ClipboardMessage::Offer(candidate.clone()).validate()
                || clipboard_offer_is_sensitive(&candidate.mimes)
                || limina_proto::is_sensitive_clipboard_mime(&candidate.mime)
            {
                return false;
            }
            if !self.clipboard_dedupe.observe(&candidate) {
                return false;
            }
            offer = Some(candidate);
            break;
        }
        let Some(offer) = offer else {
            return false;
        };
        let transfer_id = offer.transfer_id;
        self.remember_clipboard_transfer(transfer_id, self.local);
        self.clipboard_incoming.remove(&transfer_id);
        self.mesh
            .broadcast(MeshMessage::Clipboard {
                message: ClipboardMessage::Offer(offer),
            })
            .await;
        for (index, chunk) in bytes.chunks(CLIPBOARD_CHUNK_BYTES).enumerate() {
            self.mesh
                .broadcast(MeshMessage::Clipboard {
                    message: ClipboardMessage::Chunk(ClipboardChunk {
                        transfer_id,
                        offset: (index * CLIPBOARD_CHUNK_BYTES) as u32,
                        data: chunk.to_vec(),
                    }),
                })
                .await;
        }
        self.forget_clipboard_transfer(transfer_id);
        self.mesh
            .broadcast(MeshMessage::Clipboard {
                message: ClipboardMessage::Complete { transfer_id },
            })
            .await;
        true
    }

    pub(super) async fn on_clipboard_local(&mut self, mut message: ClipboardMessage) {
        if !self.clipboard_enabled {
            return;
        }
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_clipboard_transfer(transfer_id, self.local);
            tracing::warn!(target: "limina_node::runtime", "rejecting invalid local clipboard payload");
            return;
        }
        match &mut message {
            ClipboardMessage::Offer(offer) => {
                if clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    self.drop_owned_clipboard_transfer(offer.transfer_id, self.local);
                    tracing::warn!(target: "limina_node::runtime", "dropping local clipboard offer with password-manager MIME");
                    return;
                }
                // The local bridge is not authoritative for its own peer id.
                offer.origin = self.local;
                if self.clipboard_active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", "dropping duplicate local clipboard offer");
                    return;
                }
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                self.remember_clipboard_transfer(offer.transfer_id, self.local);
                self.clipboard_incoming.remove(&offer.transfer_id);
            }
            ClipboardMessage::Chunk(chunk)
                if self.clipboard_active.get(&chunk.transfer_id) != Some(&self.local) =>
            {
                return;
            }
            ClipboardMessage::Complete { transfer_id }
            | ClipboardMessage::Cancel { transfer_id, .. }
                if self.clipboard_active.get(transfer_id) == Some(&self.local) =>
            {
                self.forget_clipboard_transfer(*transfer_id);
            }
            ClipboardMessage::Complete { .. } => return,
            ClipboardMessage::Cancel { transfer_id, .. } => {
                // A local bridge may cancel an inbound remote transfer after
                // its assembly times out; Cancel carries no payload.
                if !self.clipboard_active.contains_key(transfer_id) {
                    return;
                }
                self.forget_clipboard_transfer(*transfer_id);
            }
            ClipboardMessage::Chunk(_) => {}
        }
        self.mesh
            .broadcast(MeshMessage::Clipboard { message })
            .await;
    }

    pub(super) async fn on_remote_clipboard(&mut self, peer: PeerId, message: ClipboardMessage) {
        if !self.clipboard_enabled {
            return;
        }
        if !message.validate() {
            let transfer_id = message.transfer_id();
            self.drop_owned_clipboard_transfer(transfer_id, peer);
            tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid remote clipboard payload");
            return;
        }
        let now = Instant::now();
        self.expire_clipboard_incoming(now);
        match &message {
            ClipboardMessage::Offer(offer) => {
                if offer.origin != peer
                    || clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid clipboard offer");
                    self.drop_owned_clipboard_transfer(offer.transfer_id, peer);
                    return;
                }
                if self.clipboard_active.contains_key(&offer.transfer_id) {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping duplicate clipboard offer for active transfer");
                    return;
                }
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                self.remember_clipboard_transfer(offer.transfer_id, peer);
                self.clipboard_incoming.remove(&offer.transfer_id);
                if offer.kind == ClipboardKind::Text
                    && offer.files.is_empty()
                    && is_text_clipboard_mime(&offer.mime)
                    && offer.total > 0
                {
                    if self.clipboard_incoming.len() >= CLIPBOARD_INCOMING_LIMIT {
                        if let Some(oldest) = self.clipboard_incoming.keys().next().copied() {
                            self.forget_clipboard_transfer(oldest);
                        }
                    }
                    self.clipboard_incoming.insert(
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
                if self.clipboard_active.get(&chunk.transfer_id) != Some(&peer) {
                    return;
                }
                let incoming_bytes = self.incoming_clipboard_bytes();
                let mut invalid = false;
                if let Some(pending) = self.clipboard_incoming.get_mut(&chunk.transfer_id) {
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
                    self.forget_clipboard_transfer(chunk.transfer_id);
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid or out-of-order clipboard chunk");
                    return;
                }
            }
            ClipboardMessage::Complete { transfer_id } => {
                if self.clipboard_active.get(transfer_id) != Some(&peer) {
                    return;
                }
                self.clipboard_active.remove(transfer_id);
                if let Some(pending) = self.clipboard_incoming.remove(transfer_id) {
                    if pending.owner == peer && now <= pending.deadline {
                        self.write_remote_text_to_helper(pending).await;
                    } else {
                        tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping stale remote clipboard text");
                    }
                }
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                let owned_inbound = self.clipboard_active.get(transfer_id) == Some(&peer);
                let owned_outbound = self.clipboard_active.get(transfer_id) == Some(&self.local);
                if !owned_inbound && !owned_outbound {
                    return;
                }
                self.forget_clipboard_transfer(*transfer_id);
            }
        }
        // Do not relay a remote clipboard back into the mesh: the bridge only
        // applies it locally, and the hash latch prevents a copy loop.
        let _ = self.clipboard_tx.send(message);
    }
}
