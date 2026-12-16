use std::collections::VecDeque;
use std::io;
#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_helper::HelperClient;
use limina_layout::Layout;
use limina_proto::{InputBatch, InputEvent};
use tokio::sync::{mpsc, oneshot};

use crate::events::Event;

mod session;

use session::{Flow, HelperSession, StartFailure};

/// Keep the physical grab briefly after focus returns locally. Rapid
/// back-and-forth crossings otherwise pay a pause/resume handshake (and may
/// drain a long queued evdev backlog) before the next handoff can forward
/// input, which appears as a delayed cursor jump on the target.
const CAPTURE_RELEASE_GRACE: Duration = Duration::from_millis(500);
const PENDING_INPUT_LIMIT: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputQueueState {
    Continue,
    Reconnect,
    Closed,
}

fn queue_input_event(
    pending: &mut VecDeque<InputEvent>,
    frame_has_key: &mut bool,
    input_tx: &mpsc::Sender<InputEvent>,
    event: InputEvent,
) -> InputQueueState {
    use mpsc::error::TrySendError;

    let is_rel = event.kind == limina_input::EV_REL;
    let is_sync = event.kind == limina_input::EV_SYN;
    let preserve = if is_sync {
        let keep = *frame_has_key;
        *frame_has_key = false;
        keep
    } else if is_rel {
        false
    } else {
        *frame_has_key = true;
        true
    };
    if !preserve {
        if pending.is_empty() {
            match input_tx.try_send(event) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(_)) => return InputQueueState::Closed,
            }
        }
        return InputQueueState::Continue;
    }
    if pending.is_empty() {
        match input_tx.try_send(event) {
            Ok(()) => return InputQueueState::Continue,
            Err(TrySendError::Full(event)) => {
                if pending.len() >= PENDING_INPUT_LIMIT {
                    return InputQueueState::Reconnect;
                }
                pending.push_back(event);
                return InputQueueState::Continue;
            }
            Err(TrySendError::Closed(_)) => return InputQueueState::Closed,
        }
    }
    if pending.len() >= PENDING_INPUT_LIMIT {
        return InputQueueState::Reconnect;
    }
    pending.push_back(event);
    InputQueueState::Continue
}

pub(crate) enum HelperCommand {
    Apply(InputBatch),
    ApplyNow(InputBatch),
    ReleaseAll,
    ReleaseLocal,
    ReleaseLocalAck(oneshot::Sender<bool>),
    PrepareLocal,
    GrabLocal,
    ClipboardWrite(String),
    Shutdown,
    Warp {
        side: String,
        along: u16,
        generation: u32,
        output: (i32, i32, u16, u16),
        workspace: (i32, i32, u16, u16),
        entry: Option<(i32, i32)>,
    },
}

#[derive(Default)]
pub(crate) struct ClipboardSlot {
    latest: Mutex<Option<String>>,
    notify: tokio::sync::Notify,
}

impl ClipboardSlot {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn store(&self, text: String) {
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
        self.notify.notify_one();
    }

    pub(crate) fn take(&self) -> Option<String> {
        self.latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[derive(Clone)]
pub(crate) struct HelperHandle {
    pub(crate) apply: mpsc::Sender<HelperCommand>,
    pub(crate) critical: mpsc::UnboundedSender<HelperCommand>,
    pub(crate) warp: mpsc::Sender<HelperCommand>,
    pub(crate) clipboard: Arc<ClipboardSlot>,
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
    use std::collections::BTreeMap;
    let mut out = Vec::with_capacity(events.len());
    let mut relative: BTreeMap<u16, i32> = BTreeMap::new();
    let flush = |out: &mut Vec<InputEvent>, relative: &mut BTreeMap<u16, i32>| {
        if relative.is_empty() {
            return;
        }
        for (code, value) in std::mem::take(relative) {
            out.push(InputEvent {
                kind: 2,
                code,
                value,
            });
        }
        out.push(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    };
    for event in events {
        match event.kind {
            2 => *relative.entry(event.code).or_insert(0) += event.value,
            0 if relative.is_empty() => out.push(event),
            0 => {}
            _ => {
                flush(&mut out, &mut relative);
                out.push(event);
            }
        }
    }
    flush(&mut out, &mut relative);
    out
}

#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortableHelperPlan {
    pub(crate) pipe: PathBuf,
    pub(crate) helper_exe: PathBuf,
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
    helper_exe: Option<&Path>,
    node_exe: &Path,
    pid: u32,
) -> Option<PortableHelperPlan> {
    if service || dry_run_input || helper_socket.is_some() {
        return None;
    }
    let helper_exe = helper_exe.map(Path::to_path_buf).unwrap_or_else(|| {
        node_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("limina-helper.exe")
    });
    Some(PortableHelperPlan {
        pipe: limina_ipc::portable_helper_pipe_path(pid),
        helper_exe,
    })
}

#[cfg(windows)]
pub(crate) type PortableHelperHandle = Arc<Mutex<PortableHelper>>;
#[cfg(not(windows))]
pub(crate) type PortableHelperHandle = ();

#[cfg(windows)]
pub(crate) struct PortableHelper {
    pub(crate) pipe: PathBuf,
    pub(crate) helper_exe: PathBuf,
    node_exe: PathBuf,
    session: u32,
    require_signature: bool,
    respawn: bool,
    _job: limina_ipc::HelperJob,
    _process: limina_ipc::SessionHelper,
}

// Windows kernel handles are process-wide and safe to pass between threads.
// The helper is only accessed through a Mutex by the supervisor and shutdown
// paths.
#[cfg(windows)]
// SAFETY: contained Windows kernel handles are process-wide and accessed only
// through the supervisor/shutdown Mutex.
unsafe impl Send for PortableHelper {}

#[cfg(windows)]
impl PortableHelper {
    pub(crate) fn spawn(
        plan: PortableHelperPlan,
        node_exe: &Path,
        require_signature: bool,
    ) -> io::Result<Self> {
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
        let job = limina_ipc::HelperJob::new()?;
        let process = limina_ipc::spawn_portable_helper(
            &job,
            &plan.helper_exe,
            &plan.pipe,
            session,
            Some(node_exe),
            Some(std::process::id()),
            require_signature,
        )?;
        Ok(Self {
            pipe: plan.pipe,
            helper_exe: plan.helper_exe,
            node_exe: node_exe.to_path_buf(),
            session,
            require_signature,
            respawn: true,
            _job: job,
            _process: process,
        })
    }

    /// Relaunch the helper in the same job if it exited unexpectedly.
    pub(crate) fn ensure_running(&mut self) -> io::Result<()> {
        if !self.respawn || !self._process.wait_for_exit(Duration::ZERO) {
            return Ok(());
        }
        let process = limina_ipc::spawn_portable_helper(
            &self._job,
            &self.helper_exe,
            &self.pipe,
            self.session,
            Some(&self.node_exe),
            Some(std::process::id()),
            self.require_signature,
        )?;
        self._process = process;
        Ok(())
    }

    pub(crate) fn disable_respawn(&mut self) {
        self.respawn = false;
    }

    /// Give a normally stopping helper time to finish its own cleanup before
    /// the kill-on-close job is dropped. Error exits terminate immediately.
    pub(crate) fn shutdown(&mut self, grace: Duration) {
        if grace.is_zero() || !self._process.wait_for_exit(grace) {
            self._process.terminate();
            let _ = self._process.wait_for_exit(Duration::from_secs(2));
        }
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
    if let Some(prefix) = prefix {
        if let Some(session) = limina_ipc::active_session_id() {
            let effective = if limina_ipc::privileged_helper_enabled() {
                limina_ipc::WINDOWS_PRIVILEGED_HELPER_PIPE_PREFIX
            } else {
                prefix
            };
            return PathBuf::from(format!("{effective}{session}"));
        }
    }
    let _ = prefix;
    base.to_path_buf()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn helper_loop(
    path: PathBuf,
    expected_exe: Option<PathBuf>,
    pipe_prefix: Option<String>,
    require_signature: bool,
    session_source: HelperSessionSource,
    portable_helper: Option<PortableHelperHandle>,
    clipboard_enabled: bool,
    input_tx: mpsc::Sender<InputEvent>,
    mut commands: mpsc::Receiver<HelperCommand>,
    mut critical: mpsc::UnboundedReceiver<HelperCommand>,
    mut warps: mpsc::Receiver<HelperCommand>,
    clipboard: Arc<ClipboardSlot>,
    node_events: mpsc::Sender<Event>,
) {
    #[cfg(not(windows))]
    let _ = (&portable_helper, require_signature);
    let mut capture_requested = false;
    let mut pending_input = VecDeque::new();
    let mut frame_has_key = false;
    loop {
        #[cfg(windows)]
        let active_session = match session_source {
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
            let _ = session_source;
            None
        };
        let active_path = helper_path(&path, pipe_prefix.as_deref());
        #[cfg(windows)]
        let connect_result = if limina_ipc::privileged_helper_enabled() {
            HelperClient::connect_privileged_with_expected(
                &active_path,
                expected_exe.as_deref(),
                active_session,
                require_signature,
            )
            .await
        } else {
            HelperClient::connect_with_expected(
                &active_path,
                expected_exe.as_deref(),
                active_session,
            )
            .await
        };
        #[cfg(not(windows))]
        let connect_result = HelperClient::connect_with_expected(
            &active_path,
            expected_exe.as_deref(),
            active_session,
        )
        .await;
        let helper = match connect_result {
            Ok(helper) => helper,
            Err(err) => {
                tracing::warn!(%err, "helper connect failed; retrying");
                #[cfg(windows)]
                ensure_portable_helper_running(&portable_helper);
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let mut session = HelperSession::new(helper, capture_requested, clipboard_enabled);
        match session.start(&node_events).await {
            Ok(()) => {}
            Err(StartFailure::Retry) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(StartFailure::Fatal) => {
                let _ = node_events.send(Event::HelperDisconnected).await;
                return;
            }
        }
        // The helper reports its first capture block/ready generation
        // immediately after connecting. Drop the previous connection's
        // high-water mark before that frame can arrive.
        if node_events.send(Event::HelperConnected).await.is_err() {
            return;
        }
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
        loop {
            while let Some(event) = pending_input.pop_front() {
                match input_tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event)) => {
                        pending_input.push_front(event);
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            let flow = tokio::select! {
                biased;
                command = warps.recv(), if critical.is_empty() => {
                    session.handle_warp(command, false, true, &node_events).await
                }
                command = commands.recv(), if critical.is_empty() => {
                    let Some(command) = command else { return; };
                    if matches!(command, HelperCommand::Shutdown) {
                        #[cfg(windows)]
                        disable_portable_respawn(&portable_helper);
                    }
                    session
                        .handle_command(command, false, &mut commands, &node_events)
                        .await
                }
                command = critical.recv() => {
                    let Some(command) = command else { return; };
                    if matches!(command, HelperCommand::Shutdown) {
                        #[cfg(windows)]
                        disable_portable_respawn(&portable_helper);
                    }
                    session
                        .handle_command(command, true, &mut commands, &node_events)
                        .await
                }
                permit = input_tx.reserve(), if !pending_input.is_empty() => {
                    let Ok(permit) = permit else { return; };
                    if let Some(event) = pending_input.pop_front() {
                        permit.send(event);
                    }
                    Flow::Continue
                }
                event = async {
                    match session.events.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending().await,
                    }
                } => match event {
                    Some(event) => {
                        match queue_input_event(
                            &mut pending_input,
                            &mut frame_has_key,
                            &input_tx,
                            event,
                        ) {
                            InputQueueState::Continue => Flow::Continue,
                            InputQueueState::Reconnect => {
                                tracing::warn!("local key queue overflow; reconnecting helper");
                                Flow::Reconnect
                            }
                            InputQueueState::Closed => return,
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
                    Some(event) => session.handle_control_event(event, &node_events).await,
                    None => Flow::Reconnect,
                },
                _ = clipboard.notify.notified() => {
                    if let Some(text) = clipboard.take() {
                        session
                            .handle_command(
                                HelperCommand::ClipboardWrite(text),
                                false,
                                &mut commands,
                                &node_events,
                            )
                            .await
                    } else {
                        Flow::Continue
                    }
                }
                _ = async {
                    match session.release_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                }, if session.release_deadline.is_some() => {
                    session.flush_release_deadline().await
                }
                _ = health.tick() => {
                    if session.is_closed() {
                        tracing::warn!("helper connection closed; reconnecting");
                        Flow::Reconnect
                    } else {
                        Flow::Continue
                    }
                }
                _ = session_tick.tick(), if cfg!(windows) => {
                    if helper_path(&path, pipe_prefix.as_deref()) != active_path {
                        tracing::info!("active Windows session changed; reconnecting helper");
                        Flow::Reconnect
                    } else {
                        Flow::Continue
                    }
                }
                _ = regrab.tick(), if session.capture_requested && !session.captured => {
                    session.regrab(&node_events).await
                }
            };
            match flow {
                Flow::Continue => {}
                Flow::Reconnect => {
                    pending_input.clear();
                    frame_has_key = false;
                    break;
                }
                Flow::Exit => {
                    pending_input.clear();
                    let _ = node_events.send(Event::HelperDisconnected).await;
                    return;
                }
            }
        }
        tracing::warn!("helper connection lost; reconnecting");
        if node_events.send(Event::HelperDisconnected).await.is_err() {
            return;
        }
        // A reconnect has to re-establish the monitor before remote edge
        // attribution becomes trustworthy again.
        capture_requested = session.capture_requested;
        if session.monitor_available {
            let _ = node_events
                .send(Event::LocalMonitor { available: false })
                .await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(crate) fn workspace_geometry(layout: &Arc<Mutex<Layout>>) -> (i32, i32, u16, u16) {
    let graph = layout.lock().expect("layout mutex");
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
        .expect("layout mutex")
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
) -> std::io::Result<()> {
    let Some((abs_x, abs_y)) = absolute_warp_position(side, along, output, workspace, entry) else {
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

pub(crate) async fn send_helper(helper: &Option<HelperHandle>, command: HelperCommand) -> bool {
    let Some(helper) = helper else {
        return false;
    };
    // The main loop must never block on a full helper queue: a helper
    // restart or a burst of input would otherwise stall focus handling.
    // Focus/edge commands use an unbounded critical queue; input batches
    // are droppable and must never delay those commands.
    match command {
        HelperCommand::Apply(batch) => {
            let has_key = batch.events.iter().any(|event| event.kind == 1);
            if helper.apply.try_send(HelperCommand::Apply(batch)).is_err() {
                if has_key {
                    // A dropped key event can leave a key/button down.
                    let _ = helper.critical.send(HelperCommand::ReleaseAll);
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
        HelperCommand::ClipboardWrite(text) => {
            // Latest write wins; never let clipboard churn grow memory or
            // place remote text ahead of input release/focus work.
            helper.clipboard.store(text);
            true
        }
        command => helper.critical.send(command).is_ok(),
    }
}

pub(crate) async fn set_local_capture(
    helper: &Option<HelperHandle>,
    capture: &mut bool,
    desired: bool,
    enabled: bool,
) {
    struct CriticalCapture<'a> {
        helper: &'a Option<HelperHandle>,
    }

    impl limina_node::release::CaptureSink for CriticalCapture<'_> {
        fn send(&mut self, command: limina_node::release::CaptureCommand) {
            use limina_node::release::CaptureCommand;
            let Some(helper) = self.helper else {
                return;
            };
            // Critical commands are unbounded, so queueing cannot block the
            // focus path and the release order is preserved exactly.
            let command = match command {
                CaptureCommand::GrabLocal => HelperCommand::GrabLocal,
                CaptureCommand::ReleaseAll => HelperCommand::ReleaseAll,
                CaptureCommand::ReleaseLocal => HelperCommand::ReleaseLocal,
            };
            let _ = helper.critical.send(command);
        }
    }

    limina_node::release::apply_capture(&mut CriticalCapture { helper }, capture, desired, enabled);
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
    use super::{absolute_warp_position, relative_warp_slam, warp_entry_position};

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
mod clipboard_queue_tests {
    use super::{ClipboardSlot, HelperCommand, HelperHandle, send_helper};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn clipboard_writes_are_latest_wins_and_never_fill_critical_queue() {
        let (apply, _apply_rx) = mpsc::channel(8);
        let (critical, mut critical_rx) = mpsc::unbounded_channel();
        let (warp, _warp_rx) = mpsc::channel(8);
        let clipboard = Arc::new(ClipboardSlot::new());
        let helper = Some(HelperHandle {
            apply,
            critical,
            warp,
            clipboard: Arc::clone(&clipboard),
        });
        for index in 0..100 {
            assert!(
                send_helper(
                    &helper,
                    HelperCommand::ClipboardWrite(format!("clipboard-{index}"))
                )
                .await
            );
        }
        assert_eq!(clipboard.take().as_deref(), Some("clipboard-99"));
        assert!(clipboard.take().is_none());
        assert!(critical_rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod capture_release_tests {
    use super::{
        ClipboardSlot, HelperCommand, HelperHandle, capture_update_applies, set_local_capture,
    };
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn fake_helper() -> (Option<HelperHandle>, mpsc::UnboundedReceiver<HelperCommand>) {
        let (apply, _apply_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::unbounded_channel();
        let (warp, _warp_rx) = mpsc::channel(8);
        let clipboard = Arc::new(ClipboardSlot::new());
        (
            Some(HelperHandle {
                apply,
                critical,
                warp,
                clipboard,
            }),
            critical_rx,
        )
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
    use std::sync::Arc;
    use std::time::Duration;

    use limina_helper::{Request, WireMessage, wire_version};
    use limina_proto::{InputBatch, InputEvent, OutputAnnounce, Side};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::{ClipboardSlot, HelperCommand, helper_loop};
    use crate::events::Event;

    const WAIT: Duration = Duration::from_secs(3);

    #[derive(Debug)]
    struct Observed {
        kind: &'static str,
        batch: Option<InputBatch>,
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
        InputBatch { epoch, seq, events }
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
                        Request::ClipboardStart => ("clipboard_start", None),
                        Request::ClipboardStop => ("clipboard_stop", None),
                        Request::ClipboardWrite { .. } => ("clipboard_write", None),
                        Request::Prepare => ("prepare", None),
                        Request::Grab => ("grab", None),
                        Request::Release => ("release", None),
                        Request::ReleaseAll => ("release_all", None),
                        Request::Shutdown => ("shutdown", None),
                        Request::Ping => ("ping", None),
                        Request::Apply { batch } => ("apply", Some(batch)),
                        Request::ApplyFast { batch } => ("apply_fast", Some(batch)),
                    };
                    let _ = observed.send(Observed { kind, batch });
                    // ApplyFast is deliberately fire-and-forget; a reply here
                    // would be consumed by the next request instead of the
                    // matching request.
                    if kind == "apply_fast" {
                        continue;
                    }
                    let message = if kind == "version" {
                        wire_version()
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

    async fn next_observed(observed: &mut mpsc::UnboundedReceiver<Observed>) -> Observed {
        tokio::time::timeout(WAIT, observed.recv())
            .await
            .expect("helper command timed out")
            .expect("helper observation channel closed")
    }

    struct Fixture {
        commands: mpsc::Sender<HelperCommand>,
        critical: mpsc::UnboundedSender<HelperCommand>,
        warps: mpsc::Sender<HelperCommand>,
        clipboard: Arc<ClipboardSlot>,
        scripted: mpsc::UnboundedSender<WireMessage>,
        observed: mpsc::UnboundedReceiver<Observed>,
        node_events: mpsc::Receiver<Event>,
        task: tokio::task::JoinHandle<()>,
        server: tokio::task::JoinHandle<()>,
        _input_rx: mpsc::Receiver<InputEvent>,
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
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind fake helper socket");
        let (observed_tx, observed) = mpsc::unbounded_channel();
        let (scripted, scripted_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve_fake_helper(listener, observed_tx, scripted_rx));

        let (input_tx, input_rx) = mpsc::channel(8);
        let (commands, commands_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::unbounded_channel();
        let (warps, warp_rx) = mpsc::channel(4);
        let clipboard = Arc::new(ClipboardSlot::new());
        let (node_tx, node_rx) = mpsc::channel(16);
        let task = tokio::spawn(helper_loop(
            path,
            None,
            None,
            false,
            super::HelperSessionSource::Active,
            None,
            false,
            input_tx,
            commands_rx,
            critical_rx,
            warp_rx,
            Arc::clone(&clipboard),
            node_tx,
        ));

        let mut fixture = Fixture {
            commands,
            critical,
            warps,
            clipboard,
            scripted,
            observed,
            node_events: node_rx,
            task,
            server,
            _input_rx: input_rx,
            _dir: dir,
        };
        for expected in ["version", "warmup", "monitor_local", "release"] {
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
    async fn critical_commands_preempt_a_queued_apply_but_keep_release_order() {
        let mut fixture = start().await;
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .expect("critical grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");

        // Queue an apply and both release commands before the loop runs. The
        // critical queue must be drained first, and ReleaseAll must precede
        // the deferred physical release.
        fixture
            .commands
            .try_send(HelperCommand::Apply(batch(3, 7, vec![rel(0, 2), syn()])))
            .expect("queued apply");
        fixture
            .critical
            .send(HelperCommand::ReleaseAll)
            .expect("critical release all");
        fixture
            .critical
            .send(HelperCommand::ReleaseLocal)
            .expect("critical release local");

        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "release_all"
        );
        assert_eq!(
            next_observed(&mut fixture.observed).await.kind,
            "apply_fast"
        );
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "release");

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
    async fn repeated_critical_grab_is_not_duplicated() {
        let mut fixture = start().await;
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
            .expect("grab");
        assert_eq!(next_observed(&mut fixture.observed).await.kind, "grab");
        // The second grab is queued while the loop is idle; critical commands
        // are FIFO, so shutdown only runs after it has been consumed.
        fixture
            .critical
            .send(HelperCommand::GrabLocal)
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
                assert!(revision > 0);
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
                },
                crate::events::HelperEdgeCandidate {
                    output: 0,
                    side: Side::Top,
                    along: 250,
                },
            ]
        );
        let rest = shutdown(fixture).await;
        assert!(rest.iter().all(|item| item.kind == "shutdown"));
    }

    #[tokio::test]
    async fn clipboard_text_event_reaches_node_events() {
        let mut fixture = start().await;
        fixture.script(WireMessage::ClipboardText {
            text: "from helper".to_owned(),
        });
        assert!(matches!(
            next_node_event(&mut fixture.node_events).await,
            Event::HelperClipboardText { text } if text == "from helper"
        ));
        let rest = shutdown(fixture).await;
        assert!(rest.iter().all(|item| item.kind == "shutdown"));
    }

    #[tokio::test]
    async fn clipboard_writes_do_not_starve_helper_events() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut fixture = start().await;
        let clipboard = Arc::clone(&fixture.clipboard);
        let stop = Arc::new(AtomicBool::new(false));
        let spam_stop = Arc::clone(&stop);
        let spam = tokio::spawn(async move {
            let mut index = 0usize;
            while !spam_stop.load(Ordering::Relaxed) {
                clipboard.store(format!("clipboard-{index}"));
                index = index.wrapping_add(1);
                tokio::task::yield_now().await;
            }
        });
        fixture.script(WireMessage::ClipboardText {
            text: "must-drain".to_owned(),
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut seen = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(
                Duration::from_millis(100),
                next_node_event(&mut fixture.node_events),
            )
            .await
            {
                Ok(Event::HelperClipboardText { text }) if text == "must-drain" => {
                    seen = true;
                    break;
                }
                _ => {}
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = spam.await;
        assert!(
            seen,
            "helper control events must drain while clipboard writes are pending"
        );
        let rest = shutdown(fixture).await;
        assert!(rest.iter().any(|item| item.kind == "shutdown"));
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
        let (_critical, critical_rx) = mpsc::unbounded_channel();
        let (_warps, warp_rx) = mpsc::channel(4);
        let clipboard = Arc::new(ClipboardSlot::new());
        let (node_tx, mut node_events) = mpsc::channel(32);
        let task = tokio::spawn(helper_loop(
            path,
            None,
            None,
            false,
            super::HelperSessionSource::Active,
            None,
            false,
            input_tx,
            commands_rx,
            critical_rx,
            warp_rx,
            clipboard,
            node_tx,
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
        assert_eq!(
            input_rx.try_recv().expect("first key event"),
            InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }
        );

        let first_after_reconnect = tokio::time::timeout(WAIT, input_rx.recv())
            .await
            .expect("reconnected helper event timed out")
            .expect("input channel closed");
        assert_eq!(
            first_after_reconnect,
            InputEvent {
                kind: 1,
                code: 31,
                value: 1,
            },
            "stale queued keys/syncs must not replay after reconnect"
        );
        assert_eq!(
            tokio::time::timeout(WAIT, input_rx.recv())
                .await
                .expect("reconnected helper sync timed out")
                .expect("input channel closed"),
            syn()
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
}

#[cfg(test)]
mod input_backlog_tests {
    use super::{InputQueueState, queue_input_event};
    use limina_proto::InputEvent;
    use std::collections::VecDeque;
    use tokio::sync::mpsc;

    fn event(kind: u16, code: u16, value: i32) -> InputEvent {
        InputEvent { kind, code, value }
    }

    #[tokio::test]
    async fn pending_queue_keeps_key_sync_order_and_drops_motion_when_full() {
        let (tx, mut rx) = mpsc::channel(1);
        let initial = event(0, 0, 0);
        tx.try_send(initial).expect("fill input channel");
        let mut pending = VecDeque::new();
        let mut frame_has_key = false;
        let down = event(1, 30, 1);
        let sync = event(0, 0, 0);
        let up = event(1, 30, 0);

        assert_eq!(
            queue_input_event(&mut pending, &mut frame_has_key, &tx, down),
            InputQueueState::Continue
        );
        assert_eq!(
            queue_input_event(&mut pending, &mut frame_has_key, &tx, event(2, 0, 4)),
            InputQueueState::Continue
        );
        assert_eq!(
            queue_input_event(&mut pending, &mut frame_has_key, &tx, sync),
            InputQueueState::Continue
        );
        assert_eq!(
            queue_input_event(&mut pending, &mut frame_has_key, &tx, up),
            InputQueueState::Continue
        );
        assert_eq!(
            queue_input_event(&mut pending, &mut frame_has_key, &tx, sync),
            InputQueueState::Continue
        );
        assert_eq!(
            pending.iter().copied().collect::<Vec<_>>(),
            vec![down, sync, up, sync],
            "key down/up and their frame syncs must stay FIFO"
        );
        assert_eq!(rx.try_recv().expect("initial event"), initial);
        while let Some(event) = pending.pop_front() {
            tx.try_send(event).expect("drain ordered backlog");
            assert_eq!(rx.try_recv().expect("drained event"), event);
        }
        assert!(!frame_has_key);
    }
}

#[cfg(test)]
mod portable_helper_plan_tests {
    use super::portable_helper_plan;
    use std::path::{Path, PathBuf};

    #[test]
    fn portable_launch_skips_service_dry_run_and_explicit_socket() {
        let node = PathBuf::from("Limina").join("limina-node.exe");
        let socket = Path::new(r"\\.\pipe\limina-helper-custom");
        assert!(portable_helper_plan(true, false, None, None, &node, 42).is_none());
        assert!(portable_helper_plan(false, true, None, None, &node, 42).is_none());
        assert!(portable_helper_plan(false, false, Some(socket), None, &node, 42).is_none());
    }

    #[test]
    fn portable_launch_uses_pid_pipe_and_sibling_or_explicit_helper() {
        let node = PathBuf::from("Limina").join("limina-node.exe");
        let plan = portable_helper_plan(false, false, None, None, &node, 42)
            .expect("portable helper plan");
        assert_eq!(plan.pipe, PathBuf::from(r"\\.\pipe\limina-helper-user-42"));
        assert_eq!(
            plan.helper_exe,
            node.parent()
                .expect("node parent")
                .join("limina-helper.exe")
        );

        let explicit = Path::new("Custom").join("helper.exe");
        let plan = portable_helper_plan(false, false, None, Some(&explicit), &node, 7)
            .expect("portable helper plan");
        assert_eq!(plan.pipe, PathBuf::from(r"\\.\pipe\limina-helper-user-7"));
        assert_eq!(plan.helper_exe, explicit);
    }
}
