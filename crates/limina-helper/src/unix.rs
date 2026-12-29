//! Unix helper backend: socket activation, capture/prewarm state, local
//! monitoring, input injection, and the X11 absolute-pointer fallback.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use limina_helper::dispatch::{self, HelperBackend, Reply};
use limina_helper::{MAX_HELPER_LINE_BYTES, WireMessage};
use limina_input::{
    Capture, CaptureTouchpadOptions, DeviceClass, DeviceInfo, HighResTimerGuard, Injector,
    LocalMonitor, LocalMonitorEvent, PreparedCapture, discover,
};
use limina_ipc::{BoundedLine, read_bounded_line};
use limina_proto::{InputBatch, InputEvent};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::auth::{ClientSlot, accept_client};
use crate::serve::{self, LineReader, RequestReader, Session, Step};
#[cfg(target_os = "linux")]
mod seccomp;

#[derive(Debug, Parser)]
#[command(
    name = "limina-helper",
    version = env!("LIMINA_VERSION_DISPLAY"),
    about = "Limina privileged input helper"
)]
pub(crate) struct Args {
    #[arg(long, default_value = "/run/limina-helper/helper.sock")]
    pub(crate) socket: PathBuf,
    #[arg(long)]
    pub(crate) socket_group: Option<String>,
    #[arg(long)]
    pub(crate) require_exe: Option<PathBuf>,
    #[arg(long)]
    pub(crate) require_unit: Option<String>,
    #[arg(long)]
    pub(crate) require_user: Option<String>,
}

/// Install the process-wide syscall/ioctl policy before the Tokio runtime
/// spawns worker threads. Installation failure is fatal: an input helper with
/// device access must never fall back to an unfiltered process.
pub(crate) fn harden_process() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    seccomp::install()?;
    Ok(())
}

#[tokio::main]
pub(crate) async fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
    #[cfg(target_os = "linux")]
    tracing::info!("limina-helper seccomp policy active");
    let listener = match activated_listener_fd() {
        Some(fd) => {
            if args.socket_group.is_some() {
                tracing::warn!("--socket-group is ignored for a socket-activated listener");
            }
            let listener = inherited_unix_listener(fd)?;
            tracing::info!(fd, "limina-helper listening on socket-activated fd");
            listener
        }
        None => {
            let listener = bind_manual_socket(&args)?;
            tracing::info!(socket = %args.socket.display(), "limina-helper listening");
            listener
        }
    };
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    #[cfg(unix)]
    tokio::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        let mut interrupt = match signal(SignalKind::interrupt()) {
            Ok(signal) => signal,
            Err(_) => return,
        };
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        std::process::exit(0);
    });

    let client_slot = Arc::new(ClientSlot::new());
    let mut watchdog_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = watchdog_tick.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            accepted = accept_client(&listener, &args, &client_slot) => {
                if let Err(err) = accepted {
                    tracing::warn!(%err, "helper accept failed");
                }
            }
        }
    }
}

const SD_LISTEN_FDS_START: RawFd = 3;
const LOCAL_POINTER_ACTIVITY_INTERVAL: Duration = Duration::from_millis(40);
const MONITOR_RETRY_BASE: Duration = Duration::from_millis(500);
const MONITOR_RETRY_MAX: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TouchpadPrefs {
    enabled: bool,
    tap_to_click: bool,
    natural_scroll: bool,
}

impl Default for TouchpadPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            tap_to_click: true,
            natural_scroll: false,
        }
    }
}

impl TouchpadPrefs {
    fn capture_options(self) -> CaptureTouchpadOptions {
        CaptureTouchpadOptions {
            enabled: self.enabled,
            tap_to_click: self.tap_to_click,
            natural_scroll: self.natural_scroll,
        }
    }
}

fn include_capturable_info(info: &DeviceInfo, touchpad_enabled: bool) -> bool {
    info.class.is_capturable() || (touchpad_enabled && info.class == DeviceClass::Touchpad)
}

fn discover_capturable(touchpad_enabled: bool) -> io::Result<Vec<DeviceInfo>> {
    discover().map(|devices| {
        devices
            .into_iter()
            .filter(|info| include_capturable_info(info, touchpad_enabled))
            .collect()
    })
}

fn local_pointer_activity_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_none_or(|elapsed| elapsed >= LOCAL_POINTER_ACTIVITY_INTERVAL)
    })
}

fn socket_activation_fd(
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    self_pid: u32,
) -> Option<RawFd> {
    let pid = listen_pid?.trim().parse::<u32>().ok()?;
    if pid != self_pid {
        return None;
    }
    let fds = listen_fds?.trim().parse::<u32>().ok()?;
    (fds >= 1).then_some(SD_LISTEN_FDS_START)
}

fn activated_listener_fd() -> Option<RawFd> {
    let listen_pid = std::env::var("LISTEN_PID").ok();
    let listen_fds = std::env::var("LISTEN_FDS").ok();
    socket_activation_fd(
        listen_pid.as_deref(),
        listen_fds.as_deref(),
        std::process::id(),
    )
}

#[allow(unsafe_code)]
fn inherited_unix_listener(fd: RawFd) -> io::Result<UnixListener> {
    let metadata = fs::metadata(format!("/proc/self/fd/{fd}"))?;
    if !std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("inherited fd {fd} is not a socket"),
        ));
    }
    // SAFETY: socket activation guarantees fd is an open Unix socket passed to
    // this process at exec time; the /proc check above confirms the descriptor
    // is open and refers to a socket. No other owner exists, the process never
    // touches the raw descriptor again, and `from_raw_fd` is called exactly
    // once, after which the `UnixListener` owns and closes it.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener)
}

fn bind_manual_socket(args: &Args) -> io::Result<UnixListener> {
    if let Some(parent) = args.socket.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
    }
    match fs::remove_file(&args.socket) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(&args.socket)?;
    fs::set_permissions(&args.socket, fs::Permissions::from_mode(0o660))?;
    if let Some(group) = args.socket_group.as_deref() {
        match gid_for_name(group) {
            Some(gid) => {
                // Best-effort: an unprivileged helper keeps the process group
                // instead of failing when it may not chown to `group`.
                if let Err(err) = std::os::unix::fs::chown(&args.socket, None, Some(gid)) {
                    tracing::warn!(group, %err, "socket group chown failed; keeping process group");
                }
            }
            None => tracing::warn!(group, "socket group not found"),
        }
    }
    Ok(listener)
}

fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

fn start_prewarm(tx: &mpsc::Sender<(Option<PreparedCapture>, bool)>, prefs: TouchpadPrefs) {
    let tx = tx.clone();
    let options = prefs.capture_options();
    tokio::task::spawn_blocking(move || {
        let result = match discover_capturable(options.enabled) {
            Ok(devices) if devices.is_empty() => (None, true),
            Ok(devices) => (Capture::prepare_with_options(&devices, options).ok(), false),
            Err(_) => (None, false),
        };
        let _ = tx.blocking_send(result);
    });
}

fn begin_prewarm(state: &mut ClientState) {
    state.prewarm_pending = true;
    state.prewarm_touchpad = state.touchpad;
    start_prewarm(&state.prewarm_tx, state.touchpad);
}

fn touchpad_prewarm_is_stale(state: &ClientState) -> bool {
    state.prewarm_touchpad != state.touchpad
}

/// Reply for a successful `monitor_local` request. The monitor-ready frame
/// always precedes the presence observation so the daemon processes health
/// and device state in wire order.
fn monitor_local_ready_reply(
    message: &str,
    present: bool,
    push_available: bool,
    buttons: u8,
) -> Reply {
    Reply::ok(message)
        .with_follow_up(WireMessage::MonitorReady)
        .with_follow_up(WireMessage::InputPresence { present })
        .with_follow_up(WireMessage::PointerCapability {
            available: push_available,
        })
        .with_follow_up(WireMessage::PointerState { buttons })
}

/// Frames a monitor presence transition must emit. A no-device transition
/// emits presence only when it changed, and a positive transition always pairs
/// `MonitorReady` with the live-device presence frame so the daemon observes
/// monitor health before presence.
fn tick_presence_plan(
    previous: Option<bool>,
    was_monitoring: bool,
    devices_present: bool,
) -> Vec<WireMessage> {
    if devices_present {
        return vec![
            WireMessage::MonitorReady,
            WireMessage::InputPresence { present: true },
        ];
    }
    let mut frames = Vec::with_capacity(3);
    if was_monitoring {
        frames.push(WireMessage::MonitorLost);
    }
    if previous != Some(false) || was_monitoring {
        // A no-device result is a healthy attribution state. If presence was
        // unknown or the monitor had just been lost, re-announce readiness
        // before the presence observation so the daemon never combines an
        // unavailable monitor with a stale no-device grant.
        frames.push(WireMessage::MonitorReady);
        frames.push(WireMessage::InputPresence { present: false });
    }
    frames
}

struct ClientState {
    injector: Option<Injector>,
    prepared: Option<PreparedCapture>,
    capture: Option<Capture>,
    no_input_until: Option<Instant>,
    prewarm_tx: mpsc::Sender<(Option<PreparedCapture>, bool)>,
    prewarm_pending: bool,
    prewarm_touchpad: TouchpadPrefs,
    grab_requested: bool,
    capture_events: Option<mpsc::Receiver<InputEvent>>,
    capture_replay: VecDeque<InputEvent>,
    capture_keys: BTreeSet<u16>,
    monitor: Option<LocalMonitor>,
    local_activity: Option<mpsc::Receiver<LocalMonitorEvent>>,
    last_local_pointer_activity: Option<Instant>,
    /// Whether the daemon asked for post-edge displacement samples.
    push_track: bool,
    /// Whether the daemon asked for displacement samples for shake detection.
    shake_track: bool,
    monitor_requested: bool,
    monitor_retry: Option<mpsc::Receiver<()>>,
    monitor_retry_attempt: u32,
    /// Latest confidently observed physical input-device presence. `None`
    /// means unknown after a monitor failure, discovery error, or stop.
    input_presence: Option<bool>,
    high_res_timer: Option<HighResTimerGuard>,
    touchpad: TouchpadPrefs,
}

fn sync_capture_timer(state: &mut ClientState) {
    let active = state
        .capture
        .as_ref()
        .is_some_and(|capture| !capture.is_paused());
    HighResTimerGuard::sync(&mut state.high_res_timer, active);
}

struct UnixBackend {
    state: ClientState,
    out: mpsc::Sender<WireMessage>,
    prewarm_rx: mpsc::Receiver<(Option<PreparedCapture>, bool)>,
    watchdog_tick: tokio::time::Interval,
}

impl HelperBackend for UnixBackend {
    async fn warmup(&mut self) -> Reply {
        handle_warmup(&mut self.state).await
    }

    async fn prepare(&mut self) -> Reply {
        handle_prepare(&mut self.state).await
    }

    async fn grab(&mut self) -> Reply {
        handle_grab(&mut self.state).await
    }

    async fn release(&mut self) -> Reply {
        handle_release(&mut self.state).await
    }

    async fn release_keep_keys(&mut self) -> Reply {
        handle_release_keep_keys(&mut self.state).await
    }

    async fn release_all(&mut self) -> Reply {
        handle_release_all(&mut self.state).await
    }

    async fn monitor_local(&mut self) -> Reply {
        handle_monitor_local(&mut self.state).await
    }

    async fn monitor_stop(&mut self) -> Reply {
        handle_monitor_stop(&mut self.state).await
    }

    async fn push_track(&mut self, enabled: bool) -> Reply {
        handle_push_track(&mut self.state, enabled).await
    }

    async fn query_cursor_position(&mut self) -> Reply {
        handle_query_cursor_position().await
    }

    async fn set_shake_tracking(&mut self, enabled: bool) -> Reply {
        handle_set_shake_tracking(&mut self.state, enabled).await
    }

    async fn set_action_side_buttons(&mut self, _mouse_back: bool, _mouse_forward: bool) -> Reply {
        Reply::ok("action side buttons updated")
    }

    async fn configure_touchpad(
        &mut self,
        enabled: bool,
        tap_to_click: bool,
        natural_scroll: bool,
    ) -> Reply {
        handle_configure_touchpad(&mut self.state, enabled, tap_to_click, natural_scroll).await
    }

    async fn apply(&mut self, batch: &InputBatch) -> Reply {
        handle_apply(&mut self.state, batch).await
    }

    async fn apply_fast(&mut self, batch: &InputBatch) -> Option<Reply> {
        handle_apply_fast(&mut self.state, batch).await;
        None
    }

    async fn shutdown(&mut self) -> Reply {
        self.state.high_res_timer = None;
        handle_shutdown(&self.out).await
    }
}

impl Session for UnixBackend {
    async fn next_event(&mut self) -> io::Result<Step> {
        let state = &mut self.state;
        tokio::select! {
            biased;
            prepared_new = self.prewarm_rx.recv() => {
                handle_prewarm_complete(state, &self.out, prepared_new).await;
            }
            event = next_capture_event(&mut state.capture_replay, &mut state.capture_events) => {
                if !handle_capture_event(state, &self.out, event).await {
                    return Ok(Step::Stop);
                }
            }
            _ = self.watchdog_tick.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            activity = next_channel_event(&mut state.local_activity) => {
                if !handle_local_activity(state, &self.out, activity).await {
                    return Ok(Step::Stop);
                }
            }
            retry = next_channel_event(&mut state.monitor_retry) => {
                state.monitor_retry = None;
                if retry.is_some() && state.monitor_requested {
                    retry_monitor_local(state, &self.out).await;
                }
            }
        }
        Ok(Step::Continue)
    }

    async fn write_reply(&mut self, reply: Reply) -> io::Result<()> {
        reply.send(&self.out).await;
        Ok(())
    }

    async fn write_invalid_request(&mut self, err: &serde_json::Error) -> io::Result<()> {
        let _ = self
            .out
            .send(WireMessage::Reply {
                ok: false,
                message: format!("invalid request: {err}"),
            })
            .await;
        Ok(())
    }

    async fn finish(&mut self) {
        let state = &mut self.state;
        if let Some(mut capture) = state.capture.take() {
            capture.stop_and_drain().await;
        }
        sync_capture_timer(state);
        if let Some(mut monitor) = state.monitor.take() {
            monitor.stop();
        }
        if let Some(injector) = state.injector.as_mut()
            && let Err(err) = injector.release_all()
        {
            tracing::warn!(%err, "helper cleanup could not release keys");
        }
    }
}

/// Wait on a capture or monitor receiver that may not be installed yet.
async fn next_channel_event<T>(events: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match events.as_mut() {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_capture_event(
    replay: &mut VecDeque<InputEvent>,
    events: &mut Option<mpsc::Receiver<InputEvent>>,
) -> Option<InputEvent> {
    if let Some(event) = replay.pop_front() {
        return Some(event);
    }
    next_channel_event(events).await
}

/// Drop buffered capture events on pause without losing releases for keys the
/// daemon already saw pressed. Presses still sitting in the channel were never
/// forwarded and are discarded; releases whose press was forwarded are queued
/// ahead of the next capture event so the remote target releases them.
fn drain_capture_events(
    events: &mut mpsc::Receiver<InputEvent>,
    capture_keys: &mut BTreeSet<u16>,
    replay: &mut VecDeque<InputEvent>,
) {
    let mut released = false;
    while let Ok(event) = events.try_recv() {
        if event.kind != 1 || event.value != 0 {
            continue;
        }
        if capture_keys.remove(&event.code) {
            replay.push_back(event);
            released = true;
        }
    }
    if released {
        replay.push_back(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    }
}

fn schedule_monitor_retry(state: &mut ClientState) {
    if state.monitor_retry.is_some() {
        return;
    }
    let shift = state.monitor_retry_attempt.min(6);
    state.monitor_retry_attempt = state.monitor_retry_attempt.saturating_add(1);
    let delay = MONITOR_RETRY_BASE
        .saturating_mul(1u32 << shift)
        .min(MONITOR_RETRY_MAX);
    let (tx, rx) = mpsc::channel(1);
    state.monitor_retry = Some(rx);
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tx.send(()).await;
    });
}

async fn start_monitor_state(state: &mut ClientState) -> Result<(bool, bool), String> {
    match discover() {
        Ok(devices) => {
            let present = !devices.is_empty();
            // Start the monitor even with no devices yet: its event-driven
            // `/dev/input` watcher adopts hotplugged devices without periodic
            // rescans and keeps the same activity channel alive.
            match LocalMonitor::start(&devices).await {
                Ok(mut new_monitor) => {
                    state.local_activity = new_monitor.take_activity();
                    state.last_local_pointer_activity = None;
                    new_monitor.set_push_tracking(state.push_track);
                    new_monitor.set_shake_tracking(state.shake_track);
                    let push_available = new_monitor.push_available();
                    state.monitor = Some(new_monitor);
                    state.input_presence = Some(present);
                    Ok((present, push_available))
                }
                Err(err) => Err(format!("monitor failed: {err}")),
            }
        }
        Err(err) => Err(format!("discover failed: {err}")),
    }
}

async fn retry_monitor_local(state: &mut ClientState, out: &mpsc::Sender<WireMessage>) {
    if !state.monitor_requested || state.monitor.is_some() {
        return;
    }
    if let Some(mut old) = state.monitor.take() {
        old.stop();
    }
    state.local_activity = None;
    state.last_local_pointer_activity = None;
    state.input_presence = None;
    match start_monitor_state(state).await {
        Ok((present, push_available)) => {
            state.monitor_retry_attempt = 0;
            for frame in [
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present },
                WireMessage::PointerCapability {
                    available: push_available,
                },
                WireMessage::PointerState {
                    buttons: state.monitor.as_ref().map_or(0, LocalMonitor::buttons),
                },
            ] {
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(2), out.send(frame)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        }
        Err(err) => {
            tracing::warn!(%err, "local activity monitor retry failed");
            schedule_monitor_retry(state);
        }
    }
}

impl RequestReader for BufReader<OwnedReadHalf> {
    async fn read_request_line<'a>(
        &'a mut self,
        line: &'a mut String,
    ) -> io::Result<Option<&'a str>> {
        line.clear();
        match read_bounded_line(&mut *self, line, MAX_HELPER_LINE_BYTES).await {
            Ok(BoundedLine::Eof) => return Ok(None),
            Ok(BoundedLine::Line(_)) => {}
            Ok(BoundedLine::TooLarge) => {
                tracing::warn!("helper request line too large");
                return Ok(None);
            }
            Err(err) => {
                tracing::warn!(%err, "helper request read failed");
                return Ok(None);
            }
        }
        // Match `Lines::next_line`: strip the terminator and a CRLF's CR.
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        Ok(Some(line.as_str()))
    }
}

pub(crate) async fn handle_client(stream: UnixStream) -> io::Result<()> {
    let (read, write) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel(512);
    let writer = tokio::spawn(async move {
        let mut write = write;
        while let Some(message) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&message) else {
                continue;
            };
            line.push(b'\n');
            if write.write_all(&line).await.is_err() {
                break;
            }
        }
    });

    let (prewarm_tx, prewarm_rx) = mpsc::channel::<(Option<PreparedCapture>, bool)>(1);
    let state = ClientState {
        injector: None,
        prepared: None,
        capture: None,
        // Input-less targets would otherwise rescan every /dev/input/event*
        // on every Approach (up to 10 Hz), blocking injection and warp.
        no_input_until: None,
        prewarm_tx,
        prewarm_pending: false,
        prewarm_touchpad: TouchpadPrefs::default(),
        grab_requested: false,
        capture_events: None,
        capture_replay: VecDeque::new(),
        capture_keys: BTreeSet::new(),
        monitor: None,
        local_activity: None,
        last_local_pointer_activity: None,
        push_track: false,
        shake_track: false,
        monitor_requested: false,
        monitor_retry: None,
        monitor_retry_attempt: 0,
        input_presence: None,
        high_res_timer: None,
        touchpad: TouchpadPrefs::default(),
    };
    let mut watchdog_tick = tokio::time::interval(std::time::Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut session = UnixBackend {
        state,
        out: out_tx,
        prewarm_rx,
        watchdog_tick,
    };
    let mut reader = LineReader::spawn(BufReader::new(read));
    let result = serve::serve(&mut reader, &mut session).await;
    writer.abort();
    result
}

async fn handle_warmup(state: &mut ClientState) -> Reply {
    if state.injector.is_none() {
        match Injector::new() {
            Ok(new_injector) => state.injector = Some(new_injector),
            Err(err) => return Reply::error(format!("uinput failed: {err}")),
        }
    }
    let options = state.touchpad.capture_options();
    if state.prepared.is_none()
        && let Ok(devices) = discover_capturable(options.enabled)
    {
        if devices.is_empty() {
            state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
        } else {
            state.no_input_until = None;
            state.prepared = Capture::prepare_with_options(&devices, options).ok();
        }
    }
    Reply::ok("warm")
}

async fn handle_prepare(state: &mut ClientState) -> Reply {
    if let Some(capture) = state.capture.as_ref() {
        return Reply::ok(if capture.is_paused() {
            "already prepared"
        } else {
            "already grabbing"
        });
    }
    if state.prepared.is_some() {
        return Reply::ok("already prepared");
    }
    if state.prewarm_pending {
        return Reply::error("capture prewarm in progress");
    }
    if state
        .no_input_until
        .is_some_and(|until| Instant::now() < until)
    {
        return Reply::error("no keyboard or pointer found");
    }
    begin_prewarm(state);
    Reply::ok("capture prewarm started")
}

async fn handle_grab(state: &mut ClientState) -> Reply {
    if let Some(capture) = state.capture.as_mut() {
        if capture.is_paused() {
            let result = capture.resume().await;
            sync_capture_timer(state);
            return match result {
                // The event receiver was taken when this
                // capture was first created; resume
                // keeps using the same channel.
                Ok(()) => Reply::ok("grabbed"),
                Err(err) => Reply::error(format!("grab failed: {err}")),
            };
        }
        return Reply::ok("already grabbing");
    }
    if state.capture.is_none() && state.prepared.is_none() {
        state.grab_requested = true;
        if state.prewarm_pending {
            return Reply::error("capture prewarm in progress");
        }
        if state
            .no_input_until
            .is_some_and(|until| Instant::now() < until)
        {
            state.grab_requested = false;
            return Reply::error("no keyboard or pointer found");
        }
        // A prewarm can take hundreds of milliseconds on a slow device scan.
        // Acknowledge now and report the result with WireMessage::Captured;
        // blocking this connection would also block release and warp.
        begin_prewarm(state);
        return Reply::error("capture prewarm in progress");
    }
    state.grab_requested = false;
    let options = state.touchpad.capture_options();
    let prepared_capture = state.prepared.take();
    let result = if let Some(prepared_capture) = prepared_capture {
        match Capture::start_prepared(prepared_capture).await {
            Ok(capture) => Ok(capture),
            Err(err) => {
                tracing::warn!(%err, "prepared capture failed; re-discovering");
                match discover_capturable(options.enabled) {
                    Ok(devices) if devices.is_empty() => {
                        state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
                        return Reply::error("no keyboard or pointer found");
                    }
                    Ok(devices) => Capture::start_with_options(&devices, options).await,
                    Err(err) => return Reply::error(format!("discover failed: {err}")),
                }
            }
        }
    } else {
        match discover_capturable(options.enabled) {
            Ok(devices) if devices.is_empty() => {
                state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
                return Reply::error("no keyboard or pointer found");
            }
            Ok(devices) => Capture::start_with_options(&devices, options).await,
            Err(err) => return Reply::error(format!("discover failed: {err}")),
        }
    };
    match result {
        Ok(mut new_capture) => {
            new_capture.set_touchpad_options(options);
            state.no_input_until = None;
            state.capture_events = new_capture.take_events();
            state.capture = Some(new_capture);
            sync_capture_timer(state);
            Reply::ok("grabbed")
        }
        Err(err) => Reply::error(format!("grab failed: {err}")),
    }
}

async fn handle_release_keep_keys(state: &mut ClientState) -> Reply {
    pause_capture(state, false).await
}

async fn handle_release(state: &mut ClientState) -> Reply {
    pause_capture(state, true).await
}

async fn pause_capture(state: &mut ClientState, release_keys: bool) -> Reply {
    // Focus moved away while a prewarm was in flight. Do not create a capture
    // behind the caller's back; the completion will only prepare devices.
    state.grab_requested = false;
    if release_keys
        && let Some(injector) = state.injector.as_mut()
        && let Err(err) = injector.release_all()
    {
        tracing::warn!(%err, "uinput release during helper release failed");
    }
    if let Some(capture) = state.capture.as_mut() {
        let _ = capture.pause().await;
    }
    sync_capture_timer(state);
    if let Some(events) = state.capture_events.as_mut() {
        drain_capture_events(events, &mut state.capture_keys, &mut state.capture_replay);
    }
    if state.capture.is_none()
        && !state.prewarm_pending
        && state.prepared.is_none()
        && state
            .no_input_until
            .is_none_or(|until| Instant::now() >= until)
    {
        begin_prewarm(state);
    }
    Reply::ok("released")
}

async fn handle_monitor_local(state: &mut ClientState) -> Reply {
    if let Some(mut old) = state.monitor.take() {
        old.stop();
    }
    state.local_activity = None;
    state.last_local_pointer_activity = None;
    state.push_track = false;
    state.shake_track = false;
    state.monitor_requested = true;
    state.monitor_retry = None;
    state.monitor_retry_attempt = 0;
    state.input_presence = None;
    match start_monitor_state(state).await {
        Ok((present, push_available)) => monitor_local_ready_reply(
            if present {
                "monitoring local input"
            } else {
                "monitor ready; no local devices"
            },
            present,
            push_available,
            state.monitor.as_ref().map_or(0, LocalMonitor::buttons),
        ),
        Err(message) => {
            schedule_monitor_retry(state);
            Reply::error(message)
        }
    }
}

async fn handle_monitor_stop(state: &mut ClientState) -> Reply {
    state.monitor_requested = false;
    state.monitor_retry = None;
    state.monitor_retry_attempt = 0;
    state.push_track = false;
    state.shake_track = false;
    if let Some(mut old) = state.monitor.take() {
        old.stop();
    }
    state.local_activity = None;
    state.last_local_pointer_activity = None;
    state.input_presence = None;
    Reply::ok("monitor stopped")
}

async fn handle_push_track(state: &mut ClientState, enabled: bool) -> Reply {
    state.push_track = enabled;
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.set_push_tracking(enabled);
    }
    let buttons = state.monitor.as_ref().map_or(0, LocalMonitor::buttons);
    Reply::ok(if enabled {
        "push tracking armed"
    } else {
        "push tracking disarmed"
    })
    .with_follow_up(WireMessage::PointerState { buttons })
}

async fn handle_set_shake_tracking(state: &mut ClientState, enabled: bool) -> Reply {
    state.shake_track = enabled;
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.set_shake_tracking(enabled);
    }
    Reply::ok(if enabled {
        "shake tracking armed"
    } else {
        "shake tracking disarmed"
    })
}

const CURSOR_QUERY_TIMEOUT: Duration = Duration::from_millis(80);

type CursorQueryReply = tokio::sync::oneshot::Sender<io::Result<(i32, i32)>>;

static CURSOR_QUERY_WORKER: std::sync::LazyLock<
    Result<std::sync::mpsc::SyncSender<CursorQueryReply>, String>,
> = std::sync::LazyLock::new(|| {
    let (sender, receiver) = std::sync::mpsc::sync_channel::<CursorQueryReply>(0);
    std::thread::Builder::new()
        .name("limina-cursor-query".to_owned())
        .spawn(move || {
            while let Ok(reply) = receiver.recv() {
                let _ = reply.send(x11_query_pointer_position());
            }
        })
        .map(|_| sender)
        .map_err(|err| format!("cursor query worker spawn failed: {err}"))
});

fn cursor_query_worker() -> io::Result<&'static std::sync::mpsc::SyncSender<CursorQueryReply>> {
    CURSOR_QUERY_WORKER
        .as_ref()
        .map_err(|err| io::Error::other(err.clone()))
}

fn wayland_session_type(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.eq_ignore_ascii_case("wayland"))
}

fn session_runs_on_wayland(session_type: Option<&str>, wayland_display: Option<&str>) -> bool {
    wayland_session_type(session_type) || wayland_display.is_some_and(|value| !value.is_empty())
}

fn runs_on_wayland() -> bool {
    session_runs_on_wayland(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
    )
}

async fn cursor_position_bounded() -> io::Result<(i32, i32)> {
    if runs_on_wayland() {
        return Err(io::Error::other(
            "global cursor position is unavailable on Wayland",
        ));
    }
    let (reply, response) = tokio::sync::oneshot::channel();
    cursor_query_worker()?
        .try_send(reply)
        .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "cursor query busy"))?;
    match tokio::time::timeout(CURSOR_QUERY_TIMEOUT, response).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(io::Error::other("cursor query worker stopped")),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "cursor query timed out",
        )),
    }
}

async fn handle_query_cursor_position() -> Reply {
    cursor_position_reply(cursor_position_bounded().await)
}

fn cursor_position_reply(result: io::Result<(i32, i32)>) -> Reply {
    match result {
        Ok((x, y)) => Reply::ok(format!(r#"{{"x":{x},"y":{y}}}"#)),
        Err(_) => Reply::error("cursor position unavailable"),
    }
}

async fn handle_configure_touchpad(
    state: &mut ClientState,
    enabled: bool,
    tap_to_click: bool,
    natural_scroll: bool,
) -> Reply {
    let prefs = TouchpadPrefs {
        enabled,
        tap_to_click,
        natural_scroll,
    };
    let changed = state.touchpad != prefs;
    state.touchpad = prefs;
    let options = prefs.capture_options();
    if let Some(capture) = state.capture.as_ref() {
        capture.set_touchpad_options(options);
    }
    if changed {
        // A prewarmed handle stores the device set and options snapshot it was
        // opened with. Drop it so the next Grab prepares the new touchpad set.
        state.prepared = None;
        if enabled {
            state.no_input_until = None;
        }
    }
    Reply::ok("touchpad configuration updated")
}

async fn handle_apply(state: &mut ClientState, batch: &InputBatch) -> Reply {
    let has_absolute = batch.events.iter().any(|event| event.kind == 3);
    if state.injector.is_none() {
        match Injector::new() {
            Ok(new_injector) => state.injector = Some(new_injector),
            Err(err) => {
                if !has_absolute {
                    return Reply::error(format!("uinput failed: {err}"));
                }
            }
        }
    }
    let result = state
        .injector
        .as_mut()
        .map(|injector| injector.apply(&batch.events));
    match result {
        Some(Ok(())) => {
            if has_absolute {
                // The compositor may accept the ABS
                // device but ignore its events. Try the
                // X11 warp as well; on Wayland it is a
                // no-op, on X11 it is the fallback.
                if let Err(err) = x11_warp_absolute(&batch.events) {
                    tracing::debug!(%err, "X11 absolute warp fallback was a no-op");
                }
            }
            Reply::ok("applied")
        }
        _ if has_absolute => match x11_warp_absolute(&batch.events) {
            Ok(()) => Reply::ok("applied via X11"),
            Err(err) => Reply::error(format!("absolute warp failed: {err}")),
        },
        Some(Err(err)) => Reply::error(format!("apply failed: {err}")),
        None => Reply::error("uinput unavailable"),
    }
}

async fn handle_apply_fast(state: &mut ClientState, batch: &InputBatch) {
    if state.injector.is_none() {
        match Injector::new() {
            Ok(new_injector) => state.injector = Some(new_injector),
            Err(err) => {
                tracing::warn!(%err, "uinput initialization failed");
                return;
            }
        }
    }
    if let Err(err) = state
        .injector
        .as_mut()
        .expect("injector initialized")
        .apply(&batch.events)
    {
        tracing::warn!(%err, "fast input apply failed");
    }
}

async fn handle_shutdown(out: &mpsc::Sender<WireMessage>) -> Reply {
    dispatch::reply(out, true, "shutting down").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    std::process::exit(0);
}

async fn handle_release_all(state: &mut ClientState) -> Reply {
    let result = match state.injector.as_mut() {
        Some(injector) => injector.release_all(),
        None => Ok(()),
    };
    match result {
        Ok(()) => Reply::ok("released all"),
        Err(err) => Reply::error(format!("release failed: {err}")),
    }
}

async fn handle_prewarm_complete(
    state: &mut ClientState,
    out: &mpsc::Sender<WireMessage>,
    prepared_new: Option<(Option<PreparedCapture>, bool)>,
) {
    state.prewarm_pending = false;
    // Consume the intent once: a release that arrived while prewarming has
    // already cleared it, and must not be overridden by this completion.
    let requested = std::mem::take(&mut state.grab_requested);
    if touchpad_prewarm_is_stale(state) {
        if requested {
            if state.capture.is_none() {
                state.grab_requested = true;
                begin_prewarm(state);
            } else {
                dispatch::captured(out, false, "already capturing").await;
            }
        }
        return;
    }
    let Some((candidate, empty)) = prepared_new else {
        if requested {
            dispatch::captured(out, false, "capture prewarm failed").await;
        }
        return;
    };
    if empty {
        state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
        if requested {
            dispatch::captured(out, false, "no keyboard or pointer found").await;
        }
    } else if let Some(candidate) = candidate {
        state.no_input_until = None;
        if requested {
            if state.capture.is_none() {
                match Capture::start_prepared(candidate).await {
                    Ok(mut new_capture) => {
                        new_capture.set_touchpad_options(state.touchpad.capture_options());
                        state.capture_events = new_capture.take_events();
                        state.capture = Some(new_capture);
                        sync_capture_timer(state);
                        dispatch::captured(out, true, "grabbed").await;
                    }
                    Err(err) => {
                        dispatch::captured(out, false, format!("grab failed: {err}")).await;
                    }
                }
            } else {
                dispatch::captured(out, false, "already capturing").await;
            }
        } else if state.prepared.is_none() && state.capture.is_none() {
            state.prepared = Some(candidate);
        }
    } else if requested {
        dispatch::captured(out, false, "capture prewarm failed").await;
    }
}

async fn handle_capture_event(
    state: &mut ClientState,
    out: &mpsc::Sender<WireMessage>,
    event: Option<InputEvent>,
) -> bool {
    match event {
        Some(event) => {
            let mut events = Vec::with_capacity(32);
            events.push(event);
            while events.len() < 64 {
                if let Some(event) = state.capture_replay.pop_front() {
                    events.push(event);
                    continue;
                }
                match state
                    .capture_events
                    .as_mut()
                    .and_then(|rx| rx.try_recv().ok())
                {
                    Some(event) => events.push(event),
                    None => break,
                }
            }
            let key_updates: Vec<(u16, i32)> = events
                .iter()
                .filter(|event| event.kind == 1)
                .map(|event| (event.code, event.value))
                .collect();
            let sent = matches!(
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::Events { events }),
                )
                .await,
                Ok(Ok(()))
            );
            if !sent {
                return false;
            }
            for (code, value) in key_updates {
                if value == 0 {
                    state.capture_keys.remove(&code);
                } else {
                    state.capture_keys.insert(code);
                }
            }
        }
        None => {
            tracing::warn!("capture ended; closing helper client");
            return false;
        }
    }
    true
}

async fn handle_local_activity(
    state: &mut ClientState,
    out: &mpsc::Sender<WireMessage>,
    activity: Option<LocalMonitorEvent>,
) -> bool {
    match activity {
        Some(LocalMonitorEvent::Key(event)) => {
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                out.send(WireMessage::LocalActivity { key: true }),
            )
            .await
            .is_err()
            {
                return false;
            }
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                out.send(WireMessage::LocalKey { event }),
            )
            .await
            .is_err()
            {
                return false;
            }
        }
        Some(LocalMonitorEvent::Pointer) => {
            let now = Instant::now();
            if !local_pointer_activity_due(state.last_local_pointer_activity, now) {
                return true;
            }
            state.last_local_pointer_activity = Some(now);
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                out.send(WireMessage::LocalActivity { key: false }),
            )
            .await
            .is_err()
            {
                return false;
            }
        }
        Some(LocalMonitorEvent::PointerMotion { dx, dy }) => {
            if (state.push_track || state.shake_track)
                && tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    out.send(WireMessage::LocalPointerDelta { dx, dy }),
                )
                .await
                .is_err()
            {
                return false;
            }
        }
        Some(LocalMonitorEvent::PointerButtons { buttons }) => {
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                out.send(WireMessage::LocalPointerButtons { buttons }),
            )
            .await
            .is_err()
            {
                return false;
            }
        }
        Some(LocalMonitorEvent::PushSource { available }) => {
            if tokio::time::timeout(
                std::time::Duration::from_secs(2),
                out.send(WireMessage::PointerCapability { available }),
            )
            .await
            .is_err()
            {
                return false;
            }
        }
        Some(LocalMonitorEvent::DevicesChanged { present }) => {
            if !state.monitor_requested {
                return true;
            }
            if present {
                state.no_input_until = None;
            }
            // A device transition is not monitor loss: the monitor task is
            // still healthy and will keep reporting on the same channel.
            let frames = tick_presence_plan(state.input_presence, false, present);
            state.input_presence = Some(present);
            for frame in frames {
                if !matches!(
                    tokio::time::timeout(std::time::Duration::from_secs(2), out.send(frame)).await,
                    Ok(Ok(()))
                ) {
                    return false;
                }
            }
        }
        None => {
            state.local_activity = None;
            state.last_local_pointer_activity = None;
            state.monitor = None;
            state.input_presence = None;
            if state.monitor_requested {
                if !matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        out.send(WireMessage::MonitorLost),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    return false;
                }
                schedule_monitor_retry(state);
            }
        }
    }
    true
}

fn x11_query_pointer_position() -> io::Result<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let (connection, screen_number) =
        x11rb::connect(None).map_err(|err| io::Error::other(format!("X11 connect: {err}")))?;
    let root = connection
        .setup()
        .roots
        .get(screen_number)
        .map(|screen| screen.root)
        .ok_or_else(|| io::Error::other("X11 screen unavailable"))?;
    let reply = connection
        .query_pointer(root)
        .map_err(|err| io::Error::other(format!("X11 query pointer: {err}")))?
        .reply()
        .map_err(|err| io::Error::other(format!("X11 query pointer: {err}")))?;
    Ok((i32::from(reply.root_x), i32::from(reply.root_y)))
}

fn x11_warp_absolute(events: &[InputEvent]) -> io::Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let mut absolute = [None; 2];
    for event in events {
        if event.kind == 3 && event.code < 2 {
            absolute[event.code as usize] = Some(event.value);
        }
    }
    let (connection, screen_number) =
        x11rb::connect(None).map_err(|err| io::Error::other(format!("X11 connect: {err}")))?;
    let root = connection.setup().roots[screen_number].root;
    let geometry = connection
        .get_geometry(root)
        .map_err(|err| io::Error::other(format!("X11 geometry: {err}")))?
        .reply()
        .map_err(|err| io::Error::other(format!("X11 geometry: {err}")))?;
    let map = |value: Option<i32>, extent: u16| -> i16 {
        let extent = i32::from(extent.max(2) - 1);
        let value = value.unwrap_or(0).clamp(0, 32_767);
        ((value * extent / 32_767).clamp(0, i32::from(i16::MAX))) as i16
    };
    connection
        .warp_pointer(
            x11rb::NONE,
            root,
            0,
            0,
            0,
            0,
            map(absolute[0], geometry.width),
            map(absolute[1], geometry.height),
        )
        .map_err(|err| io::Error::other(format!("X11 warp: {err}")))?
        .check()
        .map_err(|err| io::Error::other(format!("X11 warp: {err}")))?;
    connection
        .flush()
        .map_err(|err| io::Error::other(format!("X11 flush: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn test_state(
        prewarm_pending: bool,
        grab_requested: bool,
    ) -> (ClientState, mpsc::Receiver<(Option<PreparedCapture>, bool)>) {
        let (prewarm_tx, prewarm_rx) = mpsc::channel(1);
        (
            ClientState {
                injector: None,
                prepared: None,
                capture: None,
                no_input_until: None,
                prewarm_tx,
                prewarm_pending,
                prewarm_touchpad: TouchpadPrefs::default(),
                grab_requested,
                capture_events: None,
                capture_replay: VecDeque::new(),
                capture_keys: BTreeSet::new(),
                monitor: None,
                local_activity: None,
                last_local_pointer_activity: None,
                push_track: false,
                shake_track: false,
                monitor_requested: false,
                monitor_retry: None,
                monitor_retry_attempt: 0,
                input_presence: None,
                high_res_timer: None,
                touchpad: TouchpadPrefs::default(),
            },
            prewarm_rx,
        )
    }

    #[test]
    fn touchpad_prefs_defaults_and_device_selection_match_settings() {
        let defaults = TouchpadPrefs::default();
        assert_eq!(
            defaults,
            TouchpadPrefs {
                enabled: true,
                tap_to_click: true,
                natural_scroll: false,
            }
        );
        assert_eq!(
            defaults.capture_options(),
            CaptureTouchpadOptions {
                enabled: true,
                tap_to_click: true,
                natural_scroll: false,
            }
        );
        let pointer = DeviceInfo {
            path: PathBuf::from("synthetic-pointer"),
            name: "pointer".to_owned(),
            class: DeviceClass::Pointer,
        };
        let touchpad = DeviceInfo {
            path: PathBuf::from("synthetic-touchpad"),
            name: "touchpad".to_owned(),
            class: DeviceClass::Touchpad,
        };
        let other = DeviceInfo {
            path: PathBuf::from("synthetic-other"),
            name: "other".to_owned(),
            class: DeviceClass::Other,
        };
        assert!(include_capturable_info(&pointer, false));
        assert!(include_capturable_info(&pointer, true));
        assert!(!include_capturable_info(&touchpad, false));
        assert!(include_capturable_info(&touchpad, true));
        assert!(!include_capturable_info(&other, true));
    }

    #[tokio::test]
    async fn configure_touchpad_updates_prefs_and_invalidates_prepared_capture() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        state.prepared = Capture::prepare_with_options(&[], state.touchpad.capture_options()).ok();
        assert!(state.prepared.is_some());
        let reply = handle_configure_touchpad(&mut state, false, false, true).await;
        assert!(reply.ok, "{}", reply.message);
        assert_eq!(
            state.touchpad,
            TouchpadPrefs {
                enabled: false,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
        assert_eq!(
            state.touchpad.capture_options(),
            CaptureTouchpadOptions {
                enabled: false,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
        assert!(
            state.prepared.is_none(),
            "prepared capture must be re-created with the new touchpad options"
        );

        state.prepared = Capture::prepare_with_options(&[], state.touchpad.capture_options()).ok();
        let reply = handle_configure_touchpad(&mut state, false, false, true).await;
        assert!(reply.ok, "{}", reply.message);
        assert!(
            state.prepared.is_some(),
            "unchanged preferences keep the prepared capture"
        );
    }

    #[tokio::test]
    async fn touchpad_prewarm_change_discards_a_stale_completion() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        state.prewarm_pending = true;
        state.prewarm_touchpad = state.touchpad;
        let reply = handle_configure_touchpad(&mut state, false, true, false).await;
        assert!(reply.ok, "{}", reply.message);
        assert!(touchpad_prewarm_is_stale(&state));

        let (out_tx, mut out_rx) = mpsc::channel(4);
        let candidate = Capture::prepare_with_options(&[], state.touchpad.capture_options()).ok();
        handle_prewarm_complete(&mut state, &out_tx, Some((candidate, false))).await;
        assert!(state.prepared.is_none());
        assert!(!state.prewarm_pending);
        assert!(
            out_rx.try_recv().is_err(),
            "a stale prewarm completion must not replace the current prepared capture"
        );
    }

    #[test]
    fn pause_drain_replays_release_for_forwarded_key_only() {
        let (tx, mut rx) = mpsc::channel(8);
        let release = InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        };
        let unsent_press = InputEvent {
            kind: 1,
            code: 31,
            value: 1,
        };
        let unsent_release = InputEvent {
            kind: 1,
            code: 31,
            value: 0,
        };
        tx.try_send(release).unwrap();
        tx.try_send(unsent_press).unwrap();
        tx.try_send(unsent_release).unwrap();
        let mut keys = BTreeSet::from([30u16]);
        let mut replay = VecDeque::new();
        drain_capture_events(&mut rx, &mut keys, &mut replay);
        assert_eq!(
            replay.into_iter().collect::<Vec<_>>(),
            vec![
                release,
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0
                }
            ]
        );
        assert!(keys.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn handle_capture_event_tracks_forwarded_keys_and_replays_releases_first() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let (capture_tx, capture_rx) = mpsc::channel(8);
        state.capture_events = Some(capture_rx);
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let press = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        capture_tx.try_send(press).unwrap();
        let next = next_capture_event(&mut state.capture_replay, &mut state.capture_events)
            .await
            .expect("live press");
        assert_eq!(next, press);
        assert!(handle_capture_event(&mut state, &out_tx, Some(next)).await);
        assert!(state.capture_keys.contains(&30));
        match out_rx.try_recv().expect("press batch") {
            WireMessage::Events { events } => assert_eq!(events, vec![press]),
            other => panic!("unexpected frame: {other:?}"),
        }

        let release = InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        };
        let later = InputEvent {
            kind: 1,
            code: 31,
            value: 1,
        };
        state.capture_replay.push_back(release);
        state.capture_replay.push_back(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
        capture_tx.try_send(later).unwrap();
        let next = next_capture_event(&mut state.capture_replay, &mut state.capture_events)
            .await
            .expect("replayed release");
        assert_eq!(next, release);
        assert!(handle_capture_event(&mut state, &out_tx, Some(next)).await);
        match out_rx.try_recv().expect("release batch") {
            WireMessage::Events { events } => {
                assert_eq!(
                    events,
                    vec![
                        release,
                        InputEvent {
                            kind: 0,
                            code: 0,
                            value: 0
                        },
                        later
                    ],
                    "replayed release frame must precede live events"
                );
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(!state.capture_keys.contains(&30));
        assert!(state.capture_keys.contains(&31));
    }

    #[tokio::test]
    async fn monitor_loss_emits_frame_and_schedules_retry() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        state.monitor_requested = true;
        state.monitor = Some(LocalMonitor::test_noop());
        state.input_presence = Some(true);
        state.local_activity = Some(mpsc::channel(1).1);
        let (tx, mut rx) = mpsc::channel(4);
        assert!(handle_local_activity(&mut state, &tx, None).await);
        assert_eq!(rx.try_recv(), Ok(WireMessage::MonitorLost));
        assert!(state.monitor.is_none());
        assert!(state.input_presence.is_none());
        assert!(state.monitor_retry.is_some());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn release_keep_keys_preserves_inbound_synthetic_keys() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let mut injector = Injector::test_default();
        injector
            .apply(&[limina_proto::InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }])
            .expect("press key through test injector");
        state.injector = Some(injector);

        let reply = handle_release_keep_keys(&mut state).await;
        assert!(reply.ok, "{}", reply.message);
        assert!(
            state
                .injector
                .as_ref()
                .expect("injector")
                .held()
                .keys()
                .next()
                .is_some(),
            "keep-keys release must preserve remote inbound held keys"
        );
    }

    #[tokio::test]
    async fn release_clears_held_synthetic_keys_before_pause() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let mut injector = Injector::test_default();
        injector
            .apply(&[limina_proto::InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }])
            .expect("press key through test injector");
        assert!(injector.held().keys().next().is_some());
        state.injector = Some(injector);

        let reply = handle_release(&mut state).await;
        assert!(reply.ok, "{}", reply.message);
        assert!(
            state
                .injector
                .as_ref()
                .expect("injector")
                .held()
                .keys()
                .next()
                .is_none(),
            "grace release must never leave synthetic keys held"
        );
    }

    #[tokio::test]
    async fn grab_acknowledges_a_pending_prewarm_immediately() {
        let (mut state, _prewarm_rx) = test_state(true, false);
        let reply = handle_grab(&mut state).await;
        assert!(state.grab_requested);
        assert!(!reply.ok);
        assert!(reply.message.contains("prewarm"), "{}", reply.message);
    }

    #[tokio::test]
    async fn failed_deferred_grab_reports_a_capture_update() {
        let (mut state, _prewarm_rx) = test_state(true, true);
        let (out_tx, mut out_rx) = mpsc::channel(4);
        handle_prewarm_complete(&mut state, &out_tx, Some((None, true))).await;
        assert!(!state.grab_requested);
        assert!(state.no_input_until.is_some());
        match out_rx.try_recv().expect("capture update") {
            WireMessage::Captured { ok, message } => {
                assert!(!ok);
                assert!(message.contains("no keyboard"), "{message}");
            }
            other => panic!("unexpected update: {other:?}"),
        }
    }

    #[test]
    fn pointer_activity_window_bounds_idle_rate() {
        let start = Instant::now();
        let mut last = None;
        let mut emitted = 0;
        for offset_ms in 0..1000u64 {
            let now = start + Duration::from_millis(offset_ms);
            if local_pointer_activity_due(last, now) {
                emitted += 1;
                last = Some(now);
            }
        }
        assert!(
            emitted <= 25,
            "emitted {emitted} pointer activities in one second"
        );
        assert!(local_pointer_activity_due(None, start));
        assert!(!local_pointer_activity_due(
            Some(start),
            start + LOCAL_POINTER_ACTIVITY_INTERVAL - Duration::from_millis(1)
        ));
        assert!(local_pointer_activity_due(
            Some(start),
            start + LOCAL_POINTER_ACTIVITY_INTERVAL
        ));
        assert!(local_pointer_activity_due(
            Some(start + Duration::from_millis(1)),
            start
        ));
    }

    #[tokio::test]
    async fn local_activity_throttles_pointer_but_not_keys() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let (tx, mut rx) = mpsc::channel(8);
        assert!(handle_local_activity(&mut state, &tx, Some(LocalMonitorEvent::Pointer)).await);
        assert_eq!(rx.try_recv(), Ok(WireMessage::LocalActivity { key: false }));
        assert!(handle_local_activity(&mut state, &tx, Some(LocalMonitorEvent::Pointer)).await);
        assert!(
            rx.try_recv().is_err(),
            "pointer inside window must be suppressed"
        );

        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        assert!(handle_local_activity(&mut state, &tx, Some(LocalMonitorEvent::Key(key))).await);
        assert_eq!(rx.try_recv(), Ok(WireMessage::LocalActivity { key: true }));
        assert_eq!(rx.try_recv(), Ok(WireMessage::LocalKey { event: key }));

        state.last_local_pointer_activity = Some(Instant::now() - LOCAL_POINTER_ACTIVITY_INTERVAL);
        assert!(handle_local_activity(&mut state, &tx, Some(LocalMonitorEvent::Pointer)).await);
        assert_eq!(rx.try_recv(), Ok(WireMessage::LocalActivity { key: false }));
    }

    #[tokio::test]
    async fn hotplug_presence_updates_frames_and_clears_no_input_backoff() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        state.monitor_requested = true;
        state.monitor = Some(LocalMonitor::test_noop());
        state.input_presence = Some(false);
        state.no_input_until = Some(Instant::now() + Duration::from_secs(5));
        let (tx, mut rx) = mpsc::channel(8);
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::DevicesChanged { present: true })
            )
            .await
        );
        assert_eq!(rx.try_recv(), Ok(WireMessage::MonitorReady));
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::InputPresence { present: true })
        );
        assert_eq!(state.input_presence, Some(true));
        assert!(state.no_input_until.is_none());
        assert!(rx.try_recv().is_err());

        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::DevicesChanged { present: false })
            )
            .await
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::MonitorReady),
            "healthy monitor must not emit MonitorLost on device removal"
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::InputPresence { present: false })
        );
        assert_eq!(state.input_presence, Some(false));
    }

    #[tokio::test]
    async fn monitor_local_replies_emit_ready_then_presence_in_order() {
        let (tx, mut rx) = mpsc::channel(4);
        monitor_local_ready_reply("monitor ready; no local devices", false, false, 0)
            .send(&tx)
            .await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Reply {
                ok: true,
                message: "monitor ready; no local devices".to_owned(),
            })
        );
        assert_eq!(rx.recv().await, Some(WireMessage::MonitorReady));
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::InputPresence { present: false })
        );
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::PointerCapability { available: false })
        );

        monitor_local_ready_reply("monitoring local input", true, true, 0)
            .send(&tx)
            .await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Reply {
                ok: true,
                message: "monitoring local input".to_owned(),
            })
        );
        assert_eq!(rx.recv().await, Some(WireMessage::MonitorReady));
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::InputPresence { present: true })
        );
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::PointerCapability { available: true })
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cursor_position_reply_carries_json_or_fallback() {
        assert_eq!(
            cursor_position_reply(Ok((1280, -76))),
            Reply::ok(r#"{"x":1280,"y":-76}"#)
        );
        assert_eq!(
            cursor_position_reply(Err(std::io::Error::other("no display"))),
            Reply::error("cursor position unavailable")
        );
    }

    #[test]
    fn wayland_session_detection_rejects_xwayland_coordinates() {
        assert!(wayland_session_type(Some("wayland")));
        assert!(wayland_session_type(Some("Wayland")));
        assert!(!wayland_session_type(Some("x11")));
        assert!(!wayland_session_type(None));

        assert!(session_runs_on_wayland(None, Some("wayland-0")));
        assert!(
            session_runs_on_wayland(Some("x11"), Some("wayland-0")),
            "WAYLAND_DISPLAY must win over stale XDG_SESSION_TYPE so DISPLAY is not queried"
        );
        assert!(!session_runs_on_wayland(Some("x11"), Some("")));
        assert!(!session_runs_on_wayland(Some("x11"), None));
        assert!(!session_runs_on_wayland(None, None));
    }

    #[tokio::test]
    async fn shake_tracking_updates_monitor_and_resets_with_monitor_stop() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        state.monitor = Some(LocalMonitor::test_noop());
        assert_eq!(
            handle_set_shake_tracking(&mut state, true).await,
            Reply::ok("shake tracking armed")
        );
        assert!(state.shake_track);
        assert!(!state.push_track);
        state.push_track = true;
        assert_eq!(
            handle_monitor_stop(&mut state).await,
            Reply::ok("monitor stopped")
        );
        assert!(!state.push_track);
        assert!(!state.shake_track);
    }

    #[tokio::test]
    async fn shake_only_motion_forwards_local_pointer_delta() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let (tx, mut rx) = mpsc::channel(4);
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerMotion { dx: 4, dy: -2 })
            )
            .await
        );
        assert!(rx.try_recv().is_err());
        state.shake_track = true;
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerMotion { dx: 4, dy: -2 })
            )
            .await
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::LocalPointerDelta { dx: 4, dy: -2 })
        );
        state.shake_track = false;
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerMotion { dx: 1, dy: 1 })
            )
            .await
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn push_events_follow_arm_state_and_capability() {
        let (mut state, _prewarm_rx) = test_state(false, false);
        let (tx, mut rx) = mpsc::channel(8);
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerButtons { buttons: 5 })
            )
            .await
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::LocalPointerButtons { buttons: 5 })
        );

        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerMotion { dx: 4, dy: -2 })
            )
            .await
        );
        assert!(
            rx.try_recv().is_err(),
            "disarmed displacement must not reach the daemon"
        );

        state.push_track = true;
        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PointerMotion { dx: 4, dy: -2 })
            )
            .await
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::LocalPointerDelta { dx: 4, dy: -2 })
        );

        assert!(
            handle_local_activity(
                &mut state,
                &tx,
                Some(LocalMonitorEvent::PushSource { available: false })
            )
            .await
        );
        assert_eq!(
            rx.try_recv(),
            Ok(WireMessage::PointerCapability { available: false })
        );
    }

    #[test]
    fn monitor_refresh_emits_presence_for_no_devices_and_hotplug() {
        assert_eq!(
            tick_presence_plan(None, false, false),
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: false }
            ]
        );
        assert!(tick_presence_plan(Some(false), false, false).is_empty());
        assert_eq!(
            tick_presence_plan(Some(true), true, false),
            vec![
                WireMessage::MonitorLost,
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: false }
            ]
        );
        assert_eq!(
            tick_presence_plan(Some(true), false, false),
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: false }
            ]
        );
        assert_eq!(
            tick_presence_plan(Some(false), false, true),
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: true }
            ]
        );
        assert_eq!(
            tick_presence_plan(None, false, true),
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: true }
            ]
        );
    }

    #[test]
    fn socket_activation_accepts_matching_pid() {
        assert_eq!(
            socket_activation_fd(Some("4242"), Some("1"), 4242),
            Some(SD_LISTEN_FDS_START)
        );
        assert_eq!(
            socket_activation_fd(Some("4242"), Some("3"), 4242),
            Some(SD_LISTEN_FDS_START)
        );
    }

    #[test]
    fn socket_activation_rejects_pid_mismatch() {
        assert_eq!(socket_activation_fd(Some("4241"), Some("1"), 4242), None);
    }

    #[test]
    fn socket_activation_rejects_zero_or_malformed_fds() {
        assert_eq!(socket_activation_fd(Some("4242"), Some("0"), 4242), None);
        assert_eq!(socket_activation_fd(Some("4242"), Some("-1"), 4242), None);
        assert_eq!(socket_activation_fd(Some("4242"), Some("many"), 4242), None);
    }

    #[test]
    fn socket_activation_rejects_missing_environment() {
        assert_eq!(socket_activation_fd(None, Some("1"), 4242), None);
        assert_eq!(socket_activation_fd(Some("4242"), None, 4242), None);
        assert_eq!(
            socket_activation_fd(Some("not-a-pid"), Some("1"), 4242),
            None
        );
    }
}
