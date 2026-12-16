#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod i18n;
mod instance;
mod model;
mod platform;
mod settings;
mod tray;
mod ui;

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clap::{Parser, ValueEnum};
use tokio::sync::mpsc;

use crate::model::{Action, Model, View};
use crate::settings::Settings;
use crate::ui::AgentApp;

#[derive(Debug, Parser)]
#[command(name = "limina-agent", version = env!("LIMINA_VERSION_DISPLAY"), about = "Limina tray and pairing UI")]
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
    /// Force native Wayland even when XWayland is available.
    #[arg(long)]
    wayland: bool,
    /// Use the GPU OpenGL context instead of the software fallback.
    #[arg(long)]
    hardware_gl: bool,
    /// Start hidden in the tray. Used by the login autostart entry; a plain
    /// launch opens the window on Windows.
    #[arg(long, alias = "autostart")]
    minimized: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StartView {
    Status,
    Pair,
    Layout,
    Settings,
}

fn default_socket() -> Option<PathBuf> {
    limina_ipc::default_control_socket()
}

fn init_logging() -> PathBuf {
    for path in platform::paths::log_candidates() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_target(false)
                .with_writer(file)
                .init();
            return path;
        }
    }
    // Never write diagnostics to the terminal that launched the tray. A
    // missing writable log directory is not a reason to clobber the user's
    // desktop output; logs simply stay disabled.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .with_writer(std::io::sink)
        .init();
    PathBuf::from("disabled")
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    enable_per_monitor_v2();
    let log = init_logging();
    let args = Args::parse();
    let has_wayland = cfg!(unix) && std::env::var_os("WAYLAND_DISPLAY").is_some();
    // Native Wayland currently cannot hide or unminimize a toplevel through
    // winit. Prefer XWayland for the small agent window when both backends are
    // available; --wayland keeps the native path for debugging.
    // Native Wayland + software GL is the stable path on KDE/KMS. X11 is
    // available explicitly for environments where its GL stack works.
    let use_x11 = cfg!(unix) && args.x11;
    #[cfg(unix)]
    if use_x11 && std::env::var_os("WINIT_UNIX_BACKEND").is_none() {
        // SAFETY: this runs before any GUI thread is started; winit reads the
        // backend override during initialization.
        unsafe {
            std::env::set_var("WINIT_UNIX_BACKEND", "x11");
        }
    }
    let native_wayland = !use_x11 && has_wayland;
    #[cfg(unix)]
    if native_wayland && !args.hardware_gl && std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
        // Some Mesa/KMS combinations create a GL config successfully but
        // paint a black window; the small egui surface does not need the GPU.
        // This must happen before winit/glow initialises.
        // SAFETY: no GUI or rendering thread has started yet.
        unsafe {
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
        }
    }
    tracing::info!(
        version = env!("LIMINA_VERSION_DISPLAY"),
        log = %log.display(),
        session = ?std::env::var_os("XDG_SESSION_TYPE"),
        wayland = ?std::env::var_os("WAYLAND_DISPLAY"),
        display = ?std::env::var_os("DISPLAY"),
        backend = if use_x11 { "x11" } else if native_wayland { "wayland" } else { "native" },
        software_gl = native_wayland && !args.hardware_gl,
        "limina-agent starting"
    );
    let Some(socket) = args.control_socket.or_else(default_socket) else {
        tracing::error!("XDG_RUNTIME_DIR is not set");
        return Ok(());
    };
    let request = if args.minimized && !args.pair && args.view.is_none() {
        instance::Request::Quiet
    } else if args.pair {
        instance::Request::Pair
    } else {
        match args.view {
            Some(StartView::Pair) => instance::Request::Pair,
            Some(StartView::Layout) => instance::Request::Layout,
            Some(StartView::Settings) => instance::Request::Settings,
            Some(StartView::Status) | None => instance::Request::Show,
        }
    };
    let instance = instance::claim(request);
    if matches!(instance, instance::Instance::Secondary) {
        return Ok(());
    }
    #[cfg(windows)]
    if matches!(instance, instance::Instance::Unavailable) {
        tracing::error!(
            "limina-agent could not claim the single-instance mutex; refusing to open a duplicate window"
        );
        return Ok(());
    }
    let mut settings = Settings::load();
    settings.apply_language();
    // Never delete an existing package-created autostart entry on launch. If
    // the platform entry exists but the settings file does not record it yet
    // (for example an MSI Autostart feature), adopt it; if settings request
    // autostart, ensure the entry exists.
    let autostart = settings.autostart || crate::platform::autostart::is_enabled().unwrap_or(false);
    if autostart {
        let _ = settings.set_autostart(true);
    }
    let start_view = match args.view {
        Some(StartView::Status) | None => View::Status,
        Some(StartView::Pair) => View::Pairing,
        Some(StartView::Layout) => View::Layout,
        Some(StartView::Settings) => View::Settings,
    };
    // A plain launch (double-click) opens the window on Windows; the login
    // autostart entry passes --minimized. Linux keeps its tray-first launch.
    let wants_window =
        args.show || args.pair || args.view.is_some() || (cfg!(windows) && !args.minimized);
    let windows_service_installed = {
        #[cfg(windows)]
        {
            crate::platform::limina_service_installed()
        }
        #[cfg(not(windows))]
        {
            false
        }
    };
    let model = Arc::new(Mutex::new(Model {
        visible: wants_window,
        view: start_view,
        windows_service_installed,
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
    #[cfg(windows)]
    runtime.spawn(platform::run_clipboard(socket.clone()));
    let tray_handle = runtime.block_on(tray::spawn(model.clone(), actions.clone()));
    let tray_available = tray_handle.is_some();
    if !tray_available {
        tracing::warn!("system tray unavailable; opening the status window");
    }
    if let Ok(mut model) = model.lock() {
        model.tray_available = tray_available;
        if !tray_available {
            model.visible = true;
        }
    }
    let watch_socket = socket.clone();
    runtime.spawn(model::worker(
        socket,
        model.clone(),
        actions.clone(),
        receiver,
        repaint.clone(),
        tray_handle,
    ));
    // A user-service restart, logout, or plain SIGTERM must release local
    // capture but leave the system daemon and helper running for the next
    // login/session. Only the explicit Quit dialog requests Shutdown.
    runtime.spawn(platform::shutdown::watch(watch_socket));
    if settings.auto_resume {
        let _ = actions.send(Action::AutoResume);
    }
    if args.pair || matches!(start_view, View::Pairing) {
        let _ = actions.send(Action::Pair);
    } else if matches!(start_view, View::Layout) {
        let _ = actions.send(Action::ShowLayout);
    } else if matches!(start_view, View::Settings) {
        let _ = actions.send(Action::ShowSettings);
    }
    if native_wayland {
        // A native Wayland toplevel cannot be hidden or unminimized reliably.
        // The window is created visible below, so the UI model must also be
        // visible; otherwise the mapped window is never painted (black).
        if let Ok(mut model) = model.lock() {
            model.visible = true;
        }
    }
    let initially_visible = model.lock().map(|model| model.visible).unwrap_or(true);
    let native = eframe::NativeOptions {
        // Keep glutin's normal config matching; the software fallback is
        // selected by LIBGL_ALWAYS_SOFTWARE above.
        hardware_acceleration: eframe::HardwareAcceleration::Preferred,
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Limina")
            .with_icon(tray::window_icon())
            .with_inner_size([620.0, 760.0])
            .with_min_inner_size([540.0, 560.0])
            .with_decorations(false)
            .with_visible(initially_visible)
            .with_active(initially_visible),
        ..Default::default()
    };
    let model_for_app = model.clone();
    let actions_for_app = actions.clone();
    let repaint_for_app = repaint.clone();
    let settings_for_app = settings.clone();
    let log_for_app = log.clone();
    let result = eframe::run_native(
        "Limina",
        native,
        Box::new(move |cc| {
            AgentApp::install_style(&cc.egui_ctx);
            // Publish the context before the first update: a hidden start
            // never gets a frame, so tray and second-launch wake requests
            // must be able to reach egui from the worker thread.
            if let Ok(mut slot) = repaint_for_app.lock() {
                *slot = Some(cc.egui_ctx.clone());
            }
            cc.egui_ctx.request_repaint();
            Ok(Box::new(AgentApp::new(
                model_for_app,
                actions_for_app,
                repaint_for_app,
                log_for_app,
                settings_for_app,
                initially_visible,
                native_wayland,
            )))
        }),
    );
    if let Err(err) = &result {
        tracing::error!(%err, "limina-agent exited with an error");
    }
    result
}

/// Opt into Per-Monitor V2 DPI awareness before winit, egui, or the tray
/// touch any window, display, or GDI object.
///
/// The embedded manifest requests the same mode, but manifests are skipped
/// when the host loads the image differently, so the process asks Win32
/// explicitly first. Systems without the context API fall back to plain
/// per-monitor awareness.
#[cfg(windows)]
fn enable_per_monitor_v2() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
        SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    };
    // SAFETY: this runs before any window, display, or GDI object exists, so
    // no window message can observe the awareness change. Both calls only
    // affect this process and report failure through their return value.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            // E_ACCESSDENIED means the process already has a fixed awareness
            // (the manifest or the embedding host); ignoring it is correct.
            let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
        }
    }
}
