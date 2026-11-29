mod model;
mod tray;
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clap::Parser;
use ksni::TrayMethods;
use tokio::sync::mpsc;

use crate::model::{Action, Model};
use crate::tray::AgentTray;
use crate::ui::AgentApp;

#[derive(Debug, Parser)]
#[command(name = "limina-agent", version, about = "Limina tray and pairing UI")]
struct Args {
    /// Daemon control socket. Defaults to $XDG_RUNTIME_DIR/limina/control.sock.
    #[arg(long)]
    control_socket: Option<PathBuf>,
    /// Open the status window on start.
    #[arg(long)]
    show: bool,
    /// Open the pairing window on start.
    #[arg(long)]
    pair: bool,
}

fn default_socket() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|runtime| runtime.join("limina/control.sock"))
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
    let model = Arc::new(Mutex::new(Model {
        visible: args.show || args.pair,
        ..Model::default()
    }));
    let (actions, receiver) = mpsc::unbounded_channel::<Action>();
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
        receiver,
        repaint.clone(),
        tray_handle,
    ));
    if args.pair {
        let _ = actions.send(Action::Pair);
    }
    let native = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Limina")
            .with_inner_size([460.0, 380.0])
            .with_min_inner_size([360.0, 260.0])
            .with_visible(false),
        ..Default::default()
    };
    let model_for_app = model.clone();
    let actions_for_app = actions.clone();
    let repaint_for_app = repaint.clone();
    eframe::run_native(
        "Limina",
        native,
        Box::new(move |cc| {
            let mut visuals = eframe::egui::Visuals::dark();
            visuals.panel_fill = eframe::egui::Color32::from_rgb(25, 26, 28);
            cc.egui_ctx.set_visuals(visuals);
            Ok(Box::new(AgentApp::new(
                model_for_app,
                actions_for_app,
                repaint_for_app,
            )))
        }),
    )
}
