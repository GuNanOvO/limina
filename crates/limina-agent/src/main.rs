mod instance;
mod model;
mod tray;
mod ui;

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

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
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
            .with_visible(initially_visible),
        ..Default::default()
    };
    let model_for_app = model.clone();
    let actions_for_app = actions.clone();
    let repaint_for_app = repaint.clone();
    eframe::run_native(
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
    )
}
