mod instance;
mod model;
mod tray;
mod ui;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clap::{Parser, ValueEnum};
use ksni::TrayMethods;
use tokio::sync::mpsc;

use crate::model::{Action, Model, View};
use crate::tray::AgentTray;
use crate::ui::AgentApp;

#[derive(Debug, Parser)]
#[command(name = "limina-agent", version, about = "Limina tray and pairing UI")]
struct Args {
    /// Daemon control socket. Defaults to /run/limina/control.sock, then $XDG_RUNTIME_DIR/limina/control.sock.
    #[arg(long)]
    control_socket: Option<PathBuf>,
    /// Open the status window on start.
    #[arg(long)]
    show: bool,
    /// Open the pairing window on start.
    #[arg(long)]
    pair: bool,
    /// Open a specific view on start.
    #[arg(long, value_enum)]
    view: Option<StartView>,
    /// Force the X11/XWayland backend; useful when a Wayland GL surface is black.
    #[arg(long)]
    x11: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StartView {
    Status,
    Pair,
    Layout,
    Setup,
}

fn default_socket() -> Option<PathBuf> {
    limina_ipc::default_control_socket()
}

fn log_path() -> PathBuf {
    if let Some(path) = std::env::var_os("LIMINA_AGENT_LOG") {
        return PathBuf::from(path);
    }
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state).join("limina/agent.log");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".local/state/limina/agent.log");
    }
    std::env::temp_dir().join("limina-agent.log")
}

fn init_logging() -> PathBuf {
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => {
            let _ = writeln!(
                std::io::stderr(),
                "limina-agent: logging to {}",
                path.display()
            );
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_target(false)
                .with_writer(file)
                .init();
        }
        Err(err) => {
            eprintln!(
                "limina-agent: cannot open log {}: {err}; logging to stderr",
                path.display()
            );
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_target(false)
                .init();
        }
    }
    path
}

fn main() -> eframe::Result<()> {
    let log = init_logging();
    let args = Args::parse();
    if args.x11 && std::env::var_os("WINIT_UNIX_BACKEND").is_none() {
        // SAFETY: this runs before any GUI thread is started; winit reads the
        // backend override during initialization.
        unsafe {
            std::env::set_var("WINIT_UNIX_BACKEND", "x11");
        }
    }
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        log = %log.display(),
        session = ?std::env::var_os("XDG_SESSION_TYPE"),
        wayland = ?std::env::var_os("WAYLAND_DISPLAY"),
        display = ?std::env::var_os("DISPLAY"),
        "limina-agent starting"
    );
    let Some(socket) = args.control_socket.or_else(default_socket) else {
        eprintln!("limina-agent: XDG_RUNTIME_DIR is not set");
        return Ok(());
    };
    let instance = instance::claim();
    if matches!(instance, instance::Instance::Secondary) {
        return Ok(());
    }
    let start_view = match args.view {
        Some(StartView::Status) | None => View::Status,
        Some(StartView::Pair) => View::Pairing,
        Some(StartView::Layout) => View::Layout,
        Some(StartView::Setup) => View::Setup,
    };
    let model = Arc::new(Mutex::new(Model {
        visible: args.show || args.pair || args.view.is_some(),
        view: start_view,
        ..Model::default()
    }));
    let (actions, receiver) = mpsc::unbounded_channel::<Action>();
    if let instance::Instance::Primary(listener) = instance {
        instance::serve(listener, actions.clone());
    }
    let repaint = Arc::new(Mutex::new(None));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| eframe::Error::AppCreation(Box::new(err)))?;
    let tray = AgentTray {
        model: model.clone(),
        actions: actions.clone(),
    };
    let tray_handle = runtime.block_on(tray.spawn()).ok();
    let tray_available = tray_handle.is_some();
    if !tray_available {
        eprintln!("limina-agent: system tray unavailable; opening the status window");
    }
    if let Ok(mut model) = model.lock() {
        model.tray_available = tray_available;
        if !tray_available {
            model.visible = true;
        }
    }
    runtime.spawn(model::worker(
        socket,
        model.clone(),
        actions.clone(),
        receiver,
        repaint.clone(),
        tray_handle,
    ));
    if args.pair || matches!(start_view, View::Pairing) {
        let _ = actions.send(Action::Pair);
    } else if matches!(start_view, View::Layout) {
        let _ = actions.send(Action::ShowLayout);
    } else if matches!(start_view, View::Setup) {
        let _ = actions.send(Action::ShowSetup);
    }
    let initially_visible = model.lock().map(|model| model.visible).unwrap_or(true);
    let native = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Limina")
            .with_inner_size([520.0, 600.0])
            .with_min_inner_size([420.0, 420.0])
            .with_visible(initially_visible)
            .with_active(initially_visible),
        ..Default::default()
    };
    let model_for_app = model.clone();
    let actions_for_app = actions.clone();
    let repaint_for_app = repaint.clone();
    let result = eframe::run_native(
        "Limina",
        native,
        Box::new(move |cc| {
            AgentApp::install_style(&cc.egui_ctx);
            Ok(Box::new(AgentApp::new(
                model_for_app,
                actions_for_app,
                repaint_for_app,
                initially_visible,
            )))
        }),
    );
    if let Err(err) = &result {
        tracing::error!(%err, "limina-agent exited with an error");
        eprintln!("limina-agent: {err}");
    }
    result
}
