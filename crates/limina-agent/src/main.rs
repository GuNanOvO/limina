#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod i18n;
mod instance;
mod model;
mod platform;
mod settings;
mod tray;
mod ui;
mod update;

use std::fs::{self, OpenOptions};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use egui_winit::winit::{
    application::ApplicationHandler,
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};
use glow::HasContext as _;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextApi, ContextAttributesBuilder};
use glutin::display::GetGlDisplay as _;
use glutin::prelude::*;
use glutin::surface::{SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle};
use tokio::sync::mpsc;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, View};
use crate::settings::Settings;
use crate::ui::AgentApp;
use crate::ui::views::calibration_overlay::{self, CalibrationOutputOverlay, OverlayFingerprint};
use crate::ui::views::clipboard_card::{
    CARD_WIDTH, CARD_WIDTH_U32, CardContent, CardEvent, ClipboardCardTracker, card_height_u32,
    clipboard_card_ui,
};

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
    /// Run the headless per-session clipboard worker instead of the tray UI.
    #[arg(long)]
    clipboard_worker: bool,
    /// Named pipe delivering a graceful shutdown event to the clipboard worker.
    #[arg(long)]
    shutdown_pipe: Option<PathBuf>,
    /// Force the X11/XWayland backend; useful when a Wayland GL surface is black.
    #[arg(long)]
    x11: bool,
    /// Use software OpenGL rendering on Linux (Wayland/X11); also honors LIBGL_ALWAYS_SOFTWARE=1.
    #[arg(long)]
    software_gl: bool,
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

const WINDOW_SIZE_SAVE_DELAY: Duration = Duration::from_millis(250);

#[derive(Debug)]
enum ShellEvent {
    Repaint(Instant),
    AccessKit(egui_winit::accesskit_winit::Event),
    #[cfg(target_os = "linux")]
    ClipboardCardEvent(CardEvent),
    #[cfg(target_os = "linux")]
    ClipboardCardAvailable(bool),
}

impl From<egui_winit::accesskit_winit::Event> for ShellEvent {
    fn from(event: egui_winit::accesskit_winit::Event) -> Self {
        Self::AccessKit(event)
    }
}

struct GlState {
    config: glutin::config::Config,
    context: glutin::context::PossiblyCurrentContext,
    surface: glutin::surface::Surface<WindowSurface>,
    painter: egui_glow::Painter,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorRect {
    logical_x: f64,
    logical_y: f64,
    logical_width: f64,
    logical_height: f64,
    physical_x: i32,
    physical_y: i32,
    physical_width: u32,
    physical_height: u32,
}

impl MonitorRect {
    fn from_monitors(monitors: &[winit::monitor::MonitorHandle]) -> Vec<Self> {
        let physical: Vec<limina_proto::monitor::PhysicalMonitor> = monitors
            .iter()
            .map(|monitor| {
                let scale = (monitor.scale_factor() * 1000.0)
                    .round()
                    .clamp(1.0, f64::from(u16::MAX)) as u16;
                let position = monitor.position();
                let size = monitor.size();
                limina_proto::monitor::PhysicalMonitor {
                    x: position.x,
                    y: position.y,
                    width: i32::try_from(size.width).unwrap_or(i32::MAX),
                    height: i32::try_from(size.height).unwrap_or(i32::MAX),
                    scale_milli: scale,
                }
            })
            .collect();
        limina_proto::monitor::logical_monitors(&physical)
            .into_iter()
            .zip(monitors)
            .map(|(logical, monitor)| Self {
                logical_x: f64::from(logical.x),
                logical_y: f64::from(logical.y),
                logical_width: f64::from(logical.width),
                logical_height: f64::from(logical.height),
                physical_x: monitor.position().x,
                physical_y: monitor.position().y,
                physical_width: monitor.size().width,
                physical_height: monitor.size().height,
            })
            .collect()
    }
}

fn monitor_for_output(
    output: &limina_proto::OutputAnnounce,
    monitors: &[MonitorRect],
) -> Option<MonitorRect> {
    let x = f64::from(output.x);
    let y = f64::from(output.y);
    let width = f64::from(output.width.max(1));
    let height = f64::from(output.height.max(1));
    monitors.iter().copied().find(|monitor| {
        (monitor.logical_x - x).abs() < 1.0
            && (monitor.logical_y - y).abs() < 1.0
            && (monitor.logical_width - width).abs() < 1.0
            && (monitor.logical_height - height).abs() < 1.0
    })
}

fn should_render_overlay(
    previous: Option<&OverlayFingerprint>,
    current: &OverlayFingerprint,
) -> bool {
    previous != Some(current)
}

/// One transparent fullscreen calibration window for one physical output.
/// Windows and X11 position these independently; Wayland keeps the
/// single-window fallback in `AgentApp` instead and never creates these.
struct OverlayWindow {
    output_id: u16,
    spec: CalibrationOutputOverlay,
    window: Arc<Window>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    surface: glutin::surface::Surface<WindowSurface>,
    painter: egui_glow::Painter,
    shown: bool,
    focus_on_show: bool,
    close_requested: bool,
    dirty: bool,
    last_fingerprint: Option<OverlayFingerprint>,
}

impl OverlayWindow {
    fn update_spec(&mut self, spec: &CalibrationOutputOverlay, monitors: &[MonitorRect]) {
        if self.spec != *spec {
            self.dirty = true;
            self.last_fingerprint = None;
        }
        if self.spec.output != spec.output {
            if let Some(monitor) = monitor_for_output(&spec.output, monitors) {
                self.window
                    .set_outer_position(winit::dpi::PhysicalPosition::new(
                        monitor.physical_x,
                        monitor.physical_y,
                    ));
                let size = self.window.inner_size();
                if size.width != monitor.physical_width || size.height != monitor.physical_height {
                    let _ = self
                        .window
                        .request_inner_size(winit::dpi::PhysicalSize::new(
                            monitor.physical_width,
                            monitor.physical_height,
                        ));
                }
            } else {
                self.window
                    .set_outer_position(winit::dpi::LogicalPosition::new(
                        f64::from(spec.output.x),
                        f64::from(spec.output.y),
                    ));
                let scale = self.window.scale_factor() as f32;
                let size = self
                    .window
                    .inner_size()
                    .to_logical::<f32>(f64::from(scale.max(0.01)));
                let width = f32::from(spec.output.width).max(1.0);
                let height = f32::from(spec.output.height).max(1.0);
                if (size.width - width).abs() > 0.5 || (size.height - height).abs() > 0.5 {
                    let _ = self.window.request_inner_size(winit::dpi::LogicalSize::new(
                        f64::from(width),
                        f64::from(height),
                    ));
                }
            }
        }
        self.spec = spec.clone();
    }

    /// Draw one frame. Returns true when the shared session ended and every
    /// overlay must be removed.
    fn render(
        &mut self,
        gl: &GlState,
        model: &mut Model,
        actions: &mpsc::UnboundedSender<Action>,
        theme: crate::settings::ThemePreference,
        system_dark: bool,
    ) -> Result<bool, String> {
        let raw_input = self.egui_state.take_egui_input(&self.window);
        let close_requested = self.close_requested;
        let spec = self.spec.clone();
        let terminal = std::cell::Cell::new(false);
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            terminal.set(calibration_overlay::calibration_output_ui(
                ctx,
                model,
                actions,
                &spec,
                close_requested,
            ));
        });
        self.close_requested = false;
        self.egui_state
            .handle_platform_output(&self.window, full_output.platform_output);
        if terminal.get() {
            self.dirty = false;
            self.last_fingerprint = None;
            return Ok(true);
        }
        let Some(frame) = calibration_overlay::overlay_frame_state(&self.egui_ctx) else {
            return Err("calibration overlay frame state missing".to_owned());
        };
        let fingerprint = OverlayFingerprint {
            frame,
            theme,
            system_dark,
        };
        if !should_render_overlay(self.last_fingerprint.as_ref(), &fingerprint) {
            self.dirty = false;
            return Ok(false);
        }
        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let size: [u32; 2] = self.window.inner_size().into();
        if size[0] == 0 || size[1] == 0 {
            self.last_fingerprint = None;
            return Ok(false);
        }
        gl.context
            .make_current(&self.surface)
            .map_err(|err| format!("calibration overlay context: {err}"))?;
        self.painter.clear(size, [0.0, 0.0, 0.0, 0.0]);
        self.painter.paint_and_update_textures(
            size,
            full_output.pixels_per_point,
            &primitives,
            &full_output.textures_delta,
        );
        self.surface
            .swap_buffers(&gl.context)
            .map_err(|err| format!("calibration overlay swap: {err}"))?;
        self.last_fingerprint = Some(fingerprint);
        self.dirty = false;
        if !self.shown {
            self.shown = true;
            self.window.set_visible(true);
            if self.focus_on_show {
                self.window.focus_window();
            }
        }
        Ok(false)
    }
}

/// Dedicated tier-1 shortcut editor window. It shares the GL display with the
/// main shell but owns its own winit window, egui context, and painter so the
/// 960×480 physical keyboard can be shown independently.
struct ShortcutWindow {
    window: Arc<Window>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    viewport_info: egui::ViewportInfo,
    surface: glutin::surface::Surface<WindowSurface>,
    painter: egui_glow::Painter,
    shown: bool,
    close_requested: bool,
    focused: bool,
    cursor_pos: Option<PhysicalPosition<f64>>,
    resize_edge: Option<platform::ResizeEdge>,
}

impl ShortcutWindow {
    fn render(
        &mut self,
        gl: &GlState,
        model: &mut Model,
        actions: &mpsc::UnboundedSender<Action>,
        modifier_mask: u8,
        focused: bool,
    ) -> Result<Duration, String> {
        let maximized = self.window.is_maximized();
        egui_winit::update_viewport_info(
            &mut self.viewport_info,
            &self.egui_ctx,
            &self.window,
            false,
        );
        let mut raw_input = self.egui_state.take_egui_input(&self.window);
        raw_input
            .viewports
            .insert(egui::ViewportId::ROOT, self.viewport_info.clone());
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            crate::ui::views::settings::shortcuts::shortcut_child_editor(
                ctx,
                model,
                actions,
                modifier_mask,
                focused,
                maximized,
            );
        });
        let repaint_delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|output| output.repaint_delay)
            .unwrap_or(Duration::MAX);
        self.viewport_info.events.clear();
        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;
        let root_commands = viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|output| output.commands.clone())
            .unwrap_or_default();
        self.egui_state
            .handle_platform_output(&self.window, platform_output);
        let mut actions_requested = ahash::HashSet::default();
        egui_winit::process_viewport_commands(
            &self.egui_ctx,
            &mut self.viewport_info,
            root_commands,
            &self.window,
            &mut actions_requested,
        );
        let primitives = self.egui_ctx.tessellate(shapes, pixels_per_point);
        let size: [u32; 2] = self.window.inner_size().into();
        if size[0] == 0 || size[1] == 0 {
            return Ok(repaint_delay);
        }
        gl.context
            .make_current(&self.surface)
            .map_err(|err| format!("shortcut window context: {err}"))?;
        self.painter.clear(size, crate::ui::canvas_clear_color());
        self.painter.paint_and_update_textures(
            size,
            pixels_per_point,
            &primitives,
            &textures_delta,
        );
        self.surface
            .swap_buffers(&gl.context)
            .map_err(|err| format!("shortcut window swap: {err}"))?;
        if !self.shown {
            self.shown = true;
            self.window.set_visible(true);
            self.window.focus_window();
        }
        Ok(repaint_delay)
    }
}

struct ClipboardCardWindow {
    window: Arc<Window>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    surface: glutin::surface::Surface<WindowSurface>,
    painter: egui_glow::Painter,
    shown: bool,
}

impl ClipboardCardWindow {
    fn render(
        &mut self,
        gl: &GlState,
        content: &CardContent,
        theme: crate::settings::ThemePreference,
        system_dark: bool,
    ) -> Result<Option<CardEvent>, String> {
        crate::ui::apply_theme_for_context(&self.egui_ctx, theme, system_dark);
        let raw_input = self.egui_state.take_egui_input(&self.window);
        let content = content.clone();
        let mut event = None;
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            event = clipboard_card_ui(ctx, &content);
        });
        self.egui_state
            .handle_platform_output(&self.window, full_output.platform_output);
        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let size: [u32; 2] = self.window.inner_size().into();
        if size[0] == 0 || size[1] == 0 {
            return Ok(event);
        }
        gl.context
            .make_current(&self.surface)
            .map_err(|err| format!("clipboard card context: {err}"))?;
        self.painter.clear(size, [0.0, 0.0, 0.0, 0.0]);
        self.painter.paint_and_update_textures(
            size,
            full_output.pixels_per_point,
            &primitives,
            &full_output.textures_delta,
        );
        self.surface
            .swap_buffers(&gl.context)
            .map_err(|err| format!("clipboard card swap: {err}"))?;
        if !self.shown {
            self.shown = true;
            self.window.set_visible(true);
        }
        Ok(event)
    }
}

fn shortcut_window_dimensions(monitor_width: f64, monitor_height: f64) -> Option<(f32, f32)> {
    if monitor_width < 900.0 || monitor_height < 540.0 {
        return None;
    }
    Some((
        960.0_f64.min(monitor_width) as f32,
        620.0_f64.min(monitor_height) as f32,
    ))
}

struct WinitApp {
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    app: AgentApp,
    model: Arc<Mutex<Model>>,
    actions: mpsc::UnboundedSender<Action>,
    settings: Settings,
    initially_visible: bool,
    native_wayland: bool,
    window: Option<Arc<Window>>,
    gl: Option<GlState>,
    overlays: Vec<OverlayWindow>,
    overlay_frame_pending: bool,
    shortcut_window: Option<ShortcutWindow>,
    shortcut_window_failed: bool,
    clipboard_card: Option<ClipboardCardWindow>,
    clipboard_card_tracker: ClipboardCardTracker,
    clipboard_card_content: Option<CardContent>,
    clipboard_card_retry_at: Option<Instant>,
    clipboard_card_marker: platform::ClipboardCardMarker,
    #[cfg(target_os = "linux")]
    wayland_card: Option<platform::WaylandCard>,
    viewport_info: egui::ViewportInfo,
    proxy: EventLoopProxy<ShellEvent>,
    modifiers: u8,
    cursor_pos: Option<PhysicalPosition<f64>>,
    resize_edge: Option<platform::ResizeEdge>,
    shortcuts: platform::ShortcutsInhibitor,
    capture_active: bool,
    scroll_normalizer: ScrollNormalizer,
    pending_repaint: Option<Instant>,
    pending_size_save: Option<Instant>,
    pending_show: bool,
    focused: bool,
    system_dark: bool,
    #[cfg(windows)]
    overlay_transparent: bool,
}

#[cfg(any(windows, test))]
fn hidden_window_should_show(model_visible: bool, window_visible: Option<bool>) -> bool {
    model_visible && window_visible == Some(false)
}

fn main_window_should_redraw(
    window_visible: Option<bool>,
    model_visible: bool,
    pending_show: bool,
) -> bool {
    window_visible != Some(false) || model_visible || pending_show
}

fn clipboard_card_retry_due(retry_at: Option<Instant>, now: Instant) -> bool {
    retry_at.is_some_and(|deadline| now >= deadline)
}

fn clipboard_card_position(
    area_origin: (i32, i32),
    area_size: (i32, i32),
    scale: f64,
    card_height: u32,
) -> (i32, i32) {
    let card_width = (f64::from(CARD_WIDTH_U32) * scale).round() as i32;
    let card_height = (f64::from(card_height) * scale).round() as i32;
    let margin = (16.0 * scale).round() as i32;
    (
        area_origin.0 + area_size.0 - card_width - margin,
        area_origin.1 + area_size.1 - card_height - margin,
    )
}

#[derive(Clone, Copy)]
struct ClipboardCardArea {
    origin: (i32, i32),
    size: (i32, i32),
    scale: f64,
}

#[cfg(windows)]
fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW};

    let mut rect = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes one RECT through pvparam and retains no
    // pointer after returning.
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut rect as *mut RECT).cast(), 0) };
    if ok != 0 {
        Some((rect.left, rect.top, rect.right, rect.bottom))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BackendSelection {
    use_x11: bool,
    native_wayland: bool,
}

fn select_backend(unix: bool, x11: bool, has_wayland: bool) -> BackendSelection {
    let use_x11 = unix && x11;
    let native_wayland = unix && !use_x11 && has_wayland;
    BackendSelection {
        use_x11,
        native_wayland,
    }
}

const LINE_SCROLL_SPEED: f32 = 40.0;
const TARGET_WHEEL_PIXELS: f32 = 110.0;
const WINDOWS_DEFAULT_WHEEL_LINES: u32 = 3;
const WINDOWS_MAX_WHEEL_LINES: u32 = 20;
const WAYLAND_STANDARD_STEP_MIN: f32 = 10.0;
const WAYLAND_STANDARD_STEP_MAX: f32 = 40.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollPlatform {
    Windows,
    Wayland,
    Other,
}

fn effective_wheel_lines(lines: u32) -> u32 {
    if (1..=WINDOWS_MAX_WHEEL_LINES).contains(&lines) {
        lines
    } else {
        WINDOWS_DEFAULT_WHEEL_LINES
    }
}

#[derive(Debug, Default)]
struct ScrollNormalizer {
    wayland_pixel_gesture: bool,
    last_wayland_pixel: Option<Instant>,
}

impl ScrollNormalizer {
    /// Normalize wheel deltas before egui_winit converts them to UI points.
    ///
    /// A normal mouse-wheel notch should move roughly 100-120 logical pixels:
    /// - Windows reports one notch as `LineDelta(1.0)`; multiplying by the
    ///   system `SPI_GETWHEELSCROLLLINES` (default 3) yields ~120 px with egui's
    ///   40 px/line speed.
    /// - X11/Wayland `LineDelta(1.0)` is scaled to ~110 px.
    /// - Wayland mouse wheels normally arrive as `LineDelta` (winit prefers the
    ///   discrete value); `PixelDelta` is also emitted by touchpads. A single
    ///   isolated single-axis pixel step is normalized to a fixed 110 px notch,
    ///   while started/continuous touchpad gestures and rapid pixel streams
    ///   pass through untouched.
    fn normalize(
        &mut self,
        delta: MouseScrollDelta,
        platform: ScrollPlatform,
        pixels_per_point: f32,
        wheel_lines: u32,
        phase: TouchPhase,
        now: Instant,
    ) -> MouseScrollDelta {
        let ppp = pixels_per_point.max(0.01);
        match delta {
            MouseScrollDelta::LineDelta(x, y) => {
                self.wayland_pixel_gesture = false;
                self.last_wayland_pixel = None;
                match platform {
                    ScrollPlatform::Windows => {
                        let factor = effective_wheel_lines(wheel_lines) as f32;
                        MouseScrollDelta::LineDelta(x * factor, y * factor)
                    }
                    ScrollPlatform::Wayland | ScrollPlatform::Other => {
                        let factor = TARGET_WHEEL_PIXELS / LINE_SCROLL_SPEED;
                        MouseScrollDelta::LineDelta(x * factor, y * factor)
                    }
                }
            }
            MouseScrollDelta::PixelDelta(position) => {
                if platform != ScrollPlatform::Wayland {
                    return MouseScrollDelta::PixelDelta(position);
                }
                let logical_x = position.x as f32 / ppp;
                let logical_y = position.y as f32 / ppp;
                let magnitude = logical_x.abs().max(logical_y.abs());
                let minor = logical_x.abs().min(logical_y.abs());
                let is_standard_step = (WAYLAND_STANDARD_STEP_MIN..=WAYLAND_STANDARD_STEP_MAX)
                    .contains(&magnitude)
                    && minor <= magnitude * 0.35;
                match phase {
                    TouchPhase::Started => {
                        // A started Wayland pointer axis gesture is a touchpad
                        // or high-resolution device stream, never a notch.
                        self.wayland_pixel_gesture = true;
                        self.last_wayland_pixel = Some(now);
                        return MouseScrollDelta::PixelDelta(position);
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        self.wayland_pixel_gesture = false;
                        self.last_wayland_pixel = Some(now);
                        return MouseScrollDelta::PixelDelta(position);
                    }
                    TouchPhase::Moved => {}
                }
                let rapid = self.last_wayland_pixel.is_some_and(|last| {
                    now.saturating_duration_since(last) < Duration::from_millis(35)
                });
                self.last_wayland_pixel = Some(now);
                if self.wayland_pixel_gesture || rapid {
                    self.wayland_pixel_gesture = true;
                    return MouseScrollDelta::PixelDelta(position);
                }
                if is_standard_step {
                    let lines = TARGET_WHEEL_PIXELS / LINE_SCROLL_SPEED;
                    let x = if logical_x > 0.0 {
                        lines
                    } else if logical_x < 0.0 {
                        -lines
                    } else {
                        0.0
                    };
                    let y = if logical_y > 0.0 {
                        lines
                    } else if logical_y < 0.0 {
                        -lines
                    } else {
                        0.0
                    };
                    return MouseScrollDelta::LineDelta(x, y);
                }
                MouseScrollDelta::PixelDelta(position)
            }
        }
    }
}

#[cfg(test)]
fn scroll_delta_logical_points(delta: MouseScrollDelta, pixels_per_point: f32) -> (f32, f32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (x * LINE_SCROLL_SPEED, y * LINE_SCROLL_SPEED),
        MouseScrollDelta::PixelDelta(position) => (
            position.x as f32 / pixels_per_point.max(0.01),
            position.y as f32 / pixels_per_point.max(0.01),
        ),
    }
}

#[cfg(windows)]
fn system_wheel_scroll_lines() -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETWHEELSCROLLLINES, SystemParametersInfoW,
    };
    let mut lines: u32 = 0;
    // SAFETY: SPI_GETWHEELSCROLLLINES writes one u32 through pvparam and does
    // not retain the pointer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            (&mut lines as *mut u32).cast(),
            0,
        )
    };
    if ok != 0 {
        effective_wheel_lines(lines)
    } else {
        WINDOWS_DEFAULT_WHEEL_LINES
    }
}

#[cfg(not(windows))]
fn system_wheel_scroll_lines() -> u32 {
    WINDOWS_DEFAULT_WHEEL_LINES
}

impl WinitApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        egui_ctx: egui::Context,
        proxy: EventLoopProxy<ShellEvent>,
        model: Arc<Mutex<Model>>,
        actions: mpsc::UnboundedSender<Action>,
        log_path: PathBuf,
        settings: Settings,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        let app = AgentApp::new(
            model.clone(),
            actions.clone(),
            log_path,
            initially_visible,
            native_wayland,
        );
        Self {
            egui_ctx,
            egui_state: None,
            app,
            model,
            actions,
            settings,
            initially_visible,
            native_wayland,
            window: None,
            gl: None,
            overlays: Vec::new(),
            overlay_frame_pending: false,
            shortcut_window: None,
            shortcut_window_failed: false,
            clipboard_card: None,
            clipboard_card_tracker: ClipboardCardTracker::default(),
            clipboard_card_content: None,
            clipboard_card_retry_at: None,
            clipboard_card_marker: platform::ClipboardCardMarker::new(),
            #[cfg(target_os = "linux")]
            wayland_card: None,
            viewport_info: egui::ViewportInfo::default(),
            proxy,
            modifiers: 0,
            cursor_pos: None,
            resize_edge: None,
            shortcuts: platform::ShortcutsInhibitor::new(),
            capture_active: false,
            scroll_normalizer: ScrollNormalizer::default(),
            pending_repaint: None,
            pending_size_save: None,
            pending_show: initially_visible,
            focused: false,
            system_dark: false,
            #[cfg(windows)]
            overlay_transparent: false,
        }
    }

    fn schedule_repaint(&mut self, when: Instant) {
        self.pending_repaint = Some(match self.pending_repaint {
            Some(current) => current.min(when),
            None => when,
        });
    }

    fn request_repaint(&mut self) {
        for overlay in &mut self.overlays {
            overlay.dirty = true;
        }
        self.schedule_repaint(Instant::now());
    }

    fn calibration_active(&self) -> bool {
        self.model
            .lock()
            .map(|model| model.calibration_active())
            .unwrap_or(false)
    }

    fn clipboard_card_area(&self, event_loop: &ActiveEventLoop) -> Option<ClipboardCardArea> {
        let monitor = event_loop
            .primary_monitor()
            .or_else(|| self.window.as_ref().and_then(|main| main.current_monitor()))?;
        let scale = monitor.scale_factor().max(0.01);
        let position = monitor.position();
        let size = monitor.size();
        let monitor_origin = (position.x, position.y);
        let monitor_size = (
            i32::try_from(size.width).unwrap_or(i32::MAX),
            i32::try_from(size.height).unwrap_or(i32::MAX),
        );
        #[cfg(windows)]
        let bounds = primary_work_area().map_or(
            (monitor_origin, monitor_size),
            |(left, top, right, bottom)| {
                (
                    (left, top),
                    (right.saturating_sub(left), bottom.saturating_sub(top)),
                )
            },
        );
        #[cfg(not(windows))]
        let bounds = (monitor_origin, monitor_size);
        Some(ClipboardCardArea {
            origin: bounds.0,
            size: bounds.1,
            scale,
        })
    }

    fn hide_main_window(&mut self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        if window.is_visible() == Some(true) {
            window.set_visible(false);
            self.capture_active = false;
            self.shortcuts.release();
            self.teardown_shortcut_window();
        }
    }

    fn reveal_main_window(&mut self) {
        let visible = self
            .model
            .lock()
            .map(|model| model.visible)
            .unwrap_or(false);
        if let Some(window) = self.window.as_ref() {
            if visible && window.is_visible() == Some(false) {
                window.set_visible(true);
                window.set_minimized(false);
            }
            window.request_redraw();
        }
        self.request_repaint();
    }

    fn teardown_overlays(&mut self) {
        if self.overlays.is_empty() {
            return;
        }
        // The shared GL context may currently be bound to an overlay surface.
        if let Some(gl) = self.gl.as_ref() {
            let _ = gl.context.make_current(&gl.surface);
        }
        for mut overlay in self.overlays.drain(..) {
            overlay.painter.destroy();
            overlay.window.set_visible(false);
        }
    }

    fn teardown_clipboard_card(&mut self) {
        let Some(mut card) = self.clipboard_card.take() else {
            return;
        };
        if let Some(gl) = self.gl.as_ref() {
            let _ = gl.context.make_current(&card.surface);
        }
        card.painter.destroy();
        card.window.set_visible(false);
        if let Some(gl) = self.gl.as_ref() {
            let _ = gl.context.make_current(&gl.surface);
        }
    }

    fn create_clipboard_card(
        &self,
        event_loop: &ActiveEventLoop,
        content: &CardContent,
    ) -> Result<ClipboardCardWindow, String> {
        let gl = self.gl.as_ref().ok_or("OpenGL state is not initialized")?;
        let card_height = card_height_u32(content);
        let builder = egui::ViewportBuilder::default()
            .with_title("Limina")
            .with_inner_size([CARD_WIDTH, card_height as f32])
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(true)
            .with_visible(false)
            .with_active(false)
            .with_taskbar(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop);
        let egui_ctx = egui::Context::default();
        AgentApp::install_style(&egui_ctx);
        crate::ui::apply_theme_for_context(&egui_ctx, self.settings.theme, self.system_dark);
        let attributes = egui_winit::create_winit_window_attributes(&egui_ctx, builder.clone());
        #[cfg(all(unix, not(target_os = "macos")))]
        let attributes = if !self.native_wayland {
            use winit::platform::x11::{WindowAttributesExtX11 as _, WindowType};
            attributes
                .with_override_redirect(true)
                .with_x11_window_type(vec![WindowType::Notification])
        } else {
            attributes
        };
        let window = event_loop
            .create_window(attributes)
            .map_err(|err| format!("clipboard card window: {err}"))?;
        let window = Arc::new(window);
        egui_winit::apply_viewport_builder_to_window(&egui_ctx, &window, &builder);
        if let Some(area) = self.clipboard_card_area(event_loop) {
            let (x, y) = clipboard_card_position(area.origin, area.size, area.scale, card_height);
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
        #[cfg(windows)]
        {
            platform::set_dwm_transparent(&window, true);
            platform::set_no_activate(&window);
        }
        let raw_window_handle = window
            .window_handle()
            .map_err(|err| format!("clipboard card raw handle: {err}"))?
            .as_raw();
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        let surface_attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle,
            width,
            height,
        );
        // SAFETY: raw_window_handle belongs to the live card window and the
        // surface is created on the same GUI thread as that window.
        let surface = unsafe {
            gl.config
                .display()
                .create_window_surface(&gl.config, &surface_attributes)
        }
        .map_err(|err| format!("clipboard card surface: {err}"))?;
        if let Err(err) = surface.set_swap_interval(&gl.context, SwapInterval::DontWait) {
            tracing::debug!(%err, "could not set clipboard card swap interval");
        }
        gl.context
            .make_current(&surface)
            .map_err(|err| format!("clipboard card make-current: {err}"))?;
        let display = gl.config.display();
        // SAFETY: the surface's context is current on this thread and the
        // loader queries the live GL display that created it.
        let glow_context = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(move |symbol| {
                display.get_proc_address(symbol) as *const _
            })
        });
        let painter = match egui_glow::Painter::new(glow_context, "", None, true) {
            Ok(painter) => painter,
            Err(err) => {
                let _ = gl.context.make_current(&gl.surface);
                return Err(format!("clipboard card painter: {err}"));
            }
        };
        let proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            let _ = proxy.send_event(ShellEvent::Repaint(Instant::now() + info.delay));
        });
        let max_texture_side = painter.max_texture_side();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            event_loop.system_theme(),
            Some(max_texture_side),
        );
        let _ = gl.context.make_current(&gl.surface);
        Ok(ClipboardCardWindow {
            window,
            egui_ctx,
            egui_state,
            surface,
            painter,
            shown: false,
        })
    }

    fn fit_clipboard_card(&self, event_loop: &ActiveEventLoop, content: &CardContent) {
        let Some(card) = self.clipboard_card.as_ref() else {
            return;
        };
        let height = card_height_u32(content);
        let scale = card.window.scale_factor();
        let current = card.window.inner_size().to_logical::<f64>(scale);
        if (current.height - f64::from(height)).abs() <= 0.5 {
            return;
        }
        let _ = card.window.request_inner_size(winit::dpi::LogicalSize::new(
            f64::from(CARD_WIDTH),
            f64::from(height),
        ));
        if let Some(area) = self.clipboard_card_area(event_loop) {
            let (x, y) = clipboard_card_position(area.origin, area.size, area.scale, height);
            card.window.set_outer_position(PhysicalPosition::new(x, y));
        }
    }

    fn render_clipboard_card(&mut self, content: &CardContent) -> Option<CardEvent> {
        let gl = self.gl.as_ref()?;
        let theme = self.settings.theme;
        let system_dark = self.system_dark;
        let result = self
            .clipboard_card
            .as_mut()
            .map(|card| card.render(gl, content, theme, system_dark));
        match result {
            Some(Ok(event)) => event,
            Some(Err(err)) => {
                tracing::warn!(%err, "clipboard card frame failed");
                self.teardown_clipboard_card();
                self.clipboard_card_marker.set(false);
                self.clipboard_card_retry_at =
                    Some(Instant::now() + std::time::Duration::from_secs(1));
                None
            }
            None => None,
        }
    }

    fn handle_clipboard_card_event(&mut self, event: CardEvent) {
        let Some(content) = self.clipboard_card_content.clone() else {
            return;
        };
        let status = self
            .model
            .lock()
            .map(|model| model.server.status.clone())
            .unwrap_or_default();
        if let Some(action) =
            self.clipboard_card_tracker
                .handle_event(&content, event, &status, Instant::now())
        {
            let _ = self.actions.send(action);
        }
        self.request_repaint();
    }

    fn sync_clipboard_card(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let status = self
            .model
            .lock()
            .map(|model| model.server.status.clone())
            .unwrap_or_default();
        let content = self.clipboard_card_tracker.update(&status, now);
        let changed = content != self.clipboard_card_content;
        if changed {
            self.clipboard_card_content = content.clone();
            self.clipboard_card_retry_at = None;
            if self.native_wayland {
                #[cfg(target_os = "linux")]
                if let Some(card) = self.wayland_card.as_ref() {
                    match content.as_ref() {
                        Some(content) => {
                            card.show(content.clone(), self.settings.theme, self.system_dark)
                        }
                        None => card.hide(),
                    }
                }
            } else if let Some(content) = content.as_ref() {
                self.fit_clipboard_card(event_loop, content);
            } else {
                self.teardown_clipboard_card();
            }
        }
        if !self.native_wayland
            && let Some(content) = self.clipboard_card_content.clone()
        {
            let retry_due = clipboard_card_retry_due(self.clipboard_card_retry_at, now);
            let due = changed || retry_due;
            if due && self.clipboard_card.is_none() {
                match self.create_clipboard_card(event_loop, &content) {
                    Ok(card) => {
                        self.clipboard_card = Some(card);
                        self.clipboard_card_retry_at = None;
                    }
                    Err(err) => {
                        tracing::warn!(%err, "clipboard card window failed");
                        self.clipboard_card_marker.set(false);
                        self.clipboard_card_retry_at =
                            Some(now + std::time::Duration::from_secs(1));
                    }
                }
            }
            if due && self.clipboard_card.is_some() {
                let event = self.render_clipboard_card(&content);
                if self.clipboard_card.is_some() {
                    self.clipboard_card_marker.set(true);
                }
                if let Some(event) = event {
                    self.handle_clipboard_card_event(event);
                }
            }
        }
        let next = match (
            self.clipboard_card_tracker.next_deadline(),
            self.clipboard_card_retry_at,
        ) {
            (Some(tracker), Some(retry)) => Some(tracker.min(retry)),
            (tracker, retry) => tracker.or(retry),
        };
        if let Some(deadline) = next {
            self.schedule_repaint(deadline);
        }
    }

    fn create_shortcut_window(
        &self,
        event_loop: &ActiveEventLoop,
        monitor: &egui_winit::winit::monitor::MonitorHandle,
        dimensions: (f32, f32),
    ) -> Result<ShortcutWindow, String> {
        let gl = self.gl.as_ref().ok_or("OpenGL state is not initialized")?;
        let (width, height) = dimensions;
        let mut builder = egui::ViewportBuilder::default()
            .with_title(format!("Limina · {}", t(Key::SettingsShortcutsModalTitle)))
            .with_icon(crate::tray::window_icon())
            .with_inner_size([width, height])
            .with_min_inner_size([860.0, 540.0])
            .with_decorations(false)
            .with_resizable(true)
            .with_visible(false)
            .with_active(true);
        if !self.native_wayland {
            let scale = monitor.scale_factor().max(0.01);
            let monitor_size = monitor.size();
            let monitor_pos = monitor.position();
            let logical_x = (f64::from(monitor_pos.x)
                + (f64::from(monitor_size.width) - f64::from(width) * scale) / 2.0)
                / scale;
            let logical_y = (f64::from(monitor_pos.y)
                + (f64::from(monitor_size.height) - f64::from(height) * scale) / 2.0)
                / scale;
            builder = builder.with_position([logical_x as f32, logical_y as f32]);
        }
        let egui_ctx = egui::Context::default();
        AgentApp::install_style(&egui_ctx);
        crate::ui::apply_theme_for_context(&egui_ctx, self.settings.theme, self.system_dark);
        let attributes = egui_winit::create_winit_window_attributes(&egui_ctx, builder.clone());
        let window = event_loop
            .create_window(attributes)
            .map_err(|err| format!("shortcut window: {err}"))?;
        let window = Arc::new(window);
        egui_winit::apply_viewport_builder_to_window(&egui_ctx, &window, &builder);
        let raw_window_handle = window
            .window_handle()
            .map_err(|err| format!("shortcut window raw handle: {err}"))?
            .as_raw();
        let size = window.inner_size();
        let surface_width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let surface_height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        let surface_attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle,
            surface_width,
            surface_height,
        );
        // SAFETY: raw_window_handle belongs to the live shortcut window and
        // the surface is created on the same GUI thread as that window.
        let surface = unsafe {
            gl.config
                .display()
                .create_window_surface(&gl.config, &surface_attributes)
        }
        .map_err(|err| format!("shortcut window surface: {err}"))?;
        if let Err(err) = surface.set_swap_interval(&gl.context, SwapInterval::DontWait) {
            tracing::debug!(%err, "could not set shortcut window swap interval");
        }
        gl.context
            .make_current(&surface)
            .map_err(|err| format!("shortcut window make-current: {err}"))?;
        let display = gl.config.display();
        // SAFETY: the surface's context is current on this thread and the
        // loader queries the live GL display that created it.
        let glow_context = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(move |symbol| {
                display.get_proc_address(symbol) as *const _
            })
        });
        let painter = match egui_glow::Painter::new(glow_context, "", None, true) {
            Ok(painter) => painter,
            Err(err) => {
                let _ = gl.context.make_current(&gl.surface);
                return Err(format!("shortcut window painter: {err}"));
            }
        };
        let proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            let _ = proxy.send_event(ShellEvent::Repaint(Instant::now() + info.delay));
        });
        let max_texture_side = painter.max_texture_side();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            event_loop.system_theme(),
            Some(max_texture_side),
        );
        let mut viewport_info = egui::ViewportInfo::default();
        egui_winit::update_viewport_info(&mut viewport_info, &egui_ctx, &window, true);
        let _ = gl.context.make_current(&gl.surface);
        // Showing the window only after its first frame left the editor
        // permanently hidden on Windows: a hidden window does not receive the
        // initial RedrawRequested reliably. Show it now; the first rendered
        // frame still requests focus once real content has been painted.
        window.set_visible(true);
        Ok(ShortcutWindow {
            window,
            egui_ctx,
            egui_state,
            viewport_info,
            surface,
            painter,
            shown: false,
            close_requested: false,
            focused: false,
            cursor_pos: None,
            resize_edge: None,
        })
    }

    fn sync_shortcut_window(&mut self, event_loop: &ActiveEventLoop) {
        let (open, inactive) = self
            .model
            .lock()
            .map(|model| {
                (
                    model.shortcuts_window_open,
                    !model.visible || model.calibration_active() || model.quit_confirm,
                )
            })
            .unwrap_or((false, false));
        if open && inactive {
            if let Ok(before) = self.model.lock().map(|model| model.clone()) {
                let mut after = before.clone();
                crate::ui::views::settings::shortcuts::cancel_shortcut_window(&mut after);
                self.commit_overlay_model(&before, &after);
            }
            if let Some(main) = self.window.as_ref() {
                main.request_redraw();
            }
        }
        let open = self
            .model
            .lock()
            .map(|model| model.shortcuts_window_open)
            .unwrap_or(false);
        if !open {
            self.shortcut_window_failed = false;
        }
        let monitor = self
            .window
            .as_ref()
            .and_then(|window| window.current_monitor())
            .or_else(|| event_loop.primary_monitor())
            .or_else(|| event_loop.available_monitors().next());
        let dimensions = monitor.as_ref().and_then(|monitor| {
            let scale = monitor.scale_factor().max(0.01);
            let size = monitor.size();
            shortcut_window_dimensions(
                f64::from(size.width) / scale,
                f64::from(size.height) / scale,
            )
        });
        let available = dimensions.is_some() && self.gl.is_some() && !self.shortcut_window_failed;
        let want = open && available;
        if let Ok(mut model) = self.model.lock() {
            model.shortcut_window_available = available;
            if !want && model.shortcut_child_active {
                model.shortcut_child_active = false;
            }
        }
        if want && self.shortcut_window.is_none() {
            let monitor = monitor.expect("available requires a monitor");
            let dimensions = dimensions.expect("available requires dimensions");
            match self.create_shortcut_window(event_loop, &monitor, dimensions) {
                Ok(window) => {
                    self.shortcut_window_failed = false;
                    if let Ok(mut model) = self.model.lock() {
                        model.shortcut_child_active = true;
                        model.shortcut_window_available = true;
                    }
                    self.shortcut_window = Some(window);
                    if let Some(main) = self.window.as_ref() {
                        main.request_redraw();
                    }
                    self.request_repaint();
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "could not create independent shortcut window; falling back to inline editor"
                    );
                    self.shortcut_window_failed = true;
                    if let Ok(mut model) = self.model.lock() {
                        model.shortcut_window_available = false;
                        model.shortcut_child_active = false;
                    }
                    if let Some(main) = self.window.as_ref() {
                        main.request_redraw();
                    }
                    self.request_repaint();
                }
            }
        } else if !want && self.shortcut_window.is_some() {
            self.teardown_shortcut_window();
        }
    }

    fn teardown_shortcut_window(&mut self) {
        self.shortcuts.release();
        self.capture_active = false;
        let Some(mut window) = self.shortcut_window.take() else {
            if let Ok(mut model) = self.model.lock() {
                model.shortcut_child_active = false;
            }
            return;
        };
        if let Some(gl) = self.gl.as_ref() {
            let _ = gl.context.make_current(&gl.surface);
        }
        window.painter.destroy();
        window.window.set_visible(false);
        if let Ok(mut model) = self.model.lock() {
            model.shortcut_child_active = false;
        }
        if let Some(main) = self.window.as_ref() {
            main.request_redraw();
        }
        self.request_repaint();
    }

    fn draw_shortcut_window(&mut self, _event_loop: &ActiveEventLoop) {
        let close_pending = self
            .shortcut_window
            .as_ref()
            .is_none_or(|window| window.close_requested);
        if close_pending {
            if let Ok(before) = self.model.lock().map(|model| model.clone())
                && before.shortcuts_window_open
            {
                let mut after = before.clone();
                crate::ui::views::settings::shortcuts::cancel_shortcut_window(&mut after);
                self.commit_overlay_model(&before, &after);
            }
            self.teardown_shortcut_window();
            self.update_shortcut_inhibitor();
            if let Some(main) = self.window.as_ref() {
                main.request_redraw();
            }
            return;
        }
        let Some(gl) = self.gl.as_ref() else {
            self.teardown_shortcut_window();
            return;
        };
        let before = match self.model.lock() {
            Ok(model) => model.clone(),
            Err(_) => return,
        };
        let mut after = before.clone();
        let theme = self.settings.theme;
        let system_dark = self.system_dark;
        let modifier_mask = self.modifiers;
        let actions = self.actions.clone();
        let render_result = {
            let window = self.shortcut_window.as_mut().expect("checked above");
            crate::ui::apply_theme_for_context(&window.egui_ctx, theme, system_dark);
            let focused = window.focused || window.window.has_focus();
            window.render(gl, &mut after, &actions, modifier_mask, focused)
        };
        let repaint_delay = match render_result {
            Ok(delay) => delay,
            Err(err) => {
                tracing::warn!(%err, "shortcut window frame failed");
                let mut model = before.clone();
                crate::ui::views::settings::shortcuts::cancel_shortcut_window(&mut model);
                self.commit_overlay_model(&before, &model);
                self.teardown_shortcut_window();
                self.update_shortcut_inhibitor();
                return;
            }
        };
        let detached = !after.shortcuts_window_open;
        let model_changed = after.draft.receiver != before.draft.receiver
            || after.shortcuts_window_open != before.shortcuts_window_open
            || after.shortcut_recording != before.shortcut_recording
            || after.shortcut_child_active != before.shortcut_child_active;
        self.commit_overlay_model(&before, &after);
        self.update_shortcut_inhibitor();
        if detached {
            self.teardown_shortcut_window();
        } else {
            if repaint_delay != Duration::MAX {
                self.schedule_repaint(Instant::now() + repaint_delay);
            }
            if model_changed
                && self.shortcut_window.is_some()
                && let Some(main) = self.window.as_ref()
            {
                main.request_redraw();
            }
        }
    }

    fn update_shortcut_resize_cursor(&mut self) -> bool {
        let Some(window) = self.shortcut_window.as_mut() else {
            return false;
        };
        let edge = if window.window.is_maximized() || window.window.fullscreen().is_some() {
            None
        } else {
            window.cursor_pos.and_then(|position| {
                let scale = window.window.scale_factor() as f32;
                let logical = (position.x as f32 / scale, position.y as f32 / scale);
                if logical.1 < 1.0 {
                    return None;
                }
                let size = window.window.inner_size();
                platform::ResizeEdge::hit_test(
                    logical,
                    (size.width as f32 / scale, size.height as f32 / scale),
                    platform::RESIZE_EDGE_WIDTH,
                )
            })
        };
        let changed = edge != window.resize_edge;
        window.resize_edge = edge;
        if let Some(edge) = edge {
            window.window.set_cursor(edge.cursor_icon());
        } else if changed {
            window
                .window
                .set_cursor(egui_winit::winit::window::CursorIcon::Default);
        }
        changed
    }

    fn shortcut_window_event(&mut self, event_loop: &ActiveEventLoop, mut event: WindowEvent) {
        if matches!(event, WindowEvent::RedrawRequested) {
            self.draw_shortcut_window(event_loop);
            return;
        }
        match &event {
            WindowEvent::CloseRequested => {
                if let Some(window) = self.shortcut_window.as_mut() {
                    window.close_requested = true;
                }
                self.request_repaint();
                return;
            }
            WindowEvent::Resized(size) => {
                if size.width > 0
                    && size.height > 0
                    && let Some(gl) = self.gl.as_ref()
                    && let Some(window) = self.shortcut_window.as_ref()
                {
                    let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
                    let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
                    let _ = gl.context.make_current(&window.surface);
                    window.surface.resize(&gl.context, width, height);
                    let _ = gl.context.make_current(&gl.surface);
                }
                self.request_repaint();
            }
            WindowEvent::ThemeChanged(theme) => {
                self.system_dark = matches!(theme, winit::window::Theme::Dark);
                self.request_repaint();
            }
            _ => {}
        }
        if let WindowEvent::KeyboardInput {
            event: key_event, ..
        } = &event
        {
            self.modifiers = platform::update_shortcut_modifier_mask(
                self.modifiers,
                key_event.physical_key,
                key_event.state,
            );
            if matches!(
                key_event.physical_key,
                egui_winit::winit::keyboard::PhysicalKey::Code(
                    egui_winit::winit::keyboard::KeyCode::Escape
                )
            ) && key_event.state == ElementState::Pressed
                && !key_event.repeat
            {
                let before = self.model.lock().map(|model| model.clone()).ok();
                if let Some(before) = before {
                    let mut after = before.clone();
                    if after.shortcut_recording {
                        after.shortcut_recording = false;
                        after.raw_shortcut_events.clear();
                        self.commit_overlay_model(&before, &after);
                        self.update_shortcut_inhibitor();
                        self.request_repaint();
                    } else if after.shortcuts_window_open {
                        crate::ui::views::settings::shortcuts::cancel_shortcut_window(&mut after);
                        self.commit_overlay_model(&before, &after);
                        self.teardown_shortcut_window();
                        self.update_shortcut_inhibitor();
                        if let Some(main) = self.window.as_ref() {
                            main.request_redraw();
                        }
                    }
                }
                return;
            }
            let consumed = self
                .model
                .lock()
                .map(|mut model| self.queue_raw_shortcut_key(&mut model, key_event))
                .unwrap_or(false);
            if consumed {
                // The raw channel consumed this event; do not let egui-winit
                // pre-process Ctrl+C/X/V or drop lock/media keys.
                self.request_repaint();
                return;
            }
        }
        if let WindowEvent::ModifiersChanged(modifiers) = &event {
            let state = modifiers.state();
            if !state.control_key() {
                self.modifiers &= !0b0000_0011;
            }
            if !state.shift_key() {
                self.modifiers &= !0b0000_1100;
            }
            if !state.alt_key() {
                self.modifiers &= !0b0011_0000;
            }
            if !state.super_key() {
                self.modifiers &= !0b1100_0000;
            }
        }
        let focus_change = if let WindowEvent::Focused(focused) = &event {
            Some(*focused)
        } else {
            None
        };
        match &event {
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(window) = self.shortcut_window.as_mut() {
                    window.cursor_pos = Some(*position);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(window) = self.shortcut_window.as_mut() {
                    window.cursor_pos = None;
                    window.resize_edge = None;
                    window
                        .window
                        .set_cursor(egui_winit::winit::window::CursorIcon::Default);
                }
            }
            WindowEvent::Focused(false) => {
                self.modifiers = 0;
                if let Some(window) = self.shortcut_window.as_mut() {
                    window.cursor_pos = None;
                    window.resize_edge = None;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let resize_direction = self
                    .shortcut_window
                    .as_ref()
                    .and_then(|window| window.resize_edge)
                    .filter(|_| {
                        self.shortcut_window.as_ref().is_some_and(|window| {
                            window.window.has_focus()
                                && !window.window.is_maximized()
                                && window.window.fullscreen().is_none()
                        })
                    })
                    .map(platform::ResizeEdge::resize_direction);
                if let Some(direction) = resize_direction
                    && let Some(window) = self.shortcut_window.as_ref()
                {
                    let _ = window.window.drag_resize_window(direction);
                    return;
                }
            }
            _ => {}
        }
        if let WindowEvent::MouseWheel { delta, phase, .. } = &mut event {
            let platform = if cfg!(windows) {
                ScrollPlatform::Windows
            } else if self.native_wayland {
                ScrollPlatform::Wayland
            } else {
                ScrollPlatform::Other
            };
            let pixels_per_point = self
                .shortcut_window
                .as_ref()
                .map(|window| window.window.scale_factor() as f32 * window.egui_ctx.zoom_factor())
                .unwrap_or(1.0);
            let wheel_lines = if cfg!(windows) {
                system_wheel_scroll_lines()
            } else {
                WINDOWS_DEFAULT_WHEEL_LINES
            };
            *delta = self.scroll_normalizer.normalize(
                *delta,
                platform,
                pixels_per_point,
                wheel_lines,
                *phase,
                Instant::now(),
            );
        }
        let repaint = match self.shortcut_window.as_mut() {
            Some(window) => {
                let handle = window.window.clone();
                let response = window.egui_state.on_window_event(&handle, &event);
                if let Some(focused) = focus_change {
                    window.focused = focused;
                    if !focused {
                        window
                            .window
                            .set_cursor(egui_winit::winit::window::CursorIcon::Default);
                    }
                }
                response.repaint
            }
            None => return,
        };
        if matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::Focused(_)
                | WindowEvent::Resized(_)
        ) && self.update_shortcut_resize_cursor()
        {
            self.request_repaint();
        }
        if focus_change.is_some() {
            self.update_shortcut_inhibitor();
        }
        if repaint {
            self.request_repaint();
        }
    }

    fn commit_overlay_model(&self, before: &Model, after: &Model) {
        if let Ok(mut real) = self.model.lock() {
            crate::ui::merge_ui_changes(&mut real, before, after);
        }
    }
    fn sync_overlay_windows(
        &mut self,
        event_loop: &ActiveEventLoop,
        specs: &[CalibrationOutputOverlay],
    ) {
        let ids: std::collections::HashSet<u16> = specs.iter().map(|spec| spec.output.id).collect();
        if self
            .overlays
            .iter()
            .any(|overlay| !ids.contains(&overlay.output_id))
        {
            if let Some(gl) = self.gl.as_ref() {
                let _ = gl.context.make_current(&gl.surface);
            }
            let mut index = 0;
            while index < self.overlays.len() {
                if ids.contains(&self.overlays[index].output_id) {
                    index += 1;
                } else {
                    let mut overlay = self.overlays.remove(index);
                    overlay.painter.destroy();
                    overlay.window.set_visible(false);
                }
            }
        }
        let mut handles: Vec<_> = event_loop.available_monitors().collect();
        handles.sort_by(|left, right| {
            let left_key = (
                left.position().x,
                left.position().y,
                left.name().unwrap_or_default(),
            );
            let right_key = (
                right.position().x,
                right.position().y,
                right.name().unwrap_or_default(),
            );
            left_key.cmp(&right_key)
        });
        let monitors = MonitorRect::from_monitors(&handles);
        for spec in specs {
            if let Some(overlay) = self
                .overlays
                .iter_mut()
                .find(|overlay| overlay.output_id == spec.output.id)
            {
                overlay.update_spec(spec, &monitors);
            } else {
                match self.create_overlay(event_loop, spec, &monitors) {
                    Ok(overlay) => self.overlays.push(overlay),
                    Err(err) => {
                        tracing::warn!(%err, "could not create calibration overlay window");
                    }
                }
            }
        }
        self.overlays.sort_by_key(|overlay| overlay.output_id);
    }

    fn create_overlay(
        &self,
        event_loop: &ActiveEventLoop,
        spec: &CalibrationOutputOverlay,
        monitors: &[MonitorRect],
    ) -> Result<OverlayWindow, String> {
        let gl = self.gl.as_ref().ok_or("OpenGL state is not initialized")?;
        let builder = egui::ViewportBuilder::default()
            .with_title(format!(
                "Limina · {} {}",
                t(Key::LayoutCalibrationScreen),
                spec.output.id + 1
            ))
            .with_inner_size([
                f32::from(spec.output.width.max(1)),
                f32::from(spec.output.height.max(1)),
            ])
            .with_position([spec.output.x as f32, spec.output.y as f32])
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(true)
            .with_visible(false)
            .with_active(false)
            .with_clamp_size_to_monitor_size(false)
            .with_taskbar(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop);
        let attributes =
            egui_winit::create_winit_window_attributes(&self.egui_ctx, builder.clone());
        let window = event_loop
            .create_window(attributes)
            .map_err(|err| format!("calibration overlay window: {err}"))?;
        let window = Arc::new(window);
        egui_winit::apply_viewport_builder_to_window(&self.egui_ctx, &window, &builder);
        if let Some(monitor) = monitor_for_output(&spec.output, monitors) {
            window.set_outer_position(winit::dpi::PhysicalPosition::new(
                monitor.physical_x,
                monitor.physical_y,
            ));
            let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(
                monitor.physical_width,
                monitor.physical_height,
            ));
        }
        #[cfg(windows)]
        platform::set_dwm_transparent(&window, true);
        let raw_window_handle = window
            .window_handle()
            .map_err(|err| format!("calibration overlay raw handle: {err}"))?
            .as_raw();
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        let surface_attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle,
            width,
            height,
        );
        // SAFETY: raw_window_handle belongs to the live overlay window and the
        // surface is created on the same GUI thread as that window.
        let surface = unsafe {
            gl.config
                .display()
                .create_window_surface(&gl.config, &surface_attributes)
        }
        .map_err(|err| format!("calibration overlay surface: {err}"))?;
        if let Err(err) = surface.set_swap_interval(&gl.context, SwapInterval::DontWait) {
            tracing::debug!(%err, "could not set calibration overlay swap interval");
        }
        // The shared display and context keep the same OpenGL configuration
        // (including the alpha channel); binding the context to this surface
        // lets the overlay paint independently of the other windows.
        gl.context
            .make_current(&surface)
            .map_err(|err| format!("calibration overlay make-current: {err}"))?;
        let display = gl.config.display();
        // SAFETY: the surface's context is current on this thread and the
        // loader queries the live GL display that created it.
        let glow_context = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(move |symbol| {
                display.get_proc_address(symbol) as *const _
            })
        });
        let painter = match egui_glow::Painter::new(glow_context, "", None, true) {
            Ok(painter) => painter,
            Err(err) => {
                let _ = gl.context.make_current(&gl.surface);
                return Err(format!("calibration overlay painter: {err}"));
            }
        };
        let egui_ctx = egui::Context::default();
        AgentApp::install_style(&egui_ctx);
        crate::ui::apply_theme_for_context(&egui_ctx, self.settings.theme, self.system_dark);
        let proxy = self.proxy.clone();
        egui_ctx.set_request_repaint_callback(move |info| {
            let _ = proxy.send_event(ShellEvent::Repaint(Instant::now() + info.delay));
        });
        let max_texture_side = painter.max_texture_side();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            event_loop.system_theme(),
            Some(max_texture_side),
        );
        Ok(OverlayWindow {
            output_id: spec.output.id,
            spec: spec.clone(),
            window,
            egui_ctx,
            egui_state,
            surface,
            painter,
            shown: false,
            focus_on_show: self.overlays.is_empty(),
            close_requested: false,
            dirty: true,
            last_fingerprint: None,
        })
    }

    /// Render one frame for every active output overlay. The shared model is
    /// cloned for the frame and merged back so worker status updates are never
    /// held behind overlay painting.
    fn draw_calibration_overlays(&mut self, event_loop: &ActiveEventLoop) {
        self.overlay_frame_pending = false;
        let before = match self.model.lock() {
            Ok(model) => model.clone(),
            Err(_) => return,
        };
        let mut model = before.clone();
        calibration_overlay::sync_calibration_session(&mut model);
        calibration_overlay::calibration_overlay_tick(&mut model, &self.actions);
        let specs = calibration_overlay::calibration_outputs(&model);
        if specs.is_empty() {
            self.commit_overlay_model(&before, &model);
            self.teardown_overlays();
            self.reveal_main_window();
            return;
        }
        self.sync_overlay_windows(event_loop, &specs);
        if self.overlays.len() != specs.len() {
            tracing::error!(
                created = self.overlays.len(),
                expected = specs.len(),
                "could not create every calibration overlay window"
            );
            calibration_overlay::cancel_calibration(&mut model, &self.actions);
            self.commit_overlay_model(&before, &model);
            self.reveal_main_window();
            return;
        }
        self.hide_main_window();
        let Some(gl) = self.gl.as_ref() else {
            calibration_overlay::cancel_calibration(&mut model, &self.actions);
            self.commit_overlay_model(&before, &model);
            self.teardown_overlays();
            self.reveal_main_window();
            return;
        };
        let actions = self.actions.clone();
        let mut terminal = false;
        for overlay in &mut self.overlays {
            if !overlay.dirty {
                continue;
            }
            crate::ui::apply_theme_for_context(
                &overlay.egui_ctx,
                self.settings.theme,
                self.system_dark,
            );
            match overlay.render(
                gl,
                &mut model,
                &actions,
                self.settings.theme,
                self.system_dark,
            ) {
                Ok(finished) => terminal |= finished,
                Err(err) => {
                    tracing::warn!(%err, "calibration overlay frame failed");
                    terminal = true;
                }
            }
            if terminal {
                break;
            }
        }
        if terminal {
            calibration_overlay::cancel_calibration(&mut model, &actions);
        }
        let active = model.calibration_active();
        self.commit_overlay_model(&before, &model);
        if terminal || !active {
            self.teardown_overlays();
            self.reveal_main_window();
        }
    }

    fn overlay_window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        index: usize,
        event: WindowEvent,
    ) {
        if index >= self.overlays.len() {
            return;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            self.overlays[index].dirty = true;
            self.overlay_frame_pending = true;
            return;
        }
        match &event {
            WindowEvent::CloseRequested => {
                self.overlays[index].close_requested = true;
                self.request_repaint();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0
                    && size.height > 0
                    && let Some(gl) = self.gl.as_ref()
                {
                    let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
                    let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
                    let _ = gl.context.make_current(&self.overlays[index].surface);
                    self.overlays[index]
                        .surface
                        .resize(&gl.context, width, height);
                }
                self.request_repaint();
            }
            WindowEvent::ThemeChanged(theme) => {
                self.system_dark = matches!(theme, winit::window::Theme::Dark);
                self.request_repaint();
            }
            _ => {}
        }
        let window = self.overlays[index].window.clone();
        let response = self.overlays[index]
            .egui_state
            .on_window_event(&window, &event);
        if response.repaint {
            self.request_repaint();
        }
    }

    /// Win32 does not deliver `WM_PAINT` to a hidden HWND. A tray Show only
    /// queues a viewport command, so make the window visible first and then
    /// request the frame that processes that command.
    #[cfg(windows)]
    fn sync_window_visibility(&mut self) {
        let should_show = self
            .model
            .lock()
            .map(|model| model.visible)
            .unwrap_or(false);
        if !should_show {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        if hidden_window_should_show(should_show, window.is_visible()) {
            window.set_visible(true);
            window.set_minimized(false);
            window.request_redraw();
        }
    }

    /// A remote node may open calibration while this machine's main window is
    /// hidden in the tray or minimized. No first overlay exists yet, so no
    /// overlay window can draw the session: restore the main window once so
    /// the next frame enters the calibration overlay path.
    fn sync_calibration_entry(&mut self) {
        if self.native_wayland || !self.overlays.is_empty() || !self.calibration_active() {
            return;
        }
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let hidden = window.is_visible() != Some(true);
        let minimized = window.is_minimized().unwrap_or(false);
        if hidden || minimized {
            if hidden {
                window.set_visible(true);
            }
            if minimized {
                window.set_minimized(false);
            }
            window.request_redraw();
            self.request_repaint();
        }
    }

    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let viewport_builder = egui::ViewportBuilder::default()
            .with_title("Limina")
            .with_icon(crate::tray::window_icon())
            .with_inner_size(self.settings.window_size_points())
            .with_min_inner_size(crate::settings::MIN_WINDOW_SIZE)
            .with_decorations(false)
            // AccessKit's winit adapter must be created before the first
            // show; the window is made visible after adapter initialization.
            .with_visible(false)
            .with_active(self.initially_visible)
            .with_transparent(true);
        let window_attributes =
            egui_winit::create_winit_window_attributes(&self.egui_ctx, viewport_builder.clone());
        // Windows WGL must request hardware acceleration explicitly and must
        // not request WGL_TRANSPARENT_ARB: on Intel Arc drivers the latter
        // selects a software OpenGL 1.1 pixel format even though the desktop
        // exposes OpenGL 4.6. Alpha bits still come from the ConfigTemplate
        // default, so DWM-composited transparent windows keep working.
        let config_template = ConfigTemplateBuilder::new()
            .with_depth_size(0)
            .with_stencil_size(0);
        #[cfg(windows)]
        let config_template = config_template.prefer_hardware_accelerated(Some(true));
        #[cfg(not(windows))]
        let config_template = config_template
            .prefer_hardware_accelerated(None)
            .with_transparency(true);
        let display_builder = glutin_winit::DisplayBuilder::new()
            .with_preference(glutin_winit::ApiPreference::FallbackEgl)
            .with_window_attributes(Some(window_attributes));
        let (window, gl_config) = display_builder
            .build(event_loop, config_template, |configs| {
                configs
                    .max_by_key(|config| {
                        (
                            config.supports_transparency() == Some(true),
                            config.alpha_size() > 0,
                            config.num_samples() == 0,
                            config.alpha_size(),
                        )
                    })
                    .expect("failed to find a matching OpenGL configuration")
            })
            .map_err(|err| format!("OpenGL display setup failed: {err}"))?;
        let window = window.ok_or("OpenGL window was not created")?;
        egui_winit::apply_viewport_builder_to_window(&self.egui_ctx, &window, &viewport_builder);
        self.system_dark = matches!(event_loop.system_theme(), Some(winit::window::Theme::Dark));
        #[cfg(windows)]
        platform::enable_dwm_shadow(&window);
        let raw_window_handle = window
            .window_handle()
            .map_err(|err| format!("window raw handle: {err}"))?
            .as_raw();
        let gl_display = gl_config.display();
        let context_attributes = ContextAttributesBuilder::new().build(Some(raw_window_handle));
        let fallback_attributes = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(None))
            .build(Some(raw_window_handle));
        // SAFETY: raw_window_handle belongs to the live winit window and the
        // context is created on this GUI thread with gl_config's display.
        let not_current =
            match unsafe { gl_display.create_context(&gl_config, &context_attributes) } {
                Ok(context) => context,
                Err(err) => {
                    tracing::warn!(%err, "OpenGL context creation failed; retrying with GLES");
                    // SAFETY: same live window handle and display as above.
                    unsafe { gl_display.create_context(&gl_config, &fallback_attributes) }.map_err(
                        |fallback_err| {
                            format!("OpenGL context setup failed: {err}; fallback: {fallback_err}")
                        },
                    )?
                }
            };
        let size = window.inner_size();
        let width = NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN);
        let surface_attributes = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle,
            width,
            height,
        );
        // SAFETY: raw_window_handle belongs to the live winit window and the
        // surface is created on the same thread as the window.
        let surface = unsafe { gl_display.create_window_surface(&gl_config, &surface_attributes) }
            .map_err(|err| format!("OpenGL surface setup failed: {err}"))?;
        let context = not_current
            .make_current(&surface)
            .map_err(|err| format!("OpenGL context make-current failed: {err}"))?;
        let is_wayland = matches!(
            window.display_handle().map(|handle| handle.as_raw()),
            Ok(RawDisplayHandle::Wayland(_))
        );
        let swap_interval = if is_wayland {
            SwapInterval::DontWait
        } else {
            SwapInterval::Wait(NonZeroU32::MIN)
        };
        if let Err(err) = surface.set_swap_interval(&context, swap_interval) {
            tracing::debug!(%err, "could not enable swap interval");
        }
        let loader_display = gl_display.clone();
        // SAFETY: `context` is current on this thread, and the loader queries
        // the live GL display that created it.
        let glow_context = Arc::new(unsafe {
            glow::Context::from_loader_function_cstr(move |symbol| {
                loader_display.get_proc_address(symbol) as *const _
            })
        });
        // SAFETY: `context` is current on this thread and glow only queries
        // the live GL state.
        let (gl_version, gl_renderer, gl_vendor) = unsafe {
            (
                glow_context.get_parameter_string(glow::VERSION),
                glow_context.get_parameter_string(glow::RENDERER),
                glow_context.get_parameter_string(glow::VENDOR),
            )
        };
        tracing::info!(
            %gl_version,
            %gl_renderer,
            %gl_vendor,
            "OpenGL context ready"
        );
        let painter = egui_glow::Painter::new(glow_context, "", None, true)
            .map_err(|err| format!("OpenGL painter setup failed: {err}"))?;
        let max_texture_side = painter.max_texture_side();
        let mut egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            event_loop.system_theme(),
            Some(max_texture_side),
        );
        egui_winit::update_viewport_info(&mut self.viewport_info, &self.egui_ctx, &window, true);
        egui_state.init_accesskit(event_loop, &window, self.proxy.clone());
        self.window = Some(Arc::new(window));
        self.egui_state = Some(egui_state);
        self.gl = Some(GlState {
            config: gl_config,
            context,
            surface,
            painter,
        });
        #[cfg(target_os = "linux")]
        if self.native_wayland && self.wayland_card.is_none() {
            self.wayland_card = Some(platform::WaylandCard::spawn(self.proxy.clone()));
        }
        if !self.native_wayland {
            self.clipboard_card_marker.set(true);
        }
        self.request_repaint();
        Ok(())
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) {
        let overlay_surfaces = self
            .model
            .lock()
            .map(|model| calibration_overlay::has_overlay_outputs(&model))
            .unwrap_or(false);
        if !self.native_wayland
            && (!self.overlays.is_empty() || (self.calibration_active() && overlay_surfaces))
        {
            self.draw_calibration_overlays(event_loop);
            return;
        }
        let Some(window) = self.window.as_ref().cloned() else {
            return;
        };
        let Some(mut state) = self.egui_state.take() else {
            return;
        };
        egui_winit::update_viewport_info(&mut self.viewport_info, &self.egui_ctx, &window, false);
        let mut raw_input = state.take_egui_input(&window);
        raw_input
            .viewports
            .insert(egui::ViewportId::ROOT, self.viewport_info.clone());
        let modifier_mask = self.modifiers;
        let focused = self.focused;
        let system_dark = self.system_dark;
        let app = &mut self.app;
        let settings = &mut self.settings;
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            app.update_with_focus(ctx, settings, modifier_mask, focused, system_dark);
        });
        self.viewport_info.events.clear();
        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;
        let root_commands = viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|output| output.commands.clone())
            .unwrap_or_default();
        state.handle_platform_output(&window, platform_output);
        let mut actions_requested = ahash::HashSet::default();
        egui_winit::process_viewport_commands(
            &self.egui_ctx,
            &mut self.viewport_info,
            root_commands,
            &window,
            &mut actions_requested,
        );
        for action in actions_requested.drain() {
            match action {
                egui_winit::ActionRequested::Cut => {
                    state.egui_input_mut().events.push(egui::Event::Cut);
                }
                egui_winit::ActionRequested::Copy => {
                    state.egui_input_mut().events.push(egui::Event::Copy);
                }
                egui_winit::ActionRequested::Paste => {
                    if let Some(contents) = state.clipboard_text() {
                        let contents = contents.replace("\r\n", "\n");
                        if !contents.is_empty() {
                            state
                                .egui_input_mut()
                                .events
                                .push(egui::Event::Paste(contents));
                        }
                    }
                }
                _ => {}
            }
        }
        let clipped_primitives = self.egui_ctx.tessellate(shapes, pixels_per_point);
        let screen_size: [u32; 2] = window.inner_size().into();
        if let Some(gl) = self.gl.as_mut() {
            if let Err(err) = gl.context.make_current(&gl.surface) {
                tracing::warn!(%err, "could not make the main OpenGL surface current");
            }
            let overlay_active = self.native_wayland
                && self
                    .model
                    .lock()
                    .map(|model| model.calibration_active())
                    .unwrap_or(false);
            #[cfg(windows)]
            if overlay_active != self.overlay_transparent {
                platform::set_dwm_transparent(&window, overlay_active);
                self.overlay_transparent = overlay_active;
            }
            let clear = if overlay_active {
                [0.0, 0.0, 0.0, 0.0]
            } else {
                crate::ui::canvas_clear_color()
            };
            gl.painter.clear(screen_size, clear);
            gl.painter.paint_and_update_textures(
                screen_size,
                pixels_per_point,
                &clipped_primitives,
                &textures_delta,
            );
            if self.pending_show {
                self.pending_show = false;
                window.set_visible(true);
            }
            if let Err(err) = gl.surface.swap_buffers(&gl.context) {
                tracing::warn!(%err, "OpenGL swap_buffers failed");
            }
        }
        self.egui_state = Some(state);
        if let Some(edge) = self.resize_edge {
            window.set_cursor(edge.cursor_icon());
        }
        self.update_shortcut_inhibitor();
    }

    fn resize_gl(&mut self, width: u32, height: u32) {
        let Some(gl) = self.gl.as_mut() else {
            return;
        };
        let width = NonZeroU32::new(width).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(height).unwrap_or(NonZeroU32::MIN);
        let _ = gl.context.make_current(&gl.surface);
        gl.surface.resize(&gl.context, width, height);
        let _ = gl.context.make_current(&gl.surface);
    }

    fn remember_current_size(&mut self, window: &Window) {
        if window.is_maximized()
            || window.fullscreen().is_some()
            || self.app.calibration_overlay_active()
        {
            return;
        }
        let scale = window.scale_factor();
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let logical = size.to_logical::<f32>(scale);
        let previous = self.settings.window_size;
        let size = [logical.width, logical.height];
        self.settings.remember_window_size(size);
        self.app.note_normal_window_size(size);
        if self.settings.window_size != previous {
            self.pending_size_save = Some(Instant::now() + WINDOW_SIZE_SAVE_DELAY);
        }
    }

    fn flush_pending_size_save(&mut self) {
        if self.pending_size_save.take().is_some()
            && let Err(err) = self.settings.save()
        {
            tracing::warn!(%err, "could not save window size");
        }
    }

    fn update_resize_cursor(&mut self, window: &Window) {
        let overlay_active = self
            .model
            .lock()
            .map(|model| model.calibration_active())
            .unwrap_or(false);
        let edge = if overlay_active || window.is_maximized() || window.fullscreen().is_some() {
            None
        } else {
            self.cursor_pos.and_then(|position| {
                let scale = window.scale_factor() as f32;
                let logical = (position.x as f32 / scale, position.y as f32 / scale);
                if logical.1 < 1.0 {
                    // Keep the very top pixel draggable by the title bar.
                    return None;
                }
                let size = window.inner_size();
                platform::ResizeEdge::hit_test(
                    logical,
                    (size.width as f32 / scale, size.height as f32 / scale),
                    platform::RESIZE_EDGE_WIDTH,
                )
            })
        };
        let changed = edge != self.resize_edge;
        self.resize_edge = edge;
        if let Some(edge) = edge {
            window.set_cursor(edge.cursor_icon());
        } else if changed {
            window.set_cursor(egui_winit::winit::window::CursorIcon::Default);
        }
        if changed {
            self.request_repaint();
        }
    }

    fn handle_resize_press(&mut self, window: &Window) -> bool {
        let overlay_active = self
            .model
            .lock()
            .map(|model| model.calibration_active())
            .unwrap_or(false);
        let Some(edge) = self.resize_edge else {
            return false;
        };
        if overlay_active
            || window.is_maximized()
            || window.fullscreen().is_some()
            || !window.has_focus()
        {
            return false;
        }
        match window.drag_resize_window(edge.resize_direction()) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(%err, "drag_resize_window failed");
                false
            }
        }
    }

    /// Consume a physical key before egui-winit can filter it. The UI receives
    /// it from the lossless queue and decides whether it edits the chord.
    fn queue_raw_shortcut_key(
        &self,
        model: &mut Model,
        event: &egui_winit::winit::event::KeyEvent,
    ) -> bool {
        use egui_winit::winit::event::ElementState as WinitElementState;
        use egui_winit::winit::keyboard::PhysicalKey;
        let PhysicalKey::Code(code) = event.physical_key else {
            return false;
        };
        let active = model.shortcut_recording
            && !model.shortcut_text_focused
            && (model.shortcut_capture.is_some() || model.emergency_capture.is_some());
        if !active {
            return false;
        }
        let pressed = match event.state {
            WinitElementState::Pressed => true,
            WinitElementState::Released => false,
        };
        if pressed && event.repeat {
            return true;
        }
        if let Some(name) = platform::shortcut_key_name(code) {
            model.raw_shortcut_events.push((name.to_owned(), pressed));
        }
        true
    }

    fn record_raw_shortcut_key(&mut self, event: &egui_winit::winit::event::KeyEvent) -> bool {
        let consumed = self
            .model
            .lock()
            .map(|mut model| self.queue_raw_shortcut_key(&mut model, event))
            .unwrap_or(false);
        if consumed {
            self.request_repaint();
        }
        consumed
    }

    fn update_shortcut_inhibitor(&mut self) {
        let capturing = self
            .model
            .lock()
            .map(|model| {
                model.shortcut_recording
                    && !model.shortcut_text_focused
                    && (model.shortcut_capture.is_some() || model.emergency_capture.is_some())
            })
            .unwrap_or(false);
        self.capture_active = capturing;
        if !capturing {
            self.shortcuts.release();
            return;
        }
        let target = if self.shortcut_window.is_some() {
            self.shortcut_window
                .as_ref()
                .filter(|window| window.focused || window.window.has_focus())
                .map(|window| Arc::clone(&window.window))
        } else {
            self.window
                .as_ref()
                .filter(|window| self.focused || window.has_focus())
                .cloned()
        };
        match target {
            Some(window) => self.shortcuts.set_active(&window, true),
            None => self.shortcuts.release(),
        }
    }

    fn handle_accesskit(&mut self, event: egui_winit::accesskit_winit::Event) {
        if self
            .window
            .as_ref()
            .is_none_or(|window| window.id() != event.window_id)
        {
            return;
        }
        match event.window_event {
            egui_winit::accesskit_winit::WindowEvent::InitialTreeRequested => {
                self.egui_ctx.enable_accesskit();
                self.request_repaint();
            }
            egui_winit::accesskit_winit::WindowEvent::ActionRequested(request) => {
                if let Some(state) = self.egui_state.as_mut() {
                    state.on_accesskit_action_request(request);
                }
                self.request_repaint();
            }
            egui_winit::accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                self.egui_ctx.disable_accesskit();
            }
        }
    }
}

impl ApplicationHandler<ShellEvent> for WinitApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            self.request_repaint();
            return;
        }
        if let Err(err) = self.initialize(event_loop) {
            #[cfg(unix)]
            if self.app.is_native_wayland() && std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
                tracing::warn!(
                    %err,
                    "hardware OpenGL initialization failed; retrying with software rendering"
                );
                // SAFETY: initialization failed before a usable GUI context
                // was installed; the retry runs on the same GUI thread and
                // Mesa reads this before creating the replacement display.
                unsafe {
                    std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
                }
                if let Err(retry_err) = self.initialize(event_loop) {
                    tracing::error!(
                        %retry_err,
                        "limina-agent software OpenGL initialization failed"
                    );
                    event_loop.exit();
                }
                return;
            }
            tracing::error!(%err, "limina-agent window initialization failed");
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: ShellEvent) {
        match event {
            ShellEvent::Repaint(when) => self.schedule_repaint(when),
            ShellEvent::AccessKit(event) => self.handle_accesskit(event),
            #[cfg(target_os = "linux")]
            ShellEvent::ClipboardCardEvent(event) => self.handle_clipboard_card_event(event),
            #[cfg(target_os = "linux")]
            ShellEvent::ClipboardCardAvailable(available) => {
                self.clipboard_card_marker.set(available);
                if !available {
                    tracing::warn!(
                        "clipboard card surface unavailable; using desktop notifications"
                    );
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        mut event: WindowEvent,
    ) {
        let card_window = self.clipboard_card.as_ref().map(|card| card.window.clone());
        if card_window
            .as_ref()
            .is_some_and(|window| window.id() == window_id)
        {
            if matches!(event, WindowEvent::RedrawRequested) {
                if let Some(content) = self.clipboard_card_content.clone()
                    && let Some(event) = self.render_clipboard_card(&content)
                {
                    self.handle_clipboard_card_event(event);
                }
            } else {
                if let WindowEvent::ThemeChanged(theme) = &event {
                    self.system_dark = matches!(theme, winit::window::Theme::Dark);
                }
                if let Some(card) = self.clipboard_card.as_mut() {
                    let response = card.egui_state.on_window_event(&card.window, &event);
                    if response.repaint {
                        self.request_repaint();
                    }
                }
            }
            return;
        }
        if self
            .shortcut_window
            .as_ref()
            .is_some_and(|window| window.window.id() == window_id)
        {
            self.shortcut_window_event(event_loop, event);
            return;
        }
        if let Some(index) = self
            .overlays
            .iter()
            .position(|overlay| overlay.window.id() == window_id)
        {
            self.overlay_window_event(event_loop, index, event);
            return;
        }
        let Some(window) = self.window.as_ref().cloned() else {
            return;
        };
        if window.id() != window_id {
            return;
        }
        match &event {
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                self.modifiers = platform::update_shortcut_modifier_mask(
                    self.modifiers,
                    key_event.physical_key,
                    key_event.state,
                );
                if self.record_raw_shortcut_key(key_event) {
                    return;
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = Some(*position);
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_pos = None;
                self.resize_edge = None;
                window.set_cursor(egui_winit::winit::window::CursorIcon::Default);
            }
            WindowEvent::Focused(false) => {
                self.focused = false;
                self.modifiers = 0;
                self.cursor_pos = None;
                self.resize_edge = None;
                self.flush_pending_size_save();
            }
            WindowEvent::Focused(true) => {
                self.focused = true;
                self.request_repaint();
            }
            WindowEvent::ThemeChanged(theme) => {
                self.system_dark = matches!(theme, winit::window::Theme::Dark);
                self.request_repaint();
            }
            WindowEvent::HoveredFile(_)
            | WindowEvent::HoveredFileCancelled
            | WindowEvent::DroppedFile(_) => {
                self.request_repaint();
            }
            WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_) => {}
            _ => {}
        }
        match &event {
            WindowEvent::RedrawRequested => {
                self.draw(event_loop);
                return;
            }
            WindowEvent::CloseRequested => {
                self.flush_pending_size_save();
                self.viewport_info.events.push(egui::ViewportEvent::Close);
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            } => self.flush_pending_size_save(),
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    self.resize_gl(size.width, size.height);
                    self.remember_current_size(&window);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } if self.handle_resize_press(&window) => return,
            _ => {}
        }
        if let WindowEvent::MouseWheel { delta, phase, .. } = &mut event {
            let platform = if cfg!(windows) {
                ScrollPlatform::Windows
            } else if self.app.is_native_wayland() {
                ScrollPlatform::Wayland
            } else {
                ScrollPlatform::Other
            };
            let pixels_per_point = window.scale_factor() as f32 * self.egui_ctx.zoom_factor();
            let wheel_lines = if cfg!(windows) {
                system_wheel_scroll_lines()
            } else {
                WINDOWS_DEFAULT_WHEEL_LINES
            };
            *delta = self.scroll_normalizer.normalize(
                *delta,
                platform,
                pixels_per_point,
                wheel_lines,
                *phase,
                Instant::now(),
            );
        }
        if let Some(state) = self.egui_state.as_mut() {
            let response = state.on_window_event(&window, &event);
            if response.repaint {
                self.request_repaint();
            }
        }
        match event {
            WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::Focused(_)
            | WindowEvent::MouseInput { .. }
            | WindowEvent::Resized(_) => self.update_resize_cursor(&window),
            _ => {}
        }
        if matches!(event, WindowEvent::Focused(_)) {
            self.update_shortcut_inhibitor();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.sync_shortcut_window(event_loop);
        self.sync_clipboard_card(event_loop);
        self.sync_calibration_entry();
        #[cfg(windows)]
        if self.overlays.is_empty() {
            self.sync_window_visibility();
        }
        if self.overlay_frame_pending {
            self.overlay_frame_pending = false;
            if !self.overlays.is_empty() {
                self.draw_calibration_overlays(event_loop);
            }
        }
        let now = Instant::now();
        let mut control_flow = ControlFlow::Wait;
        if let Some(when) = self.pending_repaint {
            if when <= now {
                let mut redraw_requested = false;
                if let Some(child) = self.shortcut_window.as_ref() {
                    child.window.request_redraw();
                    redraw_requested = true;
                }
                if let Some(card) = self.clipboard_card.as_ref() {
                    card.window.request_redraw();
                    redraw_requested = true;
                }
                #[cfg(target_os = "linux")]
                if self.clipboard_card_content.is_some()
                    && let Some(card) = self.wayland_card.as_ref()
                {
                    card.wake();
                    redraw_requested = true;
                }
                if self.overlays.is_empty() {
                    if let Some(window) = self.window.as_ref() {
                        let model_visible =
                            self.model.lock().map(|model| model.visible).unwrap_or(true);
                        if main_window_should_redraw(
                            window.is_visible(),
                            model_visible,
                            self.pending_show,
                        ) {
                            window.request_redraw();
                            redraw_requested = true;
                        }
                    }
                } else {
                    for overlay in &mut self.overlays {
                        overlay.dirty = true;
                    }
                    if let Some(overlay) = self.overlays.first() {
                        // Painting one window renders every dirty overlay
                        // surface, so one redraw request covers the frame.
                        overlay.window.request_redraw();
                        redraw_requested = true;
                    }
                }
                self.pending_repaint = None;
                if redraw_requested {
                    control_flow = ControlFlow::Poll;
                }
            } else {
                control_flow = ControlFlow::WaitUntil(when);
            }
        }
        if self
            .pending_size_save
            .is_some_and(|deadline| deadline <= now)
        {
            self.flush_pending_size_save();
        }
        let mut next = match control_flow {
            ControlFlow::WaitUntil(deadline) => Some(deadline),
            _ => None,
        };
        if let Some(deadline) = self.pending_size_save {
            next = Some(next.map_or(deadline, |current| current.min(deadline)));
        }
        if !matches!(control_flow, ControlFlow::Poll) {
            control_flow = match next {
                Some(deadline) => ControlFlow::WaitUntil(deadline),
                None => ControlFlow::Wait,
            };
        }
        event_loop.set_control_flow(control_flow);
    }
}

impl Drop for WinitApp {
    fn drop(&mut self) {
        self.shortcuts.release();
        self.flush_pending_size_save();
        self.teardown_shortcut_window();
        self.teardown_clipboard_card();
        self.teardown_overlays();
        if let Some(gl) = self.gl.as_mut() {
            gl.painter.destroy();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    #[cfg(windows)]
    if args.clipboard_worker {
        return platform::run_clipboard_worker(
            args.control_socket.clone(),
            args.shutdown_pipe.clone(),
        );
    }
    #[cfg(not(windows))]
    if args.clipboard_worker {
        return Err("--clipboard-worker is supported only on Windows builds".into());
    }
    #[cfg(windows)]
    enable_per_monitor_v2();
    let log = init_logging();
    #[cfg(not(unix))]
    if args.software_gl {
        return Err("--software-gl is supported only on Linux/Unix builds".into());
    }
    let has_wayland = cfg!(unix) && std::env::var_os("WAYLAND_DISPLAY").is_some();
    // Native Wayland is the default on Wayland sessions; --x11 selects
    // X11/XWayland explicitly. Native Wayland + software GL is the stable path
    // on KDE/KMS; X11 remains available where its GL stack works.
    let BackendSelection {
        use_x11,
        native_wayland,
    } = select_backend(cfg!(unix), args.x11, has_wayland);
    #[cfg(unix)]
    if use_x11 && std::env::var_os("WINIT_UNIX_BACKEND").is_none() {
        // SAFETY: this runs before any GUI thread is started; winit reads the
        // backend override during initialization.
        unsafe {
            std::env::set_var("WINIT_UNIX_BACKEND", "x11");
        }
    }
    #[cfg(unix)]
    if args.software_gl && std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
        // Explicit opt-in to software rendering; hardware GL is the default
        // and initialize() retries with software rendering on failure.
        // SAFETY: no GUI or rendering thread has started yet.
        unsafe {
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
        }
    }
    let software_gl = args.software_gl || std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_some();
    tracing::info!(
        version = env!("LIMINA_VERSION_DISPLAY"),
        log = %log.display(),
        session = ?std::env::var_os("XDG_SESSION_TYPE"),
        wayland = ?std::env::var_os("WAYLAND_DISPLAY"),
        display = ?std::env::var_os("DISPLAY"),
        backend = if use_x11 { "x11" } else if native_wayland { "wayland" } else { "native" },
        software_gl,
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
    if autostart && !settings.autostart {
        // Adopt a package-created login entry without re-running the
        // privileged service-startup mutation on every launch.
        settings.autostart = true;
        let _ = settings.save();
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
    let normal_window_size = settings.window_size_points();
    let model = Arc::new(Mutex::new(Model {
        visible: wants_window,
        view: start_view,
        windows_service_installed,
        normal_window_size,
        ..Model::default()
    }));
    let (actions, receiver) = mpsc::unbounded_channel::<Action>();
    if let instance::Instance::Primary(listener) = instance {
        instance::serve(listener, actions.clone());
    }
    let event_loop = EventLoop::<ShellEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let egui_ctx = egui::Context::default();
    let repaint_proxy = proxy.clone();
    egui_ctx.set_request_repaint_callback(move |info| {
        if info.viewport_id == egui::ViewportId::ROOT {
            let _ = repaint_proxy.send_event(ShellEvent::Repaint(Instant::now() + info.delay));
        }
    });
    AgentApp::install_style(&egui_ctx);
    egui_ctx.options_mut(|options| {
        options.input_options.line_scroll_speed = LINE_SCROLL_SPEED;
    });
    let wake_proxy = proxy.clone();
    let repaint: Arc<Mutex<Option<crate::model::RepaintHandle>>> = Arc::new(Mutex::new(Some(
        crate::model::RepaintHandle::new(egui_ctx.clone(), move || {
            // The egui callback can be suppressed by its cached repaint
            // delay while the main window is hidden. Wake the event loop
            // directly so overlay-only frames and calibration reveal still run.
            let _ = wake_proxy.send_event(ShellEvent::Repaint(Instant::now()));
        }),
    )));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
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
        repaint,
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
    let mut shell = WinitApp::new(
        egui_ctx,
        proxy,
        model,
        actions,
        log,
        settings,
        initially_visible,
        native_wayland,
    );
    let result = event_loop.run_app(&mut shell);
    if let Err(err) = &result {
        tracing::error!(%err, "limina-agent exited with an error");
    }
    result.map_err(Into::into)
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

#[cfg(test)]
mod tests {
    use super::{
        Args, BackendSelection, LINE_SCROLL_SPEED, MonitorRect, MouseScrollDelta, PhysicalPosition,
        ScrollNormalizer, ScrollPlatform, TouchPhase, WINDOWS_DEFAULT_WHEEL_LINES,
        clipboard_card_position, clipboard_card_retry_due, effective_wheel_lines,
        hidden_window_should_show, main_window_should_redraw, monitor_for_output,
        scroll_delta_logical_points, select_backend, shortcut_window_dimensions,
        should_render_overlay,
    };
    use crate::ui::views::calibration_overlay::{OverlayFingerprint, OverlayFrameState};
    use clap::Parser;
    use std::time::{Duration, Instant};

    #[test]
    fn unchanged_overlay_fingerprint_skips_render() {
        let frame = OverlayFrameState {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0)),
            pixels_per_point: 1.0,
            top_avoid: None,
            local_drafts: Vec::new(),
            effective_rays: None,
            cursor: None,
            pointer: None,
            active: Vec::new(),
            visual_hovered: Vec::new(),
            bar_notice: None,
        };
        let first = OverlayFingerprint {
            frame: frame.clone(),
            theme: crate::settings::ThemePreference::System,
            system_dark: false,
        };
        assert!(!should_render_overlay(Some(&first), &first));
        assert!(should_render_overlay(None, &first));
        let mut theme_changed = first.clone();
        theme_changed.theme = crate::settings::ThemePreference::Dark;
        assert!(should_render_overlay(Some(&first), &theme_changed));
        let mut notice_changed = first.clone();
        notice_changed.frame.bar_notice = Some("changed".to_owned());
        assert!(should_render_overlay(Some(&first), &notice_changed));
        let mut hover_changed = first.clone();
        hover_changed.frame.visual_hovered = vec![Some(crate::model::CalibrationDrag::Start)];
        assert!(should_render_overlay(Some(&first), &hover_changed));
    }

    #[test]
    fn wheel_line_delta_moves_about_110_to_120_logical_pixels() {
        assert_eq!(LINE_SCROLL_SPEED, 40.0);
        let now = Instant::now();
        let notch = MouseScrollDelta::LineDelta(0.0, 1.0);
        let mut normalizer = ScrollNormalizer::default();
        let wayland = normalizer.normalize(
            notch,
            ScrollPlatform::Wayland,
            1.0,
            3,
            TouchPhase::Moved,
            now,
        );
        let (_, wayland_y) = scroll_delta_logical_points(wayland, 1.0);
        assert!(
            (100.0..=120.0).contains(&wayland_y),
            "Wayland line notch moved {wayland_y}px"
        );
        let windows = normalizer.normalize(
            notch,
            ScrollPlatform::Windows,
            1.0,
            3,
            TouchPhase::Moved,
            now,
        );
        let (_, windows_y) = scroll_delta_logical_points(windows, 1.0);
        assert!(
            (100.0..=120.0).contains(&windows_y),
            "Windows 3-line notch moved {windows_y}px"
        );
        let windows_five = normalizer.normalize(
            notch,
            ScrollPlatform::Windows,
            1.0,
            5,
            TouchPhase::Moved,
            now,
        );
        let (_, windows_five_y) = scroll_delta_logical_points(windows_five, 1.0);
        assert_eq!(windows_five_y, 200.0);
        assert_eq!(effective_wheel_lines(0), WINDOWS_DEFAULT_WHEEL_LINES);
        assert_eq!(effective_wheel_lines(u32::MAX), WINDOWS_DEFAULT_WHEEL_LINES);
    }

    #[test]
    fn wayland_pixel_steps_are_compensated_without_accelerating_touchpads() {
        let now = Instant::now();
        for step in [10.0, 15.0, 20.0, 30.0, 40.0] {
            let mut normalizer = ScrollNormalizer::default();
            let delta = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -step));
            let normalized = normalizer.normalize(
                delta,
                ScrollPlatform::Wayland,
                1.0,
                3,
                TouchPhase::Moved,
                now,
            );
            let (_, y) = scroll_delta_logical_points(normalized, 1.0);
            assert!(
                (100.0..=120.0).contains(&y.abs()),
                "isolated Wayland {step}pt step moved {y}px"
            );
        }
        for ppp in [1.0_f32, 1.25, 1.5] {
            let mut normalizer = ScrollNormalizer::default();
            let delta =
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -15.0 * f64::from(ppp)));
            let normalized = normalizer.normalize(
                delta,
                ScrollPlatform::Wayland,
                ppp,
                3,
                TouchPhase::Moved,
                now,
            );
            let (_, y) = scroll_delta_logical_points(normalized, ppp);
            assert!(
                (100.0..=120.0).contains(&y.abs()),
                "Wayland pixel notch at {ppp}× moved {y}px"
            );
        }
        let mut normalizer = ScrollNormalizer::default();
        for (offset_ms, step, phase) in [
            (0, 15.0, TouchPhase::Started),
            (8, 30.0, TouchPhase::Moved),
            (17, 24.0, TouchPhase::Moved),
            (26, 18.0, TouchPhase::Ended),
        ] {
            let delta = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -step));
            let normalized = normalizer.normalize(
                delta,
                ScrollPlatform::Wayland,
                1.0,
                3,
                phase,
                now + Duration::from_millis(offset_ms),
            );
            assert_eq!(
                normalized, delta,
                "touchpad frame {step}pt at {offset_ms}ms must pass through"
            );
        }
        let fine = MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.5, -2.0));
        let mut normalizer = ScrollNormalizer::default();
        let normalized = normalizer.normalize(
            fine,
            ScrollPlatform::Wayland,
            1.0,
            3,
            TouchPhase::Moved,
            now,
        );
        assert_eq!(normalized, fine, "fine touchpad stream must pass through");
        for platform in [ScrollPlatform::Other, ScrollPlatform::Windows] {
            let normalized = normalizer.normalize(fine, platform, 1.0, 3, TouchPhase::Moved, now);
            assert_eq!(normalized, fine);
        }
    }

    #[test]
    fn hidden_window_reveals_only_when_the_model_is_visible() {
        assert!(hidden_window_should_show(true, Some(false)));
        assert!(!hidden_window_should_show(false, Some(false)));
        assert!(!hidden_window_should_show(true, Some(true)));
        assert!(!hidden_window_should_show(true, None));
    }

    #[test]
    fn hidden_main_window_skips_redraw_until_shown_or_changed() {
        assert!(!main_window_should_redraw(Some(false), false, false));
        assert!(main_window_should_redraw(Some(true), false, false));
        assert!(main_window_should_redraw(Some(false), true, false));
        assert!(main_window_should_redraw(Some(false), false, true));
        assert!(main_window_should_redraw(None, false, false));
    }

    #[test]
    fn clipboard_card_retry_waits_for_an_explicit_deadline() {
        let now = Instant::now();
        assert!(!clipboard_card_retry_due(None, now));
        assert!(!clipboard_card_retry_due(
            Some(now + Duration::from_secs(1)),
            now
        ));
        assert!(clipboard_card_retry_due(Some(now), now));
        assert!(!clipboard_card_retry_due(
            None,
            now + Duration::from_secs(30)
        ));
    }

    #[test]
    fn clipboard_card_anchors_to_the_bottom_right_of_its_area() {
        assert_eq!(
            clipboard_card_position((0, 0), (1920, 1040), 1.0, 184),
            (1920 - 380 - 16, 1040 - 184 - 16)
        );
        assert_eq!(
            clipboard_card_position((0, 0), (3840, 2080), 2.0, 184),
            (3840 - 760 - 32, 2080 - 368 - 32)
        );
        assert_eq!(
            clipboard_card_position((0, 0), (1920, 1040), 1.0, 320),
            (1920 - 380 - 16, 1040 - 320 - 16)
        );
    }

    #[test]
    fn backend_selection_keeps_native_wayland_default_and_x11_override() {
        assert_eq!(
            select_backend(true, false, true),
            BackendSelection {
                use_x11: false,
                native_wayland: true,
            }
        );
        assert_eq!(
            select_backend(true, true, true),
            BackendSelection {
                use_x11: true,
                native_wayland: false,
            }
        );
        assert_eq!(
            select_backend(true, false, false),
            BackendSelection {
                use_x11: false,
                native_wayland: false,
            }
        );
        assert_eq!(
            select_backend(false, true, true),
            BackendSelection {
                use_x11: false,
                native_wayland: false,
            }
        );
    }

    #[test]
    fn agent_args_do_not_expose_the_unimplemented_wayland_override() {
        let args = Args::try_parse_from(["limina-agent"]).expect("default args");
        assert!(!args.x11);
        assert!(Args::try_parse_from(["limina-agent", "--x11"]).is_ok());
        assert!(Args::try_parse_from(["limina-agent", "--software-gl"]).is_ok());
        assert!(Args::try_parse_from(["limina-agent", "--hardware-gl"]).is_err());
        assert!(
            Args::try_parse_from(["limina-agent", "--wayland"]).is_err(),
            "the removed --wayland flag must not parse"
        );
    }

    #[test]
    fn clipboard_worker_flag_accepts_an_explicit_control_socket() {
        let args = Args::try_parse_from([
            "limina-agent",
            "--clipboard-worker",
            "--control-socket",
            r"\\.\pipe\limina-control-user",
            "--shutdown-pipe",
            r"\\.\pipe\limina-clipboard-shutdown-1",
        ])
        .expect("worker args");
        assert!(args.clipboard_worker);
        assert_eq!(
            args.control_socket.as_deref(),
            Some(std::path::Path::new(r"\\.\pipe\limina-control-user"))
        );
        assert_eq!(
            args.shutdown_pipe.as_deref(),
            Some(std::path::Path::new(
                r"\\.\pipe\limina-clipboard-shutdown-1"
            ))
        );
    }

    #[test]
    fn shortcut_window_targets_960x620_and_rejects_small_displays() {
        assert_eq!(
            shortcut_window_dimensions(1920.0, 1080.0),
            Some((960.0, 620.0))
        );
        assert_eq!(
            shortcut_window_dimensions(900.0, 600.0),
            Some((900.0, 600.0))
        );
        assert_eq!(
            shortcut_window_dimensions(920.0, 540.0),
            Some((920.0, 540.0))
        );
        assert_eq!(shortcut_window_dimensions(899.0, 1080.0), None);
        assert_eq!(shortcut_window_dimensions(1920.0, 539.0), None);
    }

    #[test]
    fn mixed_dpi_monitor_matching_uses_logical_geometry() {
        let output = limina_proto::OutputAnnounce {
            id: 0,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let monitors = [
            MonitorRect {
                logical_x: 0.0,
                logical_y: 0.0,
                logical_width: 2560.0,
                logical_height: 1440.0,
                physical_x: 0,
                physical_y: 0,
                physical_width: 5120,
                physical_height: 2880,
            },
            MonitorRect {
                logical_x: -1920.0,
                logical_y: 0.0,
                logical_width: 1920.0,
                logical_height: 1080.0,
                physical_x: -1920,
                physical_y: 0,
                physical_width: 1920,
                physical_height: 1080,
            },
        ];
        let matched = monitor_for_output(&output, &monitors).expect("left monitor");
        assert_eq!(matched.physical_x, -1920);
        assert_eq!(matched.physical_width, 1920);
    }
}
