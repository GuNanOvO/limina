//! Role-aware protocol session: handshake, handoff, input, and safety effects.

#![forbid(unsafe_code)]

use std::fmt;
use std::future::Future;
use std::io;
use std::time::{Duration, Instant};

use limina_core::{LeaveReason, LockState, Mode, SessionState, StateError, Transition};
use limina_net::{NetError, controlled_handshake, controller_handshake, read_frame, write_frame};
use limina_proto::{
    Capabilities, EdgeCrossed, FocusGranted, FocusReleased, Heartbeat, Hello, InputApplied,
    InputBatch, Message, PeerId, Role, Side, TakeFocus,
};
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Debug)]
pub enum SessionError {
    Net(NetError),
    State(StateError),
    WrongRole,
    UnexpectedMessage(&'static str),
    PeerMismatch,
    EpochMismatch { expected: u32, got: u32 },
    SequenceNotIncreasing,
    NotHeld,
    NotReceiving,
    NotEdging,
    ReaderTaken,
    TimedOut,
    Input(io::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Net(err) => write!(f, "transport error: {err}"),
            Self::State(err) => write!(f, "state error: {err:?}"),
            Self::WrongRole => f.write_str("message is invalid for this role"),
            Self::UnexpectedMessage(expected) => {
                write!(f, "unexpected message; expected {expected}")
            }
            Self::PeerMismatch => f.write_str("message from an unexpected peer"),
            Self::EpochMismatch { expected, got } => {
                write!(f, "epoch mismatch: expected {expected}, got {got}")
            }
            Self::SequenceNotIncreasing => f.write_str("input sequence did not increase"),
            Self::NotHeld => f.write_str("controller does not currently hold input"),
            Self::NotReceiving => f.write_str("controlled side is not receiving input"),
            Self::NotEdging => f.write_str("edge emission is not allowed in this mode"),
            Self::ReaderTaken => f.write_str("session reader was already taken"),
            Self::TimedOut => f.write_str("peer write timed out"),
            Self::Input(err) => write!(f, "input backend error: {err}"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Net(err) => Some(err),
            Self::State(_) => None,
            Self::Input(err) => Some(err),
            _ => None,
        }
    }
}

impl From<NetError> for SessionError {
    fn from(value: NetError) -> Self {
        Self::Net(value)
    }
}

impl From<StateError> for SessionError {
    fn from(value: StateError) -> Self {
        Self::State(value)
    }
}

impl From<io::Error> for SessionError {
    fn from(value: io::Error) -> Self {
        Self::Input(value)
    }
}

/// Side effects the owner must apply after a message or lock transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    HandoffStarted,
    EnterHeld,
    EnterReceiving,
    LeftHeld(LeaveReason),
    LeftReceiving(LeaveReason),
    SafeLocal(LeaveReason),
    Disarmed,
    FocusRejected,
    HandoffCancelled,
    InputApplied(u32),
    KeyUpAll,
    InputAcknowledged(u32),
}

/// OS integration point for the controlled side.
pub trait InputSink {
    fn apply<'a>(
        &'a mut self,
        batch: &'a InputBatch,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a;

    fn release_all(&mut self) -> impl Future<Output = io::Result<()>> + Send;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoInput;

#[allow(clippy::manual_async_fn)]
impl InputSink for NoInput {
    fn apply<'a>(
        &'a mut self,
        _batch: &'a InputBatch,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        async { Ok(()) }
    }

    fn release_all(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }
}

pub struct Session<R, W, I = NoInput> {
    reader: Option<R>,
    writer: W,
    state: SessionState,
    peer: PeerId,
    local: PeerId,
    common_caps: Capabilities,
    sink: I,
    next_seq: u32,
    last_input_seq: u32,
    last_ack: u32,
    focus_cooldown: Option<Instant>,
    require_arm: bool,
    armed_until: Option<Instant>,
    remote_unlock_budget: Option<u32>,
    remote_unlock_events: u32,
}

impl<S> Session<tokio::io::ReadHalf<S>, tokio::io::WriteHalf<S>, NoInput>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub async fn controller(mut io: S, hello: Hello) -> Result<Self, SessionError> {
        let local = hello.peer_id;
        let peer_session = controller_handshake(&mut io, hello).await?;
        let (reader, writer) = tokio::io::split(io);
        Ok(Self {
            reader: Some(reader),
            writer,
            state: SessionState::new(Role::Controlling),
            peer: peer_session.peer,
            local,
            common_caps: peer_session.common_caps,
            sink: NoInput,
            next_seq: 1,
            last_input_seq: 0,
            last_ack: 0,
            focus_cooldown: None,
            require_arm: false,
            armed_until: None,
            remote_unlock_budget: None,
            remote_unlock_events: 0,
        })
    }
}

impl<S, I> Session<tokio::io::ReadHalf<S>, tokio::io::WriteHalf<S>, I>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: InputSink,
{
    pub async fn controller_with_sink(
        mut io: S,
        hello: Hello,
        sink: I,
    ) -> Result<Self, SessionError> {
        let local = hello.peer_id;
        let peer_session = controller_handshake(&mut io, hello).await?;
        let (reader, writer) = tokio::io::split(io);
        Ok(Self {
            reader: Some(reader),
            writer,
            state: SessionState::new(Role::Controlling),
            peer: peer_session.peer,
            local,
            common_caps: peer_session.common_caps,
            sink,
            next_seq: 1,
            last_input_seq: 0,
            last_ack: 0,
            focus_cooldown: None,
            require_arm: false,
            armed_until: None,
            remote_unlock_budget: None,
            remote_unlock_events: 0,
        })
    }

    pub async fn controlled(
        mut io: S,
        hello: Hello,
        epoch: u32,
        sink: I,
    ) -> Result<Self, SessionError> {
        let local = hello.peer_id;
        let peer_session = controlled_handshake(&mut io, hello, epoch).await?;
        let (reader, writer) = tokio::io::split(io);
        Ok(Self {
            reader: Some(reader),
            writer,
            state: SessionState::new(Role::Controlled),
            peer: peer_session.peer,
            local,
            common_caps: peer_session.common_caps,
            sink,
            next_seq: 1,
            last_input_seq: 0,
            last_ack: 0,
            focus_cooldown: None,
            require_arm: false,
            armed_until: None,
            remote_unlock_budget: None,
            remote_unlock_events: 0,
        })
    }
}

impl<R, W, I> Session<R, W, I>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    I: InputSink,
{
    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn peer(&self) -> PeerId {
        self.peer
    }

    pub fn common_caps(&self) -> Capabilities {
        self.common_caps
    }

    pub fn sink(&self) -> &I {
        &self.sink
    }

    pub fn sink_mut(&mut self) -> &mut I {
        &mut self.sink
    }

    pub fn enable(&mut self) -> Result<Transition, SessionError> {
        Ok(self.state.enable()?)
    }

    pub fn set_remote_unlock(&mut self, enabled: bool) {
        self.state.set_remote_unlock(enabled);
    }

    /// Bound how many key/button events a locked peer may inject before the
    /// controller must re-arm with a fresh lock episode.
    pub fn set_remote_unlock_budget(&mut self, events: u32) {
        self.remote_unlock_budget = (events != 0).then_some(events);
    }

    pub async fn observe_lock(&mut self, lock: LockState) -> Result<Vec<Effect>, SessionError> {
        if matches!(lock, LockState::Unlocked) {
            self.remote_unlock_events = 0;
        }
        let transition = self.state.observe_lock(lock);
        self.local_release_effects(transition).await
    }

    /// Disable this session, releasing any local grab or remote injection.
    pub async fn disable(&mut self) -> Result<Vec<Effect>, SessionError> {
        let transition = self.state.disable();
        self.local_release_effects(transition).await
    }

    pub async fn release(&mut self, reason: LeaveReason) -> Result<Vec<Effect>, SessionError> {
        let transition = self.state.release(reason);
        self.local_release_effects(transition).await
    }

    /// Build an input batch with the next sequence while holding focus.
    pub fn input_batch(&mut self, events: Vec<limina_proto::InputEvent>) -> Option<InputBatch> {
        if !self.state.can_forward_input() {
            return None;
        }
        let seq = self.alloc_seq();
        Some(InputBatch {
            epoch: self.state.epoch(),
            seq,
            events,
        })
    }

    async fn local_release_effects(
        &mut self,
        transition: Transition,
    ) -> Result<Vec<Effect>, SessionError> {
        match transition {
            Transition::LeftHeld(reason) => {
                let _ =
                    tokio::time::timeout(Duration::from_millis(100), self.send_focus_released())
                        .await;
                Ok(vec![Effect::LeftHeld(reason)])
            }
            Transition::LeftReceiving(reason) => {
                let _ =
                    tokio::time::timeout(Duration::from_millis(100), self.sink.release_all()).await;
                let _ =
                    tokio::time::timeout(Duration::from_millis(100), self.send_focus_released())
                        .await;
                Ok(vec![Effect::LeftReceiving(reason)])
            }
            Transition::HandoffCancelled => {
                let _ =
                    tokio::time::timeout(Duration::from_millis(100), self.send_focus_released())
                        .await;
                Ok(vec![Effect::HandoffCancelled])
            }
            other => Ok(transition_effect(other).into_iter().collect()),
        }
    }

    pub async fn next_message(&mut self) -> Result<Message, SessionError> {
        let reader = self.reader.as_mut().ok_or(SessionError::ReaderTaken)?;
        Ok(read_frame(reader).await?)
    }

    pub fn take_reader(&mut self) -> Option<R> {
        self.reader.take()
    }

    pub async fn handle_next(&mut self) -> Result<Vec<Effect>, SessionError> {
        let message = self.next_message().await?;
        self.handle(message).await
    }

    pub async fn handle(&mut self, message: Message) -> Result<Vec<Effect>, SessionError> {
        match self.state.role() {
            Role::Controlling => self.handle_controller(message).await,
            Role::Controlled => self.handle_controlled(message).await,
        }
    }

    /// Controller requests focus after a local edge crossing.
    pub async fn on_edge(&mut self, side: Side, along: u16) -> Result<Vec<Effect>, SessionError> {
        if !matches!(self.state.role(), Role::Controlling) {
            return Err(SessionError::WrongRole);
        }
        let seq = self.alloc_seq();
        let epoch = self
            .state
            .epoch()
            .checked_add(1)
            .ok_or(SessionError::State(StateError::EpochNotMonotonic))?;
        let transition = self.state.begin_handoff(self.peer, seq)?;
        let take_focus = TakeFocus {
            peer: self.local,
            side,
            along,
            epoch,
            seq,
        };
        self.send(&Message::TakeFocus(take_focus)).await?;
        Ok(transition_effect(transition).into_iter().collect())
    }

    /// Controlled side advertises a local edge crossing.
    pub async fn send_edge(&mut self, side: Side, along: u16) -> Result<(), SessionError> {
        if !matches!(self.state.role(), Role::Controlled) {
            return Err(SessionError::WrongRole);
        }
        if !self.state.can_emit_edge() {
            return Err(SessionError::NotEdging);
        }
        let seq = self.alloc_seq();
        let edge = EdgeCrossed {
            peer: self.local,
            side,
            along,
            epoch: self.state.epoch(),
            seq,
        };
        self.send(&Message::EdgeCrossed(edge)).await
    }

    /// Send one input batch while holding focus. Sequence numbers must increase.
    pub async fn send_input(&mut self, batch: InputBatch) -> Result<(), SessionError> {
        if !self.state.can_forward_input() {
            return Err(SessionError::NotHeld);
        }
        if batch.epoch != self.state.epoch() {
            return Err(SessionError::EpochMismatch {
                expected: self.state.epoch(),
                got: batch.epoch,
            });
        }
        if batch.seq == 0 || batch.seq <= self.last_input_seq {
            return Err(SessionError::SequenceNotIncreasing);
        }
        let seq = batch.seq;
        self.send(&Message::Input(batch)).await?;
        self.last_input_seq = seq;
        Ok(())
    }

    /// Keep remote focus out for a short window after local input preempts it.
    pub fn delay_remote_focus(&mut self, duration: Duration) {
        self.focus_cooldown = Some(Instant::now() + duration);
    }

    /// Require an explicit local arm before accepting a remote TakeFocus.
    pub fn require_arm(&mut self, required: bool) {
        self.require_arm = required;
        if !required {
            self.armed_until = None;
        }
    }

    /// Arm remote focus for a bounded window. This is the local gesture that
    /// satisfies `require_arm`.
    pub fn arm_for(&mut self, duration: Duration) {
        self.armed_until = Some(Instant::now() + duration);
    }

    pub fn is_armed(&self) -> bool {
        self.armed_until.is_some_and(|until| Instant::now() < until)
    }

    pub fn requires_arm(&self) -> bool {
        self.require_arm
    }

    pub async fn send_heartbeat(&mut self) -> Result<(), SessionError> {
        let seq = self.alloc_seq();
        let heartbeat = Heartbeat {
            epoch: self.state.epoch(),
            seq,
        };
        self.send(&Message::Heartbeat(heartbeat)).await
    }

    fn alloc_seq(&mut self) -> u32 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        seq
    }

    async fn send(&mut self, message: &Message) -> Result<(), SessionError> {
        match tokio::time::timeout(
            Duration::from_secs(1),
            write_frame(&mut self.writer, message),
        )
        .await
        {
            Ok(result) => {
                result?;
                Ok(())
            }
            Err(_) => Err(SessionError::TimedOut),
        }
    }

    async fn send_focus_released(&mut self) -> Result<(), SessionError> {
        let message = FocusReleased {
            peer: self.local,
            epoch: self.state.epoch(),
        };
        self.send(&Message::FocusReleased(message)).await
    }

    fn ensure_peer(&self, peer: PeerId) -> Result<(), SessionError> {
        if peer == self.peer {
            Ok(())
        } else {
            Err(SessionError::PeerMismatch)
        }
    }

    async fn handle_controller(&mut self, message: Message) -> Result<Vec<Effect>, SessionError> {
        match message {
            Message::FocusGranted(grant) => {
                self.ensure_peer(grant.peer)?;
                let transition = self
                    .state
                    .grant(grant.peer, grant.epoch, grant.applied_seq)?;
                Ok(transition_effect(transition).into_iter().collect())
            }
            Message::FocusReleased(released) => {
                self.ensure_peer(released.peer)?;
                let was_handoff = matches!(self.state.mode(), Mode::HandoffOut);
                let transition = self.state.release(LeaveReason::PeerReleased);
                let mut effects: Vec<Effect> = transition_effect(transition).into_iter().collect();
                if was_handoff {
                    effects.push(Effect::HandoffCancelled);
                }
                Ok(effects)
            }
            Message::EdgeCrossed(edge) => {
                self.ensure_peer(edge.peer)?;
                // A peer-originated edge is only a hint; never grab local input
                // without a local gesture.
                Ok(Vec::new())
            }
            Message::InputApplied(applied) => {
                self.last_ack = applied.seq;
                Ok(vec![Effect::InputAcknowledged(applied.seq)])
            }
            Message::Heartbeat(_) | Message::Layout(_) => Ok(Vec::new()),
            _ => Err(SessionError::UnexpectedMessage("handoff or input control")),
        }
    }

    async fn handle_controlled(&mut self, message: Message) -> Result<Vec<Effect>, SessionError> {
        match message {
            Message::TakeFocus(take) => {
                self.ensure_peer(take.peer)?;
                if self.require_arm && !self.is_armed() {
                    self.send_focus_released().await?;
                    return Ok(vec![Effect::FocusRejected]);
                }
                if self
                    .focus_cooldown
                    .is_some_and(|until| Instant::now() < until)
                {
                    self.send_focus_released().await?;
                    return Ok(vec![Effect::FocusRejected]);
                }
                match self.state.accept_focus(take.peer, take.epoch, take.seq) {
                    Ok(transition) => {
                        let granted = FocusGranted {
                            peer: self.local,
                            epoch: take.epoch,
                            applied_seq: take.seq,
                        };
                        if self.send(&Message::FocusGranted(granted)).await.is_err() {
                            self.state.release(LeaveReason::LinkLost);
                            return Err(SessionError::TimedOut);
                        }
                        Ok(transition_effect(transition).into_iter().collect())
                    }
                    Err(_) => {
                        self.send_focus_released().await?;
                        Ok(vec![Effect::FocusRejected])
                    }
                }
            }
            Message::Input(batch) => {
                if !self.state.can_inject() {
                    return Err(SessionError::NotReceiving);
                }
                if batch.epoch != self.state.epoch() {
                    return Err(SessionError::EpochMismatch {
                        expected: self.state.epoch(),
                        got: batch.epoch,
                    });
                }
                if batch.seq == 0 || batch.seq <= self.last_input_seq {
                    return Err(SessionError::SequenceNotIncreasing);
                }
                if self.state.remote_unlock() && matches!(self.state.lock(), LockState::Locked) {
                    let next = self
                        .remote_unlock_events
                        .saturating_add(batch.events.len() as u32);
                    if self
                        .remote_unlock_budget
                        .is_some_and(|budget| next > budget)
                    {
                        let transition = self.state.release(LeaveReason::Locked);
                        return self.local_release_effects(transition).await;
                    }
                    self.remote_unlock_events = next;
                }
                if let Err(err) = self.sink.apply(&batch).await {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(100), self.sink.release_all())
                            .await;
                    self.state.release(LeaveReason::LinkLost);
                    let _ = tokio::time::timeout(
                        Duration::from_millis(100),
                        self.send_focus_released(),
                    )
                    .await;
                    return Err(SessionError::Input(err));
                }
                self.last_input_seq = batch.seq;
                let applied = InputApplied {
                    epoch: self.state.epoch(),
                    seq: batch.seq,
                };
                self.send(&Message::InputApplied(applied)).await?;
                Ok(vec![Effect::InputApplied(batch.seq)])
            }
            Message::KeyUpAll(key_up) => {
                self.ensure_peer(key_up.peer)?;
                if !self.state.can_inject() || key_up.epoch != self.state.epoch() {
                    return Ok(Vec::new());
                }
                self.sink.release_all().await.map_err(SessionError::Input)?;
                let applied = InputApplied {
                    epoch: self.state.epoch(),
                    seq: self.last_input_seq,
                };
                self.send(&Message::InputApplied(applied)).await?;
                Ok(vec![Effect::KeyUpAll])
            }
            Message::FocusReleased(released) => {
                self.ensure_peer(released.peer)?;
                let was_injecting = self.state.can_inject() && released.epoch == self.state.epoch();
                let transition = self.state.release(LeaveReason::PeerReleased);
                if was_injecting {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(100), self.sink.release_all())
                            .await;
                }
                Ok(transition_effect(transition).into_iter().collect())
            }
            Message::Heartbeat(_) | Message::Layout(_) => Ok(Vec::new()),
            _ => Err(SessionError::UnexpectedMessage("focus request or input")),
        }
    }
}

fn transition_effect(transition: Transition) -> Option<Effect> {
    match transition {
        Transition::Unchanged => None,
        Transition::HandoffStarted => Some(Effect::HandoffStarted),
        Transition::EnterHeld => Some(Effect::EnterHeld),
        Transition::EnterReceiving => Some(Effect::EnterReceiving),
        Transition::LeftHeld(reason) => Some(Effect::LeftHeld(reason)),
        Transition::LeftReceiving(reason) => Some(Effect::LeftReceiving(reason)),
        Transition::SafeLocal(reason) => Some(Effect::SafeLocal(reason)),
        Transition::HandoffCancelled => Some(Effect::HandoffCancelled),
        Transition::Disarmed => Some(Effect::Disarmed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{Bounds, DeviceClass, InputEvent};
    use tokio::io::duplex;

    #[derive(Default)]
    struct FakeSink {
        batches: Vec<InputBatch>,
        releases: u32,
    }

    #[allow(clippy::manual_async_fn)]
    impl InputSink for FakeSink {
        fn apply<'a>(
            &'a mut self,
            batch: &'a InputBatch,
        ) -> impl Future<Output = io::Result<()>> + Send + 'a {
            async move {
                self.batches.push(batch.clone());
                Ok(())
            }
        }

        fn release_all(&mut self) -> impl Future<Output = io::Result<()>> + Send {
            async move {
                self.releases += 1;
                Ok(())
            }
        }
    }

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn hello(role: Role, peer_id: u8) -> Hello {
        Hello {
            protocol_version: limina_proto::PROTOCOL_VERSION,
            role,
            peer_id: peer(peer_id),
            nonce: [peer_id; 16],
            bounds: Bounds::default(),
            scale_milli: 1000,
            capabilities: Capabilities::EDGE_SWITCH,
            device_class: DeviceClass::RelativePointer,
        }
    }

    fn batch(epoch: u32, seq: u32) -> InputBatch {
        InputBatch {
            epoch,
            seq,
            events: vec![InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        }
    }

    #[tokio::test]
    async fn handoff_input_and_ack_flow() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("accept focus");
            assert_eq!(effects, vec![Effect::EnterReceiving]);
            let input = session.next_message().await.expect("input");
            let effects = session.handle(input).await.expect("apply input");
            assert_eq!(effects, vec![Effect::InputApplied(1)]);
            let sink = session.sink();
            assert_eq!(sink.batches.len(), 1);
            sink.batches.clone()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        let effects = controller.on_edge(Side::Right, 500).await.expect("edge");
        assert_eq!(effects, vec![Effect::HandoffStarted]);
        let granted = controller.next_message().await.expect("grant");
        let effects = controller.handle(granted).await.expect("grant");
        assert_eq!(effects, vec![Effect::EnterHeld]);
        controller
            .send_input(batch(1, 1))
            .await
            .expect("send input");
        let applied = controller.next_message().await.expect("ack");
        let effects = controller.handle(applied).await.expect("ack");
        assert_eq!(effects, vec![Effect::InputAcknowledged(1)]);

        let batches = controlled_task.await.expect("join");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].seq, 1);
    }

    #[tokio::test]
    async fn locked_controlled_side_accepts_only_with_remote_unlock() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session.observe_lock(LockState::Locked).await.expect("lock");
            session.set_remote_unlock(true);
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("accept focus");
            assert_eq!(effects, vec![Effect::EnterReceiving]);
            assert!(session.state().can_inject());
            session.state().mode()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let granted = controller.next_message().await.expect("grant");
        let effects = controller.handle(granted).await.expect("grant");
        assert_eq!(effects, vec![Effect::EnterHeld]);
        let mode = controlled_task.await.expect("join");
        assert_eq!(mode, Mode::Receiving);
    }

    #[tokio::test]
    async fn remote_unlock_budget_releases_after_limit() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session.observe_lock(LockState::Locked).await.expect("lock");
            session.set_remote_unlock(true);
            session.set_remote_unlock_budget(1);
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            session.handle(take).await.expect("accept focus");
            let input = session.next_message().await.expect("first input");
            session.handle(input).await.expect("first input");
            let input = session.next_message().await.expect("second input");
            let effects = session.handle(input).await.expect("budget release");
            assert_eq!(effects, vec![Effect::LeftReceiving(LeaveReason::Locked)]);
            assert!(!session.state().can_inject());
            let sink = session.sink();
            (sink.batches.len(), sink.releases)
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let grant = controller.next_message().await.expect("grant");
        controller.handle(grant).await.expect("grant");
        controller
            .send_input(batch(1, 1))
            .await
            .expect("first input");
        let ack = controller.next_message().await.expect("ack");
        controller.handle(ack).await.expect("ack");
        controller
            .send_input(batch(1, 2))
            .await
            .expect("second input");
        let (applied, releases) = controlled_task.await.expect("join");
        assert_eq!(applied, 1);
        assert_eq!(releases, 1);
    }

    #[tokio::test]
    async fn armed_focus_is_accepted() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            session.require_arm(true);
            session.arm_for(Duration::from_secs(30));
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("accept armed focus");
            assert_eq!(effects, vec![Effect::EnterReceiving]);
            session.state().mode()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let granted = controller.next_message().await.expect("grant");
        let effects = controller.handle(granted).await.expect("grant");
        assert_eq!(effects, vec![Effect::EnterHeld]);
        assert_eq!(
            controlled_task.await.expect("join"),
            limina_core::Mode::Receiving
        );
    }

    #[tokio::test]
    async fn required_arm_rejects_unarmed_focus() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            session.require_arm(true);
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("reject unarmed");
            assert_eq!(effects, vec![Effect::FocusRejected]);
            session.state().mode()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let released = controller.next_message().await.expect("release");
        controller.handle(released).await.expect("release");
        assert_eq!(
            controlled_task.await.expect("join"),
            limina_core::Mode::Disarmed
        );
    }

    #[tokio::test]
    async fn local_input_cooldown_rejects_immediate_refocus() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            session.delay_remote_focus(Duration::from_secs(30));
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("reject cooldown");
            assert_eq!(effects, vec![Effect::FocusRejected]);
            session.state().mode()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let released = controller.next_message().await.expect("release");
        controller.handle(released).await.expect("release");
        assert_eq!(
            controlled_task.await.expect("join"),
            limina_core::Mode::Disarmed
        );
    }

    #[tokio::test]
    async fn locked_controlled_side_rejects_focus() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session.observe_lock(LockState::Locked).await.expect("lock");
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            let effects = session.handle(take).await.expect("reject focus");
            assert_eq!(effects, vec![Effect::FocusRejected]);
            session.state().mode()
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 500).await.expect("edge");
        let released = controller.next_message().await.expect("release");
        let effects = controller.handle(released).await.expect("release");
        assert!(effects.contains(&Effect::HandoffCancelled));
        assert_eq!(controller.state().mode(), Mode::Disarmed);

        let mode = controlled_task.await.expect("join");
        assert_eq!(mode, Mode::Disarmed);
    }

    #[tokio::test]
    async fn input_requires_held_focus_and_increasing_sequence() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            session.handle(take).await.expect("accept");
            let input = session.next_message().await.expect("input");
            session.handle(input).await.expect("apply");
            let duplicate = batch(1, 1);
            assert!(matches!(
                session.handle(Message::Input(duplicate)).await,
                Err(SessionError::SequenceNotIncreasing)
            ));
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        assert!(matches!(
            controller.send_input(batch(1, 1)).await,
            Err(SessionError::NotHeld)
        ));
        controller.on_edge(Side::Left, 10).await.expect("edge");
        let granted = controller.next_message().await.expect("grant");
        controller.handle(granted).await.expect("grant");
        controller
            .send_input(batch(1, 1))
            .await
            .expect("first input");
        let applied = controller.next_message().await.expect("ack");
        controller.handle(applied).await.expect("ack");
        let _ = controlled_task.await;
    }

    #[tokio::test]
    async fn controlled_lock_while_receiving_releases_input() {
        let (controller_io, controlled_io) = duplex(16 * 1024);
        let controlled_task = tokio::spawn(async move {
            let mut session = Session::controlled(
                controlled_io,
                hello(Role::Controlled, 2),
                1,
                FakeSink::default(),
            )
            .await
            .expect("controlled handshake");
            session
                .observe_lock(LockState::Unlocked)
                .await
                .expect("unlock");
            session.enable().expect("enable");
            let take = session.next_message().await.expect("take focus");
            session.handle(take).await.expect("accept");
            let effects = session.observe_lock(LockState::Locked).await.expect("lock");
            assert_eq!(effects, vec![Effect::LeftReceiving(LeaveReason::Locked)]);
            session.sink().releases
        });

        let mut controller = Session::controller(controller_io, hello(Role::Controlling, 1))
            .await
            .expect("controller handshake");
        controller
            .observe_lock(LockState::Unlocked)
            .await
            .expect("unlock");
        controller.enable().expect("enable");
        controller.on_edge(Side::Right, 1).await.expect("edge");
        let granted = controller.next_message().await.expect("grant");
        controller.handle(granted).await.expect("grant");
        let released = controller.next_message().await.expect("release");
        let effects = controller.handle(released).await.expect("release");
        assert_eq!(effects, vec![Effect::LeftHeld(LeaveReason::PeerReleased)]);
        assert_eq!(controller.state().mode(), Mode::Disarmed);
        let releases = controlled_task.await.expect("join");
        assert_eq!(releases, 1);
    }
}
