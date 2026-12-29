//! Mesh command channel and the cloneable handle handed to callers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use limina_proto::{InputBatch, PeerId};
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{MeshError, MeshMessage};
use crate::transport::BulkStream;

pub(crate) enum Command {
    Send(PeerId, MeshMessage),
    Broadcast(MeshMessage),
    Reload,
    Reconnect,
    SetNetwork(String),
    Disconnect(PeerId),
    OpenBulk {
        peer: PeerId,
        lane: u8,
        meta: Vec<u8>,
        reply: oneshot::Sender<Result<BulkStream, MeshError>>,
    },
    Capabilities {
        peer: PeerId,
        reply: oneshot::Sender<Option<u64>>,
    },
}

impl Command {
    fn label(&self) -> &'static str {
        match self {
            Self::Send(..) => "send",
            Self::Broadcast(..) => "broadcast",
            Self::Reload => "reload",
            Self::Reconnect => "reconnect",
            Self::SetNetwork(..) => "set-network",
            Self::Disconnect(..) => "disconnect",
            Self::OpenBulk { .. } => "open-bulk",
            Self::Capabilities { .. } => "capabilities",
        }
    }
}

/// Upper bound for control commands deferred while the command lane is full.
/// Overflow is dropped with an error instead of growing without limit.
const DEFERRED_COMMAND_QUEUE: usize = 4096;

#[derive(Default)]
pub(crate) struct DeferredCommands {
    queue: Mutex<VecDeque<Command>>,
    running: AtomicBool,
    overflow_reconnect: AtomicBool,
    network_override: Mutex<Option<String>>,
}

#[derive(Clone)]
pub struct MeshHandle {
    pub(crate) local: PeerId,
    pub(crate) name: Arc<Mutex<String>>,
    pub(crate) network: Arc<Mutex<String>>,
    pub(crate) commands: mpsc::Sender<Command>,
    pub(crate) pointer_commands: mpsc::Sender<(PeerId, InputBatch)>,
    pub(crate) listen_port: u16,
    pub(crate) port_fallback_from: Option<u16>,
    pub(crate) deferred: Arc<DeferredCommands>,
}

impl MeshHandle {
    pub fn local(&self) -> PeerId {
        self.local
    }

    pub async fn send(&self, target: PeerId, message: MeshMessage) {
        if let MeshMessage::DirectFileOffer { offer } = &message
            && offer.origin != self.local
        {
            tracing::debug!("dropping direct file offer with non-local origin");
            return;
        }
        let command = Command::Send(target, message);
        if self.deferred.running.load(Ordering::SeqCst) {
            let _ = self.defer_control(command);
            return;
        }
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                let _ = self.defer_control(command);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
    }

    pub async fn broadcast(&self, message: MeshMessage) {
        if !Self::broadcast_allowed(&message) {
            tracing::debug!("dropping unicast-only message from broadcast");
            return;
        }
        let command = Command::Broadcast(message);
        if self.deferred.running.load(Ordering::SeqCst) {
            let _ = self.defer_control(command);
            return;
        }
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                let _ = self.defer_control(command);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
            }
        }
    }

    /// Send pointer-only input over the authenticated Lane 0 datagram path,
    /// or fall through the ordered command lane when a datagram cannot be used.
    pub async fn send_pointer(&self, target: PeerId, batch: InputBatch) {
        match self.pointer_commands.try_send((target, batch)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("mesh pointer queue full; dropping pointer batch");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh pointer channel closed");
            }
        }
    }

    pub fn listen_port(&self) -> u16 {
        self.listen_port
    }

    pub fn port_fallback_from(&self) -> Option<u16> {
        self.port_fallback_from
    }

    /// Return the negotiated capability bits for one connected peer, or `None`
    /// when the peer is not connected.
    pub async fn peer_capabilities(&self, peer: PeerId) -> Option<u64> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::Capabilities { peer, reply })
            .await
            .ok()?;
        response.await.ok().flatten()
    }

    /// Whether one connected peer negotiated all bits in `capability`.
    pub async fn peer_supports_capability(&self, peer: PeerId, capability: u64) -> bool {
        self.peer_capabilities(peer)
            .await
            .is_some_and(|bits| bits & capability == capability)
    }

    /// Whether `message` is safe to fan out to every connected peer. Direct
    /// file offers/decisions and cursor-locate requests target one peer only.
    pub(crate) fn broadcast_allowed(message: &MeshMessage) -> bool {
        !matches!(
            message,
            MeshMessage::DirectFileOffer { .. }
                | MeshMessage::DirectFileDecision { .. }
                | MeshMessage::LocateCursor
        )
    }

    /// Ask one connected peer to visually locate its cursor when it negotiated
    /// cursor-locate support. Unsupported or disconnected peers are skipped.
    pub async fn send_locate_cursor(&self, target: PeerId) {
        if self
            .peer_supports_capability(target, limina_proto::wire::CAP_LOCATE_CURSOR_V1)
            .await
        {
            self.send(target, MeshMessage::LocateCursor).await;
        }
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

    /// Open an outbound Lane 3 (`lane == 3`) or Lane 4 (`lane == 4`) stream.
    pub async fn open_bulk_stream(
        &self,
        peer: PeerId,
        lane: u8,
        meta: Vec<u8>,
    ) -> Result<BulkStream, MeshError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::OpenBulk {
                peer,
                lane,
                meta,
                reply,
            })
            .await
            .map_err(|_| MeshError::Protocol("mesh command channel closed".into()))?;
        response
            .await
            .map_err(|_| MeshError::Protocol("bulk stream open cancelled".into()))?
    }

    /// Hold one overflow command in a single ordered queue. Reliable mesh
    /// callers must not block the runtime loop or silently drop their message.
    fn defer_control(&self, command: Command) -> bool {
        let label = command.label();
        // The queue lock also serializes the running flag transition with the
        // drainer: either we enqueue and start a forwarder here, or a live
        // forwarder is guaranteed to pop this command before it clears
        // `running`. This avoids a lost wakeup between enqueue and drain.
        let spawn = {
            let mut queue = self
                .deferred
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if queue.len() >= DEFERRED_COMMAND_QUEUE {
                if let Command::SetNetwork(network) = &command {
                    *self
                        .deferred
                        .network_override
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(network.clone());
                    self.deferred
                        .overflow_reconnect
                        .store(true, Ordering::SeqCst);
                    tracing::warn!(
                        capacity = DEFERRED_COMMAND_QUEUE,
                        "mesh deferred command queue full; coalescing latest network update for recovery"
                    );
                    return true;
                }
                self.deferred
                    .overflow_reconnect
                    .store(true, Ordering::SeqCst);
                tracing::error!(
                    command = label,
                    capacity = DEFERRED_COMMAND_QUEUE,
                    "mesh deferred command queue full; dropping control command and scheduling reconnect recovery"
                );
                return false;
            }
            queue.push_back(command);
            !self.deferred.running.swap(true, Ordering::SeqCst)
        };
        if spawn {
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
                    return true;
                }
                Err(_) => {
                    {
                        let mut queue = self
                            .deferred
                            .queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        queue.clear();
                        self.deferred.running.store(false, Ordering::SeqCst);
                    }
                    tracing::error!(
                        command = label,
                        "mesh command queue full outside a runtime; dropping control command"
                    );
                    return false;
                }
            }
        }
        true
    }

    fn enqueue_control(&self, command: Command) -> bool {
        if self.deferred.running.load(Ordering::SeqCst) {
            return self.defer_control(command);
        }
        match self.commands.try_send(command) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(command)) => self.defer_control(command),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("mesh command channel closed");
                false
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
        if self.enqueue_control(Command::SetNetwork(network.clone())) {
            *self
                .network
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = network;
        } else {
            tracing::warn!("mesh command queue unavailable; network state unchanged");
        }
    }

    pub fn network(&self) -> String {
        self.network
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Update the name advertised by future handshakes. Call reconnect for
    /// existing sessions; this is a display name, never an authentication fact.
    pub fn set_name(&self, name: &str) {
        *self
            .name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = name.to_owned();
    }
}

async fn drain_deferred_commands(commands: mpsc::Sender<Command>, deferred: Arc<DeferredCommands>) {
    loop {
        let command = {
            let mut queue = deferred
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match queue.pop_front() {
                Some(command) => Some(command),
                None => {
                    let network = deferred
                        .network_override
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(network) = network {
                        Some(Command::SetNetwork(network))
                    } else if deferred.overflow_reconnect.swap(false, Ordering::SeqCst) {
                        // Recovery runs after the drained commands so the
                        // command loop applies the latest network before
                        // reconnecting; `running` stays true until then.
                        Some(Command::Reconnect)
                    } else {
                        deferred.running.store(false, Ordering::SeqCst);
                        None
                    }
                }
            }
        };
        let Some(command) = command else {
            return;
        };
        if commands.send(command).await.is_err() {
            tracing::debug!("mesh command channel closed; dropping deferred commands");
            let mut queue = deferred
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.clear();
            deferred.overflow_reconnect.store(false, Ordering::SeqCst);
            deferred.running.store(false, Ordering::SeqCst);
            return;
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
            pointer_commands: mpsc::channel(1).0,
            listen_port: 29381,
            port_fallback_from: None,
            deferred: Arc::new(DeferredCommands::default()),
        }
    }

    #[tokio::test]
    async fn peer_capability_query_round_trips_through_command_channel() {
        let (commands, mut rx) = mpsc::channel(1);
        let handle = handle_with(commands);
        let target = PeerId([0x33; 16]);
        let query = tokio::spawn(async move {
            (
                handle.peer_capabilities(target).await,
                handle
                    .peer_supports_capability(target, limina_proto::wire::CAP_DIRECT_SEND_V1)
                    .await,
            )
        });
        let command = rx.recv().await.expect("capability command");
        match command {
            Command::Capabilities { peer, reply } => {
                assert_eq!(peer, target);
                let _ = reply.send(Some(limina_proto::wire::CAP_DIRECT_SEND_V1));
            }
            _ => panic!("expected capability query"),
        }
        let command = rx.recv().await.expect("capability command");
        match command {
            Command::Capabilities { peer, reply } => {
                assert_eq!(peer, target);
                let _ = reply.send(Some(limina_proto::wire::CAP_DIRECT_SEND_V1));
            }
            _ => panic!("expected capability query"),
        }
        let (capabilities, supports) = query.await.expect("query task");
        assert_eq!(capabilities, Some(limina_proto::wire::CAP_DIRECT_SEND_V1));
        assert!(supports);
    }

    #[tokio::test]
    async fn broadcast_rejects_unicast_only_messages() {
        let (commands, mut rx) = mpsc::channel(4);
        let handle = handle_with(commands);
        let offer = MeshMessage::DirectFileOffer {
            offer: limina_proto::DirectFileOffer {
                offer_id: [0x61; 16],
                origin: handle.local,
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 1,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
            },
        };
        handle.broadcast(offer).await;
        handle
            .broadcast(MeshMessage::DirectFileDecision {
                decision: limina_proto::DirectFileDecision {
                    offer_id: [0x61; 16],
                    accepted: false,
                    reason: Some("declined".to_owned()),
                },
            })
            .await;
        handle.broadcast(MeshMessage::LocateCursor).await;
        assert!(
            rx.try_recv().is_err(),
            "unicast-only messages must not queue"
        );

        handle.broadcast(MeshMessage::Ping { seq: 1 }).await;
        assert!(matches!(
            rx.recv().await,
            Some(Command::Broadcast(MeshMessage::Ping { seq: 1 }))
        ));
    }

    #[tokio::test]
    async fn send_rejects_direct_offer_with_non_local_origin() {
        let (commands, mut rx) = mpsc::channel(4);
        let handle = handle_with(commands);
        let target = PeerId([0x33; 16]);
        handle
            .send(
                target,
                MeshMessage::DirectFileOffer {
                    offer: limina_proto::DirectFileOffer {
                        offer_id: [0x62; 16],
                        origin: target,
                        file_summary: limina_proto::FileOfferSummary {
                            entries: 1,
                            total_bytes: 1,
                            skipped_symlinks: 0,
                            preview_names: Vec::new(),
                        },
                    },
                },
            )
            .await;
        assert!(rx.try_recv().is_err(), "non-local offer must not queue");
    }

    #[tokio::test]
    async fn send_locate_cursor_gates_on_peer_capability() {
        let target = PeerId([0x33; 16]);
        let (commands, mut rx) = mpsc::channel(4);
        let handle = handle_with(commands);
        let unsupported = tokio::spawn(async move {
            handle.send_locate_cursor(target).await;
        });
        match rx.recv().await.expect("capability query") {
            Command::Capabilities { peer, reply } => {
                assert_eq!(peer, target);
                let _ = reply.send(Some(limina_proto::wire::CAP_INPUT_V1));
            }
            _ => panic!("expected capability query"),
        }
        unsupported.await.expect("unsupported task");
        assert!(
            rx.try_recv().is_err(),
            "unsupported peer must not queue a locate cursor send"
        );

        let (commands, mut rx) = mpsc::channel(4);
        let handle = handle_with(commands);
        let supported = tokio::spawn(async move {
            handle.send_locate_cursor(target).await;
        });
        match rx.recv().await.expect("capability query") {
            Command::Capabilities { peer, reply } => {
                assert_eq!(peer, target);
                let _ = reply.send(Some(limina_proto::wire::CAP_LOCATE_CURSOR_V1));
            }
            _ => panic!("expected capability query"),
        }
        match rx.recv().await.expect("send command") {
            Command::Send(peer, MeshMessage::LocateCursor) => assert_eq!(peer, target),
            _ => panic!("expected locate cursor send"),
        }
        supported.await.expect("supported task");
    }

    #[tokio::test]
    async fn pointer_lane_does_not_block_on_full_control_channel() {
        let (commands, _commands_rx) = mpsc::channel(1);
        commands
            .try_send(Command::Reload)
            .expect("prime control lane");
        let (pointer_commands, mut pointer_rx) = mpsc::channel(2);
        let handle = MeshHandle {
            local: PeerId([0x11; 16]),
            name: Arc::new(Mutex::new("node".to_owned())),
            network: Arc::new(Mutex::new("network".to_owned())),
            commands,
            pointer_commands,
            listen_port: 29381,
            port_fallback_from: None,
            deferred: Arc::new(DeferredCommands::default()),
        };
        let target = PeerId([0x22; 16]);
        let batch = InputBatch {
            epoch: 1,
            seq: 1,
            events: Vec::new(),
        };
        handle.send_pointer(target, batch.clone()).await;
        let received = pointer_rx.recv().await.expect("pointer command");
        assert_eq!(received.0, target);
        assert_eq!(received.1, batch);
        handle.send_pointer(target, batch.clone()).await;
        handle.send_pointer(target, batch.clone()).await;
        handle.send_pointer(target, batch).await;
        let second = pointer_rx.recv().await.expect("second pointer command");
        assert_eq!(second.0, target);
        assert!(
            pointer_rx.try_recv().is_ok(),
            "queued pointer command remains"
        );
        assert!(
            pointer_rx.try_recv().is_err(),
            "full pointer lane drops overflow instead of blocking control"
        );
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

    #[tokio::test]
    async fn deferred_command_queue_is_bounded_under_overflow() {
        let (commands, _rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands);
        // No await in this loop: the spawned forwarder cannot run yet, so the
        // queue is filled deterministically while it is stalled on the lane.
        for _ in 0..(DEFERRED_COMMAND_QUEUE + 32) {
            handle.reconnect();
        }
        let queued = handle
            .deferred
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(queued, DEFERRED_COMMAND_QUEUE);
        assert!(handle.deferred.running.load(Ordering::SeqCst));
        assert!(handle.deferred.overflow_reconnect.load(Ordering::SeqCst));
        handle.set_network("accepted");
        assert_eq!(handle.network(), "accepted");
        assert_eq!(
            handle
                .deferred
                .network_override
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref(),
            Some("accepted")
        );
    }

    #[tokio::test]
    async fn deferred_forwarder_resets_running_and_restores_direct_sends() {
        let (commands, mut rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands);
        handle.set_network("alpha");
        assert!(handle.deferred.running.load(Ordering::SeqCst));
        assert!(matches!(rx.recv().await, Some(Command::Reload)));
        let forwarded = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("deferred command timed out")
            .expect("command channel closed");
        assert!(matches!(&forwarded, Command::SetNetwork(network) if network == "alpha"));
        tokio::time::timeout(Duration::from_secs(1), async {
            while handle.deferred.running.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("deferred forwarder did not clear running after drain");
        assert!(
            handle
                .deferred
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        // Once the overflow forwarder exits, the bounded lane is the direct
        // fast path again: no queueing or waiting is needed for a free slot.
        handle.reload();
        assert!(!handle.deferred.running.load(Ordering::SeqCst));
        assert!(matches!(rx.try_recv(), Ok(Command::Reload)));
    }

    #[tokio::test]
    async fn deferred_overflow_schedules_a_reconnect_after_draining() {
        let (commands, mut rx) = mpsc::channel(1);
        commands.try_send(Command::Reload).expect("prime lane");
        let handle = handle_with(commands);
        for _ in 0..=DEFERRED_COMMAND_QUEUE {
            handle.set_network("beta");
        }
        assert!(handle.deferred.overflow_reconnect.load(Ordering::SeqCst));
        assert!(matches!(rx.recv().await, Some(Command::Reload)));
        for _ in 0..DEFERRED_COMMAND_QUEUE {
            let command = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("deferred command timed out")
                .expect("command channel closed");
            assert!(matches!(command, Command::SetNetwork(ref network) if network == "beta"));
        }
        let override_update = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("network override timed out")
            .expect("command channel closed");
        assert!(matches!(override_update, Command::SetNetwork(ref network) if network == "beta"));
        let reconnect = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("overflow recovery timed out")
            .expect("command channel closed");
        assert!(matches!(reconnect, Command::Reconnect));
    }
}
