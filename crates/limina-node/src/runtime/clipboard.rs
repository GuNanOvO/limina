use super::*;

impl Runtime {
    pub(super) async fn on_clipboard_local(&mut self, mut message: ClipboardMessage) {
        if !self.clipboard_enabled {
            return;
        }
        if !message.validate() {
            tracing::warn!(target: "limina_node::runtime", "rejecting invalid local clipboard payload");
            return;
        }
        match &mut message {
            ClipboardMessage::Offer(offer) => {
                if clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(target: "limina_node::runtime", "dropping local clipboard offer with password-manager MIME");
                    return;
                }
                // The local bridge is not authoritative for its own peer id.
                offer.origin = self.local;
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                if self.clipboard_active.len() >= 64 {
                    if let Some(oldest) = self.clipboard_active.keys().next().copied() {
                        self.clipboard_active.remove(&oldest);
                    }
                }
                self.clipboard_active.insert(offer.transfer_id, self.local);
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
                self.clipboard_active.remove(transfer_id);
            }
            ClipboardMessage::Complete { .. } | ClipboardMessage::Cancel { .. } => return,
            ClipboardMessage::Chunk(_) => {}
        }
        self.mesh
            .broadcast(MeshMessage::Clipboard { message })
            .await;
    }

    pub(super) async fn on_remote_clipboard(&mut self, peer: PeerId, message: ClipboardMessage) {
        if !self.clipboard_enabled || !message.validate() {
            return;
        }
        match &message {
            ClipboardMessage::Offer(offer) => {
                if offer.origin != peer
                    || clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(target: "limina_node::runtime", peer = %hex(&peer.0), "dropping invalid clipboard offer");
                    self.clipboard_active.remove(&offer.transfer_id);
                    return;
                }
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                if self.clipboard_active.len() >= 64 {
                    self.clipboard_active.clear();
                }
                self.clipboard_active.insert(offer.transfer_id, self.local);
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
                self.clipboard_active.remove(transfer_id);
            }
            ClipboardMessage::Complete { .. } | ClipboardMessage::Cancel { .. } => return,
            ClipboardMessage::Chunk(_) => {}
        }
        // Do not relay a remote clipboard back into the mesh: the bridge only
        // applies it locally, and the hash latch prevents a copy loop.
        let _ = self.clipboard_tx.send(message);
    }
}
