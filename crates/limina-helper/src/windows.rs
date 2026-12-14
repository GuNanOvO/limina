//! Windows per-session helper backend.
//! The LocalSystem service owns the mesh and control pipe. This process runs
//! inside the interactive user's session and owns the low-level hooks and
//! `SendInput`. It never runs in Session 0 and never accepts a client from a
//! different session.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use limina_helper::WireMessage;
use limina_helper::dispatch::{HelperBackend, Reply};
use limina_helper::session::authorized_client;
use limina_input::windows::display::{self, DisplayMonitor};
use limina_input::windows::security;
use limina_input::windows::{Capture, Injector, WindowsMonitorEvent};
use limina_ipc::{ControlConnection, ControlReadHalf, ControlWriteHalf, bind_current_user};
use limina_proto::{InputBatch, InputEvent};
use tokio::sync::mpsc;

use crate::serve::{self, ClientSlot, LineReader, RequestReader, Session, Step};

/// Pointer activity frames are coalesced to this interval. A 1000 Hz mouse
/// otherwise emits thousands of high-priority local frames per second and can
/// crowd edge/state updates out of the bounded control channel.
const LOCAL_POINTER_ACTIVITY_INTERVAL: Duration = Duration::from_millis(40);

fn local_pointer_activity_due(last: Option<Instant>, now: Instant) -> bool {
    match last {
        None => true,
        Some(last) => now
            .checked_duration_since(last)
            .is_none_or(|elapsed| elapsed >= LOCAL_POINTER_ACTIVITY_INTERVAL),
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "limina-helper",
    version,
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

pub(crate) fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let log_file = args
        .log_file
        .clone()
        .or_else(|| default_log_path(args.session));
    init_logging(log_file.as_deref());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(accept_clients(args))?;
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

async fn accept_clients(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let own_session = limina_ipc::current_session_id();
    if let (Some(expected), Some(own)) = (args.session, own_session) {
        if expected != own {
            return Err(format!("helper session {own} does not match requested {expected}").into());
        }
    }
    if own_session == Some(0) {
        return Err("the interactive helper must not run in Session 0".into());
    }
    if let Some(session) = args.session {
        if !pipe_matches_session(&args.pipe, session) {
            return Err(format!(
                "helper pipe {} does not belong to session {session}",
                args.pipe.display()
            )
            .into());
        }
    }
    let mut listener = bind_current_user(&args.pipe).await?;
    tracing::info!(pipe = %args.pipe.display(), "Windows session helper listening");
    let client_slot = Arc::new(ClientSlot::new());
    loop {
        let mut connection = match listener.accept().await {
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
        // The hooks and Raw Input registration are process-global. The loser
        // must never reach `Capture::start`, whose failure cleanup would
        // unregister the winner's mouse.
        let Some(slot) = client_slot.try_acquire() else {
            tracing::warn!("helper client rejected: another capture is active");
            let _ = connection
                .write_json_line(&WireMessage::Reply {
                    ok: false,
                    message: "helper busy".to_owned(),
                })
                .await;
            continue;
        };
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(err) = handle_client(connection).await {
                tracing::debug!(%err, "helper client disconnected");
            }
        });
    }
}

struct WindowsState {
    capture: Option<Capture>,
    local_events: mpsc::Receiver<WindowsMonitorEvent>,
    events: mpsc::Receiver<InputEvent>,
    injector: Option<Injector>,
    write: ControlWriteHalf,
    stopping: bool,
    monitors: Vec<DisplayMonitor>,
    last_edge: Option<(u16, &'static str)>,
    last_local_pointer_activity: Option<Instant>,
    blocked: bool,
    block_generation: u32,
    display_tick: tokio::time::Interval,
    security_tick: tokio::time::Interval,
    edge_tick: tokio::time::Interval,
}

impl WindowsState {
    fn release_injected(&mut self) {
        if let Some(injector) = self.injector.as_mut() {
            let _ = injector.release_all();
        }
    }

    /// Report the current integrity state. `initial` starts a new connection
    /// at generation 1 and always writes a frame, even when capture is ready;
    /// the daemon must learn the state immediately instead of waiting for the
    /// 250 ms security tick or inferring it from silence.
    async fn update_security(&mut self, initial: bool) -> std::io::Result<()> {
        let reason = security::capture_block_reason();
        if !initial && reason.is_some() == self.blocked {
            return Ok(());
        }
        self.blocked = reason.is_some();
        self.block_generation = if initial {
            1
        } else {
            self.block_generation.wrapping_add(1)
        };
        match reason {
            Some(reason) => {
                self.write
                    .write_json_line(&WireMessage::CaptureBlocked {
                        reason,
                        generation: self.block_generation,
                    })
                    .await?;
            }
            None => {
                self.write
                    .write_json_line(&WireMessage::CaptureReady {
                        generation: self.block_generation,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    async fn forward_input(&mut self, event: InputEvent) -> std::io::Result<()> {
        self.write
            .write_json_line(&WireMessage::Events {
                events: vec![event],
            })
            .await?;
        if event.kind == 0 {
            self.report_cursor_edge().await?;
        }
        Ok(())
    }

    async fn report_cursor_edge(&mut self) -> std::io::Result<()> {
        let Some((x, y)) = display::cursor_position() else {
            return Ok(());
        };
        let edge = display::edge_at(&self.monitors, x, y, 1);
        let key = edge.as_ref().map(|edge| (edge.output, edge.side));
        if key == self.last_edge {
            return Ok(());
        }
        let left_edge = self.last_edge.is_some() && key.is_none();
        self.last_edge = key;
        if left_edge {
            self.write.write_json_line(&WireMessage::EdgeCancel).await?;
            return Ok(());
        }
        let Some(edge) = edge else {
            return Ok(());
        };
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
        self.write
            .write_json_line(&WireMessage::Edge {
                output: edge.output,
                side: edge.side.to_owned(),
                x: edge.x,
                y: edge.y,
                width: edge.width,
                height: edge.height,
            })
            .await?;
        tracing::debug!(
            output = edge.output,
            side = edge.side,
            along,
            "outer edge reached"
        );
        Ok(())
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
            Ok(()) => Reply::ok("grabbed"),
            Err(err) => Reply::error(err.to_string()),
        }
    }

    async fn release(&mut self) -> Reply {
        if let Some(capture) = self.capture.as_mut() {
            if let Err(err) = capture.pause().await {
                return Reply::error(err.to_string());
            }
        }
        match self.injector.as_mut() {
            Some(injector) => match injector.release_all() {
                Ok(()) => Reply::ok("released"),
                Err(err) => Reply::error(err.to_string()),
            },
            None => Reply::ok("released"),
        }
    }

    async fn release_all(&mut self) -> Reply {
        match self.injector.as_mut() {
            Some(injector) => match injector.release_all() {
                Ok(()) => Reply::ok("released"),
                Err(err) => Reply::error(err.to_string()),
            },
            None => Reply::ok("released"),
        }
    }

    async fn monitor_local(&mut self) -> Reply {
        Reply::ok("monitoring local input")
    }

    async fn monitor_stop(&mut self) -> Reply {
        Reply::ok("ok")
    }

    async fn apply(&mut self, batch: &InputBatch) -> Reply {
        if self.blocked {
            self.release_injected();
            return Reply::error("capture blocked by the Windows integrity boundary");
        }
        if self.injector.is_none() {
            match Injector::new() {
                Ok(value) => self.injector = Some(value),
                Err(err) => return Reply::error(err.to_string()),
            }
        }
        match self
            .injector
            .as_mut()
            .map(|injector| injector.apply(&batch.events))
        {
            Some(Ok(())) => Reply::ok("applied"),
            Some(Err(err)) => Reply::error(err.to_string()),
            None => Reply::error("injector unavailable"),
        }
    }

    async fn apply_fast(&mut self, batch: &InputBatch) -> Option<Reply> {
        if self.blocked {
            self.release_injected();
            return None;
        }
        if self.injector.is_none() {
            if let Ok(value) = Injector::new() {
                self.injector = Some(value);
            }
        }
        if let Some(injector) = self.injector.as_mut() {
            if let Err(err) = injector.apply(&batch.events) {
                tracing::warn!(%err, "fast input apply failed");
            }
        }
        None
    }

    async fn shutdown(&mut self) -> Reply {
        let reply = Reply::ok("shutdown");
        let _ = self.write.write_json_line(&reply.clone().into_wire()).await;
        self.stopping = true;
        reply
    }
}

impl Session for WindowsState {
    async fn next_event(&mut self) -> std::io::Result<Step> {
        tokio::select! {
            _ = self.display_tick.tick() => {
                if self
                    .capture
                    .as_ref()
                    .is_some_and(|capture| capture.take_display_change())
                {
                    self.monitors = current_monitors();
                    self.last_edge = None;
                    send_outputs(&mut self.write, &self.monitors).await?;
                }
            }
            _ = self.security_tick.tick() => {
                self.update_security(false).await?;
            }
            _ = self.edge_tick.tick() => {
                // Injected target-side motion never reaches the local monitor,
                // so poll the cursor for the return edge as well.
                self.report_cursor_edge().await?;
            }
            event = self.events.recv() => {
                if let Some(event) = event {
                    self.forward_input(event).await?;
                }
            }
            local = self.local_events.recv() => {
                match local {
                    Some(WindowsMonitorEvent::Key(event)) => {
                        self.write.write_json_line(&WireMessage::LocalActivity { key: true }).await?;
                        self.write.write_json_line(&WireMessage::LocalKey { event }).await?;
                    }
                    Some(WindowsMonitorEvent::Pointer) => {
                        let now = Instant::now();
                        if local_pointer_activity_due(self.last_local_pointer_activity, now) {
                            self.last_local_pointer_activity = Some(now);
                            self.write.write_json_line(&WireMessage::LocalActivity { key: false }).await?;
                        }
                        // Edge detection still runs on every physical sample so
                        // a handoff is never delayed by the activity throttle.
                        self.report_cursor_edge().await?;
                    }
                    None => return Ok(Step::Stop),
                }
            }
        }
        Ok(Step::Continue)
    }

    async fn write_reply(&mut self, reply: Reply) -> std::io::Result<()> {
        self.write.write_json_line(&reply.into_wire()).await
    }

    async fn write_invalid_request(&mut self, err: &serde_json::Error) -> std::io::Result<()> {
        self.write
            .write_json_line(&WireMessage::Reply {
                ok: false,
                message: format!("invalid request: {err}"),
            })
            .await
    }

    fn stopping(&self) -> bool {
        self.stopping
    }

    async fn finish(&mut self) {
        if let Some(mut capture) = self.capture.take() {
            // Stopping joins the hook thread; never block the helper's
            // runtime on it.
            let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
            // Give the local activity forwarder a chance to observe the
            // closed channel before the process or connection teardown.
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if let Some(injector) = self.injector.as_mut() {
            let _ = injector.release_all();
        }
    }
}

impl RequestReader for ControlReadHalf {
    async fn read_request_line<'a>(
        &'a mut self,
        line: &'a mut String,
    ) -> std::io::Result<Option<&'a str>> {
        line.clear();
        let count = self.read_line(line).await?;
        if count == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim()))
    }
}

fn current_monitors() -> Vec<DisplayMonitor> {
    let mut monitors = display::monitors();
    display::sort_monitors(&mut monitors);
    monitors
}

async fn send_outputs(
    write: &mut ControlWriteHalf,
    monitors: &[DisplayMonitor],
) -> std::io::Result<()> {
    write
        .write_json_line(&WireMessage::Outputs {
            outputs: display::output_announces(monitors),
        })
        .await
}

async fn handle_client(connection: ControlConnection) -> std::io::Result<()> {
    let (read, write) = connection.into_split();
    let mut read = LineReader::spawn(read);
    let mut capture = Capture::start()?;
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
        write,
        stopping: false,
        monitors: current_monitors(),
        last_edge: None,
        last_local_pointer_activity: None,
        blocked: false,
        block_generation: 0,
        display_tick,
        security_tick,
        edge_tick,
    };
    send_outputs(&mut state.write, &state.monitors).await?;
    state.update_security(true).await?;
    let result = serve::serve(&mut read, &mut state).await;
    if state.stopping() {
        // A portable daemon asked this helper to terminate. `serve` already
        // ran `finish`, so the hooks and injector are released.
        std::process::exit(0);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        LOCAL_POINTER_ACTIVITY_INTERVAL, local_pointer_activity_due, pipe_matches_session,
    };
    use std::path::Path;
    use std::time::{Duration, Instant};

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
