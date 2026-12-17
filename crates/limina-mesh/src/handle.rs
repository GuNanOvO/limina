//! Mesh command channel and the cloneable handle handed to callers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use limina_proto::{InputBatch, PeerId};
use tokio::sync::mpsc;

use crate::protocol::MeshMessage;

pub(crate) enum Command {
    Send(PeerId, MeshMessage, Option<u64>),
    Broadcast(MeshMessage, Option<u64>),
    Pointer(PeerId, InputBatch),
    Reload,
    Reconnect,
    RotateSessions(u64),
    SetNetwork(String),
    Disconnect(PeerId),
}

#[derive(Clone)]
pub struct MeshHandle {
    pub(crate) local: PeerId,
    pub(crate) name: Arc<Mutex<String>>,
    pub(crate) network: Arc<Mutex<String>>,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
    pub(crate) clipboard_epoch: Arc<AtomicU64>,
    pub(crate) next_id: Arc<AtomicU64>,
    pub(crate) rotation_state: Arc<Mutex<u64>>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let clipboard_epoch = matches!(message, MeshMessage::Clipboard { .. })
            .then(|| self.clipboard_epoch.load(Ordering::SeqCst));
        let _ = self
            .commands
            .send(Command::Send(target, message, clipboard_epoch));
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let clipboard_epoch = matches!(message, MeshMessage::Clipboard { .. })
            .then(|| self.clipboard_epoch.load(Ordering::SeqCst));
        let _ = self
            .commands
            .send(Command::Broadcast(message, clipboard_epoch));
    }

    /// Send pointer-only input over the authenticated UDP fast path, or fall
    /// back through the same ordered command lane as every other message.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        let _ = self.commands.send(Command::Pointer(target, batch));
    }

    /// Advance the clipboard gate epoch so queued clipboard frames captured
    /// before the gate closed are dropped on egress.
    pub fn close_clipboard(&self) {
        self.clipboard_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Rotate every currently installed session and return the barrier
    /// generation. A new session installed after this call gets a higher id
    /// and fresh TLS/UDP keys; the mesh emits `SessionsRotated` once all
    /// pre-rotation sessions have stopped.
    pub fn rotate_sessions(&self) -> u64 {
        let mut cutoff = self.rotation_state.lock().expect("mesh rotation mutex");
        let generation = self.next_id.fetch_add(1, Ordering::SeqCst);
        *cutoff = (*cutoff).max(generation);
        drop(cutoff);
        let _ = self.commands.send(Command::RotateSessions(generation));
        generation
    }

    pub fn reload(&self) {
        let _ = self.commands.send(Command::Reload);
    }

    pub fn reconnect(&self) {
        let _ = self.commands.send(Command::Reconnect);
    }

    /// Close one peer's authenticated session without disturbing other peers.
    pub fn disconnect(&self, target: PeerId) {
        let _ = self.commands.send(Command::Disconnect(target));
    }

    /// Switch the active network. Existing sessions are dropped; the dialer
    /// picks up only peers in the new network on its next tick.
    pub fn set_network(&self, network: impl Into<String>) {
        let network = network.into();
        if network.trim().is_empty() {
            tracing::warn!("ignoring empty mesh network id");
            return;
        }
        *self.network.lock().expect("mesh network mutex") = network.clone();
        let _ = self.commands.send(Command::SetNetwork(network));
    }

    pub fn network(&self) -> String {
        self.network.lock().expect("mesh network mutex").clone()
    }

    /// Update the name advertised by future handshakes. Call reconnect for
    /// existing sessions; this is a display name, never an authentication fact.
    pub fn set_name(&self, name: &str) {
        *self.name.lock().expect("mesh name mutex") = name.to_owned();
    }
}
