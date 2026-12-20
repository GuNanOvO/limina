//! Mesh command channel and the cloneable handle handed to callers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use limina_proto::{InputBatch, PeerId};
use tokio::sync::{Notify, mpsc};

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

impl Command {
    fn label(&self) -> &'static str {
        match self {
            Self::Send(..) => "send",
            Self::Broadcast(..) => "broadcast",
            Self::Pointer(..) => "pointer",
            Self::Reload => "reload",
            Self::Reconnect => "reconnect",
            Self::RotateSessions(..) => "rotate-sessions",
            Self::SetNetwork(..) => "set-network",
            Self::Disconnect(..) => "disconnect",
        }
    }
}

#[derive(Default)]
pub(crate) struct DeferredCommands {
    queue: Mutex<VecDeque<Command>>,
    notify: Notify,
    running: AtomicBool,
}

#[derive(Clone)]
pub struct MeshHandle {
    pub(crate) local: PeerId,
    pub(crate) name: Arc<Mutex<String>>,
    pub(crate) network: Arc<Mutex<String>>,
    pub(crate) commands: mpsc::Sender<Command>,
    pub(crate) clipboard_epoch: Arc<AtomicU64>,
    pub(crate) next_id: Arc<AtomicU64>,
    pub(crate) rotation_state: Arc<Mutex<u64>>,
    pub(crate) deferred: Arc<DeferredCommands>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        let clipboard_epoch = matches!(message, MeshMessage::Clipboard { .. })
            .then(|| self.clipboard_epoch.load(Ordering::SeqCst));
        let command = Command::Send(target, message, clipboard_epoch);
        if self.deferred.running.load(Ordering::SeqCst) {
            self.defer_control(command);
            return;
        }
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => self.defer_control(command),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        let clipboard_epoch = matches!(message, MeshMessage::Clipboard { .. })
            .then(|| self.clipboard_epoch.load(Ordering::SeqCst));
        let command = Command::Broadcast(message, clipboard_epoch);
        if self.deferred.running.load(Ordering::SeqCst) {
            self.defer_control(command);
            return;
        }
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => self.defer_control(command),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
    }

    /// Send pointer-only input over the authenticated UDP fast path, or fall
    /// back through the same ordered command lane as every other message.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        // Pointer traffic is lossy under backpressure: blocking the runtime
        // loop on a full shared command lane can deadlock the session writer.
        match self.commands.try_send(Command::Pointer(target, batch)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("mesh command queue full; dropping pointer batch");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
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
        self.enqueue_control(Command::RotateSessions(generation));
        generation
    }

    pub fn reload(&self) {
        self.enqueue_control(Command::Reload);
    }

    pub fn reconnect(&self) {
        self.enqueue_control(Command::Reconnect);
    }

    /// Close one peer's authenticated session without disturbing other peers.
    pub fn disconnect(&self, target: PeerId) {
        self.enqueue_control(Command::Disconnect(target));
    }

    /// Hold one overflow command in a single ordered queue. Reliable mesh
    /// callers must not block the runtime loop or silently drop their message.
    fn defer_control(&self, command: Command) {
        let label = command.label();
        let mut queue = self
            .deferred
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.push_back(command);
        drop(queue);
        self.deferred.notify.notify_one();
        if !self.deferred.running.swap(true, Ordering::SeqCst) {
            let commands = self.commands.clone();
            let deferred = Arc::clone(&self.deferred);
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    tracing::warn!(
                        command = label,
                        "mesh command queue full; draining deferred commands in order"
                    );
                    handle.spawn(async move {
                        drain_deferred_commands(commands, deferred).await;
                    });
                }
                Err(_) => {
                    self.deferred.running.store(false, Ordering::SeqCst);
                    tracing::error!(
                        command = label,
                        "mesh command queue full outside a runtime; dropping control command"
                    );
                }
            }
        }
    }

    fn enqueue_control(&self, command: Command) {
        if self.deferred.running.load(Ordering::SeqCst) {
            self.defer_control(command);
            return;
        }
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => self.defer_control(command),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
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
        self.enqueue_control(Command::SetNetwork(network));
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

async fn drain_deferred_commands(commands: mpsc::Sender<Command>, deferred: Arc<DeferredCommands>) {
    loop {
        let notified = deferred.notify.notified();
        tokio::pin!(notified);
        loop {
            let command = {
                let mut queue = deferred
                    .queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                queue.pop_front()
            };
            let Some(command) = command else {
                break;
            };
            if commands.send(command).await.is_err() {
                deferred.running.store(false, Ordering::SeqCst);
                return;
            }
        }
        tokio::select! {
            _ = notified => {}
            _ = commands.closed() => {
                deferred.running.store(false, Ordering::SeqCst);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn handle_with(commands: mpsc::Sender<Command>) -> MeshHandle {
        MeshHandle {
            local: PeerId([0x11; 16]),
            name: Arc::new(Mutex::new("node".to_owned())),
            network: Arc::new(Mutex::new("network".to_owned())),
            commands,
            clipboard_epoch: Arc::new(AtomicU64::new(0)),
            next_id: Arc::new(AtomicU64::new(1)),
            rotation_state: Arc::new(Mutex::new(0)),
            deferred: Arc::new(DeferredCommands::default()),
        }
    }

    #[tokio::test]
    async fn full_command_lane_backpressures_instead_of_dropping() {
        let (commands, mut rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands.clone());
        handle.reconnect();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(commands.capacity(), 0, "retry must wait for capacity");
        assert!(matches!(rx.recv().await, Some(Command::Reload)));
        let forwarded = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("retry timed out")
            .expect("command channel closed");
        assert!(matches!(forwarded, Command::Reconnect));
    }

    #[tokio::test]
    async fn deferred_control_commands_preserve_enqueue_order() {
        let (commands, mut rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands);
        handle.set_network("alpha");
        handle.set_network("beta");
        assert!(matches!(rx.recv().await, Some(Command::Reload)));
        for expected in ["alpha", "beta"] {
            let command = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("deferred command timed out")
                .expect("command channel closed");
            match command {
                Command::SetNetwork(network) => assert_eq!(network, expected),
                _ => panic!("unexpected command variant"),
            }
        }
    }

    #[tokio::test]
    async fn a_direct_control_cannot_overtake_a_deferred_command() {
        let (commands, mut rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands);
        handle.set_network("alpha");
        assert!(matches!(rx.recv().await, Some(Command::Reload)));
        handle.set_network("beta");
        for expected in ["alpha", "beta"] {
            let command = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("deferred command timed out")
                .expect("command channel closed");
            match command {
                Command::SetNetwork(network) => assert_eq!(network, expected),
                _ => panic!("unexpected command variant"),
            }
        }
    }
}
