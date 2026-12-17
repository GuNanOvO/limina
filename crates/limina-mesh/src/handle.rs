//! Mesh command channel and the cloneable handle handed to callers.

use std::sync::{Arc, Mutex};

use limina_proto::{InputBatch, PeerId};
use tokio::sync::mpsc;

use crate::protocol::MeshMessage;

pub(crate) enum Command {
    Send(PeerId, MeshMessage),
    Broadcast(MeshMessage),
    Reload,
    Reconnect,
    SetNetwork(String),
    Disconnect(PeerId),
}

#[derive(Clone)]
pub struct MeshHandle {
    pub(crate) local: PeerId,
    pub(crate) name: Arc<Mutex<String>>,
    pub(crate) network: Arc<Mutex<String>>,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
    pub(crate) pointer: mpsc::Sender<(PeerId, InputBatch)>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let _ = self.commands.send(Command::Send(target, message));
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let _ = self.commands.send(Command::Broadcast(message));
    }

    /// Send pointer-only input over the authenticated UDP fast path. The mesh
    /// writer falls back to TCP when no UDP session is available.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        let _ = self.pointer.try_send((target, batch));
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
