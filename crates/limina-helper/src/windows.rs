//! Windows per-session helper backend.
//! The LocalSystem service owns the mesh and control pipe. This process runs
//! inside the interactive user's session and owns the low-level hooks and
//! `SendInput`. It never runs in Session 0 and never accepts a client from a
//! different session.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::Parser;
use limina_helper::dispatch::{HelperBackend, Reply};
use limina_helper::session::authorized_client;
use limina_helper::{EdgeCandidate, MAX_HELPER_LINE_BYTES, Request, WireMessage};
use limina_input::syn_report::SynReportCoalescer;
use limina_input::windows::display::{self, DisplayEdge, DisplayMonitor};
use limina_input::windows::local_input_present;
use limina_input::windows::security;
use limina_input::windows::{Capture, Injector, WindowsMonitorEvent};
use limina_input::{EV_ABS, EV_REL, HighResTimerGuard};
use limina_ipc::{
    BoundedLine, ControlReadHalf, ControlWriteHalf, bind_current_user, bind_system_only,
    process_is_local_system,
};
use limina_proto::{InputBatch, InputEvent};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::serve::{self, ClientSlot, LineReader, PendingFrames, RequestReader, Session, Step};

/// Pointer activity frames are coalesced to this interval. A 1000 Hz mouse
/// otherwise emits thousands of high-priority local frames per second and can
/// crowd edge/state updates out of the bounded control channel.
const LOCAL_POINTER_ACTIVITY_INTERVAL: Duration = Duration::from_millis(40);
/// Maximum number of capture events carried by one `WireMessage::Events`.
const INPUT_BATCH_LIMIT: usize = 64;
/// A stalled control pipe must never hold injection or process teardown
/// indefinitely.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CURSOR_QUERY_TIMEOUT: Duration = Duration::from_millis(80);
const OUTPUT_QUEUE_CAPACITY: usize = 512;
/// A destroyed foreground window can make the integrity query fail for one
/// frame. Retry once after this short delay before releasing capture.
const SECURITY_RETRY_DELAY: Duration = Duration::from_millis(30);

fn local_pointer_activity_due(last: Option<Instant>, now: Instant) -> bool {
    match last {
        None => true,
        Some(last) => now
            .checked_duration_since(last)
            .is_none_or(|elapsed| elapsed >= LOCAL_POINTER_ACTIVITY_INTERVAL),
    }
}

fn is_relative_motion(event: &InputEvent) -> bool {
    event.kind == 2 && matches!(event.code, 0 | 1)
}

fn fill_input_batch(receiver: &mut mpsc::Receiver<InputEvent>, pending: &mut VecDeque<InputEvent>) {
    while pending.len() < INPUT_BATCH_LIMIT {
        match receiver.try_recv() {
            Ok(event) => pending.push_back(event),
            Err(_) => break,
        }
    }
}

fn batch_has_pointer_motion(batch: &InputBatch) -> bool {
    batch
        .events
        .iter()
        .any(|event| matches!(event.kind, EV_REL | EV_ABS))
}

fn batch_is_warp(batch: &InputBatch) -> bool {
    batch.events.iter().any(|event| event.kind == EV_ABS)
}

/// An empty Apply/ApplyFast batch is the node's side-effect-free signal that
/// an edge report was rejected as a corner deadzone. Reset the edge latch
/// without touching the injector.
fn batch_resets_edge_latch(batch: &InputBatch) -> bool {
    batch.events.is_empty()
}

/// Lock actions must release every injected modifier first so Win/L cannot
/// stick after the desktop locks. Kept as a small ordering seam for tests.
fn release_before_lock(
    release: impl FnOnce() -> std::io::Result<()>,
    lock: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    release()?;
    lock()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeTransition {
    None,
    Enter,
    Cancel,
}

type EdgeKey = Vec<(u16, &'static str)>;

fn edge_key(edges: &[DisplayEdge]) -> Option<EdgeKey> {
    if edges.is_empty() {
        None
    } else {
        Some(edges.iter().map(|edge| (edge.output, edge.side)).collect())
    }
}

/// Edge set at a saved CursorPark restore coordinate. `None` means no known
/// restore point or an interior point.
fn restored_edge_key(monitors: &[DisplayMonitor], position: Option<(i32, i32)>) -> Option<EdgeKey> {
    let (x, y) = position?;
    edge_key(&display::edges_at(monitors, x, y, 1))
}

fn cursor_position_reply(position: Option<(i32, i32)>) -> Reply {
    match position {
        Some((x, y)) => Reply::ok(format!(r#"{{"x":{x},"y":{y}}}"#)),
        None => Reply::error("cursor position unavailable"),
    }
}

#[derive(Debug, Default)]
struct EdgeLatch {
    last_edge: Option<EdgeKey>,
    restored_edge: Option<EdgeKey>,
}

impl EdgeLatch {
    fn reset(&mut self) {
        self.last_edge = None;
        self.restored_edge = None;
    }

    /// A release restores the cursor to the position saved at capture start,
    /// which is normally the outer edge that triggered the crossing. Ignore
    /// that edge until the cursor departs, and suppress the departure cancel:
    /// the restored pixel is state from before the capture, not a new crossing.
    fn suppress_restored(&mut self, current: Option<EdgeKey>) {
        self.last_edge = current.clone();
        self.restored_edge = current;
    }

    fn update(&mut self, current: Option<EdgeKey>) -> EdgeTransition {
        if let Some(restored) = self.restored_edge.as_ref() {
            if current.as_ref() == Some(restored) {
                return EdgeTransition::None;
            }
            self.restored_edge = None;
            self.last_edge = None;
            if current.is_none() {
                return EdgeTransition::None;
            }
        }
        if current == self.last_edge {
            return EdgeTransition::None;
        }
        let left_edge = self.last_edge.is_some() && current.is_none();
        self.last_edge = current;
        if left_edge {
            EdgeTransition::Cancel
        } else if self.last_edge.is_some() {
            EdgeTransition::Enter
        } else {
            EdgeTransition::None
        }
    }
}

trait MessageWriter: Send + 'static {
    fn write_message(
        &mut self,
        message: &WireMessage,
    ) -> impl Future<Output = std::io::Result<()>> + Send;
}

#[allow(clippy::manual_async_fn)]
impl MessageWriter for ControlWriteHalf {
    fn write_message(
        &mut self,
        message: &WireMessage,
    ) -> impl Future<Output = std::io::Result<()>> + Send {
        async move { self.write_json_line(message).await }
    }
}

/// Independent pipe writer with a bounded outbox and a bounded per-frame
/// write time. Callers only enqueue frames, so injection and edge/state work
/// never waits on the named-pipe write syscall.
struct Outbox {
    sender: Option<mpsc::Sender<WireMessage>>,
    failed: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl Outbox {
    fn spawn(writer: ControlWriteHalf) -> Self {
        Self::spawn_with_timeout(writer, WRITE_TIMEOUT)
    }

    fn spawn_with_timeout<W: MessageWriter>(mut writer: W, timeout: Duration) -> Self {
        let (sender, mut receiver) = mpsc::channel::<WireMessage>(OUTPUT_QUEUE_CAPACITY);
        let failed = Arc::new(AtomicBool::new(false));
        let task_failed = Arc::clone(&failed);
        let task = tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                match tokio::time::timeout(timeout, writer.write_message(&message)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "helper output write failed");
                        task_failed.store(true, Ordering::Release);
                        break;
                    }
                    Err(_) => {
                        tracing::warn!(
                            timeout_ms = timeout.as_millis(),
                            "helper output write timed out"
                        );
                        task_failed.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        });
        Self {
            sender: Some(sender),
            failed,
            task: Some(task),
        }
    }

    async fn send(&mut self, message: WireMessage) -> std::io::Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "helper output writer failed",
            ));
        }
        let Some(sender) = self.sender.as_ref() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "helper output closed",
            ));
        };
        match tokio::time::timeout(WRITE_TIMEOUT, sender.send(message)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "helper output writer stopped",
            )),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "helper output send timed out",
            )),
        }
    }

    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    async fn close(&mut self) {
        self.sender.take();
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(WRITE_TIMEOUT, &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(Default)]
struct MouseKeysActivation {
    /// Original `MOUSEKEYS.dw_flags` while Limina temporarily enables Mouse
    /// Keys; `None` means Limina does not own the setting.
    saved_flags: Option<u32>,
}

impl MouseKeysActivation {
    /// Return the session-only MouseKeys enable needed for inbound input.
    /// Once enabled, keep it until an explicit restore: enabling MouseKeys
    /// itself makes Windows report a simulated mouse, so re-checking presence
    /// would otherwise flap the setting on every batch. `None` leaves a
    /// user's existing preference untouched.
    fn desired(&self, mouse_present: bool, already_enabled: bool) -> Option<bool> {
        if self.saved_flags.is_some() {
            return None;
        }
        (display::needs_mouse_keys(mouse_present) && !already_enabled).then_some(true)
    }

    fn enable(
        &mut self,
        enable: impl FnOnce() -> std::io::Result<Option<u32>>,
        cleanup_marker: impl FnOnce(),
    ) -> std::io::Result<Option<u32>> {
        if self.saved_flags.is_some() {
            return Ok(None);
        }
        match enable() {
            Ok(saved_flags) => {
                self.saved_flags = saved_flags;
                Ok(saved_flags)
            }
            Err(err) => {
                cleanup_marker();
                Err(err)
            }
        }
    }

    fn restore(
        &mut self,
        restore: impl FnOnce(u32) -> std::io::Result<()>,
    ) -> std::io::Result<bool> {
        let Some(saved_flags) = self.saved_flags else {
            return Ok(false);
        };
        restore(saved_flags)?;
        self.saved_flags = None;
        Ok(true)
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "limina-helper",
    version = env!("LIMINA_VERSION_DISPLAY"),
    about = "Limina Windows session helper"
)]
struct Args {
    #[arg(long, default_value = r"\\.\pipe\limina-helper")]
    pipe: PathBuf,
    #[arg(long)]
    require_exe: Option<PathBuf>,
    #[arg(long)]
    require_pid: Option<u32>,
    #[arg(long)]
    session: Option<u32>,
    #[arg(long)]
    require_signature: bool,
    /// Run as the LocalSystem service's privileged session helper.
    #[arg(long)]
    privileged: bool,
    /// Allow injection on Winlogon/UAC secure desktops (requires --privileged
    /// and is passed by the service only when remote unlock is enabled).
    #[arg(long)]
    allow_secure_desktop: bool,
    /// Diagnostic log; defaults to %LOCALAPPDATA%\limina\helper-<session>.log.
    #[arg(long)]
    log_file: Option<PathBuf>,
}

fn default_log_path(session: Option<u32>) -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))?;
    Some(
        PathBuf::from(base)
            .join("limina")
            .join(format!("helper-{}.log", session.unwrap_or(0))),
    )
}

fn init_logging(path: Option<&std::path::Path>) {
    const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
    if let Some(path) = path {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let truncate = std::fs::metadata(path)
            .map(|metadata| metadata.len() > MAX_LOG_BYTES)
            .unwrap_or(false);
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true);
        if truncate {
            options.truncate(true);
        } else {
            options.append(true);
        }
        let file = options.open(path);
        if let Ok(file) = file {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .init();
            return;
        }
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
}

/// Configuration for the portable in-process helper. It shares the node's
/// process and tracing subscriber, so it never parses command-line flags or
/// installs a second global logger.
#[derive(Debug, Clone)]
pub struct EmbeddedConfig {
    pub pipe: PathBuf,
    pub require_exe: Option<PathBuf>,
    pub require_pid: Option<u32>,
    pub require_signature: bool,
}

/// Heal temporary Windows state left by a previously killed helper. The
/// session-scoped sentinels prevent Limina's temporary MouseKeys grant from
/// being mistaken for a user preference after a restart.
fn recover_startup_state(session: Option<u32>) {
    let session = session.or_else(limina_ipc::current_session_id).unwrap_or(0);
    let state_dir = display::recovery_state_dir();
    let cursor_pending =
        display::recovery_marker_present(&state_dir, session, display::CURSOR_HIDDEN_PREFIX);
    let mouse_pending =
        display::recovery_marker_present(&state_dir, session, display::MOUSEKEYS_TEMP_PREFIX);
    let recovered = display::recover_session_sentinels(
        &state_dir,
        session,
        display::restore_cursor_visibility,
        display::recover_mouse_keys,
    );
    if !cursor_pending {
        if !display::restore_cursor_visibility() {
            tracing::warn!("restoring system cursors at helper startup failed");
        }
    } else if !recovered.cursor {
        tracing::warn!("crash recovery of hidden system cursors failed; marker retained");
    }
    if mouse_pending && !recovered.mouse_keys {
        tracing::warn!("crash recovery of temporary MouseKeys failed; marker retained");
    } else if recovered.mouse_keys {
        tracing::info!("recovered temporary MouseKeys state left by a previous helper");
    }
}

/// Run the Windows session helper on the current thread. The portable node
/// uses this so a normal-user portable install is two processes (agent +
/// node), not three; service mode keeps its separate LocalSystem helper.
pub fn run_embedded(config: EmbeddedConfig) -> Result<(), Box<dyn std::error::Error>> {
    limina_input::windows::enable_per_monitor_v2();
    // A previously killed helper could leave system cursors replaced or
    // temporary MouseKeys enabled. A fresh helper always heals both.
    recover_startup_state(None);
    let args = Args {
        pipe: config.pipe,
        require_exe: config.require_exe,
        require_pid: config.require_pid,
        session: None,
        require_signature: config.require_signature,
        privileged: false,
        allow_secure_desktop: false,
        log_file: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(accept_clients(args, true))?;
    Ok(())
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    validate_privileged_args(&args)?;
    let log_file = args
        .log_file
        .clone()
        .or_else(|| default_log_path(args.session));
    init_logging(log_file.as_deref());
    // A previously killed helper could leave system cursors replaced or
    // temporary MouseKeys enabled. A fresh helper always heals both.
    recover_startup_state(args.session);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(accept_clients(args, false))?;
    Ok(())
}

fn validate_privileged_args(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    if args.allow_secure_desktop && !args.privileged {
        return Err("--allow-secure-desktop requires --privileged".into());
    }
    if !args.privileged {
        return Ok(());
    }
    if !process_is_local_system() {
        return Err("--privileged helper must run as LocalSystem".into());
    }
    if args.session.is_none() {
        return Err("--privileged helper requires --session".into());
    }
    if args.require_pid.is_none() || args.require_exe.is_none() {
        return Err("--privileged helper requires client --require-pid and --require-exe".into());
    }
    if args.require_signature {
        let exe = std::env::current_exe()?;
        limina_ipc::verify_authenticode(&exe)
            .map_err(|err| format!("privileged helper signature verification failed: {err}"))?;
    }
    Ok(())
}

/// A session helper may only bind the pipe name belonging to its own
/// session. Without this check another logged-on user could run the genuine
/// helper in session B against session A's pipe name, receive A's remote
/// input, and deny A's real helper the first pipe instance.
fn pipe_matches_session(path: &std::path::Path, session: u32) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let suffix = session.to_string();
    let Some(prefix) = name.strip_suffix(&suffix) else {
        return false;
    };
    // Reject `limina11` for session 1: the character before the session
    // digits must not itself be a digit.
    prefix
        .chars()
        .last()
        .is_none_or(|character| !character.is_ascii_digit())
}

#[derive(Debug)]
struct ShutdownSignal {
    sender: tokio::sync::watch::Sender<bool>,
}

impl ShutdownSignal {
    fn new() -> Arc<Self> {
        let (sender, _) = tokio::sync::watch::channel(false);
        Arc::new(Self { sender })
    }

    fn request(&self) {
        self.sender.send_replace(true);
    }

    fn is_requested(&self) -> bool {
        *self.sender.borrow()
    }

    async fn wait_requested(&self) {
        let mut receiver = self.sender.subscribe();
        loop {
            if *receiver.borrow() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

const FIRST_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

fn first_request_is_shutdown(line: &str) -> bool {
    matches!(serde_json::from_str::<Request>(line), Ok(Request::Shutdown))
}

async fn accept_clients(args: Args, embedded: bool) -> Result<(), Box<dyn std::error::Error>> {
    let own_session = limina_ipc::current_session_id();
    if let (Some(expected), Some(own)) = (args.session, own_session)
        && expected != own
    {
        return Err(format!("helper session {own} does not match requested {expected}").into());
    }
    if own_session == Some(0) {
        return Err("the interactive helper must not run in Session 0".into());
    }
    if let Some(session) = args.session
        && !pipe_matches_session(&args.pipe, session)
    {
        return Err(format!(
            "helper pipe {} does not belong to session {session}",
            args.pipe.display()
        )
        .into());
    }
    let mut listener = if args.privileged {
        bind_system_only(&args.pipe).await?
    } else {
        bind_current_user(&args.pipe).await?
    };
    tracing::info!(
        pipe = %args.pipe.display(),
        privileged = args.privileged,
        allow_secure_desktop = args.allow_secure_desktop,
        "Windows session helper listening"
    );
    let client_slot = Arc::new(ClientSlot::new());
    let embedded_stop = embedded.then(|| Arc::new(tokio::sync::Notify::new()));
    let shutdown = ShutdownSignal::new();
    loop {
        let accepted = if let Some(stop) = embedded_stop.as_ref() {
            tokio::select! {
                connection = listener.accept() => Some(connection),
                _ = stop.notified() => return Ok(()),
                _ = shutdown.wait_requested() => None,
            }
        } else {
            tokio::select! {
                connection = listener.accept() => Some(connection),
                _ = shutdown.wait_requested() => None,
            }
        };
        let Some(accepted) = accepted else {
            break;
        };
        let connection = match accepted {
            Ok(connection) => connection,
            Err(err) => {
                // A connect-then-abort can surface as an accept error; never
                // tear down a healthy capture for one bad pipe instance.
                tracing::warn!(%err, "helper accept failed; continuing");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        if !authorized_client(
            connection.peer_identity(),
            args.require_exe.as_deref(),
            args.require_pid,
            args.require_signature,
        ) {
            tracing::warn!(peer = ?connection.peer_identity(), "helper client rejected");
            continue;
        }
        let privileged = args.privileged;
        let allow_secure_desktop = args.allow_secure_desktop;
        let embedded_stop = embedded_stop.clone();
        let slot_handle = Arc::clone(&client_slot);
        let shutdown = Arc::clone(&shutdown);
        tokio::spawn(async move {
            let (read, mut write) = connection.into_split();
            let mut reader = LineReader::spawn(read);
            let mut line = String::new();
            let first_line = match tokio::time::timeout(
                FIRST_REQUEST_TIMEOUT,
                reader.read_request_line(&mut line),
            )
            .await
            {
                Ok(Ok(Some(_))) => line.clone(),
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    tracing::debug!(%err, "helper client read failed during admission");
                    return;
                }
                Err(_) => {
                    tracing::warn!("helper client sent no initial request");
                    return;
                }
            };
            // An already-authenticated client may request Shutdown even while
            // the node holds the capture slot. Handle it before acquiring the
            // slot or starting hooks, and coordinate cleanup with the active
            // connection instead of rejecting it as "helper busy".
            if first_request_is_shutdown(&first_line) {
                let reply = WireMessage::Reply {
                    ok: true,
                    message: "shutdown".to_owned(),
                };
                let _ = write.write_json_line(&reply).await;
                shutdown.request();
                return;
            }
            // The hooks and Raw Input registration are process-global. The
            // loser must never reach `Capture::start`, whose failure cleanup
            // would unregister the winner's mouse.
            let Some(slot) = slot_handle.try_acquire() else {
                tracing::warn!("helper client rejected: another capture is active");
                let _ = write
                    .write_json_line(&WireMessage::Reply {
                        ok: false,
                        message: "helper busy".to_owned(),
                    })
                    .await;
                return;
            };
            let _slot = slot;
            reader.prepend_line(first_line);
            if let Err(err) = handle_client(
                reader,
                write,
                privileged,
                allow_secure_desktop,
                embedded,
                embedded_stop,
                shutdown,
            )
            .await
            {
                tracing::debug!(%err, "helper client disconnected");
            }
        });
    }
    // Stop accepting new clients, then give the active connection a bounded
    // chance to run finish() and release hooks/cursor/MouseKeys before the
    // service's exit grace expires. A standalone active client exits the
    // process itself after finish(); embedded helpers return to the host.
    let deadline = Instant::now() + Duration::from_millis(350);
    while client_slot.is_active() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

struct WindowsState {
    capture: Option<Capture>,
    local_events: mpsc::Receiver<WindowsMonitorEvent>,
    events: mpsc::Receiver<InputEvent>,
    injector: Option<Injector>,
    write: Outbox,
    stopping: bool,
    monitors: Vec<DisplayMonitor>,
    edge_latch: EdgeLatch,
    last_edge_position: Option<(u16, &'static str, i32, i32)>,
    last_local_pointer_activity: Option<Instant>,
    motion: SynReportCoalescer,
    high_res_timer: Option<HighResTimerGuard>,
    blocked: bool,
    block_generation: u32,
    display_tick: tokio::time::Interval,
    security_tick: tokio::time::Interval,
    edge_tick: tokio::time::Interval,
    mouse_keys: MouseKeysActivation,
    privileged: bool,
    allow_secure_desktop: bool,
    desktop_attached: bool,
    last_desktop: Option<String>,
    pending_input: VecDeque<InputEvent>,
    pending_frames: PendingFrames,
    input_presence: Option<bool>,
    idle_inhibited: bool,
    ignore_third_party_injected: bool,
    last_rdp_session_active: Option<bool>,
    security_retry: security::TransientConfirmation,
    shutdown: Arc<ShutdownSignal>,
}

impl WindowsState {
    fn sync_high_res_timer(&mut self) {
        let active = !self.blocked
            && self
                .capture
                .as_ref()
                .is_some_and(|capture| !capture.is_paused());
        HighResTimerGuard::sync(&mut self.high_res_timer, active);
    }

    fn queue_local_button_state(&mut self) {
        let buttons = self.capture.as_ref().map_or(0, Capture::buttons);
        self.pending_frames
            .push_back(WireMessage::PointerState { buttons });
    }

    fn queue_outputs(&mut self) {
        self.pending_frames.push_back(WireMessage::Outputs {
            outputs: display::output_announces(&self.monitors),
        });
    }

    async fn flush_pending_frames(&mut self) -> std::io::Result<()> {
        while let Some(message) = self.pending_frames.front().cloned() {
            self.write.send(message).await?;
            self.pending_frames.pop_front();
        }
        Ok(())
    }

    fn attach_before_injection(&mut self) -> std::io::Result<()> {
        if !self.privileged {
            return Ok(());
        }
        let allow_secure_desktop = self.allow_secure_desktop;
        let previous = self.last_desktop.clone();
        let injector = &mut self.injector;
        let name = security::attach_input_desktop_checked_with(allow_secure_desktop, |next| {
            if previous
                .as_deref()
                .is_some_and(|previous| !previous.eq_ignore_ascii_case(next))
                && let Some(injector) = injector.as_mut()
                && let Err(err) = injector.release_all()
            {
                tracing::warn!(%err, "desktop switch key release failed");
            }
        })?;
        self.last_desktop = Some(name);
        self.desktop_attached = true;
        Ok(())
    }

    fn release_injected(&mut self) {
        if let Some(injector) = self.injector.as_mut()
            && let Err(err) = injector.release_all()
        {
            tracing::warn!(%err, "releasing injected input failed");
        }
    }

    fn try_release_injected(&mut self) -> std::io::Result<()> {
        match self.injector.as_mut() {
            Some(injector) => injector.release_all(),
            None => Ok(()),
        }
    }

    fn sync_mouse_keys_for_inbound(&mut self) {
        let mouse_present = display::mouse_present();
        let already_enabled = !mouse_present
            && display::mouse_keys_flags()
                .is_some_and(|flags| flags & display::MKF_MOUSEKEYSON != 0);
        if self.mouse_keys.desired(mouse_present, already_enabled) != Some(true) {
            return;
        }
        if let Err(err) = self
            .mouse_keys
            .enable(display::enable_temporary_mouse_keys, || {
                if let Err(err) = display::clear_mouse_keys_marker() {
                    tracing::warn!(%err, "temporary MouseKeys marker cleanup failed");
                }
            })
        {
            tracing::warn!(%err, "Windows MouseKeys update failed");
        }
    }

    fn restore_mouse_keys(&mut self) {
        if let Err(err) = self.mouse_keys.restore(display::restore_mouse_keys) {
            tracing::warn!(%err, "restoring temporary MouseKeys failed; marker retained");
        }
    }

    fn reset_edge_latch(&mut self) {
        self.edge_latch.reset();
        self.last_edge_position = None;
    }

    fn note_restored_cursor(&mut self) {
        let position = self
            .capture
            .as_ref()
            .and_then(Capture::cursor_restore_position);
        let current = restored_edge_key(&self.monitors, position);
        self.edge_latch.suppress_restored(current);
    }

    /// A secure desktop can make the cursor restore fail or target the wrong
    /// desktop. Retry whenever capture is blocked or a restore is pending,
    /// including after unlock when the helper is back on the user's desktop.
    fn restore_managed_cursor(&mut self, blocked: bool) {
        let should_restore = self.capture.as_ref().is_some_and(|capture| {
            capture.cursor_restore_pending() || (blocked && capture.cursor_managed())
        });
        if !should_restore {
            return;
        }
        if self
            .capture
            .as_mut()
            .is_some_and(|capture| capture.restore_cursor())
        {
            self.note_restored_cursor();
        }
    }

    fn evaluate_security(&mut self) -> security::CaptureDecision {
        if self.privileged {
            let attach_error = self.attach_before_injection().err();
            match attach_error {
                Some(err) => {
                    security::CaptureDecision::Blocked(format!("input desktop unavailable: {err}"))
                }
                None => security::capture_decision_privileged(self.allow_secure_desktop),
            }
        } else {
            security::capture_decision()
        }
    }

    fn apply_security_decision(&mut self, decision: security::CaptureDecision, initial: bool) {
        let reason = decision.reason();
        if reason.is_some() {
            self.release_injected();
        }
        self.restore_managed_cursor(reason.is_some());
        if !initial && reason.is_some() == self.blocked {
            return;
        }
        self.blocked = reason.is_some();
        self.sync_high_res_timer();
        self.block_generation = if initial {
            1
        } else {
            self.block_generation.wrapping_add(1)
        };
        match reason {
            Some(reason) => self.pending_frames.push_back(WireMessage::CaptureBlocked {
                reason,
                generation: self.block_generation,
            }),
            None => self.pending_frames.push_back(WireMessage::CaptureReady {
                generation: self.block_generation,
            }),
        }
    }

    fn resolve_due_security(&mut self) -> bool {
        let now = Instant::now();
        let Some(first) = self.security_retry.take_due(now) else {
            return false;
        };
        let decision = security::confirm_transient(first, || self.evaluate_security());
        self.apply_security_decision(decision, false);
        true
    }

    /// Report the current integrity state. `initial` starts a new connection
    /// at generation 1 and always writes a frame, even when capture is ready;
    /// the daemon must learn the state immediately instead of waiting for the
    /// 250 ms security tick or inferring it from silence.
    ///
    /// A transient first result is stored in `WindowsState` instead of
    /// sleeping inline. Request handling can cancel `next_event` during the
    /// retry window; the pending confirmation survives and is resolved by the
    /// deadline branch on the next loop turn.
    async fn update_security(&mut self, initial: bool) {
        if self.security_retry.is_pending() {
            return;
        }
        let first = self.evaluate_security();
        if let Some(decision) =
            self.security_retry
                .begin(first, Instant::now(), SECURITY_RETRY_DELAY)
        {
            self.apply_security_decision(decision, initial);
            return;
        }
        if initial {
            // The startup observation runs before the serve loop, so no
            // request can cancel it. Resolve it before advertising readiness.
            if let Some(deadline) = self.security_retry.deadline() {
                let now = Instant::now();
                if deadline > now {
                    tokio::time::sleep(deadline - now).await;
                }
            }
            let deadline = self.security_retry.deadline().unwrap_or_else(Instant::now);
            let now = Instant::now().max(deadline);
            if let Some(first) = self.security_retry.take_due(now) {
                let decision = security::confirm_transient(first, || self.evaluate_security());
                self.apply_security_decision(decision, initial);
            }
        }
    }

    async fn flush_pending_motion(&mut self) -> std::io::Result<()> {
        let Some((dx, dy)) = self.motion.take(Instant::now()) else {
            return Ok(());
        };
        if dx != 0 {
            self.pending_input.push_back(InputEvent {
                kind: 2,
                code: 0,
                value: dx,
            });
        }
        if dy != 0 {
            self.pending_input.push_back(InputEvent {
                kind: 2,
                code: 1,
                value: dy,
            });
        }
        self.pending_input.push_back(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
        self.flush_pending_input().await
    }

    async fn flush_pending_input(&mut self) -> std::io::Result<()> {
        let batch_len = self.pending_input.len().min(INPUT_BATCH_LIMIT);
        if batch_len == 0 {
            return Ok(());
        }
        let events: Vec<InputEvent> = self.pending_input.iter().copied().take(batch_len).collect();
        let saw_sync = events.iter().any(|event| event.kind == 0);
        // Keep the events in `pending_input` until the send succeeds: if
        // `next_event` is cancelled by `tokio::select!` while this write is
        // pending, the next call retries the same batch instead of losing keys.
        self.write.send(WireMessage::Events { events }).await?;
        self.pending_input.drain(..batch_len);
        if saw_sync {
            self.report_cursor_edge().await?;
        }
        Ok(())
    }

    async fn forward_input(&mut self, event: InputEvent) -> std::io::Result<()> {
        if is_relative_motion(&event) {
            if event.code == 0 {
                self.motion.push_rel(event.value, 0);
            } else {
                self.motion.push_rel(0, event.value);
            }
            return Ok(());
        }
        if event.kind == 0 && event.code == 0 && self.motion.has_pending() {
            if self.motion.finish_report(Instant::now()) {
                self.flush_pending_motion().await?;
            }
            return Ok(());
        }
        // Keys, buttons, wheels, and absolute positioning flush accumulated
        // motion first so the wire order matches the physical device order.
        self.flush_pending_motion().await?;
        self.pending_input.push_back(event);
        fill_input_batch(&mut self.events, &mut self.pending_input);
        self.flush_pending_input().await
    }

    fn queue_cursor_edge(&mut self) {
        let Some((x, y)) = display::cursor_position() else {
            return;
        };
        let edges = display::edges_at(&self.monitors, x, y, 1);
        let key = edge_key(&edges);
        match self.edge_latch.update(key) {
            EdgeTransition::None => {
                let Some(edge) = edges.first() else {
                    self.last_edge_position = None;
                    return;
                };
                let current = (edge.output, edge.side, edge.x, edge.y);
                if self.last_edge_position != Some(current) {
                    self.last_edge_position = Some(current);
                    self.pending_frames.push_back(WireMessage::EdgePosition {
                        output: edge.output,
                        side: edge.side.to_owned(),
                        x: edge.x,
                        y: edge.y,
                        width: edge.width,
                        height: edge.height,
                    });
                }
                return;
            }
            EdgeTransition::Cancel => {
                self.last_edge_position = None;
                self.pending_frames.push_back(WireMessage::EdgeCancel);
                return;
            }
            EdgeTransition::Enter => {}
        }
        let Some(edge) = edges.first() else {
            self.last_edge_position = None;
            return;
        };
        self.last_edge_position = Some((edge.output, edge.side, edge.x, edge.y));
        let extent = match edge.side {
            "left" | "right" => edge.height,
            _ => edge.width,
        };
        let position = match edge.side {
            "left" | "right" => edge.y,
            _ => edge.x,
        };
        let along = if extent > 0 {
            (i64::from(position.max(0)) * 1000 / i64::from(extent)).clamp(0, 1000) as u16
        } else {
            0
        };
        let candidates = edges
            .iter()
            .map(|candidate| EdgeCandidate {
                output: candidate.output,
                side: candidate.side.to_owned(),
                x: candidate.x,
                y: candidate.y,
                width: candidate.width,
                height: candidate.height,
            })
            .collect();
        self.pending_frames.push_back(WireMessage::Edge {
            output: edge.output,
            side: edge.side.to_owned(),
            x: edge.x,
            y: edge.y,
            width: edge.width,
            height: edge.height,
            candidates,
        });
        tracing::debug!(
            output = edge.output,
            side = edge.side,
            along,
            "outer edge reached"
        );
    }

    async fn report_cursor_edge(&mut self) -> std::io::Result<()> {
        self.queue_cursor_edge();
        self.flush_pending_frames().await
    }
}

impl HelperBackend for WindowsState {
    fn ping(&self) -> Reply {
        Reply::ok("pong")
    }

    async fn warmup(&mut self) -> Reply {
        Reply::ok("ok")
    }

    async fn prepare(&mut self) -> Reply {
        Reply::ok("ok")
    }

    async fn grab(&mut self) -> Reply {
        if self.blocked {
            return Reply::error("capture blocked by the Windows integrity boundary");
        }
        let Some(capture) = self.capture.as_mut() else {
            return Reply::error("capture stopped");
        };
        match capture.resume().await {
            Ok(()) => {
                self.reset_edge_latch();
                self.sync_high_res_timer();
                Reply::ok("grabbed").with_follow_up(WireMessage::InputConflict { active: false })
            }
            Err(err) => Reply::error(err.to_string()),
        }
    }

    async fn release(&mut self) -> Reply {
        let cursor_managed = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.cursor_managed());
        let pause_result = match self.capture.as_mut() {
            Some(capture) => capture.pause().await,
            None => Ok(()),
        };
        self.queue_local_button_state();
        if cursor_managed
            && !self
                .capture
                .as_ref()
                .is_some_and(|capture| capture.cursor_managed())
        {
            self.note_restored_cursor();
        }
        self.sync_high_res_timer();
        if let Err(err) = pause_result {
            return Reply::error(err.to_string());
        }
        match self.injector.as_mut() {
            Some(injector) => match injector.release_all() {
                Ok(()) => Reply::ok("released"),
                Err(err) => Reply::error(err.to_string()),
            },
            None => Reply::ok("released"),
        }
    }

    async fn release_keep_keys(&mut self) -> Reply {
        let cursor_managed = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.cursor_managed());
        let pause_result = match self.capture.as_mut() {
            Some(capture) => capture.pause().await,
            None => Ok(()),
        };
        self.queue_local_button_state();
        if cursor_managed
            && !self
                .capture
                .as_ref()
                .is_some_and(|capture| capture.cursor_managed())
        {
            self.note_restored_cursor();
        }
        self.sync_high_res_timer();
        match pause_result {
            Ok(()) => Reply::ok("released"),
            Err(err) => Reply::error(err.to_string()),
        }
    }

    async fn release_all(&mut self) -> Reply {
        let restored = self
            .capture
            .as_mut()
            .is_some_and(|capture| capture.restore_cursor());
        if restored {
            self.note_restored_cursor();
        }
        let reply = match self.injector.as_mut() {
            Some(injector) => match injector.release_all() {
                Ok(()) => Reply::ok("released"),
                Err(err) => Reply::error(err.to_string()),
            },
            None => Reply::ok("released"),
        };
        self.restore_mouse_keys();
        reply
    }

    async fn lock_workstation(&mut self) -> Reply {
        match release_before_lock(|| self.try_release_injected(), security::lock_workstation) {
            Ok(()) => Reply::ok("locked"),
            Err(err) => Reply::error(err.to_string()),
        }
    }

    async fn set_idle_inhibit(&mut self, enabled: bool) -> Reply {
        let ok = limina_input::windows::set_idle_inhibit(enabled);
        if ok {
            self.idle_inhibited = enabled;
            Reply::ok("idle inhibit updated")
        } else {
            Reply::error("idle inhibit update failed")
        }
    }

    async fn set_injection_policy(&mut self, ignore_third_party_injected: bool) -> Reply {
        self.ignore_third_party_injected = ignore_third_party_injected;
        if let Some(capture) = self.capture.as_ref() {
            capture.set_ignore_third_party_injected(ignore_third_party_injected);
        }
        Reply::ok("injection policy updated")
    }

    async fn configure_touchpad(
        &mut self,
        _enabled: bool,
        _tap_to_click: bool,
        _natural_scroll: bool,
    ) -> Reply {
        Reply::ok("touchpad settings ignored on Windows")
    }

    async fn monitor_local(&mut self) -> Reply {
        match local_input_present() {
            Ok(present) => {
                self.input_presence = Some(present);
                let rdp_session_active = limina_input::windows::is_remote_desktop_session();
                self.last_rdp_session_active = Some(rdp_session_active);
                Reply::ok("monitoring local input")
                    .with_follow_up(WireMessage::MonitorReady)
                    .with_follow_up(WireMessage::InputPresence { present })
                    .with_follow_up(WireMessage::PointerCapability {
                        available: self.capture.as_ref().is_some_and(Capture::push_available),
                    })
                    .with_follow_up(WireMessage::PointerState {
                        buttons: self.capture.as_ref().map_or(0, Capture::buttons),
                    })
                    .with_follow_up(WireMessage::SessionInfo { rdp_session_active })
            }
            Err(err) => Reply::error(format!("monitor failed: {err}")),
        }
    }

    async fn monitor_stop(&mut self) -> Reply {
        if let Some(capture) = self.capture.as_ref() {
            capture.set_push_tracking(false);
            capture.set_shake_tracking(false);
        }
        Reply::ok("ok")
    }

    async fn push_track(&mut self, enabled: bool) -> Reply {
        let buttons = match self.capture.as_ref() {
            Some(capture) => capture.set_push_tracking(enabled),
            None => 0,
        };
        Reply::ok(if enabled {
            "push tracking armed"
        } else {
            "push tracking disarmed"
        })
        .with_follow_up(WireMessage::PointerState { buttons })
    }

    async fn query_cursor_position(&mut self) -> Reply {
        let position = tokio::time::timeout(
            CURSOR_QUERY_TIMEOUT,
            tokio::task::spawn_blocking(|| {
                display::cursor_position().and_then(|(x, y)| {
                    let monitors = display::monitors();
                    display::logical_cursor_position(&monitors, x, y)
                })
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
        cursor_position_reply(position)
    }

    async fn set_shake_tracking(&mut self, enabled: bool) -> Reply {
        if let Some(capture) = self.capture.as_ref() {
            capture.set_shake_tracking(enabled);
        }
        Reply::ok(if enabled {
            "shake tracking armed"
        } else {
            "shake tracking disarmed"
        })
    }

    async fn set_action_side_buttons(&mut self, mouse_back: bool, mouse_forward: bool) -> Reply {
        if let Some(capture) = self.capture.as_ref() {
            capture.set_action_side_buttons(mouse_back, mouse_forward);
        }
        Reply::ok("action side buttons updated")
    }

    async fn apply(&mut self, batch: &InputBatch) -> Reply {
        if batch_resets_edge_latch(batch) {
            self.reset_edge_latch();
            return Reply::ok("applied");
        }
        if self.blocked {
            self.release_injected();
            let restored = self
                .capture
                .as_mut()
                .is_some_and(|capture| capture.restore_cursor());
            if restored {
                self.note_restored_cursor();
            }
            self.restore_mouse_keys();
            return Reply::error("capture blocked by the Windows integrity boundary");
        }
        if batch_is_warp(batch) {
            self.reset_edge_latch();
        }
        if let Err(err) = self.attach_before_injection() {
            self.release_injected();
            return Reply::error(format!("input desktop unavailable: {err}"));
        }
        if self.injector.is_none() {
            match Injector::new() {
                Ok(value) => self.injector = Some(value),
                Err(err) => return Reply::error(err.to_string()),
            }
        }
        self.sync_mouse_keys_for_inbound();
        match self
            .injector
            .as_mut()
            .map(|injector| injector.apply(&batch.events))
        {
            Some(Ok(())) => {
                if batch_has_pointer_motion(batch)
                    && let Err(err) = self.report_cursor_edge().await
                {
                    tracing::warn!(%err, "immediate edge report failed after apply");
                }
                Reply::ok("applied")
            }
            Some(Err(err)) => Reply::error(err.to_string()),
            None => Reply::error("injector unavailable"),
        }
    }

    async fn apply_fast(&mut self, batch: &InputBatch) -> Option<Reply> {
        if batch_resets_edge_latch(batch) {
            self.reset_edge_latch();
            return None;
        }
        if self.blocked {
            self.release_injected();
            let restored = self
                .capture
                .as_mut()
                .is_some_and(|capture| capture.restore_cursor());
            if restored {
                self.note_restored_cursor();
            }
            self.restore_mouse_keys();
            return None;
        }
        if batch_is_warp(batch) {
            self.reset_edge_latch();
        }
        if let Err(err) = self.attach_before_injection() {
            self.release_injected();
            tracing::warn!(%err, "fast apply skipped: input desktop unavailable");
            return None;
        }
        if self.injector.is_none()
            && let Ok(value) = Injector::new()
        {
            self.injector = Some(value);
        }
        self.sync_mouse_keys_for_inbound();
        let mut injected = false;
        if let Some(injector) = self.injector.as_mut() {
            match injector.apply(&batch.events) {
                Ok(()) => injected = true,
                Err(err) => tracing::warn!(%err, "fast input apply failed"),
            }
        }
        if injected
            && batch_has_pointer_motion(batch)
            && let Err(err) = self.report_cursor_edge().await
        {
            tracing::warn!(%err, "immediate edge report failed after fast apply");
        }
        None
    }

    async fn shutdown(&mut self) -> Reply {
        let cursor_managed = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.cursor_managed());
        if let Some(capture) = self.capture.as_mut() {
            let _ = capture.pause().await;
        }
        self.sync_high_res_timer();
        if cursor_managed {
            self.note_restored_cursor();
        }
        let reply = Reply::ok("shutdown");
        let _ = self
            .write
            .send(WireMessage::Reply {
                ok: reply.ok,
                message: reply.message.clone(),
            })
            .await;
        self.stopping = true;
        reply
    }
}

impl Drop for WindowsState {
    fn drop(&mut self) {
        let _ = limina_input::windows::set_idle_inhibit(false);
        if let Some(capture) = self.capture.as_mut() {
            capture.restore_cursor();
        }
        self.release_injected();
        self.restore_mouse_keys();
        if self.privileged && self.desktop_attached {
            if let Err(err) = security::restore_default_desktop() {
                tracing::warn!(%err, "restoring default desktop on helper teardown failed");
            }
            self.desktop_attached = false;
        }
    }
}

impl Session for WindowsState {
    async fn next_event(&mut self) -> std::io::Result<Step> {
        if self.shutdown.is_requested() && !self.stopping {
            self.stopping = true;
            return Ok(Step::Stop);
        }
        if self
            .security_retry
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
            && self.resolve_due_security()
        {
            self.flush_pending_frames().await?;
        }
        if let Some(capture) = self.capture.as_ref()
            && (capture.hook_lost() || capture.hook_thread_exited())
        {
            tracing::error!(
                "Windows low-level input hook stopped unexpectedly; releasing capture for reinstall"
            );
            return Ok(Step::Stop);
        }
        if self.write.failed() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "helper output writer failed",
            ));
        }
        if !self.pending_frames.is_empty() {
            self.flush_pending_frames().await?;
            return Ok(Step::Continue);
        }
        if self
            .motion
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.flush_pending_motion().await?;
            return Ok(Step::Continue);
        }
        if !self.pending_input.is_empty() {
            fill_input_batch(&mut self.events, &mut self.pending_input);
            self.flush_pending_input().await?;
            return Ok(Step::Continue);
        }
        tokio::select! {
            _ = async {
                match self.security_retry.deadline() {
                    Some(deadline) => {
                        let now = Instant::now();
                        if deadline > now {
                            tokio::time::sleep(deadline - now).await;
                        }
                    }
                    None => std::future::pending().await,
                }
            }, if self.security_retry.is_pending() => {
                if self.resolve_due_security() {
                    self.flush_pending_frames().await?;
                }
            }
            _ = self.display_tick.tick() => {
                if let Ok(present) = local_input_present()
                    && self.input_presence != Some(present)
                {
                    self.input_presence = Some(present);
                    self.pending_frames.push_back(WireMessage::MonitorReady);
                    self.pending_frames
                        .push_back(WireMessage::InputPresence { present });
                }
                let rdp_session_active =
                    limina_input::windows::is_remote_desktop_session();
                if self.last_rdp_session_active != Some(rdp_session_active) {
                    self.last_rdp_session_active = Some(rdp_session_active);
                    self.pending_frames
                        .push_back(WireMessage::SessionInfo {
                            rdp_session_active,
                        });
                }
                if self
                    .capture
                    .as_ref()
                    .is_some_and(|capture| capture.take_display_change())
                {
                    self.monitors = current_monitors();
                    self.reset_edge_latch();
                    self.queue_outputs();
                }
                self.flush_pending_frames().await?;
            }
            _ = self.security_tick.tick(), if !self.security_retry.is_pending() => {
                self.update_security(false).await;
                self.flush_pending_frames().await?;
            }
            _ = self.shutdown.wait_requested() => {
                if !self.stopping {
                    self.stopping = true;
                    return Ok(Step::Stop);
                }
            }
            _ = self.edge_tick.tick() => {
                // Injected target-side motion never reaches the local monitor,
                // so poll the cursor for the return edge as well.
                self.queue_cursor_edge();
                self.flush_pending_frames().await?;
            }
            _ = async {
                match self.motion.deadline() {
                    Some(deadline) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }, if self.motion.deadline().is_some() => {
                self.flush_pending_motion().await?;
            }
            event = self.events.recv() => {
                match event {
                    Some(event) => self.forward_input(event).await?,
                    None => return Ok(Step::Stop),
                }
            }
            local = self.local_events.recv() => {
                match local {
                    Some(WindowsMonitorEvent::Key(event)) => {
                        self.pending_frames
                            .push_back(WireMessage::LocalActivity { key: true });
                        self.pending_frames
                            .push_back(WireMessage::LocalKey { event });
                    }
                    Some(WindowsMonitorEvent::Pointer) => {
                        let now = Instant::now();
                        if local_pointer_activity_due(self.last_local_pointer_activity, now) {
                            self.last_local_pointer_activity = Some(now);
                            self.pending_frames
                                .push_back(WireMessage::LocalActivity { key: false });
                        }
                        // Edge detection still runs on every physical sample so
                        // a handoff is never delayed by the activity throttle.
                        self.queue_cursor_edge();
                    }
                    Some(WindowsMonitorEvent::PointerDelta { dx, dy }) => {
                        self.pending_frames
                            .push_back(WireMessage::LocalPointerDelta { dx, dy });
                    }
                    Some(WindowsMonitorEvent::PointerButtons { buttons }) => {
                        self.pending_frames
                            .push_back(WireMessage::LocalPointerButtons { buttons });
                    }
                    Some(WindowsMonitorEvent::PointerCapability { available }) => {
                        self.pending_frames
                            .push_back(WireMessage::PointerCapability { available });
                    }
                    Some(WindowsMonitorEvent::InputConflict { active }) => {
                        if active {
                            if let Some(capture) = self.capture.as_mut() {
                                let _ = capture.pause().await;
                            }
                            self.release_injected();
                            self.sync_high_res_timer();
                        }
                        self.pending_frames
                            .push_back(WireMessage::InputConflict { active });
                    }
                    None => return Ok(Step::Stop),
                }
                self.flush_pending_frames().await?;
            }
        }
        Ok(Step::Continue)
    }

    async fn write_reply(&mut self, reply: Reply) -> std::io::Result<()> {
        self.flush_pending_frames().await?;
        let (first, follow_ups) = reply.into_parts();
        self.write.send(first).await?;
        for message in follow_ups {
            self.write.send(message).await?;
        }
        Ok(())
    }

    async fn write_invalid_request(&mut self, err: &serde_json::Error) -> std::io::Result<()> {
        self.write
            .send(WireMessage::Reply {
                ok: false,
                message: format!("invalid request: {err}"),
            })
            .await
    }

    fn stopping(&self) -> bool {
        self.stopping
    }

    async fn finish(&mut self) {
        if let Some(capture) = self.capture.as_mut() {
            capture.restore_cursor();
        }
        self.high_res_timer = None;
        if let Some(mut capture) = self.capture.take() {
            // Stopping joins the hook thread; never block the helper's
            // runtime on it.
            let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
            // Give the local activity forwarder a chance to observe the
            // closed channel before the process or connection teardown.
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if let Some(injector) = self.injector.as_mut()
            && let Err(err) = injector.release_all()
        {
            tracing::warn!(%err, "finish key release failed");
        }
        let _ = limina_input::windows::set_idle_inhibit(false);
        self.idle_inhibited = false;
        self.restore_mouse_keys();
        self.write.close().await;
    }
}

impl RequestReader for ControlReadHalf {
    async fn read_request_line<'a>(
        &'a mut self,
        line: &'a mut String,
    ) -> std::io::Result<Option<&'a str>> {
        line.clear();
        match self.read_line_limited(line, MAX_HELPER_LINE_BYTES).await? {
            BoundedLine::Eof => Ok(None),
            BoundedLine::Line(_) => Ok(Some(line.trim())),
            BoundedLine::TooLarge => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "helper request line too large",
            )),
        }
    }
}

fn current_monitors() -> Vec<DisplayMonitor> {
    let mut monitors = display::monitors();
    display::sort_monitors(&mut monitors);
    monitors
}

async fn handle_client(
    mut read: LineReader,
    write: ControlWriteHalf,
    privileged: bool,
    allow_secure_desktop: bool,
    embedded: bool,
    embedded_stop: Option<Arc<tokio::sync::Notify>>,
    shutdown: Arc<ShutdownSignal>,
) -> std::io::Result<()> {
    let mut capture = tokio::task::spawn_blocking(Capture::start)
        .await
        .map_err(|error| {
            std::io::Error::other(format!("Windows input hook task failed: {error}"))
        })??;
    capture.pause().await?;
    let local_events = capture
        .take_local_activity()
        .ok_or_else(|| std::io::Error::other("local monitor unavailable"))?;
    let mut capture_events = capture
        .take_events()
        .ok_or_else(|| std::io::Error::other("capture stream unavailable"))?;
    let (event_tx, events) = mpsc::channel(1024);
    tokio::spawn(async move {
        while let Some(event) = capture_events.recv().await {
            if event_tx.send(event).await.is_err() {
                break;
            }
        }
    });
    // WM_DISPLAYCHANGE only sets a flag in the hook thread; this poll turns
    // it into a fresh monitor enumeration without blocking the hook callback.
    let mut display_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(500),
        Duration::from_millis(500),
    );
    display_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut security_tick = tokio::time::interval(Duration::from_millis(250));
    security_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut edge_tick = tokio::time::interval(Duration::from_millis(100));
    edge_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut state = WindowsState {
        capture: Some(capture),
        local_events,
        events,
        injector: None,
        write: Outbox::spawn(write),
        stopping: false,
        monitors: current_monitors(),
        edge_latch: EdgeLatch::default(),
        last_edge_position: None,
        last_local_pointer_activity: None,
        motion: SynReportCoalescer::default(),
        high_res_timer: None,
        blocked: false,
        block_generation: 0,
        display_tick,
        security_tick,
        edge_tick,
        mouse_keys: MouseKeysActivation::default(),
        privileged,
        allow_secure_desktop,
        desktop_attached: false,
        last_desktop: None,
        pending_input: VecDeque::new(),
        pending_frames: PendingFrames::new(),
        input_presence: None,
        idle_inhibited: false,
        ignore_third_party_injected: false,
        last_rdp_session_active: None,
        security_retry: security::TransientConfirmation::default(),
        shutdown,
    };
    state.queue_outputs();
    state.update_security(true).await;
    state.flush_pending_frames().await?;
    let result = serve::serve(&mut read, &mut state).await;
    if state.stopping() {
        // `serve` already ran `finish`, so the hooks and injector are
        // released. Standalone helpers own this process and exit; an embedded
        // portable helper must return to the node, which owns shutdown.
        match limina_helper::helper_shutdown_action(embedded) {
            limina_helper::HelperShutdownAction::ExitProcess => std::process::exit(0),
            limina_helper::HelperShutdownAction::ReturnToEmbedder => {
                if let Some(stop) = embedded_stop {
                    stop.notify_one();
                }
                return Ok(());
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        EdgeLatch, EdgeTransition, INPUT_BATCH_LIMIT, LOCAL_POINTER_ACTIVITY_INTERVAL,
        MessageWriter, MouseKeysActivation, Outbox, batch_has_pointer_motion, batch_is_warp,
        batch_resets_edge_latch, cursor_position_reply, fill_input_batch,
        first_request_is_shutdown, local_pointer_activity_due, pipe_matches_session,
        release_before_lock, restored_edge_key,
    };
    use limina_helper::WireMessage;
    use limina_input::syn_report::SynReportCoalescer;
    use limina_input::windows::display;
    use limina_input::{EV_ABS, EV_REL};
    use limina_proto::{InputBatch, InputEvent};
    use std::path::Path;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    fn event(value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code: 0,
            value,
        }
    }

    struct FailingWriter;

    #[allow(clippy::manual_async_fn)]
    impl MessageWriter for FailingWriter {
        fn write_message(
            &mut self,
            _message: &WireMessage,
        ) -> impl Future<Output = std::io::Result<()>> + Send {
            async {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "write failed",
                ))
            }
        }
    }

    struct HangingWriter;

    #[allow(clippy::manual_async_fn)]
    impl MessageWriter for HangingWriter {
        fn write_message(
            &mut self,
            _message: &WireMessage,
        ) -> impl Future<Output = std::io::Result<()>> + Send {
            async {
                std::future::pending::<()>().await;
                Ok(())
            }
        }
    }

    async fn wait_until_failed(outbox: &Outbox) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !outbox.failed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer failure observed");
    }

    #[test]
    fn cursor_reply_formats_position_or_fallback() {
        assert_eq!(
            cursor_position_reply(Some((320, -45))),
            limina_helper::dispatch::Reply::ok(r#"{"x":320,"y":-45}"#)
        );
        assert_eq!(
            cursor_position_reply(None),
            limina_helper::dispatch::Reply::error("cursor position unavailable")
        );
    }

    #[test]
    fn edge_reset_and_warp_batches_are_classified() {
        let empty = InputBatch {
            epoch: 0,
            seq: 0,
            events: Vec::new(),
        };
        assert!(batch_resets_edge_latch(&empty));
        let relative = InputBatch {
            epoch: 0,
            seq: 0,
            events: vec![InputEvent {
                kind: EV_REL,
                code: 0,
                value: 4,
            }],
        };
        assert!(batch_has_pointer_motion(&relative));
        assert!(!batch_is_warp(&relative));
        let absolute = InputBatch {
            epoch: 0,
            seq: 0,
            events: vec![InputEvent {
                kind: EV_ABS,
                code: 0,
                value: 100,
            }],
        };
        assert!(batch_has_pointer_motion(&absolute));
        assert!(batch_is_warp(&absolute));
        let key = InputBatch {
            epoch: 0,
            seq: 0,
            events: vec![InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        };
        assert!(!batch_has_pointer_motion(&key));
        assert!(!batch_is_warp(&key));
        assert!(!batch_resets_edge_latch(&key));
    }

    #[test]
    fn saved_cursor_coordinate_drives_restored_edge_suppression() {
        use limina_input::windows::display::DisplayMonitor;
        let monitors = vec![DisplayMonitor {
            name: "main".to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
        }];
        let saved = restored_edge_key(&monitors, Some((1919, 500)));
        assert_eq!(saved, Some(vec![(0, "right")]));
        assert_eq!(restored_edge_key(&monitors, Some((100, 100))), None);
        assert_eq!(restored_edge_key(&monitors, None), None);

        let mut latch = EdgeLatch::default();
        latch.suppress_restored(saved.clone());
        assert_eq!(
            latch.update(saved),
            EdgeTransition::None,
            "saved restore target must suppress the restored edge even before async cursor movement lands"
        );
        assert_eq!(latch.update(None), EdgeTransition::None);
        assert_eq!(latch.update(Some(vec![(0, "left")])), EdgeTransition::Enter);
    }

    #[test]
    fn edge_latch_suppresses_restored_edge_until_departure() {
        let edge = Some(vec![(0, "right")]);
        let mut latch = EdgeLatch::default();
        assert_eq!(latch.update(edge.clone()), EdgeTransition::Enter);
        assert_eq!(latch.update(edge.clone()), EdgeTransition::None);
        latch.reset();
        assert_eq!(latch.update(edge.clone()), EdgeTransition::Enter);

        latch.suppress_restored(edge.clone());
        assert_eq!(
            latch.update(edge.clone()),
            EdgeTransition::None,
            "a restored cursor on the edge must not report a new crossing"
        );
        assert_eq!(
            latch.update(None),
            EdgeTransition::None,
            "leaving the restored edge must not emit a stale cancel"
        );
        assert_eq!(
            latch.update(edge.clone()),
            EdgeTransition::Enter,
            "a genuinely new crossing after departure still reports"
        );

        latch.suppress_restored(None);
        assert_eq!(latch.update(edge.clone()), EdgeTransition::Enter);
        latch.reset();
        assert_eq!(
            latch.update(None),
            EdgeTransition::None,
            "warp/reset to an interior point is silent"
        );
    }

    #[test]
    fn edge_latch_tracks_candidate_sets_at_corners() {
        let corner = Some(vec![(0, "left"), (0, "top")]);
        let connected = Some(vec![(0, "right")]);
        let mut latch = EdgeLatch::default();
        assert_eq!(latch.update(corner.clone()), EdgeTransition::Enter);
        assert_eq!(latch.update(corner.clone()), EdgeTransition::None);
        assert_eq!(
            latch.update(connected.clone()),
            EdgeTransition::Enter,
            "sliding from a corner candidate set to a connected side reports once"
        );
        assert_eq!(latch.update(connected), EdgeTransition::None);
        assert_eq!(latch.update(None), EdgeTransition::Cancel);
    }

    #[test]
    fn input_batches_are_capped_at_64_events() {
        let (sender, mut receiver) = mpsc::channel(128);
        for value in 0..100 {
            sender.try_send(event(value)).expect("queued");
        }
        let mut pending = std::collections::VecDeque::new();
        pending.push_back(receiver.try_recv().expect("first event"));
        fill_input_batch(&mut receiver, &mut pending);
        assert_eq!(pending.len(), INPUT_BATCH_LIMIT);
        assert_eq!(pending[0].value, 0);
        assert_eq!(pending[INPUT_BATCH_LIMIT - 1].value, 63);
        pending.clear();
        pending.push_back(receiver.try_recv().expect("next event"));
        fill_input_batch(&mut receiver, &mut pending);
        assert_eq!(pending.len(), 36);
        assert_eq!(pending[0].value, 64);
        assert_eq!(pending[35].value, 99);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn outbox_reports_write_failure() {
        let mut outbox = Outbox::spawn_with_timeout(FailingWriter, Duration::from_secs(1));
        outbox
            .send(WireMessage::LocalActivity { key: true })
            .await
            .expect("queued");
        wait_until_failed(&outbox).await;
        let error = outbox
            .send(WireMessage::LocalActivity { key: true })
            .await
            .expect_err("failed writer rejects further frames");
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn outbox_bounds_a_stalled_write() {
        let mut outbox = Outbox::spawn_with_timeout(HangingWriter, Duration::from_millis(20));
        outbox
            .send(WireMessage::LocalActivity { key: true })
            .await
            .expect("queued");
        wait_until_failed(&outbox).await;
        let error = outbox
            .send(WireMessage::LocalActivity { key: true })
            .await
            .expect_err("timed-out writer rejects further frames");
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    struct CountingWriter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[allow(clippy::manual_async_fn)]
    impl MessageWriter for CountingWriter {
        fn write_message(
            &mut self,
            _message: &WireMessage,
        ) -> impl Future<Output = std::io::Result<()>> + Send {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            async { Ok(()) }
        }
    }

    #[tokio::test]
    async fn outbox_close_drains_queued_frames() {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut outbox = Outbox::spawn_with_timeout(
            CountingWriter(std::sync::Arc::clone(&count)),
            Duration::from_secs(1),
        );
        outbox
            .send(WireMessage::LocalActivity { key: true })
            .await
            .expect("first queued");
        outbox
            .send(WireMessage::LocalActivity { key: false })
            .await
            .expect("second queued");
        outbox.close().await;
        assert_eq!(count.load(std::sync::atomic::Ordering::Acquire), 2);
    }

    #[test]
    fn lock_workstation_releases_injected_input_before_locking() {
        let order = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let release_order = std::rc::Rc::clone(&order);
        let lock_order = std::rc::Rc::clone(&order);
        let result = release_before_lock(
            || {
                release_order.borrow_mut().push("release");
                Ok(())
            },
            || {
                lock_order.borrow_mut().push("lock");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*order.borrow(), ["release", "lock"]);
    }

    #[test]
    fn lock_workstation_aborts_when_releasing_injected_input_fails() {
        let mut locked = false;
        let result = release_before_lock(
            || Err(std::io::Error::other("release failed")),
            || {
                locked = true;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!locked, "LockWorkStation must not run after failed release");
    }

    #[test]
    fn shutdown_first_request_is_detected_without_capture_startup() {
        assert!(first_request_is_shutdown(r#""#).eq(&false));
        assert!(first_request_is_shutdown(r#"{"cmd":"shutdown"}"#).eq(&true));
        assert!(!first_request_is_shutdown(r#"{"cmd":"version"}"#));
        assert!(!first_request_is_shutdown("not json"));
    }

    #[test]
    fn mouse_keys_enable_stores_snapshot_and_cleans_up_on_failure() {
        let mut activation = MouseKeysActivation::default();
        let mut cleaned = 0usize;
        let error = activation
            .enable(
                || Err(std::io::Error::other("SPI_SETMOUSEKEYS failed")),
                || cleaned += 1,
            )
            .expect_err("failed enable propagates");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(cleaned, 1, "failed enable clears the crash marker");
        assert_eq!(activation.saved_flags, None);
        assert_eq!(activation.desired(false, false), Some(true));

        let original = display::MKF_REPLACENUMBERS | 0x3e;
        let saved = activation
            .enable(|| Ok(Some(original)), || cleaned += 1)
            .expect("enable succeeds");
        assert_eq!(saved, Some(original));
        assert_eq!(activation.saved_flags, Some(original));
        assert_eq!(cleaned, 1, "successful enable keeps the crash marker");
        assert_eq!(activation.desired(false, false), None);
    }

    #[test]
    fn mouse_keys_enable_is_noop_when_user_already_enabled() {
        let mut activation = MouseKeysActivation::default();
        let mut cleaned = 0usize;
        let outcome = activation
            .enable(|| Ok(None), || cleaned += 1)
            .expect("already enabled is not an error");
        assert_eq!(outcome, None);
        assert_eq!(activation.saved_flags, None);
        assert_eq!(cleaned, 0);
    }

    #[test]
    fn mouse_keys_restore_uses_exact_snapshot_and_retains_it_on_failure() {
        let original = display::MKF_REPLACENUMBERS | 0x3e;
        let mut activation = MouseKeysActivation::default();
        activation
            .enable(|| Ok(Some(original)), || {})
            .expect("enable succeeds");

        let error = activation
            .restore(|_| Err(std::io::Error::other("restore failed")))
            .expect_err("failed restore propagates");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            activation.saved_flags,
            Some(original),
            "failed restore keeps the snapshot for retry"
        );

        let mut restored = None;
        assert!(
            activation
                .restore(|flags| {
                    restored = Some(flags);
                    Ok(())
                })
                .expect("restore succeeds")
        );
        assert_eq!(restored, Some(original));
        assert_eq!(activation.saved_flags, None);
        assert!(
            !activation
                .restore(|_| Ok(()))
                .expect("no snapshot is not an error")
        );
    }

    #[test]
    fn mouse_keys_activation_is_temporary_and_restorable() {
        let mut activation = MouseKeysActivation::default();
        assert_eq!(activation.desired(true, false), None);
        assert_eq!(activation.desired(false, true), None);
        assert_eq!(activation.desired(false, false), Some(true));
        activation
            .enable(|| Ok(Some(display::MKF_REPLACENUMBERS | 0x3e)), || {})
            .expect("enable succeeds");
        assert_eq!(activation.desired(false, false), None);
        // Enabling MouseKeys makes Windows report a simulated mouse. That
        // feedback must not toggle the temporary setting back off mid-lease.
        assert_eq!(activation.desired(true, false), None);
        activation.restore(|_| Ok(())).expect("restore succeeds");
        assert_eq!(activation.desired(false, true), None);
    }

    #[test]
    fn helper_pipe_must_end_with_its_session() {
        assert!(pipe_matches_session(
            Path::new(r"\\.\pipe\limina-helper-1"),
            1
        ));
        assert!(pipe_matches_session(
            Path::new(r"\\.\pipe\limina-dev-12"),
            12
        ));
        assert!(pipe_matches_session(Path::new(r"\\.\pipe\limina1"), 1));
        assert!(!pipe_matches_session(
            Path::new(r"\\.\pipe\limina-helper-2"),
            1
        ));
        assert!(!pipe_matches_session(Path::new(r"\\.\pipe\limina11"), 1));
        assert!(!pipe_matches_session(
            Path::new(r"\\.\pipe\limina-helper"),
            1
        ));
    }

    #[test]
    fn syn_report_keeps_diagonal_axes_together() {
        let start = Instant::now();
        let mut motion = SynReportCoalescer::default();
        motion.push_rel(12, 0);
        motion.push_rel(0, -4);
        assert!(motion.finish_report(start));
        assert_eq!(motion.take(start), Some((12, -4)));
    }

    #[test]
    fn first_pointer_activity_is_always_reported() {
        assert!(local_pointer_activity_due(None, Instant::now()));
    }

    #[test]
    fn pointer_activity_is_coalesced_within_the_window() {
        let now = Instant::now();
        let just_before = now - (LOCAL_POINTER_ACTIVITY_INTERVAL - Duration::from_millis(1));
        let at_window = now - LOCAL_POINTER_ACTIVITY_INTERVAL;
        assert!(!local_pointer_activity_due(Some(just_before), now));
        assert!(local_pointer_activity_due(Some(at_window), now));
        // A backwards clock must never panic; it reports activity.
        assert!(local_pointer_activity_due(
            Some(now + Duration::from_millis(1)),
            now
        ));
    }
}
