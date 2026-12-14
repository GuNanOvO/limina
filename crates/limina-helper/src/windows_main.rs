//! Windows per-session helper.
//! The LocalSystem service owns the mesh and control pipe. This process runs
//! inside the interactive user's session and owns the low-level hooks and
//! `SendInput`. It never runs in Session 0 and never accepts a client from a
//! different session.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use limina_helper::dispatch::{self, HelperBackend, Reply};
use limina_helper::session::authorized_client;
use limina_helper::{Request, WireMessage};
use limina_input::windows::display::{self, DisplayMonitor};
use limina_input::windows::security;
use limina_input::windows::{Capture, Injector, WindowsMonitorEvent};
use limina_ipc::{ControlConnection, ControlWriteHalf, bind_current_user};
use limina_proto::{InputBatch, InputEvent};
use tokio::sync::mpsc;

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
}

pub(crate) fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve(args))?;
    Ok(())
}

async fn serve(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let own_session = limina_ipc::current_session_id();
    if let (Some(expected), Some(own)) = (args.session, own_session) {
        if expected != own {
            return Err(format!("helper session {own} does not match requested {expected}").into());
        }
    }
    if own_session == Some(0) {
        return Err("the interactive helper must not run in Session 0".into());
    }
    let mut listener = bind_current_user(&args.pipe).await?;
    tracing::info!(pipe = %args.pipe.display(), "Windows session helper listening");
    loop {
        let connection = listener.accept().await?;
        if !authorized_client(
            connection.peer_identity(),
            args.require_exe.as_deref(),
            args.require_pid,
            args.require_signature,
        ) {
            tracing::warn!(peer = ?connection.peer_identity(), "helper client rejected");
            continue;
        }
        tokio::spawn(async move {
            if let Err(err) = handle_client(connection).await {
                tracing::debug!(%err, "helper client disconnected");
            }
        });
    }
}

struct WindowsState {
    capture: Capture,
    local_events: mpsc::Receiver<WindowsMonitorEvent>,
    events: mpsc::Receiver<InputEvent>,
    injector: Option<Injector>,
    write: ControlWriteHalf,
    stopping: bool,
    monitors: Vec<DisplayMonitor>,
    last_edge: Option<(u16, &'static str)>,
    blocked: bool,
    block_generation: u32,
}

impl WindowsState {
    async fn update_security(&mut self) -> std::io::Result<()> {
        let reason = security::capture_block_reason();
        match (reason, self.blocked) {
            (Some(reason), false) => {
                self.blocked = true;
                self.block_generation = self.block_generation.wrapping_add(1);
                self.write
                    .write_json_line(&WireMessage::CaptureBlocked {
                        reason,
                        generation: self.block_generation,
                    })
                    .await?;
            }
            (None, true) => {
                self.blocked = false;
                self.block_generation = self.block_generation.wrapping_add(1);
                self.write
                    .write_json_line(&WireMessage::CaptureReady {
                        generation: self.block_generation,
                    })
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn forward_input(&mut self, event: InputEvent) -> std::io::Result<()> {
        self.write
            .write_json_line(&WireMessage::Events {
                events: vec![event],
            })
            .await?;
        if event.kind != 0 {
            return Ok(());
        }
        let Some((x, y)) = display::cursor_position() else {
            return Ok(());
        };
        let edge = display::edge_at(&self.monitors, x, y, 1);
        let key = edge.as_ref().map(|edge| (edge.output, edge.side));
        if key == self.last_edge {
            return Ok(());
        }
        self.last_edge = key;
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
        match self.capture.resume().await {
            Ok(()) => Reply::ok("grabbed"),
            Err(err) => Reply::error(err.to_string()),
        }
    }

    async fn release(&mut self) -> Reply {
        if let Err(err) = self.capture.pause().await {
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
    let (mut read, write) = connection.into_split();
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
    let mut state = WindowsState {
        capture,
        local_events,
        events,
        injector: None,
        write,
        stopping: false,
        monitors: current_monitors(),
        last_edge: None,
        blocked: false,
        block_generation: 0,
    };
    send_outputs(&mut state.write, &state.monitors).await?;
    state.update_security().await?;
    // WM_DISPLAYCHANGE only sets a flag in the hook thread; this poll turns
    // it into a fresh monitor enumeration without blocking the hook callback.
    let mut display_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(500),
        Duration::from_millis(500),
    );
    display_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut security_tick = tokio::time::interval(Duration::from_millis(250));
    security_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut line = String::new();
    loop {
        tokio::select! {
            read_result = read.read_line(&mut line) => {
                let count = read_result?;
                if count == 0 {
                    break;
                }
                let request = match serde_json::from_str::<Request>(line.trim()) {
                    Ok(request) => request,
                    Err(err) => {
                        state.write.write_json_line(&WireMessage::Reply {
                            ok: false,
                            message: format!("invalid request: {err}"),
                        }).await?;
                        line.clear();
                        continue;
                    }
                };
                line.clear();
                if let Some(reply) = dispatch::handle(request, &mut state).await {
                    state.write.write_json_line(&reply.into_wire()).await?;
                }
                if state.stopping {
                    break;
                }
            }
            _ = display_tick.tick() => {
                if state.capture.take_display_change() {
                    state.monitors = current_monitors();
                    state.last_edge = None;
                    send_outputs(&mut state.write, &state.monitors).await?;
                }
            }
            _ = security_tick.tick() => {
                state.update_security().await?;
            }
            event = state.events.recv() => {
                if let Some(event) = event {
                    state.forward_input(event).await?;
                }
            }
            local = state.local_events.recv() => {
                match local {
                    Some(WindowsMonitorEvent::Key(event)) => {
                        state.write.write_json_line(&WireMessage::LocalActivity { key: true }).await?;
                        state.write.write_json_line(&WireMessage::LocalKey { event }).await?;
                    }
                    Some(WindowsMonitorEvent::Pointer) => {
                        state.write.write_json_line(&WireMessage::LocalActivity { key: false }).await?;
                    }
                    None => break,
                }
            }
        }
    }
    state.capture.stop_and_drain().await;
    if let Some(injector) = state.injector.as_mut() {
        let _ = injector.release_all();
    }
    Ok(())
}
