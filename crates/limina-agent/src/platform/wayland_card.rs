//! Non-activating Wayland layer-shell clipboard card rendered with egui/EGL.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::num::NonZeroU32;
use std::ptr::NonNull;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use egui_winit::winit::event_loop::EventLoopProxy;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::{ContextAttributesBuilder, NotCurrentGlContext as _, PossiblyCurrentContext};
use glutin::display::{DisplayApiPreference, GetGlDisplay as _, GlDisplay as _};
use glutin::prelude::*;
use glutin::surface::{Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::reexports::calloop::channel::{
    Channel, Event as ChannelEvent, Sender as ChannelSender,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, registry_handlers,
};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_pointer, wl_seat, wl_surface};
use wayland_client::{Connection, Proxy, QueueHandle};

use crate::ShellEvent;
use crate::settings::ThemePreference;
use crate::ui::views::clipboard_card::{
    CARD_WIDTH_U32, CardContent, card_height_u32, clipboard_card_ui,
};

const CARD_NAMESPACE: &str = "limina-clipboard-card";
const CARD_MARGIN: i32 = 16;
const CARD_BOTTOM_MARGIN: i32 = 56;

pub(crate) enum CardCommand {
    Show {
        content: CardContent,
        theme: ThemePreference,
        system_dark: bool,
    },
    Hide,
    Repaint,
    Shutdown,
}

pub(crate) struct WaylandCard {
    commands: ChannelSender<CardCommand>,
    thread: Option<JoinHandle<()>>,
}

impl WaylandCard {
    pub(crate) fn spawn(proxy: EventLoopProxy<ShellEvent>) -> Self {
        let (commands, channel) = calloop::channel::channel();
        let thread = thread::Builder::new()
            .name("limina-clipboard-card".to_owned())
            .spawn(move || {
                if let Err(err) = run(channel, proxy.clone()) {
                    tracing::warn!(%err, "Wayland clipboard card unavailable");
                    let _ = proxy.send_event(ShellEvent::ClipboardCardAvailable(false));
                }
            })
            .ok();
        Self { commands, thread }
    }

    pub(crate) fn show(&self, content: CardContent, theme: ThemePreference, system_dark: bool) {
        let _ = self.commands.send(CardCommand::Show {
            content,
            theme,
            system_dark,
        });
    }

    pub(crate) fn hide(&self) {
        let _ = self.commands.send(CardCommand::Hide);
    }

    pub(crate) fn wake(&self) {
        let _ = self.commands.send(CardCommand::Repaint);
    }
}

impl Drop for WaylandCard {
    fn drop(&mut self) {
        let _ = self.commands.send(CardCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct EglState {
    painter: Option<egui_glow::Painter>,
    surface: Option<Surface<WindowSurface>>,
    context: PossiblyCurrentContext,
    config: glutin::config::Config,
    display: glutin::display::Display,
    size: (u32, u32),
}

struct CardSurface {
    layer: LayerSurface,
    configured: bool,
    width: u32,
    height: u32,
}

struct CardState {
    conn: Connection,
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    qh: QueueHandle<CardState>,
    proxy: EventLoopProxy<ShellEvent>,
    content: Option<CardContent>,
    theme: ThemePreference,
    system_dark: bool,
    surface: Option<CardSurface>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_pos: Option<egui::Pos2>,
    egui_ctx: Option<egui::Context>,
    egl: Option<EglState>,
    scale: i32,
    events: Vec<egui::Event>,
    started: Instant,
    dirty: bool,
    shutdown: bool,
    available_sent: Option<bool>,
    surface_retry_at: Option<Instant>,
    entered_output: Option<wl_output::WlOutput>,
}

fn run(commands: Channel<CardCommand>, proxy: EventLoopProxy<ShellEvent>) -> Result<(), String> {
    let conn = Connection::connect_to_env()
        .map_err(|err| format!("cannot connect to Wayland display: {err}"))?;
    let (globals, event_queue) = registry_queue_init::<CardState>(&conn)
        .map_err(|err| format!("Wayland registry failed: {err}"))?;
    let qh = event_queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|err| format!("wl_compositor unavailable: {err}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|err| format!("zwlr_layer_shell_v1 unavailable: {err}"))?;
    let output_state = OutputState::new(&globals, &qh);
    let seat_state = SeatState::new(&globals, &qh);
    let display_ptr = conn.backend().display_ptr();
    let Some(display_ptr) = NonNull::new(display_ptr.cast()) else {
        return Err("Wayland display pointer unavailable".to_owned());
    };
    let raw_display = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display_ptr));
    // SAFETY: display_ptr belongs to the live Wayland connection owned by this
    // worker thread for the lifetime of the EGL display.
    let display = unsafe { glutin::display::Display::new(raw_display, DisplayApiPreference::Egl) }
        .map_err(|err| format!("EGL display unavailable: {err}"))?;
    let template = ConfigTemplateBuilder::new()
        .with_transparency(true)
        .with_alpha_size(8);
    // SAFETY: display is live and template describes the requested config.
    let config = unsafe { display.find_configs(template.build()) }
        .map_err(|err| format!("EGL config query failed: {err}"))?
        .max_by_key(|config| {
            (
                config.supports_transparency() == Some(true),
                config.alpha_size() > 0,
                config.num_samples() == 0,
                config.alpha_size(),
            )
        })
        .ok_or_else(|| "no matching EGL config".to_owned())?;
    let context_attributes = ContextAttributesBuilder::new().build(None);
    // SAFETY: display and config are live EGL objects on this thread.
    let context = unsafe { display.create_context(&config, &context_attributes) }
        .map_err(|err| format!("EGL context creation failed: {err}"))?
        .treat_as_possibly_current();
    let mut state = CardState {
        conn,
        registry_state: RegistryState::new(&globals),
        output_state,
        seat_state,
        compositor,
        layer_shell,
        qh,
        proxy: proxy.clone(),
        content: None,
        theme: ThemePreference::System,
        system_dark: false,
        surface: None,
        pointer: None,
        pointer_pos: None,
        egui_ctx: None,
        egl: Some(EglState {
            display,
            config,
            context,
            surface: None,
            painter: None,
            size: (0, 0),
        }),
        scale: 1,
        events: Vec::new(),
        started: Instant::now(),
        dirty: false,
        shutdown: false,
        available_sent: None,
        surface_retry_at: None,
        entered_output: None,
    };
    state.set_available(true);
    let mut event_loop = calloop::EventLoop::<CardState>::try_new()
        .map_err(|err| format!("card event loop failed: {err}"))?;
    smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource::new(
        state.conn.clone(),
        event_queue,
    )
    .insert(event_loop.handle())
    .map_err(|err| format!("card Wayland source failed: {}", err.error))?;
    event_loop
        .handle()
        .insert_source(
            commands,
            |event, &mut (), state: &mut CardState| match event {
                ChannelEvent::Msg(command) => state.handle_command(command),
                ChannelEvent::Closed => state.shutdown = true,
            },
        )
        .map_err(|err| format!("card command source failed: {}", err.error))?;
    loop {
        let timeout = state.next_timeout();
        event_loop
            .dispatch(timeout, &mut state)
            .map_err(|err| format!("card Wayland dispatch failed: {err}"))?;
        if !state.tick() {
            break;
        }
    }
    Ok(())
}

impl Drop for CardState {
    fn drop(&mut self) {
        self.destroy_surface();
        self.egui_ctx = None;
        self.egl = None;
    }
}

impl CardState {
    fn set_available(&mut self, available: bool) {
        if self.available_sent == Some(available) {
            return;
        }
        self.available_sent = Some(available);
        let _ = self
            .proxy
            .send_event(ShellEvent::ClipboardCardAvailable(available));
    }

    fn output_scale(&self) -> i32 {
        self.entered_output
            .as_ref()
            .and_then(|output| self.output_state.info(output))
            .or_else(|| {
                self.output_state
                    .outputs()
                    .next()
                    .and_then(|output| self.output_state.info(&output))
            })
            .map(|info| info.scale_factor.max(1))
            .unwrap_or(1)
    }

    fn handle_command(&mut self, command: CardCommand) {
        match command {
            CardCommand::Show {
                content,
                theme,
                system_dark,
            } => {
                self.content = Some(content);
                self.theme = theme;
                self.system_dark = system_dark;
                self.dirty = true;
                self.sync_surface_height();
            }
            CardCommand::Hide => {
                self.content = None;
                self.dirty = false;
                self.surface_retry_at = None;
                self.destroy_surface();
            }
            CardCommand::Repaint => {
                if self.content.is_some() {
                    self.dirty = true;
                }
            }
            CardCommand::Shutdown => {
                self.shutdown = true;
            }
        }
    }

    fn next_timeout(&self) -> Option<Duration> {
        if self.shutdown || (self.dirty && self.content.is_some()) {
            return Some(Duration::ZERO);
        }
        if self.content.is_some() && self.surface.is_none() && self.surface_retry_at.is_none() {
            return Some(Duration::ZERO);
        }
        self.surface_retry_at
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn tick(&mut self) -> bool {
        if self.shutdown {
            return false;
        }
        let now = Instant::now();
        if self.content.is_some()
            && self.surface.is_none()
            && self.surface_retry_at.is_none_or(|at| now >= at)
        {
            self.surface_retry_at = None;
            let height = self.content.as_ref().map_or(0, card_height_u32);
            self.create_surface(height);
        }
        if self.dirty && self.content.is_some() {
            self.dirty = false;
            if let Err(err) = self.render() {
                tracing::warn!(%err, "Wayland clipboard card frame failed");
                self.destroy_surface();
                self.surface_retry_at = Some(Instant::now() + Duration::from_millis(500));
                self.set_available(false);
            }
        }
        true
    }

    fn sync_surface_height(&mut self) {
        let Some(height) = self.content.as_ref().map(card_height_u32) else {
            return;
        };
        let changed = self.surface.as_mut().is_some_and(|card| {
            if card.height == height {
                return false;
            }
            card.height = height;
            card.layer.set_size(CARD_WIDTH_U32, height);
            card.layer.commit();
            true
        });
        if changed {
            self.dirty = true;
        }
    }

    fn create_surface(&mut self, height: u32) {
        if self.surface.is_some() {
            return;
        }
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some(CARD_NAMESPACE),
            None,
        );
        layer.set_anchor(Anchor::BOTTOM | Anchor::RIGHT);
        layer.set_margin(0, CARD_MARGIN, CARD_BOTTOM_MARGIN, 0);
        layer.set_size(CARD_WIDTH_U32, height);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        self.surface = Some(CardSurface {
            layer,
            configured: false,
            width: CARD_WIDTH_U32,
            height,
        });
    }

    fn destroy_surface(&mut self) {
        if let Some(egl) = self.egl.as_mut() {
            if let Some(surface) = egl.surface.as_ref() {
                let _ = egl.context.make_current(surface);
            }
            if let Some(mut painter) = egl.painter.take() {
                painter.destroy();
            }
            egl.surface = None;
        }
        self.egui_ctx = None;
        if let Some(surface) = self.surface.take() {
            drop(surface);
        }
        let _ = self.conn.flush();
    }

    fn ensure_egl_surface(&mut self) -> Result<(), String> {
        let Some(card) = self.surface.as_ref() else {
            return Ok(());
        };
        let scale = self.output_scale();
        self.scale = scale;
        let width = card
            .width
            .saturating_mul(scale.max(1).cast_unsigned())
            .max(1);
        let height = card
            .height
            .saturating_mul(scale.max(1).cast_unsigned())
            .max(1);
        let surface_ptr = card.layer.wl_surface().id().as_ptr();
        let Some(surface_ptr) = NonNull::new(surface_ptr.cast()) else {
            return Err("card wl_surface is unavailable".to_owned());
        };
        let raw_window = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface_ptr));
        let egl = self.egl.as_mut().ok_or("EGL state unavailable")?;
        if egl.surface.is_none() {
            let width = NonZeroU32::new(width).unwrap_or(NonZeroU32::MIN);
            let height = NonZeroU32::new(height).unwrap_or(NonZeroU32::MIN);
            let attributes =
                SurfaceAttributesBuilder::<WindowSurface>::new().build(raw_window, width, height);
            // SAFETY: raw_window points to the live layer-shell wl_surface and
            // the EGL display belongs to the same Wayland connection.
            let surface = unsafe { egl.display.create_window_surface(&egl.config, &attributes) }
                .map_err(|err| format!("card EGL surface failed: {err}"))?;
            let _ = surface.set_swap_interval(&egl.context, SwapInterval::DontWait);
            egl.surface = Some(surface);
            egl.size = (width.get(), height.get());
        } else if egl.size != (width, height)
            && let Some(surface) = egl.surface.as_ref()
        {
            surface.resize(
                &egl.context,
                NonZeroU32::new(width).unwrap_or(NonZeroU32::MIN),
                NonZeroU32::new(height).unwrap_or(NonZeroU32::MIN),
            );
            egl.size = (width, height);
        }
        let surface = egl.surface.as_ref().ok_or("card EGL surface missing")?;
        egl.context
            .make_current(surface)
            .map_err(|err| format!("card EGL make-current failed: {err}"))?;
        if egl.painter.is_none() {
            let display = egl.config.display();
            // SAFETY: the EGL context is current on this thread and the loader
            // queries the live GL display that created it.
            let glow_context = Arc::new(unsafe {
                glow::Context::from_loader_function_cstr(move |symbol| {
                    display.get_proc_address(symbol) as *const _
                })
            });
            let painter = egui_glow::Painter::new(glow_context, "", None, true)
                .map_err(|err| format!("card painter failed: {err}"))?;
            egl.painter = Some(painter);
        }
        if self.egui_ctx.is_none() {
            let ctx = egui::Context::default();
            crate::ui::AgentApp::install_style(&ctx);
            ctx.set_pixels_per_point(scale as f32);
            let proxy = self.proxy.clone();
            ctx.set_request_repaint_callback(move |info| {
                let _ = proxy.send_event(ShellEvent::Repaint(Instant::now() + info.delay));
            });
            self.egui_ctx = Some(ctx);
        }
        if let Some(ctx) = self.egui_ctx.as_ref() {
            crate::ui::apply_theme_for_context(ctx, self.theme, self.system_dark);
            ctx.set_pixels_per_point(scale as f32);
        }
        if let Some(card) = self.surface.as_ref() {
            card.layer.wl_surface().set_buffer_scale(scale);
        }
        Ok(())
    }

    fn render(&mut self) -> Result<(), String> {
        let Some(content) = self.content.clone() else {
            return Ok(());
        };
        let Some((configured, card_width, card_height)) = self
            .surface
            .as_ref()
            .map(|card| (card.configured, card.width, card.height))
        else {
            return Ok(());
        };
        if !configured {
            return Ok(());
        }
        self.ensure_egl_surface()?;
        let Some(ctx) = self.egui_ctx.as_ref() else {
            return Ok(());
        };
        let card_size = egui::vec2(card_width as f32, card_height as f32);
        let mut raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, card_size)),
            time: Some(self.started.elapsed().as_secs_f64()),
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw_input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(self.scale as f32),
                inner_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, card_size)),
                focused: Some(true),
                ..Default::default()
            },
        );
        let mut event = None;
        let full_output = ctx.run(raw_input, |ctx| {
            event = clipboard_card_ui(ctx, &content);
        });
        let primitives = ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
        let width = card_width
            .saturating_mul(self.scale.max(1).cast_unsigned())
            .max(1);
        let height = card_height
            .saturating_mul(self.scale.max(1).cast_unsigned())
            .max(1);
        let egl = self.egl.as_mut().ok_or("EGL state unavailable")?;
        let surface = egl.surface.as_ref().ok_or("card EGL surface missing")?;
        egl.context
            .make_current(surface)
            .map_err(|err| format!("card EGL make-current failed: {err}"))?;
        if let Some(painter) = egl.painter.as_mut() {
            painter.clear([width, height], [0.0, 0.0, 0.0, 0.0]);
            painter.paint_and_update_textures(
                [width, height],
                full_output.pixels_per_point,
                &primitives,
                &full_output.textures_delta,
            );
        }
        surface
            .swap_buffers(&egl.context)
            .map_err(|err| format!("card EGL swap failed: {err}"))?;
        self.set_available(true);
        if let Some(event) = event {
            let _ = self.proxy.send_event(ShellEvent::ClipboardCardEvent(event));
        }
        Ok(())
    }

    fn push_pointer(&mut self, event: egui::Event) {
        self.events.push(event);
        self.dirty = true;
    }
}

impl CompositorHandler for CardState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
        self.dirty = true;
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if self
            .surface
            .as_ref()
            .is_some_and(|card| card.layer.wl_surface() == surface)
        {
            self.entered_output = Some(output.clone());
            self.dirty = true;
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if self
            .surface
            .as_ref()
            .is_some_and(|card| card.layer.wl_surface() == surface)
            && self
                .entered_output
                .as_ref()
                .is_some_and(|current| current == output)
        {
            self.entered_output = None;
            self.dirty = true;
        }
    }
}

impl OutputHandler for CardState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.dirty = true;
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl SeatHandler for CardState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            match self.seat_state.get_pointer(qh, &seat) {
                Ok(pointer) => self.pointer = Some(pointer),
                Err(err) => tracing::warn!(%err, "Wayland card pointer unavailable"),
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
        self.pointer = None;
    }
}

impl LayerShellHandler for CardState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        if self
            .surface
            .as_ref()
            .is_some_and(|surface| surface.layer == *layer)
        {
            self.destroy_surface();
            self.surface_retry_at = Some(Instant::now() + Duration::from_millis(500));
            self.set_available(false);
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        _configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if surface.layer != *layer {
            return;
        }
        surface.configured = true;
        self.dirty = true;
    }
}

impl PointerHandler for CardState {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(card) = self.surface.as_ref() else {
            return;
        };
        let card_surface = card.layer.wl_surface().id();
        for event in events {
            if event.surface.id() != card_surface {
                continue;
            }
            let pos = egui::pos2(
                pointer_coordinate(event.position.0),
                pointer_coordinate(event.position.1),
            );
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.pointer_pos = Some(pos);
                    self.push_pointer(egui::Event::PointerMoved(pos));
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_pos = None;
                    self.push_pointer(egui::Event::PointerGone);
                }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    self.pointer_pos = Some(pos);
                    self.push_pointer(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    self.pointer_pos = Some(pos);
                    self.push_pointer(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                PointerEventKind::Press { .. }
                | PointerEventKind::Release { .. }
                | PointerEventKind::Axis { .. } => {}
            }
        }
    }
}

impl ProvidesRegistryState for CardState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "compositor pointer coordinates are local card values that fit in f32"
)]
fn pointer_coordinate(value: f64) -> f32 {
    value as f32
}

delegate_compositor!(CardState);
delegate_output!(CardState);
delegate_seat!(CardState);
delegate_pointer!(CardState);
delegate_layer!(CardState);
delegate_registry!(CardState);
