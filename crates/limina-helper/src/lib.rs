//! Protocol and client for the privileged input helper.

#![forbid(unsafe_code)]

#[cfg(windows)]
extern crate self as limina_helper;

use std::collections::VecDeque;
use std::io;
use std::path::Path;

#[cfg(unix)]
use limina_ipc::connect;
use limina_ipc::{BoundedLine, ControlWriteHalf};

pub mod dispatch;
#[cfg(windows)]
pub mod serve;
pub mod session;
#[cfg(windows)]
pub mod windows;
use limina_proto::{InputBatch, InputEvent, OutputAnnounce};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// What the Windows helper client loop should do after a Shutdown request.
/// Standalone helpers terminate their own process; the portable embedded
/// helper must only return so the host node can finish its own teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperShutdownAction {
    ExitProcess,
    ReturnToEmbedder,
}

pub const fn helper_shutdown_action(embedded: bool) -> HelperShutdownAction {
    if embedded {
        HelperShutdownAction::ReturnToEmbedder
    } else {
        HelperShutdownAction::ExitProcess
    }
}

/// Helper wire-protocol version. A daemon refuses a helper with a different
/// value rather than interpreting an incompatible request stream. Version 16
/// adds Linux touchpad translation configuration, cursor position queries,
/// shake tracking, and action side-button swallowing. Version 15 adds
/// display-sleep inhibition, session-info reporting, injection-conflict
/// reporting, and the third-party injection policy. Version 14 widened
/// `InputBatch.epoch` to `u64`; version 13 added `PushTrack`, batched helper
/// event frames, and local pointer samples; older builds fail exact version
/// negotiation and must be upgraded with the daemon.
pub const PROTOCOL_VERSION: &str = "16";
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Maximum JSON line accepted from either side of the helper protocol.
pub const MAX_HELPER_LINE_BYTES: usize = 64 * 1024;
// `{"kind":65535,"code":65535,"value":-2147483648}` is 47 bytes. Leave one
// byte for each separator and one for the envelope margin below.
const MAX_ENCODED_INPUT_EVENT_BYTES: usize = 48;
const APPLY_FAST_ENVELOPE_BYTES: usize = 96;
const MAX_EVENTS_PER_APPLY_LINE: usize =
    (MAX_HELPER_LINE_BYTES - APPLY_FAST_ENVELOPE_BYTES) / (MAX_ENCODED_INPUT_EVENT_BYTES + 1);

pub fn wire_version() -> String {
    format!("protocol={PROTOCOL_VERSION};package={PACKAGE_VERSION}")
}

/// Sample lightweight process health without touching input state.
pub fn process_metrics() -> limina_ipc::HelperMetrics {
    let collected_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    #[cfg(unix)]
    let open_fds = std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|entries| entries.filter_map(Result::ok).count() as u32);
    #[cfg(not(unix))]
    let open_fds = None;
    #[cfg(windows)]
    let open_handles = limina_input::windows::process_handle_count();
    #[cfg(not(windows))]
    let open_handles = None;
    limina_ipc::HelperMetrics {
        open_fds,
        open_handles,
        collected_at_ms,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Version,
    Warmup,
    Prepare,
    Grab,
    MonitorLocal,
    MonitorStop,
    /// Arm or disarm unthrottled relative pointer displacement reporting for
    /// the post-edge push barrier.
    PushTrack {
        enabled: bool,
    },
    /// Query the global pointer position in logical desktop coordinates.
    QueryCursorPosition,
    /// Arm or disarm relative pointer displacement reporting for shake
    /// detection.
    SetShakeTracking {
        enabled: bool,
    },
    /// Swallow configured mouse side buttons while input stays local.
    SetActionSideButtons {
        mouse_back: bool,
        mouse_forward: bool,
    },
    Release,
    ReleaseKeepKeys,
    Apply {
        batch: InputBatch,
    },
    ApplyFast {
        batch: InputBatch,
    },
    ReleaseAll,
    Shutdown,
    /// Lock the interactive Windows workstation from the session helper.
    LockWorkstation,
    /// Sample process descriptor/handle usage for `limina diag`.
    Metrics,
    /// Hold or release the interactive display/idle inhibitor for an active
    /// remote input lease.
    SetIdleInhibit {
        enabled: bool,
    },
    /// Explicitly ignore third-party injected input while captured.
    SetInjectionPolicy {
        ignore_third_party_injected: bool,
    },
    /// Configure Linux touchpad translation and tap/scroll preferences.
    ConfigureTouchpad {
        enabled: bool,
        tap_to_click: bool,
        natural_scroll: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCandidate {
    pub output: u16,
    pub side: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMessage {
    Reply {
        ok: bool,
        message: String,
    },
    Event {
        event: InputEvent,
    },
    Events {
        events: Vec<InputEvent>,
    },
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    MonitorLost,
    /// The local activity monitor is live again after a device hotplug or an
    /// internal restart. Distinguishes recovery from stale queued activity.
    MonitorReady,
    /// Latest observation of physical input devices on the helper host.
    /// `false` is emitted only after a successful discovery found no devices;
    /// monitor loss or helper disconnect makes this state unknown again.
    InputPresence {
        present: bool,
    },
    /// A deferred grab finished. Sent without a request so a slow capture
    /// prewarm can never hold up release or warp commands.
    Captured {
        ok: bool,
        message: String,
    },
    /// Display outputs available to the interactive session. Produced by the
    /// Windows output reporting.
    Outputs {
        outputs: Vec<OutputAnnounce>,
    },
    /// Left/right/middle buttons currently held by a local pointer.
    LocalPointerButtons {
        buttons: u8,
    },
    /// One unthrottled relative pointer displacement sample while push or
    /// shake tracking is armed.
    LocalPointerDelta {
        dx: i32,
        dy: i32,
    },
    /// Whether a relative pointer device is available for push tracking.
    PointerCapability {
        available: bool,
    },
    /// Current left/right/middle button state without a displacement sample.
    PointerState {
        buttons: u8,
    },
    /// A pointer reached a physical outer edge. Produced by the Windows edge
    /// detection.
    Edge {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<EdgeCandidate>,
    },
    /// Updated cursor position while a reported edge push or dwell is still
    /// waiting for the daemon's decision.
    EdgePosition {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Injection is blocked at an integrity boundary. Produced by the Windows
    /// UIPI boundary detection.
    CaptureBlocked {
        reason: String,
        generation: u32,
    },
    /// Injection may resume after a `CaptureBlocked`. Produced by the Windows
    /// UIPI boundary detection.
    CaptureReady {
        generation: u32,
    },
    /// The pointer left the outer edge before a dwell completed.
    EdgeCancel,
    /// Current interactive session environment reported by the helper.
    SessionInfo {
        rdp_session_active: bool,
    },
    /// Third-party injected input loop detected and capture must fail local.
    InputConflict {
        active: bool,
    },
}

/// Control events share one bounded channel so their wire order survives. The
/// channel is sized to absorb a burst, and pointer `LocalActivity` frames may
/// only use capacity above [`CONTROL_LOCAL_ACTIVITY_RESERVE`]; a mouse flood
/// therefore drops only itself and can never displace edges, capture state, or
/// local keys.
const CONTROL_CHANNEL_CAPACITY: usize = 256;
const CONTROL_LOCAL_ACTIVITY_RESERVE: usize = 32;

/// Control-plane event from the helper. The reader preserves wire order on a
/// single bounded channel; input events keep their separate data-plane
/// channel because a slow consumer may drop them without losing control.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperEvent {
    CaptureUpdate(CaptureUpdate),
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    MonitorLost,
    MonitorReady,
    InputPresence {
        present: bool,
    },
    PointerCapability {
        available: bool,
    },
    PointerState {
        buttons: u8,
    },
    PointerDelta {
        dx: i32,
        dy: i32,
    },
    Outputs(Vec<OutputAnnounce>),
    Edge {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        candidates: Vec<EdgeCandidate>,
    },
    EdgePosition {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    CaptureBlocked {
        reason: String,
        generation: u32,
    },
    CaptureReady {
        generation: u32,
    },
    EdgeCancel,
    SessionInfo {
        rdp_session_active: bool,
    },
    InputConflict {
        active: bool,
    },
}

/// Result of a grab that the helper completed after acknowledging it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureUpdate {
    pub ok: bool,
    pub message: String,
}

#[cfg(windows)]
fn resolve_windows_helper_exe(expected: Option<&Path>) -> io::Result<std::path::PathBuf> {
    expected
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("limina-helper.exe")))
        })
        .ok_or_else(|| io::Error::other("cannot resolve helper executable"))
}

const INPUT_PENDING_LIMIT: usize = 8192;
const CONTROL_PENDING_LIMIT: usize = CONTROL_CHANNEL_CAPACITY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardOutcome {
    Continue,
    Overflow,
    Closed,
}

fn forward_ok(outcome: ForwardOutcome) -> bool {
    match outcome {
        ForwardOutcome::Continue => true,
        ForwardOutcome::Overflow => {
            eprintln!("limina-helper-client: pending event queue overflow");
            false
        }
        ForwardOutcome::Closed => false,
    }
}

fn classify_input_event(event: &InputEvent, frame_has_key: &mut bool) -> bool {
    let is_rel = event.kind == limina_input::EV_REL;
    let is_sync = event.kind == limina_input::EV_SYN;
    if is_sync {
        let keep = *frame_has_key;
        *frame_has_key = false;
        keep
    } else if is_rel {
        false
    } else {
        *frame_has_key = true;
        true
    }
}

fn advance_input_frame(events: &[InputEvent], frame_has_key: &mut bool) {
    for event in events {
        let _ = classify_input_event(event, frame_has_key);
    }
}

fn forward_input_batch(
    event_tx: &mpsc::Sender<Vec<InputEvent>>,
    pending: &mut VecDeque<InputEvent>,
    frame_has_key: &mut bool,
    events: Vec<InputEvent>,
) -> ForwardOutcome {
    use mpsc::error::TrySendError;

    if pending.is_empty() && event_tx.capacity() > 0 {
        let frame_before = *frame_has_key;
        let mut frame_after = frame_before;
        advance_input_frame(&events, &mut frame_after);
        match event_tx.try_send(events) {
            Ok(()) => {
                *frame_has_key = frame_after;
                return ForwardOutcome::Continue;
            }
            Err(TrySendError::Full(events)) => {
                *frame_has_key = frame_before;
                return preserve_input_batch(pending, frame_has_key, events);
            }
            Err(TrySendError::Closed(_)) => return ForwardOutcome::Closed,
        }
    }
    preserve_input_batch(pending, frame_has_key, events)
}

fn preserve_input_batch(
    pending: &mut VecDeque<InputEvent>,
    frame_has_key: &mut bool,
    events: Vec<InputEvent>,
) -> ForwardOutcome {
    let mut kept = Vec::new();
    for event in events {
        if classify_input_event(&event, frame_has_key) {
            kept.push(event);
        }
    }
    if kept.is_empty() {
        return ForwardOutcome::Continue;
    }
    if pending.len().saturating_add(kept.len()) > INPUT_PENDING_LIMIT {
        return ForwardOutcome::Overflow;
    }
    pending.extend(kept);
    ForwardOutcome::Continue
}

fn flush_input_pending(
    event_tx: &mpsc::Sender<Vec<InputEvent>>,
    pending: &mut VecDeque<InputEvent>,
) -> ForwardOutcome {
    use mpsc::error::TrySendError;

    while !pending.is_empty() {
        let len = pending.len().min(64);
        let batch: Vec<InputEvent> = pending.drain(..len).collect();
        match event_tx.try_send(batch) {
            Ok(()) => {}
            Err(TrySendError::Full(batch)) => {
                for event in batch.into_iter().rev() {
                    pending.push_front(event);
                }
                break;
            }
            Err(TrySendError::Closed(_)) => return ForwardOutcome::Closed,
        }
    }
    ForwardOutcome::Continue
}

fn forward_control_event(
    control_tx: &mpsc::Sender<HelperEvent>,
    pending: &mut VecDeque<HelperEvent>,
    event: HelperEvent,
    droppable: bool,
) -> ForwardOutcome {
    use mpsc::error::TrySendError;

    if droppable {
        if pending.is_empty() && control_tx.capacity() > CONTROL_LOCAL_ACTIVITY_RESERVE {
            match control_tx.try_send(event) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Closed(_)) => return ForwardOutcome::Closed,
            }
        }
        return ForwardOutcome::Continue;
    }
    if pending.is_empty() {
        match control_tx.try_send(event) {
            Ok(()) => return ForwardOutcome::Continue,
            Err(TrySendError::Full(event)) => {
                if pending.len() >= CONTROL_PENDING_LIMIT {
                    return ForwardOutcome::Overflow;
                }
                pending.push_back(event);
                return ForwardOutcome::Continue;
            }
            Err(TrySendError::Closed(_)) => return ForwardOutcome::Closed,
        }
    }
    if pending.len() >= CONTROL_PENDING_LIMIT {
        return ForwardOutcome::Overflow;
    }
    pending.push_back(event);
    ForwardOutcome::Continue
}

fn flush_control_pending(
    control_tx: &mpsc::Sender<HelperEvent>,
    pending: &mut VecDeque<HelperEvent>,
) -> ForwardOutcome {
    use mpsc::error::TrySendError;

    while let Some(event) = pending.pop_front() {
        match control_tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(event)) => {
                pending.push_front(event);
                break;
            }
            Err(TrySendError::Closed(_)) => return ForwardOutcome::Closed,
        }
    }
    ForwardOutcome::Continue
}

fn apply_event_chunks(events: &[InputEvent]) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut last_sync_end = None;
    for (index, event) in events.iter().enumerate() {
        if index - start == MAX_EVENTS_PER_APPLY_LINE {
            let end = last_sync_end.filter(|&end| end > start).unwrap_or(index);
            chunks.push((start, end));
            start = end;
            last_sync_end = None;
        }
        if event.kind == limina_input::EV_SYN {
            last_sync_end = Some(index + 1);
        }
    }
    if start < events.len() {
        chunks.push((start, events.len()));
    }
    chunks
}

pub struct HelperClient {
    writer: ControlWriteHalf,
    replies: mpsc::Receiver<WireMessage>,
    poisoned: bool,
    events: Option<mpsc::Receiver<Vec<InputEvent>>>,
    control: Option<mpsc::Receiver<HelperEvent>>,
    reader: JoinHandle<()>,
}

impl HelperClient {
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::connect_with_expected(path, None, None).await
    }

    pub async fn connect_with_expected(
        path: impl AsRef<Path>,
        _expected_exe: Option<&Path>,
        expected_session: Option<u32>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let (read, write) = connect(path.as_ref()).await?.into_split();
        #[cfg(windows)]
        let (read, write) = {
            let exe = resolve_windows_helper_exe(_expected_exe)?;
            limina_ipc::connect_user(path.as_ref(), &exe, expected_session)
                .await?
                .into_split()
        };
        #[cfg(not(any(unix, windows)))]
        let (read, write) = return Err(io::Error::other("unsupported platform"));
        #[cfg(not(windows))]
        let _ = expected_session;
        Self::from_split(read, write)
    }

    /// Connect to a SYSTEM-only privileged helper pipe. Both the pipe server
    /// and the client are LocalSystem; the image, session, and (when required)
    /// Authenticode signature are verified before the connection is used.
    #[cfg(windows)]
    pub async fn connect_privileged_with_expected(
        path: impl AsRef<Path>,
        expected_exe: Option<&Path>,
        expected_session: Option<u32>,
        require_signature: bool,
    ) -> io::Result<Self> {
        let exe = resolve_windows_helper_exe(expected_exe)?;
        let (read, write) = limina_ipc::connect_privileged(
            path.as_ref(),
            &exe,
            expected_session,
            require_signature,
        )
        .await?
        .into_split();
        Self::from_split(read, write)
    }

    fn from_split(read: limina_ipc::ControlReadHalf, write: ControlWriteHalf) -> io::Result<Self> {
        let (reply_tx, replies) = mpsc::channel(64);
        let (event_tx, events) = mpsc::channel::<Vec<InputEvent>>(256);
        let (control_tx, control) = mpsc::channel(CONTROL_CHANNEL_CAPACITY);
        let reader = tokio::spawn(async move {
            struct AbortTask(JoinHandle<()>);
            impl Drop for AbortTask {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let (line_tx, mut line_rx) = mpsc::channel::<io::Result<Option<String>>>(8);
            let mut read = read;
            let line_task = tokio::spawn(async move {
                let mut line = String::new();
                loop {
                    line.clear();
                    let next = match read
                        .read_line_limited(&mut line, MAX_HELPER_LINE_BYTES)
                        .await
                    {
                        Ok(BoundedLine::Eof) => Ok(None),
                        Ok(BoundedLine::Line(_)) => Ok(Some(std::mem::take(&mut line))),
                        Ok(BoundedLine::TooLarge) => Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "helper line too large",
                        )),
                        Err(err) => Err(err),
                    };
                    let eof = matches!(next, Ok(None));
                    if line_tx.send(next).await.is_err() || eof {
                        return;
                    }
                }
            });
            let _line_task = AbortTask(line_task);
            let mut pending_input = VecDeque::new();
            let mut pending_control = VecDeque::new();
            let mut frame_has_key = false;
            loop {
                if !forward_ok(flush_input_pending(&event_tx, &mut pending_input))
                    || !forward_ok(flush_control_pending(&control_tx, &mut pending_control))
                {
                    break;
                }
                let line = tokio::select! {
                    line = line_rx.recv() => match line {
                        Some(Ok(Some(line))) => line,
                        Some(Ok(None)) | None => break,
                        Some(Err(err)) => {
                            eprintln!("limina-helper-client: read failed: {err}");
                            break;
                        }
                    },
                    permit = event_tx.reserve(), if !pending_input.is_empty() => {
                        let Ok(permit) = permit else { break; };
                        let len = pending_input.len().min(64);
                        let batch: Vec<InputEvent> = pending_input.drain(..len).collect();
                        permit.send(batch);
                        continue;
                    }
                    permit = control_tx.reserve(), if !pending_control.is_empty() => {
                        let Ok(permit) = permit else { break; };
                        if let Some(event) = pending_control.pop_front() {
                            permit.send(event);
                        }
                        continue;
                    }
                };
                match serde_json::from_str::<WireMessage>(&line) {
                    Ok(WireMessage::Reply { ok, message }) => {
                        if reply_tx
                            .send(WireMessage::Reply { ok, message })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(WireMessage::Event { event }) => {
                        if !forward_ok(forward_input_batch(
                            &event_tx,
                            &mut pending_input,
                            &mut frame_has_key,
                            vec![event],
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::Events { events }) => {
                        if !forward_ok(forward_input_batch(
                            &event_tx,
                            &mut pending_input,
                            &mut frame_has_key,
                            events,
                        )) {
                            break;
                        }
                    }
                    // Control events share one bounded channel so their
                    // wire order survives. Pointer activity is droppable;
                    // keys, edges, and capture state are not, so those wait
                    // in a bounded reader-owned queue while replies and
                    // control frames keep draining.
                    Ok(WireMessage::LocalActivity { key }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::LocalActivity { key },
                            !key,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::LocalKey { event }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::LocalKey { event },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::MonitorLost) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::MonitorLost,
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::MonitorReady) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::MonitorReady,
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::InputPresence { present }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::InputPresence { present },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::LocalPointerButtons { buttons }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::PointerState { buttons },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::LocalPointerDelta { dx, dy }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::PointerDelta { dx, dy },
                            true,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::PointerCapability { available }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::PointerCapability { available },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::PointerState { buttons }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::PointerState { buttons },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::Captured { ok, message }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::CaptureUpdate(CaptureUpdate { ok, message }),
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::Outputs { outputs }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::Outputs(outputs),
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::Edge {
                        output,
                        side,
                        x,
                        y,
                        width,
                        height,
                        candidates,
                    }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::Edge {
                                output,
                                side,
                                x,
                                y,
                                width,
                                height,
                                candidates,
                            },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::EdgePosition {
                        output,
                        side,
                        x,
                        y,
                        width,
                        height,
                    }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::EdgePosition {
                                output,
                                side,
                                x,
                                y,
                                width,
                                height,
                            },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::CaptureBlocked { reason, generation }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::CaptureBlocked { reason, generation },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::CaptureReady { generation }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::CaptureReady { generation },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::EdgeCancel) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::EdgeCancel,
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::SessionInfo { rdp_session_active }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::SessionInfo { rdp_session_active },
                            false,
                        )) {
                            break;
                        }
                    }
                    Ok(WireMessage::InputConflict { active }) => {
                        if !forward_ok(forward_control_event(
                            &control_tx,
                            &mut pending_control,
                            HelperEvent::InputConflict { active },
                            false,
                        )) {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!("limina-helper-client: bad line: {err}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            writer: write,
            replies,
            poisoned: false,
            events: Some(events),
            control: Some(control),
            reader,
        })
    }

    pub fn take_events(&mut self) -> Option<mpsc::Receiver<Vec<InputEvent>>> {
        self.events.take()
    }

    pub fn take_control_events(&mut self) -> Option<mpsc::Receiver<HelperEvent>> {
        self.control.take()
    }

    /// True once the reader has seen EOF or a protocol/read error. The daemon
    /// must notice this even while it has no command to send.
    pub fn is_closed(&self) -> bool {
        self.reader.is_finished()
    }

    pub async fn version(&mut self) -> io::Result<String> {
        self.request(Request::Version).await
    }

    pub async fn warmup(&mut self) -> io::Result<()> {
        self.request(Request::Warmup).await.map(|_| ())
    }

    pub async fn monitor_local(&mut self) -> io::Result<()> {
        self.request(Request::MonitorLocal).await.map(|_| ())
    }

    pub async fn push_track(&mut self, enabled: bool) -> io::Result<()> {
        self.request(Request::PushTrack { enabled })
            .await
            .map(|_| ())
    }

    pub async fn query_cursor_position(&mut self) -> io::Result<(i32, i32)> {
        let message = self.request(Request::QueryCursorPosition).await?;
        parse_cursor_position(&message)
    }

    pub async fn set_shake_tracking(&mut self, enabled: bool) -> io::Result<()> {
        self.request(Request::SetShakeTracking { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_action_side_buttons(
        &mut self,
        mouse_back: bool,
        mouse_forward: bool,
    ) -> io::Result<()> {
        self.request(Request::SetActionSideButtons {
            mouse_back,
            mouse_forward,
        })
        .await
        .map(|_| ())
    }

    pub async fn stop_local_monitor(&mut self) -> io::Result<()> {
        self.request(Request::MonitorStop).await.map(|_| ())
    }

    pub async fn ping(&mut self) -> io::Result<()> {
        self.request(Request::Ping).await.map(|_| ())
    }

    pub async fn prepare(&mut self) -> io::Result<()> {
        self.request(Request::Prepare).await.map(|_| ())
    }

    pub async fn grab(&mut self) -> io::Result<()> {
        self.request(Request::Grab).await.map(|_| ())
    }

    pub async fn release(&mut self) -> io::Result<()> {
        self.request(Request::Release).await.map(|_| ())
    }

    /// Release the physical grab/prewarm while preserving synthetic keys and
    /// buttons currently held for an active inbound remote session.
    pub async fn release_keep_keys(&mut self) -> io::Result<()> {
        self.request(Request::ReleaseKeepKeys).await.map(|_| ())
    }

    pub async fn apply(&mut self, batch: &InputBatch) -> io::Result<()> {
        self.request(Request::Apply {
            batch: batch.clone(),
        })
        .await
        .map(|_| ())
    }

    /// Queue an input batch without waiting for a helper reply. The reply
    /// round-trip is on the hot path and used to stall release/warp commands.
    pub async fn apply_fast(&mut self, batch: &InputBatch) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "helper connection is desynchronized",
            ));
        }
        if batch.events.len() <= MAX_EVENTS_PER_APPLY_LINE {
            return self
                .writer
                .write_json_line(&Request::ApplyFast {
                    batch: batch.clone(),
                })
                .await;
        }
        for (start, end) in apply_event_chunks(&batch.events) {
            self.writer
                .write_json_line(&Request::ApplyFast {
                    batch: InputBatch {
                        epoch: batch.epoch,
                        seq: batch.seq,
                        events: batch.events[start..end].to_vec(),
                    },
                })
                .await?;
        }
        Ok(())
    }

    pub async fn metrics(&mut self) -> io::Result<limina_ipc::HelperMetrics> {
        let text = self.request(Request::Metrics).await?;
        serde_json::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub async fn release_all(&mut self) -> io::Result<()> {
        self.request(Request::ReleaseAll).await.map(|_| ())
    }

    /// Release any injected modifiers and lock the interactive Windows
    /// workstation. Unix helpers answer unsupported.
    pub async fn lock_workstation(&mut self) -> io::Result<()> {
        self.request(Request::LockWorkstation).await.map(|_| ())
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.request(Request::Shutdown).await.map(|_| ())
    }

    pub async fn set_idle_inhibit(&mut self, enabled: bool) -> io::Result<()> {
        self.request(Request::SetIdleInhibit { enabled })
            .await
            .map(|_| ())
    }

    pub async fn set_injection_policy(
        &mut self,
        ignore_third_party_injected: bool,
    ) -> io::Result<()> {
        self.request(Request::SetInjectionPolicy {
            ignore_third_party_injected,
        })
        .await
        .map(|_| ())
    }

    pub async fn configure_touchpad(
        &mut self,
        enabled: bool,
        tap_to_click: bool,
        natural_scroll: bool,
    ) -> io::Result<()> {
        self.request(Request::ConfigureTouchpad {
            enabled,
            tap_to_click,
            natural_scroll,
        })
        .await
        .map(|_| ())
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    async fn request(&mut self, request: Request) -> io::Result<String> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "helper connection is desynchronized after a timed-out reply",
            ));
        }
        if let Err(err) = self.writer.write_json_line(&request).await {
            self.poisoned = true;
            return Err(err);
        }
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), self.replies.recv()).await
            {
                Ok(Some(WireMessage::Reply { ok: true, message })) => return Ok(message),
                Ok(Some(WireMessage::Reply { ok: false, message })) => {
                    return Err(io::Error::other(message));
                }
                Ok(Some(WireMessage::Event { .. }))
                | Ok(Some(WireMessage::Events { .. }))
                | Ok(Some(WireMessage::LocalActivity { .. }))
                | Ok(Some(WireMessage::LocalKey { .. }))
                | Ok(Some(WireMessage::MonitorLost))
                | Ok(Some(WireMessage::MonitorReady))
                | Ok(Some(WireMessage::InputPresence { .. }))
                | Ok(Some(WireMessage::LocalPointerButtons { .. }))
                | Ok(Some(WireMessage::LocalPointerDelta { .. }))
                | Ok(Some(WireMessage::PointerCapability { .. }))
                | Ok(Some(WireMessage::PointerState { .. }))
                | Ok(Some(WireMessage::Captured { .. }))
                | Ok(Some(WireMessage::Outputs { .. }))
                | Ok(Some(WireMessage::Edge { .. }))
                | Ok(Some(WireMessage::EdgePosition { .. }))
                | Ok(Some(WireMessage::CaptureBlocked { .. }))
                | Ok(Some(WireMessage::CaptureReady { .. }))
                | Ok(Some(WireMessage::EdgeCancel))
                | Ok(Some(WireMessage::SessionInfo { .. }))
                | Ok(Some(WireMessage::InputConflict { .. })) => continue,
                Ok(None) => {
                    self.poisoned = true;
                    return Err(io::Error::other("helper closed the connection"));
                }
                Err(_) => {
                    // A timed-out reply may still arrive in `replies`; reusing
                    // this connection could satisfy the next request with the
                    // previous command's reply. Force a clean reconnect.
                    self.poisoned = true;
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "helper reply timed out",
                    ));
                }
            }
        }
    }
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn parse_cursor_position(message: &str) -> io::Result<(i32, i32)> {
    #[derive(Deserialize)]
    struct CursorPosition {
        x: i32,
        y: i32,
    }
    let position: CursorPosition = serde_json::from_str(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok((position.x, position.y))
}

#[cfg(test)]
mod protocol_version_tests {
    use super::{
        EdgeCandidate, MAX_EVENTS_PER_APPLY_LINE, MAX_HELPER_LINE_BYTES, PACKAGE_VERSION,
        PROTOCOL_VERSION, Request, WireMessage, parse_cursor_position, wire_version,
    };
    use limina_proto::{InputBatch, InputEvent, OutputAnnounce};

    #[test]
    fn worst_case_apply_fast_chunk_fits_the_helper_line_cap() {
        let events = vec![
            InputEvent {
                kind: u16::MAX,
                code: u16::MAX,
                value: i32::MIN,
            };
            MAX_EVENTS_PER_APPLY_LINE
        ];
        let line = serde_json::to_string(&Request::ApplyFast {
            batch: InputBatch {
                epoch: u64::from(u32::MAX),
                seq: u64::from(u32::MAX),
                events,
            },
        })
        .expect("encode worst-case apply batch");
        assert!(
            line.len() < MAX_HELPER_LINE_BYTES,
            "serialized apply line of {} bytes exceeds {}",
            line.len() + 1,
            MAX_HELPER_LINE_BYTES
        );
    }

    #[test]
    fn wire_version_carries_protocol_and_package_versions() {
        let version = wire_version();
        assert_eq!(version, format!("protocol=16;package={PACKAGE_VERSION}"));
        assert!(version.contains(&format!("package={PACKAGE_VERSION}")));
    }

    #[test]
    fn old_protocol_is_rejected_by_exact_comparison() {
        let old_14 = format!("protocol=14;package={PACKAGE_VERSION}");
        let old_15 = format!("protocol=15;package={PACKAGE_VERSION}");
        assert_eq!(PROTOCOL_VERSION, "16");
        assert_ne!(wire_version(), old_14);
        assert_ne!(wire_version(), old_15);
    }

    #[test]
    fn configure_touchpad_request_round_trips() {
        let line = serde_json::to_string(&Request::ConfigureTouchpad {
            enabled: true,
            tap_to_click: false,
            natural_scroll: true,
        })
        .expect("encode configure touchpad");
        assert_eq!(
            line,
            r#"{"cmd":"configure_touchpad","enabled":true,"tap_to_click":false,"natural_scroll":true}"#
        );
        assert!(matches!(
            serde_json::from_str::<Request>(&line).expect("decode configure touchpad"),
            Request::ConfigureTouchpad {
                enabled: true,
                tap_to_click: false,
                natural_scroll: true,
            }
        ));
    }

    #[test]
    fn cursor_and_shake_requests_round_trip() {
        let query = serde_json::to_string(&Request::QueryCursorPosition).unwrap();
        assert_eq!(query, r#"{"cmd":"query_cursor_position"}"#);
        assert!(matches!(
            serde_json::from_str::<Request>(&query).unwrap(),
            Request::QueryCursorPosition
        ));
        for enabled in [true, false] {
            let line = serde_json::to_string(&Request::SetShakeTracking { enabled }).unwrap();
            assert_eq!(
                line,
                format!(r#"{{"cmd":"set_shake_tracking","enabled":{enabled}}}"#)
            );
            assert!(matches!(
                serde_json::from_str::<Request>(&line).unwrap(),
                Request::SetShakeTracking { enabled: decoded } if decoded == enabled
            ));
        }
    }

    #[test]
    fn action_side_button_request_round_trips() {
        let line = serde_json::to_string(&Request::SetActionSideButtons {
            mouse_back: true,
            mouse_forward: false,
        })
        .expect("encode action side buttons");
        assert_eq!(
            line,
            r#"{"cmd":"set_action_side_buttons","mouse_back":true,"mouse_forward":false}"#
        );
        assert!(matches!(
            serde_json::from_str::<Request>(&line).expect("decode action side buttons"),
            Request::SetActionSideButtons {
                mouse_back: true,
                mouse_forward: false,
            }
        ));
    }

    #[test]
    fn cursor_position_reply_parsing_is_bounded() {
        assert_eq!(
            parse_cursor_position(r#"{"x":12,"y":-34}"#).unwrap(),
            (12, -34)
        );
        assert_eq!(
            parse_cursor_position(r#"{"x":-2147483648,"y":2147483647}"#).unwrap(),
            (i32::MIN, i32::MAX)
        );
        for invalid in [
            "",
            "{}",
            r#"{"x":1}"#,
            r#"{"x":2147483648,"y":0}"#,
            r#"{"x":0,"y":-2147483649}"#,
            r#"{"x":"1","y":2}"#,
            r#"{"x":1.5,"y":2}"#,
            "not json",
        ] {
            let err = parse_cursor_position(invalid).expect_err(invalid);
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn push_track_request_and_samples_round_trip() {
        let line = serde_json::to_string(&Request::PushTrack { enabled: true }).unwrap();
        assert_eq!(line, r#"{"cmd":"push_track","enabled":true}"#);
        assert!(matches!(
            serde_json::from_str::<Request>(&line).unwrap(),
            Request::PushTrack { enabled: true }
        ));

        let buttons = serde_json::to_string(&WireMessage::LocalPointerButtons { buttons: 5 })
            .expect("encode buttons");
        assert_eq!(buttons, r#"{"type":"local_pointer_buttons","buttons":5}"#);
        let delta = serde_json::to_string(&WireMessage::LocalPointerDelta { dx: -3, dy: 9 })
            .expect("encode delta");
        assert_eq!(delta, r#"{"type":"local_pointer_delta","dx":-3,"dy":9}"#);
        let capability = serde_json::to_string(&WireMessage::PointerCapability { available: true })
            .expect("encode capability");
        assert_eq!(
            capability,
            r#"{"type":"pointer_capability","available":true}"#
        );
        let state =
            serde_json::to_string(&WireMessage::PointerState { buttons: 2 }).expect("encode state");
        assert_eq!(state, r#"{"type":"pointer_state","buttons":2}"#);
    }

    #[test]
    fn idle_inhibit_and_session_messages_round_trip() {
        let request = serde_json::to_string(&Request::SetIdleInhibit { enabled: true })
            .expect("encode idle inhibit");
        assert_eq!(request, r#"{"cmd":"set_idle_inhibit","enabled":true}"#);
        let policy = serde_json::to_string(&Request::SetInjectionPolicy {
            ignore_third_party_injected: true,
        })
        .expect("encode injection policy");
        assert_eq!(
            policy,
            r#"{"cmd":"set_injection_policy","ignore_third_party_injected":true}"#
        );
        for (message, expected) in [
            (
                WireMessage::SessionInfo {
                    rdp_session_active: true,
                },
                r#"{"type":"session_info","rdp_session_active":true}"#,
            ),
            (
                WireMessage::InputConflict { active: true },
                r#"{"type":"input_conflict","active":true}"#,
            ),
        ] {
            let text = serde_json::to_string(&message).expect("encode message");
            assert_eq!(text, expected);
            let decoded: WireMessage = serde_json::from_str(&text).expect("decode message");
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn lock_workstation_request_round_trips() {
        let line = serde_json::to_string(&Request::LockWorkstation).unwrap();
        assert_eq!(line, r#"{"cmd":"lock_workstation"}"#);
        let decoded: Request = serde_json::from_str(&line).unwrap();
        assert!(matches!(decoded, Request::LockWorkstation));
    }

    #[test]
    fn monitor_ready_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&WireMessage::MonitorReady).unwrap();
        assert_eq!(line, r#"{"type":"monitor_ready"}"#);
        let decoded: WireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(decoded, WireMessage::MonitorReady));
    }

    #[test]
    fn input_presence_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&WireMessage::InputPresence { present: false }).unwrap();
        assert_eq!(line, r#"{"type":"input_presence","present":false}"#);
        let decoded: WireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            decoded,
            WireMessage::InputPresence { present: false }
        ));
    }

    #[test]
    fn edge_position_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&WireMessage::EdgePosition {
            output: 2,
            side: "right".to_owned(),
            x: 1920,
            y: 700,
            width: 1920,
            height: 1080,
        })
        .unwrap();
        assert_eq!(
            line,
            r#"{"type":"edge_position","output":2,"side":"right","x":1920,"y":700,"width":1920,"height":1080}"#
        );
        assert!(matches!(
            serde_json::from_str::<WireMessage>(&line).unwrap(),
            WireMessage::EdgePosition {
                output: 2,
                side,
                x: 1920,
                y: 700,
                width: 1920,
                height: 1080,
            } if side == "right"
        ));
    }

    #[test]
    fn edge_candidates_are_additive_and_round_trip_in_order() {
        let legacy: WireMessage = serde_json::from_str(
            r#"{"type":"edge","output":0,"side":"left","x":0,"y":0,"width":1920,"height":1080}"#,
        )
        .expect("legacy edge decode");
        assert!(matches!(
            legacy,
            WireMessage::Edge {
                candidates,
                ..
            } if candidates.is_empty()
        ));

        let message = WireMessage::Edge {
            output: 0,
            side: "left".to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            candidates: vec![
                EdgeCandidate {
                    output: 0,
                    side: "left".to_owned(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                EdgeCandidate {
                    output: 0,
                    side: "top".to_owned(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
        };
        let value = serde_json::to_value(&message).expect("encode edge");
        let sides: Vec<&str> = value["candidates"]
            .as_array()
            .expect("candidates array")
            .iter()
            .map(|candidate| candidate["side"].as_str().expect("side"))
            .collect();
        assert_eq!(sides, vec!["left", "top"]);
        let decoded: WireMessage = serde_json::from_value(value).expect("decode edge");
        assert_eq!(decoded, message);
    }

    #[test]
    fn future_control_wire_messages_round_trip_with_expected_tags() {
        let outputs = vec![OutputAnnounce {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        let messages = [
            (
                WireMessage::Outputs {
                    outputs: outputs.clone(),
                },
                "outputs",
            ),
            (
                WireMessage::Edge {
                    output: 2,
                    side: "left".to_owned(),
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    candidates: vec![EdgeCandidate {
                        output: 2,
                        side: "left".to_owned(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    }],
                },
                "edge",
            ),
            (
                WireMessage::CaptureBlocked {
                    reason: "secure desktop".to_owned(),
                    generation: 7,
                },
                "capture_blocked",
            ),
            (WireMessage::CaptureReady { generation: 7 }, "capture_ready"),
            (WireMessage::EdgeCancel, "edge_cancel"),
        ];
        for (message, tag) in messages {
            let value = serde_json::to_value(&message).expect("encode wire message");
            assert_eq!(value["type"], tag);
            let decoded: WireMessage = serde_json::from_value(value).expect("decode wire message");
            assert_eq!(decoded, message);
        }
    }
}

#[cfg(all(test, unix))]
mod client_lifecycle_tests {
    use super::{CaptureUpdate, HelperClient, HelperEvent, WireMessage};
    use limina_proto::{InputEvent, OutputAnnounce};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn control_events_are_ordered_on_one_channel_and_never_replies() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-control-events-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");

        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        let outputs = vec![OutputAnnounce {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        let scripted = [
            WireMessage::MonitorLost,
            WireMessage::LocalActivity { key: true },
            WireMessage::LocalKey { event: key },
            WireMessage::MonitorReady,
            WireMessage::InputPresence { present: false },
            WireMessage::Captured {
                ok: true,
                message: "grabbed".to_owned(),
            },
            WireMessage::Outputs {
                outputs: outputs.clone(),
            },
            WireMessage::Edge {
                output: 2,
                side: "left".to_owned(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                candidates: Vec::new(),
            },
            WireMessage::CaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 7,
            },
            WireMessage::CaptureReady { generation: 7 },
        ];
        let mut lines = String::new();
        for message in &scripted {
            lines.push_str(&serde_json::to_string(message).expect("encode control event"));
            lines.push('\n');
        }

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept test client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read request");
            }
            assert!(request.contains("\"cmd\":\"ping\""), "{request}");
            stream
                .write_all(lines.as_bytes())
                .await
                .expect("write control events");
            stream
                .write_all(b"{\"type\":\"reply\",\"ok\":true,\"message\":\"pong\"}\n")
                .await
                .expect("write reply");
            stream.flush().await.expect("flush replies");
        });
        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut control = client.take_control_events().expect("control event channel");
        client.ping().await.expect("ping");

        let expected = [
            HelperEvent::MonitorLost,
            HelperEvent::LocalActivity { key: true },
            HelperEvent::LocalKey { event: key },
            HelperEvent::MonitorReady,
            HelperEvent::InputPresence { present: false },
            HelperEvent::CaptureUpdate(CaptureUpdate {
                ok: true,
                message: "grabbed".to_owned(),
            }),
            HelperEvent::Outputs(outputs),
            HelperEvent::Edge {
                output: 2,
                side: "left".to_owned(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                candidates: Vec::new(),
            },
            HelperEvent::CaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 7,
            },
            HelperEvent::CaptureReady { generation: 7 },
        ];
        for expected in expected {
            let actual = tokio::time::timeout(Duration::from_secs(1), control.recv())
                .await
                .expect("control event timeout")
                .expect("control event");
            assert_eq!(actual, expected);
        }
        server.await.expect("server task");
        let end = tokio::time::timeout(Duration::from_secs(1), control.recv())
            .await
            .expect("control channel closure timeout");
        assert!(end.is_none(), "unexpected extra control event");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn reader_closure_is_visible_while_the_client_is_idle() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-lifecycle-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept test client");
        });
        let client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        server.await.expect("server task");
        for _ in 0..50 {
            if client.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(client.is_closed(), "closed helper reader was not detected");
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
mod control_reserve_tests {
    use super::{
        ForwardOutcome, HelperClient, HelperEvent, INPUT_PENDING_LIMIT, flush_input_pending,
        forward_input_batch,
    };
    use limina_proto::InputEvent;
    use std::collections::VecDeque;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn backlog_drops_motion_but_preserves_key_and_key_sync() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let initial = InputEvent {
            kind: 2,
            code: 0,
            value: 1,
        };
        tx.try_send(vec![initial]).expect("fill input channel");
        let mut pending = VecDeque::new();
        let mut frame_has_key = false;
        let motion = InputEvent {
            kind: 2,
            code: 0,
            value: 5,
        };
        assert_eq!(
            forward_input_batch(&tx, &mut pending, &mut frame_has_key, vec![motion]),
            ForwardOutcome::Continue
        );
        assert!(pending.is_empty());

        let key_down = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        let sync = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let key_up = InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        };
        assert_eq!(
            forward_input_batch(
                &tx,
                &mut pending,
                &mut frame_has_key,
                vec![key_down, sync, key_up, sync]
            ),
            ForwardOutcome::Continue
        );
        assert_eq!(
            pending.iter().copied().collect::<Vec<_>>(),
            vec![key_down, sync, key_up, sync],
            "key down/up and their frame syncs must stay FIFO"
        );
        assert_eq!(rx.try_recv().expect("initial batch"), vec![initial]);
        assert_eq!(
            flush_input_pending(&tx, &mut pending),
            ForwardOutcome::Continue
        );
        assert_eq!(
            rx.recv().await.expect("queued batch"),
            vec![key_down, sync, key_up, sync]
        );
    }

    #[test]
    fn preserved_input_queue_overflow_fails_closed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(vec![InputEvent {
            kind: 2,
            code: 0,
            value: 1,
        }])
        .expect("fill input channel");
        let mut pending = VecDeque::new();
        let mut frame_has_key = false;
        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        for _ in 0..INPUT_PENDING_LIMIT {
            assert_eq!(
                forward_input_batch(&tx, &mut pending, &mut frame_has_key, vec![key]),
                ForwardOutcome::Continue
            );
        }
        assert_eq!(
            forward_input_batch(&tx, &mut pending, &mut frame_has_key, vec![key]),
            ForwardOutcome::Overflow
        );
    }

    #[tokio::test]
    async fn full_input_channel_does_not_block_reply_or_control_frames() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-reader-backlog-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept test client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read request");
            }
            assert!(request.contains("\"cmd\":\"ping\""), "{request}");
            let events = (0..1024u16)
                .map(|code| InputEvent {
                    kind: 1,
                    code,
                    value: 1,
                })
                .collect::<Vec<_>>();
            let first = serde_json::to_string(&super::WireMessage::Events { events })
                .expect("encode input backlog");
            stream
                .write_all(first.as_bytes())
                .await
                .expect("write input backlog");
            stream
                .write_all(b"\n")
                .await
                .expect("write input backlog terminator");
            let overflow_key = InputEvent {
                kind: 1,
                code: 1024,
                value: 1,
            };
            let overflow = serde_json::to_string(&super::WireMessage::Event {
                event: overflow_key,
            })
            .expect("encode overflow key");
            stream
                .write_all(overflow.as_bytes())
                .await
                .expect("write overflow key");
            stream
                .write_all(b"\n")
                .await
                .expect("write overflow key terminator");
            for message in [
                super::WireMessage::EdgeCancel,
                super::WireMessage::Reply {
                    ok: true,
                    message: "pong".to_owned(),
                },
            ] {
                let line = serde_json::to_string(&message).expect("encode control frame");
                stream
                    .write_all(line.as_bytes())
                    .await
                    .expect("write control frame");
                stream
                    .write_all(b"\n")
                    .await
                    .expect("write control frame terminator");
            }
            stream.flush().await.expect("flush scripted frames");
            let _ = done_rx.await;
        });

        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut control = client.take_control_events().expect("control channel");
        let mut events = client.take_events().expect("event channel");
        client
            .ping()
            .await
            .expect("reply must arrive while the input channel is full");

        let edge = tokio::time::timeout(Duration::from_secs(1), control.recv())
            .await
            .expect("control event timeout")
            .expect("control channel closed");
        assert_eq!(edge, HelperEvent::EdgeCancel);

        let mut received = Vec::new();
        while received.len() < 1025 {
            let batch = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("event timeout")
                .expect("event channel closed");
            received.extend(batch);
        }
        let expected = (0..=1024u16)
            .map(|code| InputEvent {
                kind: 1,
                code,
                value: 1,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            received, expected,
            "queued preserved input must stay ordered"
        );

        let _ = done_tx.send(());
        server.await.expect("server task");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn pointer_activity_flood_never_displaces_edges() {
        let flood = 400;
        let path = std::env::temp_dir().join(format!(
            "limina-helper-control-reserve-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept test client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read request");
            }
            assert!(request.contains("\"cmd\":\"ping\""), "{request}");
            let mut lines = String::new();
            for _ in 0..flood {
                lines.push_str("{\"type\":\"local_activity\",\"key\":false}\n");
            }
            lines.push_str("{\"type\":\"edge_cancel\"}\n");
            lines.push_str("{\"type\":\"reply\",\"ok\":true,\"message\":\"pong\"}\n");
            stream
                .write_all(lines.as_bytes())
                .await
                .expect("write control flood");
            stream.flush().await.expect("flush replies");
        });
        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut control = client.take_control_events().expect("control event channel");
        client.ping().await.expect("ping");

        let mut saw_edge = false;
        for _ in 0..=flood + 1 {
            let event = tokio::time::timeout(Duration::from_secs(1), control.recv())
                .await
                .expect("control event timeout")
                .expect("control event");
            if event == HelperEvent::EdgeCancel {
                saw_edge = true;
                break;
            }
        }
        assert!(
            saw_edge,
            "pointer activity flood displaced the edge control event"
        );
        server.await.expect("server task");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn timed_out_reply_poisons_connection_instead_of_shifting_the_next_reply() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-timeout-poison-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind timeout socket");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept timeout client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read metrics");
            }
            tokio::time::sleep(Duration::from_millis(2300)).await;
            let _ = stream
                .write_all(b"{\"type\":\"reply\",\"ok\":true,\"message\":\"late\"}\n")
                .await;
        });
        let mut client = HelperClient::connect(&path).await.expect("connect");
        let timed_out = client.metrics().await.expect_err("metrics must time out");
        assert_eq!(timed_out.kind(), std::io::ErrorKind::TimedOut);
        let started = std::time::Instant::now();
        let next = client
            .release_all()
            .await
            .expect_err("poisoned client must not reuse a late reply");
        assert_eq!(next.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(started.elapsed() < Duration::from_millis(200));
        server.abort();
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod shutdown_action_tests {
    use super::{HelperShutdownAction, helper_shutdown_action};

    #[test]
    fn embedded_helper_shutdown_returns_instead_of_exiting_the_host_node() {
        assert_eq!(
            helper_shutdown_action(true),
            HelperShutdownAction::ReturnToEmbedder
        );
        assert_eq!(
            helper_shutdown_action(false),
            HelperShutdownAction::ExitProcess
        );
    }
}
