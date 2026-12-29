use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use std::io;
#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_helper::HelperClient;
use limina_layout::Layout;
use limina_proto::{InputBatch, InputEvent, OutputAnnounce};
use tokio::sync::{mpsc, oneshot};

use crate::events::Event;
use crate::touchpad_prefs::SharedTouchpadPrefs;

mod session;

use session::{Flow, HelperSession, StartFailure};

/// Keep the physical grab briefly after focus returns locally. Rapid
/// back-and-forth crossings otherwise pay a pause/resume handshake (and may
/// drain a long queued evdev backlog) before the next handoff can forward
/// input, which appears as a delayed cursor jump on the target.
const CAPTURE_RELEASE_GRACE: Duration = Duration::from_millis(500);
const PENDING_INPUT_LIMIT: usize = 8192;

const INPUT_BATCH_LIMIT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputQueueState {
    Continue,
    Reconnect,
    Closed,
}

fn queue_input_event(pending: &mut VecDeque<InputEvent>, event: InputEvent) -> InputQueueState {
    if pending.len() >= PENDING_INPUT_LIMIT {
        return InputQueueState::Reconnect;
    }
    pending.push_back(event);
    InputQueueState::Continue
}

fn take_input_batch(pending: &mut VecDeque<InputEvent>) -> Vec<InputEvent> {
    let len = pending.len().min(INPUT_BATCH_LIMIT);
    pending.drain(..len).collect()
}

fn flush_input_batches(
    pending: &mut VecDeque<InputEvent>,
    input_tx: &mpsc::Sender<Vec<InputEvent>>,
) -> InputQueueState {
    use mpsc::error::TrySendError;

    while !pending.is_empty() {
        let batch = take_input_batch(pending);
        match input_tx.try_send(batch) {
            Ok(()) => {}
            Err(TrySendError::Full(batch)) => {
                for event in batch.into_iter().rev() {
                    pending.push_front(event);
                }
                break;
            }
            Err(TrySendError::Closed(_)) => return InputQueueState::Closed,
        }
    }
    InputQueueState::Continue
}

pub(crate) enum HelperCommand {
    Apply(InputBatch),
    ApplyNow(InputBatch),
    ReleaseAll,
    /// Ordered release with completion acknowledgement used before SendSAS.
    ReleaseAllAck(oneshot::Sender<bool>),
    LockWorkstation,
    ReleaseLocal,
    ReleaseLocalAck(oneshot::Sender<bool>),
    ReleaseLocalKeepKeys,
    ReleaseLocalKeepKeysAck(oneshot::Sender<bool>),
    PrepareLocal,
    GrabLocal,
    /// Arm or disarm the helper's post-edge relative displacement stream.
    PushTrack(bool),
    /// Arm or disarm the helper's shake-detection relative motion stream.
    SetShakeTracking(bool),
    /// Ask the helper for the current logical desktop cursor position.
    QueryCursorPosition(oneshot::Sender<Option<(i32, i32)>>),
    SetIdleInhibit(bool),
    SetInjectionPolicy(bool),
    ConfigureTouchpad {
        enabled: bool,
        tap_to_click: bool,
        natural_scroll: bool,
    },
    SetActionSideButtons {
        mouse_back: bool,
        mouse_forward: bool,
    },
    Shutdown,
    Warp {
        side: String,
        along: u16,
        generation: u32,
        output: (i32, i32, u16, u16),
        workspace: (i32, i32, u16, u16),
        entry: Option<(i32, i32)>,
        /// Precomputed virtual-desktop-normalized coordinates for platforms
        /// (Windows mixed-DPI) where the logical workspace fraction differs
        /// from the physical virtual-desktop fraction.
        absolute: Option<(i32, i32)>,
    },
}

/// A stalled helper must not let focus/lease commands grow without limit.
/// Producers await capacity on this lane; the queue size is large enough for
/// a normal focus transition burst.
pub(crate) const CRITICAL_QUEUE: usize = 256;
/// Upper bound for emergency commands deferred behind a full critical lane.
/// Coalesced command classes do not consume extra slots; unique overflow is
/// dropped with an error instead of growing without limit.
pub(crate) const CRITICAL_RETRY_QUEUE: usize = 2048;

pub(crate) struct CriticalRetry {
    queue: std::sync::Mutex<VecDeque<HelperCommand>>,
    running: AtomicBool,
    recovery: tokio::sync::Notify,
    cancel: tokio::sync::watch::Sender<u64>,
}

impl Default for CriticalRetry {
    fn default() -> Self {
        let (cancel, _) = tokio::sync::watch::channel(0);
        Self {
            queue: std::sync::Mutex::default(),
            running: AtomicBool::default(),
            recovery: tokio::sync::Notify::new(),
            cancel,
        }
    }
}

impl CriticalRetry {
    fn request_recovery(&self) {
        self.recovery.notify_one();
    }

    pub(crate) async fn recovery_requested(&self) {
        self.recovery.notified().await;
    }
}

pub(crate) struct HelperHandle {
    pub(crate) apply: mpsc::Sender<HelperCommand>,
    pub(crate) critical: mpsc::Sender<HelperCommand>,
    pub(crate) warp: mpsc::Sender<HelperCommand>,
    pub(crate) critical_retry: Arc<CriticalRetry>,
}

impl HelperHandle {
    fn defer_critical(&self, command: HelperCommand) -> bool {
        // The queue lock serializes enqueue and drainer ownership so a
        // concurrently enqueued retry can never be stranded after the
        // forwarder clears its running flag.
        let mut recovery = false;
        let spawn = {
            let mut queue = self
                .critical_retry
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // These emergency commands are idempotent. Coalesce only with
            // the newest queued command so alternating state changes keep
            // their final ordering.
            let coalesced = matches!(
                command,
                HelperCommand::ReleaseAll
                    | HelperCommand::ReleaseLocal
                    | HelperCommand::GrabLocal
                    | HelperCommand::LockWorkstation
            ) && queue.back().is_some_and(|queued| {
                std::mem::discriminant(queued) == std::mem::discriminant(&command)
            });
            if !coalesced {
                if queue.len() >= CRITICAL_RETRY_QUEUE {
                    queue.clear();
                    self.critical_retry
                        .cancel
                        .send_modify(|generation| *generation = generation.wrapping_add(1));
                    tracing::error!(
                        capacity = CRITICAL_RETRY_QUEUE,
                        "helper critical retry queue full; dropping stale retries and requesting helper recovery"
                    );
                    recovery = true;
                    false
                } else {
                    queue.push_back(command);
                    !self.critical_retry.running.swap(true, Ordering::SeqCst)
                }
            } else {
                !self.critical_retry.running.swap(true, Ordering::SeqCst)
            }
        };
        if recovery {
            self.critical_retry.request_recovery();
            return false;
        }
        if spawn {
            let sender = self.critical.clone();
            let retry = Arc::clone(&self.critical_retry);
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(async move { drain_critical_retries(sender, retry).await });
                    return true;
                }
                Err(_) => {
                    let mut queue = self
                        .critical_retry
                        .queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    queue.clear();
                    self.critical_retry.running.store(false, Ordering::SeqCst);
                    return false;
                }
            }
        }
        true
    }

    /// Sync critical send for callers that cannot await. A full lane is
    /// queued for one ordered forwarder instead of blocking or dropping an
    /// emergency release/capture command.
    pub(crate) fn try_critical(&self, command: HelperCommand) -> bool {
        // Once an overflow forwarder exists, all critical commands go through
        // its ordered queue so a direct send cannot overtake a pending release.
        if self.critical_retry.running.load(Ordering::SeqCst) {
            return self.defer_critical(command);
        }
        match self.critical.try_send(command) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(command)) => self.defer_critical(command),
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

async fn drain_critical_retries(sender: mpsc::Sender<HelperCommand>, retry: Arc<CriticalRetry>) {
    let mut cancel = retry.cancel.subscribe();
    loop {
        let (command, generation) = {
            let mut queue = retry
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match queue.pop_front() {
                Some(command) => (Some(command), *cancel.borrow()),
                None => {
                    retry.running.store(false, Ordering::SeqCst);
                    (None, *cancel.borrow())
                }
            }
        };
        let Some(command) = command else {
            return;
        };
        let send = sender.send(command);
        tokio::pin!(send);
        let sent: Result<(), ()> = tokio::select! {
            biased;
            changed = cancel.wait_for(|value| *value != generation) => match changed {
                Ok(_) => {
                    tracing::warn!(
                        "dropping stale helper critical retry after overflow recovery"
                    );
                    continue;
                }
                Err(_) => Err(()),
            },
            result = &mut send => result.map_err(|_| ()),
        };
        if sent.is_err() {
            tracing::debug!("helper critical lane closed; dropping retry commands");
            let mut queue = retry
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.clear();
            retry
                .cancel
                .send_modify(|generation| *generation = generation.wrapping_add(1));
            retry.running.store(false, Ordering::SeqCst);
            return;
        }
    }
}

pub(crate) fn helper_has_no_devices(err: &io::Error) -> bool {
    err.to_string().contains("no keyboard or pointer found")
}

pub(crate) fn helper_is_prewarming(err: &io::Error) -> bool {
    err.to_string().contains("capture prewarm in progress")
}

fn capture_update_applies(capture_requested: bool, update_ok: bool) -> bool {
    capture_requested && update_ok
}

pub(crate) fn inbound_input_allowed(events: &[InputEvent]) -> bool {
    // EV_ABS is reserved for the explicit absolute-warp command created by
    // this node. Peer input may never address the warp device directly.
    events.iter().all(|event| matches!(event.kind, 0..=2))
}

pub(crate) fn coalesce_pointer_events(events: Vec<InputEvent>) -> Vec<InputEvent> {
    const RELATIVE_SLOTS: usize = 8;
    let mut out = Vec::with_capacity(events.len());
    let mut relative = [(0u16, 0i32); RELATIVE_SLOTS];
    let mut relative_len = 0usize;
    let flush = |out: &mut Vec<InputEvent>,
                 relative: &mut [(u16, i32); RELATIVE_SLOTS],
                 relative_len: &mut usize| {
        if *relative_len == 0 {
            return;
        }
        // Preserve the previous BTreeMap output order (ascending evdev code)
        // without allocating a tree node for every frame.
        relative[..*relative_len].sort_unstable_by_key(|(code, _)| *code);
        for &(code, value) in &relative[..*relative_len] {
            out.push(InputEvent {
                kind: 2,
                code,
                value,
            });
        }
        *relative_len = 0;
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    };
    for event in events {
        match event.kind {
            2 => {
                if let Some((_, value)) = relative[..relative_len]
                    .iter_mut()
                    .find(|(code, _)| *code == event.code)
                {
                    *value = value.saturating_add(event.value);
                } else if relative_len < RELATIVE_SLOTS {
                    relative[relative_len] = (event.code, event.value);
                    relative_len += 1;
                } else {
                    flush(&mut out, &mut relative, &mut relative_len);
                    relative[0] = (event.code, event.value);
                    relative_len = 1;
                }
            }
            0 if relative_len == 0 => out.push(event),
            0 => {}
            _ => {
                flush(&mut out, &mut relative, &mut relative_len);
                out.push(event);
            }
        }
    }
    flush(&mut out, &mut relative, &mut relative_len);
    out
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortableHelperPlan {
    pub(crate) pipe: PathBuf,
    /// Portable helpers are threads in the node process, not child processes.
    pub(crate) embedded: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelperSessionSource {
    /// Service and externally supplied helper sockets follow the active
    /// interactive session, as they did before portable auto-launch.
    Active,
    /// A self-launched portable helper lives in the node's own session.
    Current,
}

/// Decide whether a Windows portable node should launch its sibling helper.
/// Service mode, dry-run input, and an explicit helper socket keep the
/// existing external-helper behavior.
#[cfg(any(windows, test))]
pub(crate) fn portable_helper_plan(
    service: bool,
    dry_run_input: bool,
    helper_socket: Option<&Path>,
    pid: u32,
) -> Option<PortableHelperPlan> {
    if service || dry_run_input || helper_socket.is_some() {
        return None;
    }
    Some(PortableHelperPlan {
        pipe: limina_ipc::portable_helper_pipe_path(pid),
        embedded: true,
    })
}

#[cfg(windows)]
pub(crate) type PortableHelperHandle = Arc<Mutex<PortableHelper>>;
#[cfg(not(windows))]
pub(crate) type PortableHelperHandle = ();

#[cfg(windows)]
pub(crate) struct PortableHelper {
    pub(crate) pipe: PathBuf,
    /// The peer image the helper must authenticate; embedded helpers run in
    /// the node process, so this is the node executable.
    pub(crate) helper_exe: PathBuf,
    node_exe: PathBuf,
    require_signature: bool,
    respawn: bool,
    embedded: Option<EmbeddedHelper>,
}

#[cfg(windows)]
struct EmbeddedHelper {
    thread: std::thread::JoinHandle<()>,
}

#[cfg(windows)]
impl EmbeddedHelper {
    fn spawn(pipe: PathBuf, node_exe: &Path, require_signature: bool) -> io::Result<Self> {
        let session = limina_ipc::current_session_id().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "current Windows interactive session unavailable",
            )
        })?;
        if session == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "portable helper requires an interactive Windows session",
            ));
        }
        let config = limina_helper::windows::EmbeddedConfig {
            pipe,
            require_exe: Some(node_exe.to_path_buf()),
            require_pid: Some(std::process::id()),
            require_signature,
        };
        let thread = std::thread::Builder::new()
            .name("limina-portable-helper".to_owned())
            .spawn(move || {
                if let Err(err) = limina_helper::windows::run_embedded(config) {
                    tracing::error!(%err, "embedded portable helper stopped");
                }
            })
            .map_err(io::Error::other)?;
        Ok(Self { thread })
    }

    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

#[cfg(windows)]
impl PortableHelper {
    pub(crate) fn spawn(
        plan: PortableHelperPlan,
        node_exe: &Path,
        require_signature: bool,
    ) -> io::Result<Self> {
        if !plan.embedded {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "portable helper plan must be embedded",
            ));
        }
        let embedded = EmbeddedHelper::spawn(plan.pipe.clone(), node_exe, require_signature)?;
        Ok(Self {
            pipe: plan.pipe,
            helper_exe: node_exe.to_path_buf(),
            node_exe: node_exe.to_path_buf(),
            require_signature,
            respawn: true,
            embedded: Some(embedded),
        })
    }

    /// Restart the in-process helper if its thread exited unexpectedly.
    pub(crate) fn ensure_running(&mut self) -> io::Result<()> {
        if !self.respawn {
            return Ok(());
        }
        if self
            .embedded
            .as_ref()
            .is_none_or(EmbeddedHelper::is_finished)
        {
            self.embedded = Some(EmbeddedHelper::spawn(
                self.pipe.clone(),
                &self.node_exe,
                self.require_signature,
            )?);
        }
        Ok(())
    }

    pub(crate) fn disable_respawn(&mut self) {
        self.respawn = false;
    }

    /// The embedded thread belongs to this process, so it cannot outlive the
    /// node and no separate child cleanup is required. Detach it here; the
    /// node process exits immediately after shutdown.
    pub(crate) fn shutdown(&mut self, _grace: Duration) {
        self.respawn = false;
        self.embedded.take();
    }
}

#[cfg(windows)]
fn ensure_portable_helper_running(handle: &Option<PortableHelperHandle>) {
    let Some(handle) = handle else {
        return;
    };
    let mut helper = handle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(err) = helper.ensure_running() {
        tracing::warn!(%err, "portable helper relaunch failed");
    }
}

#[cfg(windows)]
fn disable_portable_respawn(handle: &Option<PortableHelperHandle>) {
    if let Some(handle) = handle {
        handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .disable_respawn();
    }
}

pub(crate) fn helper_path(base: &std::path::Path, prefix: Option<&str>) -> PathBuf {
    #[cfg(windows)]
    if let Some(prefix) = prefix
        && let Some(session) = limina_ipc::active_session_id()
    {
        let privileged = limina_ipc::privileged_helper_enabled();
        return helper_path_with_privileged(base, Some(prefix), privileged, Some(session));
    }
    let _ = prefix;
    base.to_path_buf()
}

#[cfg(windows)]
fn helper_path_with_privileged(
    base: &std::path::Path,
    prefix: Option<&str>,
    privileged: bool,
    session: Option<u32>,
) -> PathBuf {
    if let Some(prefix) = prefix
        && let Some(session) = session
    {
        let effective = if privileged {
            limina_ipc::WINDOWS_PRIVILEGED_HELPER_PIPE_PREFIX
        } else {
            prefix
        };
        return PathBuf::from(format!("{effective}{session}"));
    }
    base.to_path_buf()
}

pub(crate) struct HelperLoopConfig {
    pub(crate) path: PathBuf,
    pub(crate) expected_exe: Option<PathBuf>,
    pub(crate) pipe_prefix: Option<String>,
    pub(crate) require_signature: bool,
    pub(crate) session_source: HelperSessionSource,
    pub(crate) portable_helper: Option<PortableHelperHandle>,
    pub(crate) critical_retry: Arc<CriticalRetry>,
    pub(crate) touchpad_prefs: SharedTouchpadPrefs,
}

pub(crate) struct HelperLoopChannels {
    pub(crate) input_tx: mpsc::Sender<Vec<InputEvent>>,
    pub(crate) commands: mpsc::Receiver<HelperCommand>,
    pub(crate) critical: mpsc::Receiver<HelperCommand>,
    pub(crate) warps: mpsc::Receiver<HelperCommand>,
    pub(crate) node_events: mpsc::Sender<Event>,
}

pub(crate) async fn helper_loop(config: HelperLoopConfig, channels: HelperLoopChannels) {
    HelperLoopState::new(config, channels).run().await;
}

struct HelperLoopState {
    config: HelperLoopConfig,
    channels: HelperLoopChannels,
    pending_input: VecDeque<InputEvent>,
    deferred_command: Option<HelperCommand>,
}

impl HelperLoopState {
    fn new(config: HelperLoopConfig, channels: HelperLoopChannels) -> Self {
        Self {
            config,
            channels,
            pending_input: VecDeque::new(),
            deferred_command: None,
        }
    }

    async fn run(mut self) {
        loop {
            let Some((helper, active_path)) = self.connect().await else {
                continue;
            };
            let mut session = HelperSession::new(helper, false);
            match session
                .start(
                    &self.channels.node_events,
                    self.config.touchpad_prefs.snapshot(),
                )
                .await
            {
                Ok(()) => {}
                Err(StartFailure::Retry) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                Err(StartFailure::Fatal) => {
                    let _ = self
                        .channels
                        .node_events
                        .send(Event::HelperDisconnected)
                        .await;
                    return;
                }
            }
            // The helper reports its first capture block/ready generation
            // immediately after connecting. Drop the previous connection's
            // high-water mark before that frame can arrive.
            if self
                .channels
                .node_events
                .send(Event::HelperConnected)
                .await
                .is_err()
            {
                return;
            }
            let flow = self.run_connection(&mut session, &active_path).await;
            if let Some(deferred) = session.take_deferred_command() {
                self.deferred_command = Some(deferred);
            }
            match flow {
                Flow::Exit => return,
                Flow::Reconnect | Flow::Continue => {}
            }
            tracing::warn!("helper connection lost; reconnecting");
            if self
                .channels
                .node_events
                .send(Event::HelperDisconnected)
                .await
                .is_err()
            {
                return;
            }
            // A reconnect always begins with capture off; the runtime owns
            // the authoritative desired state and reconciles on HelperConnected.
            if session.monitor_available {
                let _ = self
                    .channels
                    .node_events
                    .send(Event::LocalMonitor { available: false })
                    .await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn connect(&self) -> Option<(HelperClient, PathBuf)> {
        #[cfg(not(windows))]
        let _ = (&self.config.portable_helper, self.config.require_signature);
        loop {
            #[cfg(windows)]
            let active_session = match self.config.session_source {
                HelperSessionSource::Active => limina_ipc::active_session_id(),
                HelperSessionSource::Current => match limina_ipc::current_session_id() {
                    Some(session) if session != 0 => Some(session),
                    _ => {
                        tracing::warn!(
                            "current Windows session unavailable; retrying helper connection"
                        );
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                },
            };
            #[cfg(not(windows))]
            let active_session = {
                let _ = self.config.session_source;
                None
            };
            #[cfg(windows)]
            let privileged = limina_ipc::privileged_helper_enabled();
            #[cfg(windows)]
            let active_path = helper_path_with_privileged(
                &self.config.path,
                self.config.pipe_prefix.as_deref(),
                privileged,
                active_session,
            );
            #[cfg(not(windows))]
            let active_path = helper_path(&self.config.path, self.config.pipe_prefix.as_deref());
            #[cfg(windows)]
            let connect_result = if privileged {
                HelperClient::connect_privileged_with_expected(
                    &active_path,
                    self.config.expected_exe.as_deref(),
                    active_session,
                    self.config.require_signature,
                )
                .await
            } else {
                HelperClient::connect_with_expected(
                    &active_path,
                    self.config.expected_exe.as_deref(),
                    active_session,
                )
                .await
            };
            #[cfg(not(windows))]
            let connect_result = HelperClient::connect_with_expected(
                &active_path,
                self.config.expected_exe.as_deref(),
                active_session,
            )
            .await;
            match connect_result {
                Ok(helper) => return Some((helper, active_path)),
                Err(err) => {
                    tracing::warn!(%err, "helper connect failed; retrying");
                    #[cfg(windows)]
                    ensure_portable_helper_running(&self.config.portable_helper);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn run_connection(&mut self, session: &mut HelperSession, active_path: &PathBuf) -> Flow {
        let mut deferred = self.deferred_command.take();
        let HelperLoopState {
            config,
            channels,
            pending_input,
            ..
        } = self;
        let HelperLoopChannels {
            input_tx,
            commands,
            critical,
            warps,
            node_events,
        } = channels;
        // A helper can disappear while this loop is idle (device removal,
        // service restart). Detect the dead reader and reconnect even when no
        // command is queued. Otherwise the daemon keeps a stale helper handle
        // and silently stops forwarding local input.
        let mut health = tokio::time::interval(Duration::from_secs(1));
        health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Do not hammer discover() on a machine with no keyboard/pointer.
        // Keep the requested capture intent, though: a later hotplug or
        // helper restart must restore the grab without another focus change.
        let mut session_tick = tokio::time::interval(Duration::from_millis(500));
        session_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut regrab = tokio::time::interval(Duration::from_secs(5));
        regrab.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut metrics = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(5),
        );
        metrics.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if deferred.is_none() {
                deferred = session.take_deferred_command();
            }
            match flush_input_batches(pending_input, input_tx) {
                InputQueueState::Continue => {}
                InputQueueState::Reconnect => {
                    pending_input.clear();
                    return Flow::Reconnect;
                }
                InputQueueState::Closed => return Flow::Exit,
            }
            if session
                .release_deadline
                .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
            {
                let flow = session.flush_release_deadline().await;
                match flow {
                    Flow::Continue => {}
                    Flow::Reconnect => {
                        pending_input.clear();
                        return Flow::Reconnect;
                    }
                    Flow::Exit => {
                        pending_input.clear();
                        let _ = node_events.send(Event::HelperDisconnected).await;
                        return Flow::Exit;
                    }
                }
                continue;
            }
            let flow = if let Some(command) = deferred.take() {
                if matches!(command, HelperCommand::Shutdown) {
                    #[cfg(windows)]
                    disable_portable_respawn(&config.portable_helper);
                }
                session
                    .handle_command(command, false, commands, node_events)
                    .await
            } else {
                tokio::select! {
                    biased;
                    _ = config.critical_retry.recovery_requested() => {
                        tracing::warn!("helper critical queue overflow; reconnecting helper");
                        while critical.try_recv().is_ok() {}
                        Flow::Reconnect
                    }
                    _ = async {
                        match session.release_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    }, if session.release_deadline.is_some() => {
                        session.flush_release_deadline().await
                    }
                    command = warps.recv(), if critical.is_empty() => {
                        session.handle_warp(command, false, true, node_events).await
                    }
                    command = commands.recv(), if critical.is_empty() => {
                        let Some(command) = command else { return Flow::Exit; };
                        if matches!(command, HelperCommand::Shutdown) {
                            #[cfg(windows)]
                            disable_portable_respawn(&config.portable_helper);
                        }
                        session
                            .handle_command(command, false, commands, node_events)
                            .await
                    }
                    command = critical.recv() => {
                        let Some(command) = command else { return Flow::Exit; };
                        if matches!(command, HelperCommand::Shutdown) {
                            #[cfg(windows)]
                            disable_portable_respawn(&config.portable_helper);
                        }
                        session
                            .handle_command(command, true, commands, node_events)
                            .await
                    }
                    permit = input_tx.reserve(), if !pending_input.is_empty() => {
                        let Ok(permit) = permit else { return Flow::Exit; };
                        permit.send(take_input_batch(pending_input));
                        Flow::Continue
                    }
                    event = async {
                        match session.events.as_mut() {
                            Some(events) => events.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match event {
                        Some(batch) => {
                            let mut overflow = false;
                            for event in batch {
                                if queue_input_event(pending_input, event)
                                    == InputQueueState::Reconnect
                                {
                                    overflow = true;
                                    break;
                                }
                            }
                            if !overflow
                                && let Some(events) = session.events.as_mut()
                            {
                                while pending_input.len() < INPUT_BATCH_LIMIT {
                                    match events.try_recv() {
                                        Ok(next) => {
                                            for event in next {
                                                if queue_input_event(pending_input, event)
                                                    == InputQueueState::Reconnect
                                                {
                                                    overflow = true;
                                                    break;
                                                }
                                            }
                                            if overflow {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                            if overflow {
                                tracing::warn!("local input queue overflow; reconnecting helper");
                                Flow::Reconnect
                            } else {
                                match flush_input_batches(pending_input, input_tx) {
                                    InputQueueState::Continue => Flow::Continue,
                                    InputQueueState::Reconnect => {
                                        tracing::warn!("local input queue overflow; reconnecting helper");
                                        Flow::Reconnect
                                    }
                                    InputQueueState::Closed => return Flow::Exit,
                                }
                            }
                        }
                        None => Flow::Reconnect,
                    },
                    event = async {
                        match session.control_events.as_mut() {
                            Some(control) => control.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match event {
                        Some(event) => session.handle_control_event(event, node_events).await,
                        None => Flow::Reconnect,
                    },
                    _ = health.tick() => {
                        if session.is_closed() {
                            tracing::warn!("helper connection closed; reconnecting");
                            Flow::Reconnect
                        } else {
                            Flow::Continue
                        }
                    }
                    _ = session_tick.tick(), if cfg!(windows) => {
                        if helper_path(&config.path, config.pipe_prefix.as_deref()) != *active_path {
                            tracing::info!("active Windows session changed; reconnecting helper");
                            Flow::Reconnect
                        } else {
                            Flow::Continue
                        }
                    }
                    _ = regrab.tick(), if session.capture_requested && !session.captured => {
                        session.regrab(node_events).await
                    }
                    _ = metrics.tick() => session.refresh_metrics(node_events).await,
                }
            };
            match flow {
                Flow::Continue => {}
                Flow::Reconnect => {
                    pending_input.clear();
                    return Flow::Reconnect;
                }
                Flow::Exit => {
                    pending_input.clear();
                    let _ = node_events.send(Event::HelperDisconnected).await;
                    return Flow::Exit;
                }
            }
        }
    }
}

pub(crate) fn workspace_geometry(layout: &Arc<Mutex<Layout>>) -> (i32, i32, u16, u16) {
    let graph = layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for output in graph.outputs() {
        min_x = min_x.min(output.x);
        min_y = min_y.min(output.y);
        max_x = max_x.max(output.x + i32::from(output.width));
        max_y = max_y.max(output.y + i32::from(output.height));
    }
    if max_x <= min_x || max_y <= min_y {
        return (0, 0, 1920, 1080);
    }
    (
        min_x,
        min_y,
        (max_x - min_x).clamp(1, i32::from(u16::MAX)) as u16,
        (max_y - min_y).clamp(1, i32::from(u16::MAX)) as u16,
    )
}

pub(crate) fn output_rect(
    layout: &Arc<Mutex<Layout>>,
    output: u16,
) -> Option<(i32, i32, u16, u16)> {
    layout
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .outputs()
        .iter()
        .find(|candidate| candidate.id == output)
        .map(|output| (output.x, output.y, output.width, output.height))
}

pub(crate) fn warp_entry_position(
    side: &str,
    along: u16,
    width: u16,
    height: u16,
) -> Option<(i32, i32)> {
    const INSET: i32 = 8;
    let w = i32::from(width.max(2 * INSET as u16 + 1));
    let h = i32::from(height.max(2 * INSET as u16 + 1));
    let along = i32::from(along.min(1000));
    let position = |extent: i32| (along * extent / 1000).clamp(INSET, extent - INSET - 1);
    // Eight logical pixels stay clear of KWin's 1px edge trigger zone after
    // the 0..32767 rounding, and leave room at corners.
    Some(match side {
        "right" => (INSET, position(h)),
        "left" => (w - INSET - 1, position(h)),
        "top" => (position(w), h - INSET - 1),
        "bottom" => (position(w), INSET),
        _ => return None,
    })
}

/// Map a logical output-local warp point onto the physical virtual desktop
/// normalized `0..=32767` coordinate that Windows `MOUSEEVENTF_ABSOLUTE`
/// consumes. Logical monitor rectangles use each monitor's own scale, so a
/// logical-workspace fraction is not a physical-desktop fraction when DPI is
/// mixed. Physical origins are reconstructed from logical adjacency.
pub(crate) fn physical_absolute_warp_position(
    side: &str,
    along: u16,
    output_id: u16,
    outputs: &[OutputAnnounce],
    entry: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    const MAX: i64 = 32_767;
    if outputs.is_empty() {
        return None;
    }
    let target_index = outputs.iter().position(|output| output.id == output_id)?;
    let target = &outputs[target_index];
    let scale = if target.scale_milli == 0 {
        1000i64
    } else {
        i64::from(target.scale_milli)
    };
    let n = outputs.len();
    let physical_size = |logical: u16, scale_milli: u16| -> i32 {
        let scale = if scale_milli == 0 {
            1000i64
        } else {
            i64::from(scale_milli)
        };
        ((i64::from(logical) * scale + 500) / 1000).clamp(1, i64::from(i32::MAX)) as i32
    };
    let mut phys_w = Vec::with_capacity(n);
    let mut phys_h = Vec::with_capacity(n);
    for output in outputs {
        phys_w.push(physical_size(output.width, output.scale_milli));
        phys_h.push(physical_size(output.height, output.scale_milli));
    }
    let effective_scale = |scale_milli: u16| {
        if scale_milli == 0 { 1000 } else { scale_milli }
    };
    let logical_to_physical = |value: i32, scale_milli: u16| -> i32 {
        let scale = u64::from(effective_scale(scale_milli));
        let value = i64::from(value);
        let magnitude = value.unsigned_abs();
        let rounded = (magnitude * scale + 500) / 1000;
        let signed = i64::try_from(rounded).unwrap_or(i64::MAX);
        let signed = if value < 0 { -signed } else { signed };
        signed.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    };
    let mut phys_x: Vec<Option<i32>> = vec![None; n];
    let mut phys_y: Vec<Option<i32>> = vec![None; n];
    let uniform_scale = outputs
        .first()
        .map(|output| effective_scale(output.scale_milli))
        .filter(|scale| {
            outputs
                .iter()
                .all(|output| effective_scale(output.scale_milli) == *scale)
        });
    if let Some(scale_milli) = uniform_scale {
        // Uniform-DPI logical origins are exact scaled physical origins.
        for (index, output) in outputs.iter().enumerate() {
            phys_x[index] = Some(logical_to_physical(output.x, scale_milli));
            phys_y[index] = Some(logical_to_physical(output.y, scale_milli));
        }
    } else {
        // Anchor the primary monitor, then reconstruct both physical axes
        // from every touching seam. Along the non-seam axis the neighbor's
        // scale maps the logical offset back to physical pixels.
        let primary = outputs
            .iter()
            .position(|output| {
                output.x <= 0
                    && 0 < output.x + i32::from(output.width)
                    && output.y <= 0
                    && 0 < output.y + i32::from(output.height)
            })
            .or_else(|| {
                outputs
                    .iter()
                    .position(|output| output.x == 0 && output.y == 0)
            })
            .unwrap_or(0);
        let mut roots = vec![primary];
        roots.extend((0..n).filter(|index| *index != primary));
        for root in roots {
            if phys_x[root].is_some() && phys_y[root].is_some() {
                continue;
            }
            if phys_x[root].is_none() {
                phys_x[root] = Some(logical_to_physical(
                    outputs[root].x,
                    outputs[root].scale_milli,
                ));
            }
            if phys_y[root].is_none() {
                phys_y[root] = Some(logical_to_physical(
                    outputs[root].y,
                    outputs[root].scale_milli,
                ));
            }
            for _ in 0..n.saturating_mul(4) {
                let mut changed = false;
                for index in 0..n {
                    for neighbor in 0..n {
                        if neighbor == index {
                            continue;
                        }
                        let current = &outputs[index];
                        let candidate = &outputs[neighbor];
                        let current_right = current.x + i32::from(current.width);
                        let current_bottom = current.y + i32::from(current.height);
                        let candidate_right = candidate.x + i32::from(candidate.width);
                        let candidate_bottom = candidate.y + i32::from(candidate.height);
                        let horizontal_seam = current_right == candidate.x
                            && current.y < candidate_bottom
                            && candidate.y < current_bottom;
                        let horizontal_seam_reverse = candidate_right == current.x
                            && current.y < candidate_bottom
                            && candidate.y < current_bottom;
                        let vertical_seam = current_bottom == candidate.y
                            && current.x < candidate_right
                            && candidate.x < current_right;
                        let vertical_seam_reverse = candidate_bottom == current.y
                            && current.x < candidate_right
                            && candidate.x < current_right;
                        if horizontal_seam {
                            if phys_x[neighbor].is_none()
                                && let Some(x) = phys_x[index]
                            {
                                phys_x[neighbor] = Some(x.saturating_add(phys_w[index]));
                                changed = true;
                            }
                            if phys_y[neighbor].is_none()
                                && let Some(y) = phys_y[index]
                            {
                                phys_y[neighbor] = Some(y.saturating_add(logical_to_physical(
                                    candidate.y.saturating_sub(current.y),
                                    current.scale_milli,
                                )));
                                changed = true;
                            }
                        }
                        if horizontal_seam_reverse {
                            if phys_x[neighbor].is_none()
                                && let Some(x) = phys_x[index]
                            {
                                phys_x[neighbor] = Some(x.saturating_sub(phys_w[neighbor]));
                                changed = true;
                            }
                            if phys_y[neighbor].is_none()
                                && let Some(y) = phys_y[index]
                            {
                                phys_y[neighbor] = Some(y.saturating_add(logical_to_physical(
                                    candidate.y.saturating_sub(current.y),
                                    current.scale_milli,
                                )));
                                changed = true;
                            }
                        }
                        if vertical_seam {
                            if phys_y[neighbor].is_none()
                                && let Some(y) = phys_y[index]
                            {
                                phys_y[neighbor] = Some(y.saturating_add(phys_h[index]));
                                changed = true;
                            }
                            if phys_x[neighbor].is_none()
                                && let Some(x) = phys_x[index]
                            {
                                phys_x[neighbor] = Some(x.saturating_add(logical_to_physical(
                                    candidate.x.saturating_sub(current.x),
                                    current.scale_milli,
                                )));
                                changed = true;
                            }
                        }
                        if vertical_seam_reverse {
                            if phys_y[neighbor].is_none()
                                && let Some(y) = phys_y[index]
                            {
                                phys_y[neighbor] = Some(y.saturating_sub(phys_h[neighbor]));
                                changed = true;
                            }
                            if phys_x[neighbor].is_none()
                                && let Some(x) = phys_x[index]
                            {
                                phys_x[neighbor] = Some(x.saturating_add(logical_to_physical(
                                    candidate.x.saturating_sub(current.x),
                                    current.scale_milli,
                                )));
                                changed = true;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        for (index, output) in outputs.iter().enumerate() {
            if phys_x[index].is_none() {
                phys_x[index] = Some(logical_to_physical(output.x, output.scale_milli));
            }
            if phys_y[index].is_none() {
                phys_y[index] = Some(logical_to_physical(output.y, output.scale_milli));
            }
        }
    }
    let min_x = (0..n).map(|i| phys_x[i].unwrap_or(0)).min().unwrap_or(0);
    let min_y = (0..n).map(|i| phys_y[i].unwrap_or(0)).min().unwrap_or(0);
    let max_x = (0..n)
        .map(|i| phys_x[i].unwrap_or(0).saturating_add(phys_w[i]))
        .max()
        .unwrap_or(min_x + 1);
    let max_y = (0..n)
        .map(|i| phys_y[i].unwrap_or(0).saturating_add(phys_h[i]))
        .max()
        .unwrap_or(min_y + 1);
    let (x, y) = match entry {
        Some(entry) => (
            entry.0.clamp(0, i32::from(target.width.max(1)) - 1),
            entry.1.clamp(0, i32::from(target.height.max(1)) - 1),
        ),
        None => warp_entry_position(side, along, target.width, target.height)?,
    };
    let local_phys_x =
        ((i64::from(x) * scale + 500) / 1000).clamp(0, i64::from(phys_w[target_index].max(1) - 1));
    let local_phys_y =
        ((i64::from(y) * scale + 500) / 1000).clamp(0, i64::from(phys_h[target_index].max(1) - 1));
    let point_x = i64::from(phys_x[target_index].unwrap_or(0)) + local_phys_x - i64::from(min_x);
    let point_y = i64::from(phys_y[target_index].unwrap_or(0)) + local_phys_y - i64::from(min_y);
    let extent_w = i64::from(max_x.saturating_sub(min_x).max(17) - 1);
    let extent_h = i64::from(max_y.saturating_sub(min_y).max(17) - 1);
    Some((
        (point_x * MAX / extent_w).clamp(0, MAX) as i32,
        (point_y * MAX / extent_h).clamp(0, MAX) as i32,
    ))
}

pub(crate) fn absolute_warp_position(
    side: &str,
    along: u16,
    output: (i32, i32, u16, u16),
    workspace: (i32, i32, u16, u16),
    entry: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    const MAX: i32 = 32_767;
    let (output_x, output_y, output_width, output_height) = output;
    let (workspace_x, workspace_y, workspace_width, workspace_height) = workspace;
    let (x, y) = match entry {
        Some(entry) => (
            entry.0.clamp(0, i32::from(output_width.max(1)) - 1),
            entry.1.clamp(0, i32::from(output_height.max(1)) - 1),
        ),
        None => warp_entry_position(side, along, output_width, output_height)?,
    };
    let global_x = output_x + x - workspace_x;
    let global_y = output_y + y - workspace_y;
    let w = i32::from(workspace_width.max(17) - 1);
    let h = i32::from(workspace_height.max(17) - 1);
    Some((
        (global_x * MAX / w).clamp(0, MAX),
        (global_y * MAX / h).clamp(0, MAX),
    ))
}

pub(crate) fn relative_warp_slam(side: &str) -> Option<(i32, i32)> {
    Some(match side {
        "right" => (-32_767, 0),
        "left" => (32_767, 0),
        "top" => (0, 32_767),
        "bottom" => (0, -32_767),
        _ => return None,
    })
}

pub(crate) async fn helper_warp(
    helper: &mut HelperClient,
    side: &str,
    along: u16,
    output: (i32, i32, u16, u16),
    workspace: (i32, i32, u16, u16),
    entry: Option<(i32, i32)>,
    absolute: Option<(i32, i32)>,
) -> std::io::Result<()> {
    let Some((abs_x, abs_y)) =
        absolute.or_else(|| absolute_warp_position(side, along, output, workspace, entry))
    else {
        return Ok(());
    };
    let result = helper
        .apply(&InputBatch {
            epoch: 0,
            seq: 0,
            events: vec![
                InputEvent {
                    kind: 3,
                    code: 0,
                    value: abs_x,
                },
                InputEvent {
                    kind: 3,
                    code: 1,
                    value: abs_y,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        })
        .await;
    if result.is_err() {
        // Last-resort fallback: the relative pointer is always available, so
        // slam it into the requested target edge. This loses the along-edge
        // position but keeps the handoff usable without an ABS device.
        let Some((dx, dy)) = relative_warp_slam(side) else {
            return Ok(());
        };
        helper
            .apply(&InputBatch {
                epoch: 0,
                seq: 0,
                events: vec![
                    InputEvent {
                        kind: 2,
                        code: 0,
                        value: dx,
                    },
                    InputEvent {
                        kind: 2,
                        code: 1,
                        value: dy,
                    },
                    InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    },
                ],
            })
            .await?;
    }
    Ok(())
}

pub(crate) async fn release_local_keep_keys_immediate(helper: &Option<HelperHandle>) {
    if helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(helper, HelperCommand::ReleaseLocalKeepKeysAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(helper, HelperCommand::ReleaseLocalKeepKeys).await;
    }
}

pub(crate) async fn release_local_immediate(helper: &Option<HelperHandle>) {
    if helper.is_some() {
        let (ack_tx, ack_rx) = oneshot::channel();
        send_helper(helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
        let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
    } else {
        send_helper(helper, HelperCommand::ReleaseLocal).await;
    }
}

async fn send_critical(helper: &HelperHandle, command: HelperCommand) -> bool {
    helper.try_critical(command)
}

pub(crate) async fn query_cursor_position(helper: &Option<HelperHandle>) -> Option<(i32, i32)> {
    let (reply, response) = oneshot::channel();
    if !send_helper(helper, HelperCommand::QueryCursorPosition(reply)).await {
        return None;
    }
    // Longer than the helper's 80 ms cursor-query bound. A timeout only skips
    // this cue; the helper session remains healthy and may still complete it.
    tokio::time::timeout(Duration::from_millis(150), response)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
}

pub(crate) async fn send_helper(helper: &Option<HelperHandle>, command: HelperCommand) -> bool {
    let Some(helper) = helper else {
        return false;
    };
    // The main loop must never block on a full apply queue: a helper restart
    // or a burst of input would otherwise stall focus handling. Focus/edge
    // commands use the bounded critical lane and await capacity; input
    // batches are droppable and must never delay those commands.
    match command {
        HelperCommand::Apply(batch) => {
            let has_key = batch.events.iter().any(|event| event.kind == 1);
            if helper.apply.try_send(HelperCommand::Apply(batch)).is_err() {
                if has_key {
                    // A dropped key event can leave a key/button down.
                    let _ = send_critical(helper, HelperCommand::ReleaseAll).await;
                } else {
                    // Pure pointer motion is safely droppable; releasing
                    // keys on every overloaded mouse frame caused visible
                    // stutter in normal use.
                    tracing::debug!("input queue full; dropping pointer batch");
                }
                false
            } else {
                true
            }
        }
        // Warp is the handoff critical path. Keep it out of the FIFO so
        // queued approach/prepare work cannot delay it by a second. The
        // queue is bounded: a peer alternating sides must not grow it
        // without limit.
        warp @ HelperCommand::Warp { .. } => {
            if helper.warp.try_send(warp).is_err() {
                tracing::warn!("warp queue full; dropping warp");
                false
            } else {
                true
            }
        }
        // Keep the lock action ordered after any already-queued Apply batch
        // (so injected Win/L modifiers exist and are released by the helper).
        // Fall back to the critical queue only if the normal queue is full;
        // the helper drains queued Apply batches before executing a critical
        // lock so the fallback cannot overtake earlier input.
        lock @ HelperCommand::LockWorkstation => match helper.apply.try_send(lock) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(command)) => {
                send_critical(helper, command).await
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        },
        // Pre-SAS release must stay FIFO behind the current input batch. Only
        // this rare command waits for bounded queue capacity instead of
        // falling back to a priority queue that would reorder it.
        command @ HelperCommand::ReleaseAllAck(_) => match helper.apply.try_send(command) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(command)) => {
                match tokio::time::timeout(Duration::from_millis(500), helper.apply.send(command))
                    .await
                {
                    Ok(Ok(())) => true,
                    Ok(Err(_)) => false,
                    Err(_) => {
                        tracing::warn!(
                            "helper apply queue full; dropping ordered ReleaseAll before SAS"
                        );
                        false
                    }
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        },
        command => send_critical(helper, command).await,
    }
}

/// Queue an acknowledged ReleaseAll behind already-submitted Apply batches
/// and wait for the helper to confirm it completed. Used before SendSAS so
/// synthetic Ctrl/Alt/Delete never stay held across the secure desktop.
pub(crate) async fn release_all_ordered(helper: &Option<HelperHandle>) -> bool {
    if helper.is_none() {
        // No helper means no helper-injected keys can be stuck.
        return true;
    }
    let (ack_tx, ack_rx) = oneshot::channel();
    if !send_helper(helper, HelperCommand::ReleaseAllAck(ack_tx)).await {
        return false;
    }
    match tokio::time::timeout(Duration::from_secs(1), ack_rx).await {
        Ok(Ok(ok)) => ok,
        Ok(Err(_)) => false,
        Err(_) => {
            tracing::warn!("helper ReleaseAll acknowledgement timed out before SAS");
            false
        }
    }
}

pub(crate) async fn set_local_capture(
    helper: &Option<HelperHandle>,
    capture: &mut bool,
    desired: bool,
    enabled: bool,
) {
    struct CriticalCapture {
        queued: Vec<HelperCommand>,
    }

    impl limina_node::release::CaptureSink for CriticalCapture {
        fn send(&mut self, command: limina_node::release::CaptureCommand) {
            use limina_node::release::CaptureCommand;
            let command = match command {
                CaptureCommand::GrabLocal => HelperCommand::GrabLocal,
                CaptureCommand::ReleaseAll => HelperCommand::ReleaseAll,
                CaptureCommand::ReleaseLocal => HelperCommand::ReleaseLocal,
            };
            // The bounded critical lane is awaited after the transition table
            // runs, preserving release order without blocking sync callers.
            self.queued.push(command);
        }
    }

    let mut sink = CriticalCapture { queued: Vec::new() };
    limina_node::release::apply_capture(&mut sink, capture, desired, enabled);
    if let Some(helper) = helper {
        for command in sink.queued {
            let _ = send_critical(helper, command).await;
        }
    }
}

#[cfg(test)]
mod pointer_coalesce_tests {
    use super::coalesce_pointer_events;
    use limina_proto::InputEvent;

    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code,
            value,
        }
    }
    fn sync() -> InputEvent {
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        }
    }
    fn key(value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code: 30,
            value,
        }
    }

    #[test]
    fn high_resolution_wheel_deltas_accumulate_per_code() {
        // REL_WHEEL_HI_RES / REL_HWHEEL_HI_RES: 120 units per wheel notch.
        const REL_WHEEL_HI_RES: u16 = 11;
        const REL_HWHEEL_HI_RES: u16 = 12;
        let out = coalesce_pointer_events(vec![
            rel(REL_WHEEL_HI_RES, 120),
            rel(REL_HWHEEL_HI_RES, -40),
            sync(),
            rel(REL_WHEEL_HI_RES, -30),
            rel(REL_HWHEEL_HI_RES, 15),
            sync(),
        ]);
        // Values are summed per axis, not truncated to whole notches.
        assert_eq!(
            out,
            vec![
                rel(REL_WHEEL_HI_RES, 90),
                rel(REL_HWHEEL_HI_RES, -25),
                sync()
            ]
        );
    }

    #[test]
    fn relative_frames_merge_but_keys_keep_boundaries() {
        let out = coalesce_pointer_events(vec![
            rel(0, 2),
            rel(1, 3),
            sync(),
            rel(0, 4),
            sync(),
            key(1),
            sync(),
            rel(1, -1),
            sync(),
        ]);
        assert_eq!(
            out,
            vec![
                rel(0, 6),
                rel(1, 3),
                sync(),
                key(1),
                sync(),
                rel(1, -1),
                sync()
            ]
        );
    }
}

#[cfg(test)]
mod warp_tests {
    use super::{
        absolute_warp_position, physical_absolute_warp_position, relative_warp_slam,
        warp_entry_position,
    };
    use limina_proto::OutputAnnounce;

    fn warp(side: &str, along: u16, width: u16, height: u16) -> Option<(i32, i32)> {
        absolute_warp_position(
            side,
            along,
            (0, 0, width, height),
            (0, 0, width, height),
            None,
        )
    }

    #[test]
    fn entry_edge_stays_clear_of_trigger_zone() {
        assert_eq!(warp("right", 0, 1920, 1080), Some((136, 242)));
        assert_eq!(warp("left", 500, 1920, 1080), Some((32_630, 16_398)));
        assert_eq!(warp("top", 0, 1920, 1080), Some((136, 32_524)));
        assert_eq!(warp("bottom", 1000, 1920, 1080), Some((32_630, 242)));
        assert_eq!(warp("sideways", 0, 1920, 1080), None);
    }

    #[test]
    fn target_output_origin_is_applied_before_workspace_mapping() {
        assert_eq!(
            absolute_warp_position(
                "right",
                500,
                (1920, 0, 1920, 1080),
                (0, 0, 3840, 1080),
                None
            ),
            Some((16_456, 16_398))
        );
    }

    #[test]
    fn aligned_entry_overrides_proportional_position() {
        assert_eq!(warp("right", 500, 1920, 1080,).map(|_| ()), Some(()));
        assert_eq!(
            super::absolute_warp_position(
                "right",
                500,
                (0, 0, 1920, 1080),
                (0, 0, 1920, 1080),
                Some((100, 200)),
            ),
            Some((1_707, 6_073))
        );
    }

    #[test]
    fn proportional_mapping_matches_center_on_landscape_and_portrait() {
        assert_eq!(
            warp_entry_position("right", 500, 1920, 1080).unwrap().1,
            540
        );
        assert_eq!(
            warp_entry_position("right", 500, 1080, 1920).unwrap().1,
            960
        );
        assert_eq!(
            warp_entry_position("bottom", 500, 1920, 1080).unwrap().0,
            960
        );
    }

    #[test]
    fn relative_fallback_moves_toward_opposite_edge() {
        assert_eq!(relative_warp_slam("right"), Some((-32_767, 0)));
        assert_eq!(relative_warp_slam("left"), Some((32_767, 0)));
        assert_eq!(relative_warp_slam("top"), Some((0, 32_767)));
        assert_eq!(relative_warp_slam("bottom"), Some((0, -32_767)));
    }

    #[test]
    fn degenerate_extents_do_not_panic() {
        assert!(warp("right", 0, 1, 1).is_some());
        assert!(warp("top", 1000, 4, 4).is_some());
    }

    #[test]
    fn along_stays_inside_selected_edge() {
        let (_, y) = warp("right", 5000, 1920, 1080).unwrap();
        assert!(y > 32_000);
        let (x, _) = warp("bottom", 5000, 1920, 1080).unwrap();
        assert!(x > 32_000);
    }

    #[test]
    fn mixed_dpi_warp_maps_logical_boundary_to_physical_desktop_fraction() {
        // Primary 1920x1080@100% at physical (0,0); secondary 2560x1440@125%
        // (logical 2048x1152) to its right at physical x=1920.
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 0,
                width: 2048,
                height: 1440,
                scale_milli: 1250,
                seat: "seat0".to_owned(),
            },
        ];
        let (wire_x, _) =
            physical_absolute_warp_position("left", 0, 1, &outputs, Some((0, 0))).unwrap();
        // Physical desktop width is 1920 + 2560 = 4480; secondary left edge
        // is physical x=1920.
        let mapped_x = i64::from(wire_x) * 4480 / 32_767;
        assert!(
            (mapped_x - 1920).abs() <= 2,
            "wire {wire_x} maps to physical x {mapped_x}, expected 1920"
        );
        // Primary's right edge must map to the same physical boundary, not
        // the overlap produced by scaling the absolute logical origin.
        let (edge_x, _) =
            physical_absolute_warp_position("right", 500, 0, &outputs, Some((1919, 540))).unwrap();
        let mapped_edge = i64::from(edge_x) * 4480 / 32_767;
        assert!(
            (mapped_edge - 1919).abs() <= 2,
            "primary right edge mapped to {mapped_edge}"
        );
    }

    #[test]
    fn offset_side_by_side_monitors_preserve_vertical_physical_offset() {
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 300,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
        ];
        let (wire_x, wire_y) =
            physical_absolute_warp_position("left", 0, 1, &outputs, Some((0, 0))).unwrap();
        // Physical desktop is 3840x1380; target origin is (1920, 300).
        let mapped_x = i64::from(wire_x) * 3840 / 32_767;
        let mapped_y = i64::from(wire_y) * 1380 / 32_767;
        assert!((mapped_x - 1920).abs() <= 2, "wire x maps to {mapped_x}");
        assert!((mapped_y - 300).abs() <= 2, "wire y maps to {mapped_y}");
    }

    #[test]
    fn horizontally_offset_stacked_monitors_preserve_horizontal_physical_offset() {
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 200,
                y: 1080,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
        ];
        let (wire_x, wire_y) =
            physical_absolute_warp_position("top", 0, 1, &outputs, Some((0, 0))).unwrap();
        // Physical desktop is 2120x2160; target origin is (200, 1080).
        let mapped_x = i64::from(wire_x) * 2120 / 32_767;
        let mapped_y = i64::from(wire_y) * 2160 / 32_767;
        assert!((mapped_x - 200).abs() <= 2, "wire x maps to {mapped_x}");
        assert!((mapped_y - 1080).abs() <= 2, "wire y maps to {mapped_y}");
    }

    #[test]
    fn mixed_dpi_offset_side_by_side_preserves_vertical_physical_offset() {
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 300,
                width: 2048,
                height: 1152,
                scale_milli: 1250,
                seat: "seat0".to_owned(),
            },
        ];
        let (wire_x, wire_y) =
            physical_absolute_warp_position("left", 0, 1, &outputs, Some((0, 0))).unwrap();
        // Physical desktop is 4480x1740; target origin is (1920, 300).
        let mapped_x = i64::from(wire_x) * 4480 / 32_767;
        let mapped_y = i64::from(wire_y) * 1740 / 32_767;
        assert!((mapped_x - 1920).abs() <= 2, "wire x maps to {mapped_x}");
        assert!((mapped_y - 300).abs() <= 2, "wire y maps to {mapped_y}");
    }
}

#[cfg(test)]
mod inbound_input_tests {
    use super::inbound_input_allowed;
    use limina_proto::InputEvent;

    fn event(kind: u16) -> InputEvent {
        InputEvent {
            kind,
            code: 0,
            value: 0,
        }
    }

    #[test]
    fn peer_events_cannot_address_the_warp_device() {
        assert!(inbound_input_allowed(&[event(0), event(1), event(2)]));
        assert!(!inbound_input_allowed(&[event(3)]));
        assert!(!inbound_input_allowed(&[event(1), event(3)]));
    }
}

#[cfg(test)]
mod critical_retry_tests {
    use super::{CRITICAL_RETRY_QUEUE, CriticalRetry, HelperCommand, HelperHandle};
    use limina_proto::InputBatch;
    use tokio::sync::mpsc;

    fn helper_with(critical_capacity: usize) -> (HelperHandle, mpsc::Receiver<HelperCommand>) {
        let (apply, _apply_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::channel(critical_capacity);
        let (warp, _warp_rx) = mpsc::channel(8);
        (
            HelperHandle {
                apply,
                critical,
                warp,
                critical_retry: std::sync::Arc::new(CriticalRetry::default()),
            },
            critical_rx,
        )
    }

    fn apply(seq: u64) -> HelperCommand {
        HelperCommand::Apply(InputBatch {
            epoch: 0,
            seq,
            events: Vec::new(),
        })
    }

    #[tokio::test]
    async fn critical_retry_queue_is_bounded_and_coalesces_emergency_commands() {
        let (helper, _critical_rx) = helper_with(1);
        assert!(helper.try_critical(HelperCommand::GrabLocal));
        assert!(helper.try_critical(HelperCommand::ReleaseLocal));
        for seq in 1..u64::from(CRITICAL_RETRY_QUEUE as u32) {
            assert!(helper.try_critical(apply(seq)), "queued unique retry {seq}");
        }
        let queued = helper
            .critical_retry
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(queued, CRITICAL_RETRY_QUEUE);

        // With the newest queued command being a non-emergency batch, a new
        // emergency command overflows, drops stale retries, and requests
        // helper session recovery instead of leaving a full queue to replay.
        assert!(!helper.try_critical(HelperCommand::GrabLocal));
        let queued = helper
            .critical_retry
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(queued, 0, "overflow must drop stale retries");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                helper.critical_retry.recovery_requested()
            )
            .await
            .is_ok(),
            "critical retry overflow must request helper recovery"
        );
        assert!(helper.try_critical(apply(0)));
    }

    #[tokio::test]
    async fn critical_retry_forwarder_drains_coalesced_command_and_resets_running() {
        let (helper, mut critical_rx) = helper_with(1);
        assert!(helper.try_critical(HelperCommand::GrabLocal));
        assert!(helper.try_critical(HelperCommand::ReleaseLocal));
        assert!(helper.try_critical(HelperCommand::ReleaseLocal));
        assert!(helper.try_critical(HelperCommand::GrabLocal));
        let queued = helper
            .critical_retry
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(
            queued, 2,
            "alternating emergency commands must retain their final order"
        );

        assert!(matches!(
            critical_rx.recv().await,
            Some(HelperCommand::GrabLocal)
        ));
        assert!(matches!(
            critical_rx.recv().await,
            Some(HelperCommand::ReleaseLocal)
        ));
        assert!(matches!(
            critical_rx.recv().await,
            Some(HelperCommand::GrabLocal)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while helper
                .critical_retry
                .running
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("critical retry forwarder did not reset running after drain");

        assert!(helper.try_critical(HelperCommand::ReleaseAll));
        assert!(matches!(
            critical_rx.try_recv(),
            Ok(HelperCommand::ReleaseAll)
        ));
        assert!(
            !helper
                .critical_retry
                .running
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn critical_retry_overflow_cancels_inflight_and_drops_stale_queue() {
        let (helper, mut critical_rx) = helper_with(1);
        assert!(helper.try_critical(HelperCommand::GrabLocal));
        assert!(helper.try_critical(apply(1)));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !helper
                .critical_retry
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drainer did not take the first retry");
        for seq in 2..=(CRITICAL_RETRY_QUEUE as u64 + 1) {
            assert!(helper.try_critical(apply(seq)));
        }
        assert!(!helper.try_critical(HelperCommand::ReleaseAll));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                helper.critical_retry.recovery_requested()
            )
            .await
            .is_ok(),
            "overflow must request helper recovery"
        );
        assert!(matches!(
            critical_rx.recv().await,
            Some(HelperCommand::GrabLocal)
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), critical_rx.recv())
                .await
                .is_err(),
            "stale in-flight and queued retries must not reach the helper lane"
        );
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while helper
                .critical_retry
                .running
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("critical retry forwarder did not reset running after overflow");
    }
}

#[cfg(test)]
mod capture_release_tests {
    use super::{HelperCommand, HelperHandle, capture_update_applies, set_local_capture};
    use tokio::sync::mpsc;

    fn fake_helper() -> (Option<HelperHandle>, mpsc::Receiver<HelperCommand>) {
        let (apply, _apply_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (warp, _warp_rx) = mpsc::channel(8);
        (
            Some(HelperHandle {
                apply,
                critical,
                warp,
                critical_retry: std::sync::Arc::new(super::CriticalRetry::default()),
            }),
            critical_rx,
        )
    }

    #[tokio::test]
    async fn full_critical_lane_defers_without_unbounded_growth() {
        let (apply, _apply_rx) = mpsc::channel(1);
        let (critical, _critical_rx) = mpsc::channel(1);
        let (warp, _warp_rx) = mpsc::channel(1);
        let helper = HelperHandle {
            apply,
            critical,
            warp,
            critical_retry: std::sync::Arc::new(super::CriticalRetry::default()),
        };
        assert!(helper.try_critical(HelperCommand::GrabLocal));
        assert!(
            helper.try_critical(HelperCommand::ReleaseLocal),
            "within the bounded retry capacity the lane defers in order"
        );
        assert_eq!(
            helper
                .critical_retry
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn release_all_precedes_release_local_on_the_critical_queue() {
        let (helper, mut critical) = fake_helper();
        let mut capture = false;
        set_local_capture(&helper, &mut capture, true, true).await;
        assert!(capture);
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::GrabLocal)));

        set_local_capture(&helper, &mut capture, false, true).await;
        assert!(!capture);
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::ReleaseLocal)
        ));
        assert!(critical.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_restarting_helper_cannot_leave_capture_true() {
        let (helper, critical) = fake_helper();
        // The helper process disappears while a grab is held.
        drop(critical);
        let mut capture = true;
        set_local_capture(&helper, &mut capture, false, true).await;
        assert!(!capture);
        // Releasing again is a no-op and still cannot resurrect capture.
        set_local_capture(&helper, &mut capture, true, false).await;
        assert!(!capture);
    }

    #[test]
    fn stale_capture_update_after_release_does_not_mark_capture_live() {
        assert!(!capture_update_applies(false, true));
        assert!(capture_update_applies(true, true));
        assert!(!capture_update_applies(true, false));
    }
}

// The fake helper is a Unix-socket server; the wire behavior it pins is
// platform-independent, so Windows keeps the runtime tests but omits this
// harness rather than carrying a second socket implementation.
#[cfg(all(test, unix))]
mod helper_loop_ordering_tests {
    use std::time::Duration;

    use limina_helper::{MAX_HELPER_LINE_BYTES, Request, WireMessage, wire_version};
    use limina_proto::{InputBatch, InputEvent, OutputAnnounce, Side};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::{HelperCommand, helper_loop};
    use crate::events::Event;

    const WAIT: Duration = Duration::from_secs(3);

    #[derive(Debug)]
    struct Observed {
        kind: &'static str,
        batch: Option<InputBatch>,
        line_bytes: usize,
    }

    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code,
            value,
        }
    }

    fn syn() -> InputEvent {
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        }
    }

    fn batch(epoch: u32, seq: u32, events: Vec<InputEvent>) -> InputBatch {
        InputBatch {
            epoch: u64::from(epoch),
            seq: u64::from(seq),
            events,
        }
    }

    async fn reply(stream: &mut tokio::net::unix::OwnedWriteHalf, message: &str) {
        let line = serde_json::to_string(&WireMessage::Reply {
            ok: true,
            message: message.to_owned(),
        })
        .expect("encode helper reply");
        stream
            .write_all(line.as_bytes())
            .await
            .expect("write helper reply");
        stream
            .write_all(b"\n")
            .await
            .expect("write helper reply terminator");
    }

    async fn write_wire(stream: &mut tokio::net::unix::OwnedWriteHalf, message: &WireMessage) {
        let line = serde_json::to_string(message).expect("encode helper control event");
        stream
            .write_all(line.as_bytes())
            .await
            .expect("write helper control event");
        stream
            .write_all(b"\n")
            .await
            .expect("write helper control event terminator");
        stream.flush().await.expect("flush helper control event");
    }

    async fn serve_fake_helper(
        listener: UnixListener,
        observed: mpsc::UnboundedSender<Observed>,
        mut scripted: mpsc::UnboundedReceiver<WireMessage>,
        query_delay: Duration,
    ) {
        let (stream, _) = listener.accept().await.expect("accept helper client");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        loop {
            tokio::select! {
                line = lines.next_line() => {
                    let Some(line) = line.expect("read helper request") else {
                        break;
                    };
                    let request: Request =
                        serde_json::from_str(&line).expect("parse helper request");
                    let (kind, batch) = match request {
                        Request::Version => ("version", None),
                        Request::Warmup => ("warmup", None),
                        Request::MonitorLocal => ("monitor_local", None),
                        Request::MonitorStop => ("monitor_stop", None),
                        Request::Prepare => ("prepare", None),
                        Request::Grab => ("grab", None),
                        Request::Release => ("release", None),
                        Request::ReleaseKeepKeys => ("release_keep_keys", None),
                        Request::ReleaseAll => ("release_all", None),
                        Request::LockWorkstation => ("lock_workstation", None),
                        Request::Shutdown => ("shutdown", None),
                        Request::Ping => ("ping", None),
                        Request::Apply { batch } => ("apply", Some(batch)),
                        Request::ApplyFast { batch } => ("apply_fast", Some(batch)),
                        Request::Metrics => ("metrics", None),
                        Request::PushTrack { .. } => ("push_track", None),
                        Request::SetIdleInhibit { .. } => ("set_idle_inhibit", None),
                        Request::SetInjectionPolicy { .. } => ("set_injection_policy", None),
                        Request::ConfigureTouchpad { .. } => ("configure_touchpad", None),
                        Request::QueryCursorPosition => ("query_cursor_position", None),
                        Request::SetShakeTracking { .. } => ("set_shake_tracking", None),
                        Request::SetActionSideButtons { .. } => ("set_action_side_buttons", None),
                    };
                    let _ = observed.send(Observed {
                        kind,
                        batch,
                        line_bytes: line.len() + 1,
                    });
                    // ApplyFast is deliberately fire-and-forget; a reply here
                    // would be consumed by the next request instead of the
                    // matching request.
                    if kind == "apply_fast" {
                        continue;
                    }
                    let message = if kind == "version" {
                        wire_version()
                    } else if kind == "query_cursor_position" {
                        if !query_delay.is_zero() {
                            tokio::time::sleep(query_delay).await;
                        }
                        r#"{"x":123,"y":-45}"#.to_owned()
                    } else {
                        String::new()
                    };
                    reply(&mut write, &message).await;
                }
                message = scripted.recv() => {
                    let Some(message) = message else {
                        break;
                    };
                    write_wire(&mut write, &message).await;
                }
            }
        }
    }

    #[expect(
        clippy::panic,
        reason = "test fixture rejects unexpected startup requests"
    )]
    async fn serve_startup_requests(
        lines: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        write: &mut tokio::net::unix::OwnedWriteHalf,
    ) {
        for expected in [
            "version",
            "configure_touchpad",
            "warmup",
            "monitor_local",
            "release",
        ] {
            let line = lines
                .next_line()
                .await
                .expect("read startup request")
                .expect("startup request line");
            let request: Request = serde_json::from_str(&line).expect("parse startup request");
            let kind = match &request {
                Request::Version => "version",
                Request::ConfigureTouchpad { .. } => "configure_touchpad",
                Request::Warmup => "warmup",
                Request::MonitorLocal => "monitor_local",
                Request::Release => "release",
                Request::ReleaseKeepKeys => "release_keep_keys",
                other => panic!("unexpected startup request: {other:?}"),
            };
            assert_eq!(kind, expected, "unexpected startup request order");
            let message = if matches!(request, Request::Version) {
                wire_version()
            } else {
                String::new()
            };
            reply(write, &message).await;
        }
    }

    async fn next_observed(observed: &mut mpsc::UnboundedReceiver<Observed>) -> Observed {
        tokio::time::timeout(WAIT, observed.recv())
            .await
            .expect("helper command timed out")
            .expect("helper observation channel closed")
    }

    struct Fixture {
        commands: mpsc::Sender<HelperCommand>,
        critical: mpsc::Sender<HelperCommand>,
        warps: mpsc::Sender<HelperCommand>,
        scripted: mpsc::UnboundedSender<WireMessage>,
        observed: mpsc::UnboundedReceiver<Observed>,
        node_events: mpsc::Receiver<Event>,
        task: tokio::task::JoinHandle<()>,
        server: tokio::task::JoinHandle<()>,
        _input_rx: mpsc::Receiver<Vec<InputEvent>>,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        fn script(&self, message: WireMessage) {
            self.scripted
                .send(message)
                .expect("script fake helper control event");
        }
    }

    async fn next_node_event(events: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(WAIT, events.recv())
            .await
            .expect("node event timed out")
            .expect("node event channel closed")
    }

    async fn start() -> Fixture {
        start_with_query_delay(Duration::ZERO).await
    }

    async fn start_with_query_delay(query_delay: Duration) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let (observed_tx, observed) = mpsc::unbounded_channel();
        let (scripted, scripted_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve_fake_helper(
            listener,
            observed_tx,
            scripted_rx,
            query_delay,
        ));

        let (input_tx, input_rx) = mpsc::channel(8);
        let (commands, commands_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (warps, warp_rx) = mpsc::channel(4);
        let (node_tx, node_rx) = mpsc::channel(16);
        let task = tokio::spawn(helper_loop(
            super::HelperLoopConfig {
                path,
                expected_exe: None,
                pipe_prefix: None,
                require_signature: false,
                session_source: super::HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Default::default(),
                touchpad_prefs: Default::default(),
            },
            super::HelperLoopChannels {
                input_tx,
                commands: commands_rx,
                critical: critical_rx,
                warps: warp_rx,
                node_events: node_tx,
            },
        ));

        let mut fixture = Fixture {
            commands,
            critical,
            warps,
            scripted,
            observed,
            node_events: node_rx,
            task,
            server,
            _input_rx: input_rx,
            _dir: dir,
        };
        for expected in [
            "version",
            "configure_touchpad",
            "warmup",
            "monitor_local",
            "release",
        ] {
            let item = next_observed(&mut fixture.observed).await;
            assert_eq!(item.kind, expected, "unexpected startup sequence");
        }
        // The monitor health report is emitted before the startup release.
        assert!(matches!(
            fixture.node_events.try_recv(),
            Ok(Event::LocalMonitor { available: true })
        ));
        // A fresh connection resets block generations before any control
        // frame is processed.
        assert!(matches!(
            tokio::time::timeout(WAIT, fixture.node_events.recv())
                .await
                .expect("helper connected event timed out")
                .expect("event channel closed"),
            Event::HelperConnected
        ));
        fixture
    }

    async fn shutdown(mut fixture: Fixture) -> Vec<Observed> {
        fixture
            .commands
            .send(HelperCommand::Shutdown)
            .await
            .expect("queue helper shutdown");
        tokio::time::timeout(WAIT, fixture.task)
            .await
            .expect("helper loop did not exit")
            .expect("helper loop task");
        tokio::time::timeout(WAIT, fixture.server)
            .await
            .expect("fake helper did not exit")
            .expect("fake helper task");
        std::iter::from_fn(|| fixture.observed.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn shake_tracking_and_cursor_query_reach_helper() {
        let mut fixture = start().await;
        let (reply, response) = tokio::sync::oneshot::channel();
        fixture
            .critical
            .send(HelperCommand::SetShakeTracking(true))
            .await
            .expect("queue shake tracking");
        fixture
            .critical
            .send(HelperCommand::QueryCursorPosition(reply))
            .await
            .expect("queue cursor query");
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "set_shake_tracking"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "query_cursor_position"
        );
        assert_eq!(
            tokio::time::timeout(WAIT, response)
                .await
                .expect("cursor query response timed out")
                .expect("cursor query channel closed"),
            Some((123, -45))
        );
        shutdown(fixture).await;
    }

    #[tokio::test]
    async fn cursor_query_timeout_does_not_disconnect_helper() {
        let mut fixture = start_with_query_delay(Duration::from_millis(500)).await;
        let handle = Some(super::HelperHandle {
            apply: fixture.commands.clone(),
            critical: fixture.critical.clone(),
            warp: fixture.warps.clone(),
            critical_retry: std::sync::Arc::new(super::CriticalRetry::default()),
        });
        let started = std::time::Instant::now();
        assert_eq!(super::query_cursor_position(&handle).await, None);
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "query_cursor_position"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), fixture.node_events.recv())
                .await
                .is_err(),
            "cursor query timeout must not emit HelperDisconnected"
        );
        fixture
            .critical
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("queue release after delayed query");
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );
        shutdown(fixture).await;
    }

    #[tokio::test]
    async fn full_apply_queue_and_acknowledged_release_keep_fifo_order() {
        let mut fixture = start().await;
        let handle = Some(super::HelperHandle {
            apply: fixture.commands.clone(),
            critical: fixture.critical.clone(),
            warp: fixture.warps.clone(),
            critical_retry: std::sync::Arc::new(super::CriticalRetry::default()),
        });
        let mut queued = 0u32;
        loop {
            let batch = batch(
                1,
                queued,
                vec![rel(0, i32::from((queued as u16) + 1)), syn()],
            );
            match fixture.commands.try_send(HelperCommand::Apply(batch)) {
                Ok(()) => queued += 1,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => break,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    panic!("command channel closed")
                }
            }
        }
        assert!(queued > 0, "test queue must contain queued Apply batches");
        assert!(
            super::send_helper(&handle, HelperCommand::LockWorkstation).await,
            "lock fallback must be accepted even when the apply queue is full"
        );
        let first = next_observed(&mut fixture.observed).await;
        assert_eq!(
            first.kind, "apply_fast",
            "queued Apply batches must flush before the critical lock"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "lock_workstation",
            "LockWorkstation must not overtake already-queued Apply work"
        );

        // The acknowledged release shares the same ordered queue and must
        // flush pending Apply work before invoking helper ReleaseAll.
        fixture
            .commands
            .send(HelperCommand::Apply(batch(2, 1, vec![rel(0, 7), syn()])))
            .await
            .expect("queue apply before release");
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        assert!(
            super::send_helper(&handle, HelperCommand::ReleaseAllAck(ack_tx)).await,
            "ReleaseAllAck must queue behind Apply"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "apply_fast",
            "current Apply batch must reach the helper before ReleaseAll"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );
        assert!(
            tokio::time::timeout(WAIT, ack_rx)
                .await
                .expect("ack timeout")
                .expect("ack channel")
        );

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after release: {rest:?}"
        );
    }

    #[tokio::test]
    async fn normal_commands_keep_apply_then_release_order() {
        let mut fixture = start().await;
        fixture
            .commands
            .send(HelperCommand::GrabLocal)
            .await
            .expect("grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");

        fixture
            .commands
            .send(HelperCommand::Apply(batch(9, 4, vec![rel(0, 1), syn()])))
            .await
            .expect("apply");
        let apply = next_observed(&mut fixture.observed).await;
        assert_eq!(apply.kind, "apply_fast");
        let apply_batch = apply.batch.expect("apply batch");
        assert_eq!(apply_batch.events, vec![rel(0, 1), syn()]);

        fixture
            .commands
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("release all");
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );

        fixture
            .commands
            .send(HelperCommand::ReleaseLocal)
            .await
            .expect("release local");
        // Capture is held, so ReleaseLocal defers the physical release until
        // the grace deadline while ReleaseAll was already sent.
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "release");

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after release: {rest:?}"
        );
    }

    #[tokio::test]
    async fn critical_commands_flush_queued_apply_before_release() {
        let mut fixture = start().await;
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .await
            .expect("critical grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");

        // Queue an apply and both release commands before the loop runs. The
        // critical queue must still not let a stale Apply run after ReleaseAll.
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(3, 7, vec![rel(0, 2), syn()])))
            .expect("queued apply");
        fixture
            .critical
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("critical release all");
        fixture
            .critical
            .send(HelperCommand::ReleaseLocal)
            .await
            .expect("critical release local");

        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "apply_fast"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "release");

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after release: {rest:?}"
        );
    }

    #[tokio::test]
    async fn critical_release_flushes_queued_key_down_before_release_all() {
        let mut fixture = start().await;
        let key_down = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(3, 8, vec![key_down, syn()])))
            .expect("queued key down");
        fixture
            .critical
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("critical release all");

        let apply = next_observed(&mut fixture.observed).await;
        assert_eq!(apply.kind, "apply_fast");
        assert_eq!(
            apply.batch.expect("apply batch").events,
            vec![key_down, syn()]
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after release: {rest:?}"
        );
    }

    #[tokio::test]
    async fn warp_outranks_a_queued_apply_from_an_older_generation() {
        let mut fixture = start().await;

        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(9, 5, vec![rel(0, 4), syn()])))
            .expect("queued stale apply");
        fixture
            .warps
            .try_send(HelperCommand::Warp {
                side: "right".to_owned(),
                along: 500,
                generation: 11,
                output: (0, 0, 1920, 1080),
                workspace: (0, 0, 1920, 1080),
                entry: None,
                absolute: None,
            })
            .expect("queued warp");

        let warp_apply = next_observed(&mut fixture.observed).await;
        assert_eq!(warp_apply.kind, "apply");
        let warp_batch = warp_apply.batch.expect("warp batch");
        assert_eq!(warp_batch.epoch, 0, "warps use the absolute batch shape");
        assert_eq!(
            warp_batch
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![3, 3, 0]
        );

        let stale_apply = next_observed(&mut fixture.observed).await;
        assert_eq!(stale_apply.kind, "apply_fast");
        assert_eq!(
            stale_apply.batch.expect("stale batch").events,
            vec![rel(0, 4), syn()]
        );

        let started = tokio::time::timeout(WAIT, fixture.node_events.recv())
            .await
            .expect("warp started event timed out")
            .expect("warp event channel closed");
        assert!(matches!(started, Event::WarpStarted { generation: 11 }));
        let completed = tokio::time::timeout(WAIT, fixture.node_events.recv())
            .await
            .expect("warp completed event timed out")
            .expect("warp event channel closed");
        assert!(matches!(completed, Event::WarpCompleted { generation: 11 }));

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after warp: {rest:?}"
        );
    }

    #[tokio::test]
    async fn release_local_without_a_held_grab_does_not_release_twice() {
        let mut fixture = start().await;
        fixture
            .commands
            .send(HelperCommand::ReleaseAll)
            .await
            .expect("release all");
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );
        fixture
            .commands
            .send(HelperCommand::ReleaseLocal)
            .await
            .expect("release local");
        // The startup connection never grabbed, so ReleaseAll was the only
        // physical release; ReleaseLocal must not duplicate it.
        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected commands after release: {rest:?}"
        );
    }

    #[tokio::test]
    async fn queued_apply_batches_coalesce_into_one_frame() {
        let mut fixture = start().await;
        // Both batches are queued before the loop can run, so the apply drain
        // must merge them into a single coalesced frame.
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(1, 1, vec![rel(0, 1), syn()])))
            .expect("first apply");
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(1, 2, vec![rel(0, 2), syn()])))
            .expect("second apply");

        let frame = next_observed(&mut fixture.observed).await;
        assert_eq!(frame.kind, "apply_fast");
        assert_eq!(
            frame.batch.expect("coalesced batch").events,
            vec![rel(0, 3), syn()]
        );

        let rest = shutdown(fixture).await;
        assert_eq!(
            rest.iter().filter(|item| item.kind == "apply_fast").count(),
            0,
            "queued applies must not produce a second frame"
        );
        assert!(rest.iter().all(|item| item.kind == "shutdown"));
    }

    #[tokio::test]
    async fn oversized_coalesced_apply_is_split_below_helper_line_cap() {
        let fixture = start().await;
        let mut expected = Vec::new();
        for batch_index in 0..2u32 {
            let mut events = Vec::with_capacity(3000);
            for frame in 0..1500u32 {
                let index = batch_index * 1500 + frame;
                events.push(InputEvent {
                    kind: 1,
                    code: u16::MAX - (index % 60000) as u16,
                    value: if frame % 2 == 0 { 1 } else { 0 },
                });
                events.push(syn());
            }
            expected.extend(events.iter().copied());
            fixture
                .commands
                .try_send(HelperCommand::Apply(batch(
                    batch_index,
                    batch_index,
                    events,
                )))
                .expect("queue oversized apply");
        }

        let observed = shutdown(fixture).await;
        let frames: Vec<_> = observed
            .iter()
            .filter(|item| item.kind == "apply_fast")
            .collect();
        assert!(!frames.is_empty(), "expected apply frames");
        let mut delivered = Vec::new();
        for frame in &frames {
            assert!(
                frame.line_bytes <= MAX_HELPER_LINE_BYTES,
                "apply line of {} bytes exceeds helper cap {}",
                frame.line_bytes,
                MAX_HELPER_LINE_BYTES
            );
            delivered.extend(
                frame
                    .batch
                    .as_ref()
                    .expect("apply batch")
                    .events
                    .iter()
                    .copied(),
            );
        }
        assert!(
            frames.len() > 1,
            "coalesced apply must split across multiple frames"
        );
        assert_eq!(
            delivered, expected,
            "split frames must preserve event order"
        );
        assert!(
            observed
                .iter()
                .all(|item| matches!(item.kind, "apply_fast" | "shutdown")),
            "unexpected helper commands: {observed:?}"
        );
    }

    #[tokio::test]
    async fn queued_shutdown_after_apply_is_not_dropped_by_coalescing() {
        let mut fixture = start().await;
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(1, 1, vec![rel(0, 1), syn()])))
            .expect("queued apply");
        fixture
            .commands
            .try_send(HelperCommand::Shutdown)
            .expect("queued shutdown");

        let frame = next_observed(&mut fixture.observed).await;
        assert_eq!(frame.kind, "apply_fast");
        assert_eq!(
            frame.batch.expect("applied batch").events,
            vec![rel(0, 1), syn()]
        );
        let shutdown = next_observed(&mut fixture.observed).await;
        assert_eq!(shutdown.kind, "shutdown");
        tokio::time::timeout(WAIT, fixture.task)
            .await
            .expect("helper loop did not exit")
            .expect("helper loop task");
        tokio::time::timeout(WAIT, fixture.server)
            .await
            .expect("fake helper did not exit")
            .expect("fake helper task");
    }

    #[tokio::test]
    async fn release_ack_clears_pending_release_grace_deadline() {
        let mut fixture = start().await;
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .await
            .expect("grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");

        fixture
            .commands
            .send(HelperCommand::ReleaseLocal)
            .await
            .expect("schedule grace release");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), fixture.observed.recv())
                .await
                .is_err(),
            "grace release must not release physically before the deadline"
        );
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        fixture
            .critical
            .send(HelperCommand::ReleaseLocalAck(ack_tx))
            .await
            .expect("immediate release");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "release");
        assert!(ack_rx.await.expect("release ack"));

        assert!(
            tokio::time::timeout(Duration::from_millis(650), fixture.observed.recv())
                .await
                .is_err(),
            "stale grace deadline must not issue a second release"
        );
        shutdown(fixture).await;
    }

    #[tokio::test]
    async fn repeated_critical_grab_is_not_duplicated() {
        let mut fixture = start().await;
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .await
            .expect("grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");
        // The second grab is queued while the loop is idle; critical commands
        // are FIFO, so shutdown only runs after it has been consumed.
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .await
            .expect("repeated grab");

        let mut rest = shutdown(fixture).await;
        rest.retain(|item| item.kind == "grab");
        assert!(
            rest.is_empty(),
            "a repeated grab must not re-send: {rest:?}"
        );
    }

    #[tokio::test]
    async fn control_events_keep_capture_monitor_and_reserved_variant_behavior() {
        let mut fixture = start().await;
        fixture
            .commands
            .send(HelperCommand::GrabLocal)
            .await
            .expect("grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");

        // A deferred capture update after a requested grab is accepted; it
        // must not undo the capture or issue a release.
        fixture.script(WireMessage::Captured {
            ok: true,
            message: "grabbed".to_owned(),
        });
        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        fixture.script(WireMessage::LocalKey { event: key });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalKey { event } if event == key
        ));

        fixture.script(WireMessage::LocalActivity { key: true });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalActivity { key: true }
        ));

        fixture.script(WireMessage::MonitorLost);
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalMonitor { available: false }
        ));
        // A repeated loss is still forwarded: the runtime must invalidate any
        // presence observation accepted while the health flag was already down.
        fixture.script(WireMessage::MonitorLost);
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalMonitor { available: false }
        ));

        // Activity queued while the monitor is down is suppressed, but keys
        // are still forwarded and no event from the suppressed frame leaks.
        fixture.script(WireMessage::LocalActivity { key: false });
        fixture.script(WireMessage::LocalKey { event: key });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalKey { event } if event == key
        ));
        assert!(matches!(
            fixture.node_events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        fixture.script(WireMessage::MonitorReady);
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalMonitor { available: true }
        ));

        fixture.script(WireMessage::InputPresence { present: false });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::InputPresence {
                present: Some(false)
            }
        ));
        fixture.script(WireMessage::InputPresence { present: true });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::InputPresence {
                present: Some(true)
            }
        ));

        fixture.script(WireMessage::LocalActivity { key: false });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalActivity { key: false }
        ));

        // Outputs is consumed into a local revision and Edge becomes a
        // reply-less HelperEdge; the still-reserved 2.7 CaptureBlocked/
        // CaptureReady frames are dropped. A trailing LocalKey proves all
        // control frames were consumed without helper commands.
        let outputs = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        fixture.script(WireMessage::Outputs {
            outputs: outputs.clone(),
        });
        fixture.script(WireMessage::Edge {
            output: 0,
            side: "left".to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            candidates: vec![limina_helper::EdgeCandidate {
                output: 0,
                side: "left".to_owned(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }],
        });
        fixture.script(WireMessage::CaptureBlocked {
            reason: "secure desktop".to_owned(),
            generation: 9,
        });
        fixture.script(WireMessage::CaptureReady { generation: 9 });
        fixture.script(WireMessage::EdgeCancel);
        fixture.script(WireMessage::LocalKey { event: key });
        match next_node_event(&mut fixture.node_events).await {
            Event::OutputsReported {
                revision,
                outputs: reported,
            } => {
                assert_eq!(revision, 0, "node assigns the monotonic output revision");
                assert_eq!(reported, outputs);
            }
            _ => panic!("unexpected outputs event"),
        }
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::HelperEdge { candidates }
                if candidates == vec![crate::events::HelperEdgeCandidate {
                    output: 0,
                    side: Side::Left,
                    along: 0,
                    position: 0,
                }]
        ));
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::HelperCaptureBlocked {
                reason,
                generation: 9
            } if reason == "secure desktop"
        ));
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::HelperCaptureReady { generation: 9 }
        ));
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::EdgeCancel
        ));
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::LocalKey { event } if event == key
        ));
        assert!(matches!(
            fixture.node_events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "control events must not issue helper commands: {rest:?}"
        );
    }

    #[tokio::test]
    async fn helper_edge_candidate_set_is_forwarded_in_order() {
        let mut fixture = start().await;
        fixture.script(WireMessage::Edge {
            output: 0,
            side: "left".to_owned(),
            x: 0,
            y: 100,
            width: 1000,
            height: 1000,
            candidates: vec![
                limina_helper::EdgeCandidate {
                    output: 0,
                    side: "left".to_owned(),
                    x: 0,
                    y: 100,
                    width: 1000,
                    height: 1000,
                },
                limina_helper::EdgeCandidate {
                    output: 0,
                    side: "top".to_owned(),
                    x: 250,
                    y: 0,
                    width: 1000,
                    height: 1000,
                },
            ],
        });
        let event = tokio::time::timeout(WAIT, fixture.node_events.recv())
            .await
            .expect("candidate edge timeout")
            .expect("node event");
        let Event::HelperEdge { candidates } = event else {
            panic!("candidate edge did not arrive as HelperEdge");
        };
        assert_eq!(
            candidates,
            vec![
                crate::events::HelperEdgeCandidate {
                    output: 0,
                    side: Side::Left,
                    along: 100,
                    position: 100,
                },
                crate::events::HelperEdgeCandidate {
                    output: 0,
                    side: Side::Top,
                    along: 250,
                    position: 250,
                },
            ]
        );
        let rest = shutdown(fixture).await;
        assert!(rest.iter().all(|item| item.kind == "shutdown"));
    }

    #[tokio::test]
    async fn helper_edge_candidate_preserves_exact_raw_position() {
        let mut fixture = start().await;
        fixture.script(WireMessage::Edge {
            output: 0,
            side: "bottom".to_owned(),
            x: 3377,
            y: 1440,
            width: 3440,
            height: 1440,
            candidates: vec![limina_helper::EdgeCandidate {
                output: 0,
                side: "bottom".to_owned(),
                x: 3377,
                y: 1440,
                width: 3440,
                height: 1440,
            }],
        });
        let event = tokio::time::timeout(WAIT, fixture.node_events.recv())
            .await
            .expect("raw edge timeout")
            .expect("node event");
        let Event::HelperEdge { candidates } = event else {
            panic!("raw edge did not arrive as HelperEdge");
        };
        assert_eq!(
            candidates,
            vec![crate::events::HelperEdgeCandidate {
                output: 0,
                side: Side::Bottom,
                along: 981,
                position: 3377,
            }]
        );
        let rest = shutdown(fixture).await;
        assert!(rest.iter().all(|item| item.kind == "shutdown"));
    }

    #[tokio::test]
    async fn stale_capture_update_releases_and_failure_reports_unavailable() {
        let mut fixture = start().await;

        // Startup never requested capture, so an unsolicited successful
        // update must undo the helper-side grab and surface no node event.
        fixture.script(WireMessage::Captured {
            ok: true,
            message: "late grab".to_owned(),
        });
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "release");

        // A failed update is reported as unavailable devices.
        fixture.script(WireMessage::Captured {
            ok: false,
            message: "no keyboard or pointer found".to_owned(),
        });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::InputDevicesUnavailable
        ));
        assert!(
            matches!(
                fixture.node_events.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "stale capture update must not surface another node event"
        );

        let rest = shutdown(fixture).await;
        assert!(
            rest.iter().all(|item| item.kind == "shutdown"),
            "unexpected helper commands after capture updates: {rest:?}"
        );
    }

    async fn serve_startup_and_events(
        listener: &UnixListener,
        events: Vec<WireMessage>,
        hold_open: bool,
    ) {
        let (stream, _) = listener.accept().await.expect("accept helper connection");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        loop {
            let line = lines
                .next_line()
                .await
                .expect("read request")
                .expect("request");
            let request: Request = serde_json::from_str(&line).expect("parse request");
            let grab = matches!(request, Request::Grab);
            let message = if matches!(request, Request::Version) {
                wire_version()
            } else {
                String::new()
            };
            reply(&mut write, &message).await;
            if grab {
                for message in &events {
                    write_wire(&mut write, message).await;
                }
                if hold_open {
                    std::future::pending::<()>().await;
                }
                return;
            }
        }
    }

    #[tokio::test]
    async fn deferred_command_survives_apply_flush_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<&'static str>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("first accept");
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            serve_startup_requests(&mut lines, &mut write).await;
            let line = lines
                .next_line()
                .await
                .expect("read first apply")
                .expect("first apply line");
            let request: Request = serde_json::from_str(&line).expect("parse first apply");
            assert!(
                matches!(request, Request::ApplyFast { .. }),
                "expected ApplyFast, got {line}"
            );
            drop(lines);
            drop(write);
            let _ = observed_tx.send("first_apply");

            let (stream, _) = listener.accept().await.expect("second accept");
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            serve_startup_requests(&mut lines, &mut write).await;
            let _ = observed_tx.send("second_started");

            let line = lines
                .next_line()
                .await
                .expect("read deferred command")
                .expect("deferred command line");
            let request: Request = serde_json::from_str(&line).expect("parse deferred command");
            assert!(
                matches!(request, Request::ReleaseAll),
                "deferred ReleaseAll was dropped; got {line}"
            );
            reply(&mut write, "").await;
            let _ = observed_tx.send("release_all");

            let line = lines
                .next_line()
                .await
                .expect("read shutdown")
                .expect("shutdown line");
            let request: Request = serde_json::from_str(&line).expect("parse shutdown");
            assert!(
                matches!(request, Request::Shutdown),
                "expected Shutdown, got {line}"
            );
            reply(&mut write, "").await;
        });

        let (input_tx, _input_rx) = mpsc::channel(8);
        let (commands, commands_rx) = mpsc::channel(8);
        let (_critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (_warps, warp_rx) = mpsc::channel(4);
        let (node_tx, mut node_events) = mpsc::channel(16);
        let task = tokio::spawn(helper_loop(
            super::HelperLoopConfig {
                path,
                expected_exe: None,
                pipe_prefix: None,
                require_signature: false,
                session_source: super::HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Default::default(),
                touchpad_prefs: Default::default(),
            },
            super::HelperLoopChannels {
                input_tx,
                commands: commands_rx,
                critical: critical_rx,
                warps: warp_rx,
                node_events: node_tx,
            },
        ));

        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), node_events.recv())
                .await
                .expect("helper connected timeout")
                .expect("node event channel closed");
            if matches!(event, Event::HelperConnected) {
                break;
            }
        }

        let mut events = Vec::with_capacity(40000);
        for frame in 0..20000u32 {
            events.push(InputEvent {
                kind: 1,
                code: (frame % 65536) as u16,
                value: 1,
            });
            events.push(syn());
        }
        commands
            .try_send(HelperCommand::Apply(batch(1, 1, events)))
            .expect("queue oversized apply");
        commands
            .try_send(HelperCommand::ReleaseAll)
            .expect("queue deferred release");

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
                .await
                .expect("first apply timeout")
                .expect("observed channel closed"),
            "first_apply"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(6), observed_rx.recv())
                .await
                .expect("reconnect timeout")
                .expect("observed channel closed"),
            "second_started"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), observed_rx.recv())
                .await
                .expect("deferred command was dropped after apply flush failure")
                .expect("observed channel closed"),
            "release_all"
        );

        commands
            .send(HelperCommand::Shutdown)
            .await
            .expect("queue shutdown");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("helper loop did not exit")
            .expect("helper task");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server did not exit")
            .expect("server task");
    }

    #[tokio::test]
    async fn reconnect_starts_with_capture_off_without_auto_grab() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<&'static str>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept first helper");
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            serve_startup_requests(&mut lines, &mut write).await;
            let line = lines
                .next_line()
                .await
                .expect("read first grab")
                .expect("first grab line");
            let request: Request = serde_json::from_str(&line).expect("parse first grab");
            assert!(
                matches!(request, Request::Grab),
                "expected Grab, got {line}"
            );
            reply(&mut write, "").await;
            drop(lines);
            drop(write);

            let (stream, _) = listener.accept().await.expect("accept reconnect");
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            serve_startup_requests(&mut lines, &mut write).await;
            let _ = observed_tx.send("second_started");
            loop {
                let Some(line) = lines.next_line().await.expect("read request") else {
                    break;
                };
                let request: Request = serde_json::from_str(&line).expect("parse request");
                let shutdown = matches!(request, Request::Shutdown);
                let kind = match request {
                    Request::Grab => {
                        let _ = observed_tx.send("second_grab");
                        "grab"
                    }
                    Request::Shutdown => "shutdown",
                    _ => "other",
                };
                let _ = observed_tx.send(kind);
                reply(&mut write, "").await;
                if shutdown {
                    break;
                }
            }
        });

        let (input_tx, _input_rx) = mpsc::channel(8);
        let (commands, commands_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (_warps, warp_rx) = mpsc::channel(4);
        let (node_tx, _node_rx) = mpsc::channel(32);
        let task = tokio::spawn(helper_loop(
            super::HelperLoopConfig {
                path,
                expected_exe: None,
                pipe_prefix: None,
                require_signature: false,
                session_source: super::HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Default::default(),
                touchpad_prefs: Default::default(),
            },
            super::HelperLoopChannels {
                input_tx,
                commands: commands_rx,
                critical: critical_rx,
                warps: warp_rx,
                node_events: node_tx,
            },
        ));
        critical
            .send(HelperCommand::GrabLocal)
            .await
            .expect("request first capture");
        loop {
            let item = tokio::time::timeout(WAIT, observed_rx.recv())
                .await
                .expect("helper event timeout")
                .expect("observed channel closed");
            if item == "second_started" {
                break;
            }
        }
        // Give a stale auto-grab a chance to appear before runtime sends any
        // reconnect command. The helper loop must stay in capture-off.
        if let Ok(Some(item)) =
            tokio::time::timeout(Duration::from_millis(150), observed_rx.recv()).await
        {
            assert_eq!(item, "other", "second connection issued {}", item);
        }
        commands
            .send(HelperCommand::Shutdown)
            .await
            .expect("shutdown helper");
        tokio::time::timeout(WAIT, task)
            .await
            .expect("helper loop did not exit")
            .expect("helper task");
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_discards_queued_input_from_lost_helper_connection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let server = tokio::spawn(async move {
            let first = vec![
                InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                },
                syn(),
                InputEvent {
                    kind: 1,
                    code: 30,
                    value: 0,
                },
                syn(),
            ];
            serve_startup_and_events(
                &listener,
                vec![WireMessage::Events { events: first }],
                false,
            )
            .await;
            let second = vec![
                InputEvent {
                    kind: 1,
                    code: 31,
                    value: 1,
                },
                syn(),
            ];
            serve_startup_and_events(
                &listener,
                vec![WireMessage::Events { events: second }],
                true,
            )
            .await;
        });

        let (input_tx, mut input_rx) = mpsc::channel(1);
        let (commands, commands_rx) = mpsc::channel(8);
        let (_critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (_warps, warp_rx) = mpsc::channel(4);
        let (node_tx, mut node_events) = mpsc::channel(32);
        let task = tokio::spawn(helper_loop(
            super::HelperLoopConfig {
                path,
                expected_exe: None,
                pipe_prefix: None,
                require_signature: false,
                session_source: super::HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Default::default(),
                touchpad_prefs: Default::default(),
            },
            super::HelperLoopChannels {
                input_tx,
                commands: commands_rx,
                critical: critical_rx,
                warps: warp_rx,
                node_events: node_tx,
            },
        ));
        commands
            .send(HelperCommand::GrabLocal)
            .await
            .expect("request helper capture");

        let mut disconnected = false;
        for _ in 0..12 {
            if let Event::HelperDisconnected = next_node_event(&mut node_events).await {
                disconnected = true;
                break;
            }
        }
        assert!(disconnected, "first helper connection must disconnect");
        let first_batch = input_rx.try_recv().expect("first key batch");
        assert_eq!(
            first_batch.first().copied(),
            Some(InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            })
        );
        assert_eq!(first_batch.last().copied(), Some(syn()));

        let mut reconnected = false;
        for _ in 0..16 {
            if let Event::HelperConnected = next_node_event(&mut node_events).await {
                reconnected = true;
                break;
            }
        }
        assert!(reconnected, "helper must reconnect");
        commands
            .send(HelperCommand::GrabLocal)
            .await
            .expect("request capture after reconnect");

        let first_after_reconnect = tokio::time::timeout(WAIT, input_rx.recv())
            .await
            .expect("reconnected helper event timed out")
            .expect("input channel closed");
        assert_eq!(
            first_after_reconnect,
            vec![
                InputEvent {
                    kind: 1,
                    code: 31,
                    value: 1,
                },
                syn(),
            ],
            "stale queued keys/syncs must not replay after reconnect"
        );
        assert!(input_rx.try_recv().is_err());

        commands
            .send(HelperCommand::Shutdown)
            .await
            .expect("shutdown helper loop");
        tokio::time::timeout(WAIT, task)
            .await
            .expect("helper loop did not exit")
            .expect("helper task");
        server.abort();
    }

    #[tokio::test]
    async fn old_protocol_v10_is_rejected_by_handshake_and_retried() {
        use limina_helper::PACKAGE_VERSION;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let (protocol_tx, mut protocol_rx) = mpsc::unbounded_channel::<&'static str>();
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept helper");
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let line = lines
                    .next_line()
                    .await
                    .expect("read version line")
                    .expect("version line present");
                let request: Request = serde_json::from_str(&line).expect("parse version");
                assert!(matches!(request, Request::Version), "got {line}");
                if attempt == 0 {
                    let old = format!("protocol=10;package={PACKAGE_VERSION}");
                    reply(&mut write, &old).await;
                    let _ = protocol_tx.send("rejected");
                    drop(lines);
                    drop(write);
                    continue;
                }
                reply(&mut write, &wire_version()).await;
                for expected in ["configure_touchpad", "warmup", "monitor_local", "release"] {
                    let line = lines
                        .next_line()
                        .await
                        .expect("read startup request")
                        .expect("startup request line");
                    let request: Request = serde_json::from_str(&line).expect("parse startup");
                    let kind = match request {
                        Request::ConfigureTouchpad { .. } => "configure_touchpad",
                        Request::Warmup => "warmup",
                        Request::MonitorLocal => "monitor_local",
                        Request::Release => "release",
                        other => panic!("unexpected startup request: {other:?}"),
                    };
                    assert_eq!(kind, expected);
                    reply(&mut write, "").await;
                }
                let _ = protocol_tx.send("accepted");
                while let Some(line) = lines.next_line().await.expect("read request") {
                    let request: Request = serde_json::from_str(&line).expect("parse request");
                    let shutdown = matches!(request, Request::Shutdown);
                    reply(&mut write, "").await;
                    if shutdown {
                        break;
                    }
                }
            }
        });
        let (input_tx, _input_rx) = mpsc::channel(8);
        let (commands, commands_rx) = mpsc::channel(8);
        let (_critical, critical_rx) = mpsc::channel(super::CRITICAL_QUEUE);
        let (_warps, warp_rx) = mpsc::channel(4);
        let (node_tx, _node_rx) = mpsc::channel(32);
        let task = tokio::spawn(helper_loop(
            super::HelperLoopConfig {
                path,
                expected_exe: None,
                pipe_prefix: None,
                require_signature: false,
                session_source: super::HelperSessionSource::Active,
                portable_helper: None,
                critical_retry: Default::default(),
                touchpad_prefs: Default::default(),
            },
            super::HelperLoopChannels {
                input_tx,
                commands: commands_rx,
                critical: critical_rx,
                warps: warp_rx,
                node_events: node_tx,
            },
        ));
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(4), protocol_rx.recv())
                .await
                .expect("first handshake timeout")
                .expect("protocol channel"),
            "rejected"
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), protocol_rx.recv())
                .await
                .expect("retry handshake timeout")
                .expect("protocol channel"),
            "accepted"
        );
        commands
            .send(HelperCommand::Shutdown)
            .await
            .expect("shutdown helper loop");
        tokio::time::timeout(WAIT, task)
            .await
            .expect("helper loop did not exit")
            .expect("helper task");
        server.abort();
    }
}

#[cfg(test)]
mod input_backlog_tests {
    use super::{InputQueueState, flush_input_batches, queue_input_event};
    use limina_proto::InputEvent;
    use std::collections::VecDeque;

    use tokio::sync::mpsc;

    fn event(kind: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { kind, code, value }
    }

    #[tokio::test]
    async fn pending_queue_preserves_fifo_and_reports_full_channel() {
        let (tx, mut rx) = mpsc::channel(1);
        let initial = vec![event(0, 0, 0)];
        tx.try_send(initial.clone()).expect("fill input channel");
        let mut pending = VecDeque::new();
        let down = event(1, 30, 1);
        let sync = event(0, 0, 0);
        let up = event(1, 30, 0);

        for event in [down, event(2, 0, 4), sync, up, sync] {
            assert_eq!(
                queue_input_event(&mut pending, event),
                InputQueueState::Continue
            );
        }
        assert_eq!(
            flush_input_batches(&mut pending, &tx),
            InputQueueState::Continue,
            "a full channel leaves the batch pending instead of dropping it"
        );
        assert_eq!(
            pending.iter().copied().collect::<Vec<_>>(),
            vec![down, event(2, 0, 4), sync, up, sync],
            "ordered events must survive a transient full channel"
        );
        assert_eq!(rx.try_recv().expect("initial batch"), initial);
        assert_eq!(
            flush_input_batches(&mut pending, &tx),
            InputQueueState::Continue
        );
        assert!(pending.is_empty());
        assert_eq!(
            rx.try_recv().expect("drained batch"),
            vec![down, event(2, 0, 4), sync, up, sync]
        );
    }
}

#[cfg(test)]
mod portable_helper_plan_tests {
    use super::portable_helper_plan;
    use std::path::{Path, PathBuf};

    #[test]
    fn portable_launch_skips_service_dry_run_and_explicit_socket() {
        let socket = Path::new(r"\\.\pipe\limina-helper-custom");
        assert!(portable_helper_plan(true, false, None, 42).is_none());
        assert!(portable_helper_plan(false, true, None, 42).is_none());
        assert!(portable_helper_plan(false, false, Some(socket), 42).is_none());
    }

    #[test]
    fn portable_launch_uses_pid_pipe_and_an_embedded_helper() {
        let plan = portable_helper_plan(false, false, None, 42).expect("portable helper plan");
        assert_eq!(plan.pipe, PathBuf::from(r"\\.\pipe\limina-helper-user-42"));
        assert!(
            plan.embedded,
            "portable helper must run in the node process"
        );
    }
}
