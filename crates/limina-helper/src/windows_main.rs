//! Windows per-session helper.
//! The LocalSystem service owns the mesh and control pipe. This process runs
//! inside the interactive user's session and owns the low-level hooks and
//! `SendInput`. It never runs in Session 0 and never accepts a client from a
//! different session.

use std::path::PathBuf;

use clap::Parser;
use limina_helper::session::authorized_client;
use limina_helper::{Request, WireMessage};
use limina_input::windows::{Capture, Injector, WindowsMonitorEvent};
use limina_ipc::{ControlConnection, bind_current_user};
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

async fn handle_client(connection: ControlConnection) -> std::io::Result<()> {
    let (mut read, mut write) = connection.into_split();
    let mut capture = Capture::start()?;
    capture.pause().await?;
    let mut local_events = capture
        .take_local_activity()
        .ok_or_else(|| std::io::Error::other("local monitor unavailable"))?;
    let mut capture_events = capture
        .take_events()
        .ok_or_else(|| std::io::Error::other("capture stream unavailable"))?;
    let mut injector: Option<Injector> = None;
    let (event_tx, mut event_rx) = mpsc::channel(1024);
    tokio::spawn(async move {
        while let Some(event) = capture_events.recv().await {
            if event_tx.send(event).await.is_err() {
                break;
            }
        }
    });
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
                        write.write_json_line(&WireMessage::Reply {
                            ok: false,
                            message: format!("invalid request: {err}"),
                        }).await?;
                        line.clear();
                        continue;
                    }
                };
                line.clear();
                let (ok, message) = match request {
                    Request::Ping => (true, "pong".to_owned()),
                    Request::Version => (true, limina_helper::wire_version()),
                    Request::Warmup | Request::Prepare | Request::MonitorStop => (true, "ok".to_owned()),
                    Request::MonitorLocal => (true, "monitoring local input".to_owned()),
                    Request::Grab => match capture.resume().await {
                        Ok(()) => (true, "grabbed".to_owned()),
                        Err(err) => (false, err.to_string()),
                    },
                    Request::Release => {
                        if let Err(err) = capture.pause().await {
                            (false, err.to_string())
                        } else if let Some(injector) = injector.as_mut() {
                            match injector.release_all() {
                                Ok(()) => (true, "released".to_owned()),
                                Err(err) => (false, err.to_string()),
                            }
                        } else {
                            (true, "released".to_owned())
                        }
                    }
                    Request::ReleaseAll => {
                        if let Some(injector) = injector.as_mut() {
                            match injector.release_all() {
                                Ok(()) => (true, "released".to_owned()),
                                Err(err) => (false, err.to_string()),
                            }
                        } else { (true, "released".to_owned()) }
                    }
                    Request::ApplyFast { batch } => {
                        if injector.is_none() {
                            if let Ok(value) = Injector::new() { injector = Some(value); }
                        }
                        if let Some(injector) = injector.as_mut() {
                            if let Err(err) = injector.apply(&batch.events) {
                                tracing::warn!(%err, "fast input apply failed");
                            }
                        }
                        line.clear();
                        continue;
                    }
                    Request::Apply { batch } => {
                        if injector.is_none() {
                            match Injector::new() {
                                Ok(value) => injector = Some(value),
                                Err(err) => {
                                    write.write_json_line(&WireMessage::Reply { ok: false, message: err.to_string() }).await?;
                                    continue;
                                }
                            }
                        }
                        match injector.as_mut().map(|injector| injector.apply(&batch.events)) {
                            Some(Ok(())) => (true, "applied".to_owned()),
                            Some(Err(err)) => (false, err.to_string()),
                            None => (false, "injector unavailable".to_owned()),
                        }
                    }
                    Request::Shutdown => {
                        let _ = write.write_json_line(&WireMessage::Reply { ok: true, message: "shutdown".to_owned() }).await;
                        break;
                    }
                };
                write.write_json_line(&WireMessage::Reply { ok, message }).await?;
            }
            event = event_rx.recv() => {
                if let Some(event) = event {
                    write.write_json_line(&WireMessage::Events { events: vec![event] }).await?;
                }
            }
            local = local_events.recv() => {
                match local {
                    Some(WindowsMonitorEvent::Key(event)) => {
                        write.write_json_line(&WireMessage::LocalActivity { key: true }).await?;
                        write.write_json_line(&WireMessage::LocalKey { event }).await?;
                    }
                    Some(WindowsMonitorEvent::Pointer) => {
                        write.write_json_line(&WireMessage::LocalActivity { key: false }).await?;
                    }
                    None => break,
                }
            }
        }
    }
    capture.stop_and_drain().await;
    if let Some(injector) = injector.as_mut() {
        let _ = injector.release_all();
    }
    Ok(())
}
