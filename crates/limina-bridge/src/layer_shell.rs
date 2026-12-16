//! Wayland layer-shell bridge.
//! Each output gets transparent one-logical-pixel bars on its outer edges.
//! Bars on internal seams between adjacent outputs are omitted, so the pointer
//! can only trigger a handoff at the real workspace boundary. The blocking
//! Wayland event loop runs on its own thread; a stop flag lets the async
//! dispatcher end it on SIGINT/SIGTERM, and an RAII guard restores the cursor.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use smithay_client_toolkit::globals::GlobalData;
use smithay_client_toolkit::reexports::calloop::EventLoop;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport, wp_viewporter,
};
use smithay_client_toolkit::seat::{
    Capability, SeatHandler, SeatState,
    pointer::{
        CursorIcon, PointerData, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec,
        ThemedPointer,
    },
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shm::{Shm, ShmHandler, raw::RawPool},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::ObjectId,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
};

use crate::control::{ControlLink, StatusConnection, read_status};
use crate::x11::{EdgeGate, EdgeHit};
use crate::{edge_cancel_payload, edge_payload, screens_payload};

/// The event loop wakes at least this often to service status polls, edge
/// repeats, and the shutdown flag.
const TICK: Duration = Duration::from_millis(16);
const STATUS_POLL: Duration = Duration::from_millis(50);
const REBUILD_THROTTLE: Duration = Duration::from_millis(100);
const REPORT_RETRY: Duration = Duration::from_millis(1000);
const EDGE_REQUEST_TIMEOUT: Duration = Duration::from_millis(1_500);
const STATUS_MISS_LIMIT: u8 = 2;
const NAMESPACE: &str = "limina-edge";

/// Edges may be reported one logical pixel off due to fractional scaling.
const SEAM_TOLERANCE: i32 = 1;

/// Typed failure from the layer-shell backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayerShellError {
    /// The session cannot provide a layer-shell surface.
    Unavailable(String),
    /// The session was usable but the backend failed later.
    Runtime(String),
}

impl fmt::Display for LayerShellError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(formatter, "layer-shell unavailable: {reason}"),
            Self::Runtime(reason) => write!(formatter, "layer-shell backend failed: {reason}"),
        }
    }
}

impl std::error::Error for LayerShellError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Side {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

/// One logical output rectangle in compositor coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputGeometry {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u16,
}

impl OutputGeometry {
    fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn sort_key(&self) -> (i32, i32, &str) {
        (self.x, self.y, self.name.as_str())
    }
}

/// A one-pixel-thick bar on an output-relative outer edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    pub output: u16,
    pub side: Side,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Bar {
    /// Anchor the bar to the two edges of its corner so margins can place it
    /// at the exact output-relative offset.
    fn anchor(self) -> Anchor {
        match self.side {
            Side::Left => Anchor::LEFT | Anchor::TOP,
            Side::Right => Anchor::RIGHT | Anchor::TOP,
            Side::Top => Anchor::TOP | Anchor::LEFT,
            Side::Bottom => Anchor::BOTTOM | Anchor::LEFT,
        }
    }

    fn margins(self) -> (i32, i32, i32, i32) {
        match self.side {
            Side::Left => (self.y, 0, 0, 0),
            Side::Right => (self.y, 0, 0, 0),
            Side::Top => (0, 0, 0, self.x),
            Side::Bottom => (0, 0, 0, self.x),
        }
    }
}

/// Sort outputs into the stable order used for output ids: left to right, top
/// to bottom, then by connector name.
trait SortableOutput {
    fn geometry(&self) -> &OutputGeometry;
}

impl SortableOutput for OutputGeometry {
    fn geometry(&self) -> &OutputGeometry {
        self
    }
}

fn sort_outputs<T: SortableOutput>(outputs: &mut [T]) {
    outputs.sort_by(|a, b| a.geometry().sort_key().cmp(&b.geometry().sort_key()));
}

fn scale_milli(scale_factor: i32) -> u16 {
    let factor = i64::from(scale_factor.max(1));
    u16::try_from(factor.saturating_mul(1000)).unwrap_or(u16::MAX)
}

/// Convert a physical pixel dimension to logical pixels, rounding to nearest.
fn logical_dimension(physical: i32, scale_milli: u16) -> i32 {
    if physical <= 0 {
        return 0;
    }
    let scale = i64::from(scale_milli.max(1));
    let logical = (i64::from(physical) * 1000 + scale / 2) / scale;
    i32::try_from(logical).unwrap_or(i32::MAX)
}

/// Build output geometry from wl_output/xdg_output data.
/// xdg-output logical coordinates and sizes win when available. Otherwise the
/// current mode's pixel size is divided by the output scale so bars and
/// reported ids stay in logical compositor pixels. `mode_size` is in physical
/// pixels; `physical_size` in [`OutputInfo`] is millimeters and is not used.
fn output_geometry(
    name: String,
    location: (i32, i32),
    mode_size: (i32, i32),
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    scale_factor: i32,
) -> Option<OutputGeometry> {
    let milli = scale_milli(scale_factor);
    let (x, y) = logical_position.unwrap_or(location);
    let width = logical_size
        .map(|size| size.0)
        .filter(|width| *width > 0)
        .unwrap_or_else(|| logical_dimension(mode_size.0, milli));
    let height = logical_size
        .map(|size| size.1)
        .filter(|height| *height > 0)
        .unwrap_or_else(|| logical_dimension(mode_size.1, milli));
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(OutputGeometry {
        name,
        x,
        y,
        width,
        height,
        scale_milli: milli,
    })
}

/// Generate the outer-edge bars for already-sorted outputs.
/// Each side is the full output span minus the along-edge intervals occupied
/// by an adjacent output on the same seam. Cloned/mirrored outputs share a
/// rectangle and never block each other.
pub fn generate_bars(outputs: &[OutputGeometry]) -> Vec<Bar> {
    let mut bars = Vec::new();
    for (index, output) in outputs.iter().enumerate() {
        if output.width <= 0 || output.height <= 0 {
            continue;
        }
        let Some(id) = output_id(index) else {
            continue;
        };
        for side in Side::ALL {
            let (start, end) = span(output, side);
            let blocked = blocked_ranges(outputs, index, side);
            for (free_start, free_end) in subtract_ranges(start, end, blocked) {
                let length = free_end - free_start;
                if length <= 0 {
                    continue;
                }
                let along = match side {
                    Side::Left | Side::Right => free_start.saturating_sub(output.y),
                    Side::Top | Side::Bottom => free_start.saturating_sub(output.x),
                };
                let bar = match side {
                    Side::Left => Bar {
                        output: id,
                        side,
                        x: 0,
                        y: along,
                        width: 1,
                        height: length,
                    },
                    Side::Right => Bar {
                        output: id,
                        side,
                        x: output.width - 1,
                        y: along,
                        width: 1,
                        height: length,
                    },
                    Side::Top => Bar {
                        output: id,
                        side,
                        x: along,
                        y: 0,
                        width: length,
                        height: 1,
                    },
                    Side::Bottom => Bar {
                        output: id,
                        side,
                        x: along,
                        y: output.height - 1,
                        width: length,
                        height: 1,
                    },
                };
                bars.push(bar);
            }
        }
    }
    bars
}

fn span(output: &OutputGeometry, side: Side) -> (i32, i32) {
    match side {
        Side::Left | Side::Right => (output.y, output.bottom()),
        Side::Top | Side::Bottom => (output.x, output.right()),
    }
}

fn blocked_ranges(outputs: &[OutputGeometry], index: usize, side: Side) -> Vec<(i32, i32)> {
    let output = &outputs[index];
    let mut blocked = Vec::new();
    for (other_index, other) in outputs.iter().enumerate() {
        if other_index == index
            || other.width <= 0
            || other.height <= 0
            || same_rect(output, other)
            || !adjacent(output, other, side)
        {
            continue;
        }
        let (start, end) = match side {
            Side::Left | Side::Right => {
                (output.y.max(other.y), output.bottom().min(other.bottom()))
            }
            Side::Top | Side::Bottom => (output.x.max(other.x), output.right().min(other.right())),
        };
        if start < end {
            blocked.push((start, end));
        }
    }
    blocked.sort_unstable();
    blocked
}

fn adjacent(output: &OutputGeometry, other: &OutputGeometry, side: Side) -> bool {
    match side {
        Side::Left => touches(other.right(), output.x),
        Side::Right => touches(other.x, output.right()),
        Side::Top => touches(other.bottom(), output.y),
        Side::Bottom => touches(other.y, output.bottom()),
    }
}

fn touches(a: i32, b: i32) -> bool {
    (i64::from(a) - i64::from(b)).abs() <= i64::from(SEAM_TOLERANCE)
}

fn same_rect(a: &OutputGeometry, b: &OutputGeometry) -> bool {
    a.x == b.x && a.y == b.y && a.width == b.width && a.height == b.height
}

/// Subtract blocked intervals from one axis span, merging overlaps first.
fn subtract_ranges(start: i32, end: i32, blocked: Vec<(i32, i32)>) -> Vec<(i32, i32)> {
    if start >= end {
        return Vec::new();
    }
    let mut free = Vec::new();
    let mut cursor = start;
    for (blocked_start, blocked_end) in blocked {
        let blocked_start = blocked_start.max(start);
        let blocked_end = blocked_end.min(end);
        if blocked_end <= blocked_start {
            continue;
        }
        if blocked_start > cursor {
            free.push((cursor, blocked_start));
        }
        cursor = cursor.max(blocked_end);
    }
    if cursor < end {
        free.push((cursor, end));
    }
    free
}

fn output_id(index: usize) -> Option<u16> {
    u16::try_from(index).ok()
}

/// Current mode dimensions in physical pixels, used only when xdg-output does
/// not provide a logical size.
fn mode_size(info: &OutputInfo) -> (i32, i32) {
    info.modes
        .iter()
        .find(|mode| mode.current)
        .or_else(|| info.modes.first())
        .map(|mode| mode.dimensions)
        .unwrap_or((0, 0))
}

fn output_dimension(value: i32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Build a `report_outputs` control frame from sorted output geometry.
pub fn report_outputs_payload(outputs: &[OutputGeometry]) -> serde_json::Value {
    let outputs = outputs
        .iter()
        .enumerate()
        .map(|(index, output)| {
            json!({
                "id": output_id(index).unwrap_or(u16::MAX),
                "x": output.x,
                "y": output.y,
                "width": output_dimension(output.width),
                "height": output_dimension(output.height),
                "scale_milli": output.scale_milli,
                "seat": "seat0",
            })
        })
        .collect::<Vec<_>>();
    screens_payload(serde_json::Value::Array(outputs))
}

struct TrackedOutput {
    output: wl_output::WlOutput,
    geometry: OutputGeometry,
}

impl SortableOutput for TrackedOutput {
    fn geometry(&self) -> &OutputGeometry {
        &self.geometry
    }
}

struct PointerState {
    surface: ObjectId,
    hit: EdgeHit,
}

struct BarSurface {
    bar: Bar,
    layer: LayerSurface,
    viewport: Option<wp_viewport::WpViewport>,
    buffer: wl_buffer::WlBuffer,
    owns_buffer: bool,
    configured: bool,
}

impl Drop for BarSurface {
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        if self.owns_buffer {
            self.buffer.destroy();
        }
    }
}

struct LayerShellState {
    conn: Connection,
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    compositor: CompositorState,
    layer_shell: LayerShell,
    viewporter: Option<wp_viewporter::WpViewporter>,
    transparent: wl_buffer::WlBuffer,
    bars: Vec<BarSurface>,
    tracked: Vec<TrackedOutput>,
    geometry: Vec<OutputGeometry>,
    outputs_dirty: bool,
    force_rebuild: bool,
    last_rebuild: Instant,
    last_reported: Option<Vec<OutputGeometry>>,
    report_retry_at: Instant,
    report_error_logged: bool,
    socket: PathBuf,
    control: ControlLink,
    status_connection: Option<StatusConnection>,
    next_status: Instant,
    remote_focus: Option<bool>,
    status_misses: u8,
    seat_pointer: Option<ThemedPointer>,
    pointer_bar: Option<PointerState>,
    edge_gate: EdgeGate,
    edge_active: bool,
    edge_repeat: Duration,
    cursor_hidden: bool,
    cursor_restorable: bool,
    cursor_error_logged: bool,
}

impl LayerShellState {
    fn collect_outputs(&self) -> Vec<TrackedOutput> {
        let mut tracked = self
            .output_state
            .outputs()
            .filter_map(|output| {
                let info = self.output_state.info(&output)?;
                let name = info
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("output-{}", info.id));
                let geometry = output_geometry(
                    name,
                    info.location,
                    mode_size(&info),
                    info.logical_position,
                    info.logical_size,
                    info.scale_factor,
                )?;
                Some(TrackedOutput { output, geometry })
            })
            .collect::<Vec<_>>();
        sort_outputs(&mut tracked);
        tracked
    }

    fn tick(&mut self, qh: &QueueHandle<Self>) -> Result<(), LayerShellError> {
        let now = Instant::now();
        if now >= self.next_status {
            self.next_status = now + STATUS_POLL;
            self.poll_status();
        }
        if self.outputs_dirty || self.force_rebuild {
            let current = self.collect_outputs();
            if !self.force_rebuild && same_geometry(&current, &self.geometry) {
                self.outputs_dirty = false;
            } else if self.force_rebuild
                || self.bars.is_empty()
                || now.duration_since(self.last_rebuild) >= REBUILD_THROTTLE
            {
                self.apply_outputs(current, qh)?;
            }
        }
        if self.pointer_bar.is_some() {
            self.attempt_edge(Instant::now(), false);
        }
        self.reconcile_cursor();
        if now >= self.report_retry_at {
            self.report_outputs(now);
        }
        Ok(())
    }

    fn apply_outputs(
        &mut self,
        tracked: Vec<TrackedOutput>,
        qh: &QueueHandle<Self>,
    ) -> Result<(), LayerShellError> {
        self.leave_bar();
        self.reconcile_cursor();
        self.bars.clear();
        self.geometry = tracked.iter().map(|entry| entry.geometry.clone()).collect();
        self.tracked = tracked;
        self.rebuild_bars(qh)?;
        self.last_rebuild = Instant::now();
        self.outputs_dirty = false;
        self.force_rebuild = false;
        Ok(())
    }

    fn rebuild_bars(&mut self, qh: &QueueHandle<Self>) -> Result<(), LayerShellError> {
        let bars = generate_bars(&self.geometry);
        let use_viewporter = self.viewporter.is_some();
        let mut fallback_buffers = Vec::new();
        if !use_viewporter && !bars.is_empty() {
            let total = buffer_bytes(&bars)?;
            let mut pool = RawPool::new(total, &self.shm).map_err(|err| {
                LayerShellError::Runtime(format!("cannot allocate transparent edge buffers: {err}"))
            })?;
            pool.mmap()[..total].fill(0);
            let mut offset = 0i32;
            for bar in &bars {
                let stride = bar.width.checked_mul(4).ok_or_else(|| {
                    LayerShellError::Runtime("edge bar width overflows its buffer".to_owned())
                })?;
                let size = stride.checked_mul(bar.height).ok_or_else(|| {
                    LayerShellError::Runtime("edge bar height overflows its buffer".to_owned())
                })?;
                fallback_buffers.push(pool.create_buffer(
                    offset,
                    bar.width,
                    bar.height,
                    stride,
                    wl_shm::Format::Argb8888,
                    (),
                    qh,
                ));
                offset = offset.checked_add(size).ok_or_else(|| {
                    LayerShellError::Runtime("edge buffer pool is too large".to_owned())
                })?;
            }
        }

        let mut entries = Vec::with_capacity(bars.len());
        for (index, bar) in bars.into_iter().enumerate() {
            let output = self
                .tracked
                .get(usize::from(bar.output))
                .map(|entry| &entry.output);
            let surface = self.compositor.create_surface(qh);
            let layer = self.layer_shell.create_layer_surface(
                qh,
                surface,
                Layer::Overlay,
                Some(NAMESPACE),
                output,
            );
            layer.set_anchor(bar.anchor());
            let (top, right, bottom, left) = bar.margins();
            layer.set_margin(top, right, bottom, left);
            layer.set_size(
                u32::try_from(bar.width).unwrap_or(1),
                u32::try_from(bar.height).unwrap_or(1),
            );
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);

            let viewport = if use_viewporter {
                self.viewporter
                    .as_ref()
                    .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), qh, GlobalData))
            } else {
                None
            };
            // A 1x1 transparent buffer is enough when wp_viewporter stretches
            // it to the bar's logical size. Without viewporter a 1x1 surface
            // would only capture a single pixel, so fall back to equally
            // transparent bar-sized shm buffers.
            let buffer = if use_viewporter {
                self.transparent.clone()
            } else {
                fallback_buffers.get(index).cloned().ok_or_else(|| {
                    LayerShellError::Runtime("missing transparent edge buffer".to_owned())
                })?
            };
            // Layer-shell requires a buffer-less initial commit. The buffer is
            // attached from the configure callback once the role is ready.
            layer.commit();
            entries.push(BarSurface {
                bar,
                layer,
                viewport,
                buffer,
                owns_buffer: !use_viewporter,
                configured: false,
            });
        }
        self.bars = entries;
        Ok(())
    }

    fn report_outputs(&mut self, now: Instant) {
        if self.last_reported.as_ref() == Some(&self.geometry) {
            return;
        }
        // Before the first successful report an empty output list only means
        // the compositor has not sent geometry yet. Once something was
        // reported, an empty list is a real geometry change (all outputs
        // unplugged) and must clear the daemon layout.
        if self.geometry.is_empty() && self.last_reported.is_none() {
            return;
        }
        if self
            .control
            .request(&report_outputs_payload(&self.geometry))
            .is_some_and(|reply| reply.ok)
        {
            self.last_reported = Some(self.geometry.clone());
            self.report_error_logged = false;
        } else {
            self.report_retry_at = now + REPORT_RETRY;
            if !self.report_error_logged {
                eprintln!("limina-bridge: could not report layer-shell outputs to the daemon");
                self.report_error_logged = true;
            }
        }
    }

    fn poll_status(&mut self) {
        let remote = read_status(&self.socket, &mut self.status_connection)
            .map(|status| status.enabled && status.peer.is_some());
        match remote {
            Some(remote) => {
                self.remote_focus = Some(remote);
                self.status_misses = 0;
            }
            None => {
                self.status_misses = self.status_misses.saturating_add(1);
                if self.status_misses >= STATUS_MISS_LIMIT {
                    self.remote_focus = None;
                }
            }
        }
    }

    fn reconcile_cursor(&mut self) {
        let want_hidden = self.pointer_bar.is_some() && self.remote_focus == Some(true);
        if want_hidden {
            if !self.cursor_hidden {
                self.hide_cursor();
            }
        } else {
            self.show_cursor();
        }
    }

    fn hide_cursor(&mut self) {
        let Some(pointer) = self.seat_pointer.as_ref() else {
            return;
        };
        let serial = pointer
            .pointer()
            .data::<PointerData>()
            .and_then(|data| data.latest_enter_serial());
        let Some(serial) = serial else {
            return;
        };
        if !self.cursor_restorable {
            match pointer.set_cursor(&self.conn, CursorIcon::Default) {
                Ok(()) => self.cursor_restorable = true,
                Err(err) => {
                    if !self.cursor_error_logged {
                        eprintln!("limina-bridge: could not prepare cursor restore: {err}");
                        self.cursor_error_logged = true;
                    }
                    return;
                }
            }
        }
        pointer.pointer().set_cursor(serial, None, 0, 0);
        self.cursor_hidden = true;
    }

    fn show_cursor(&mut self) {
        if !self.cursor_hidden {
            return;
        }
        let Some(pointer) = self.seat_pointer.as_ref() else {
            self.cursor_hidden = false;
            return;
        };
        match pointer.set_cursor(&self.conn, CursorIcon::Default) {
            Ok(()) => {
                self.cursor_hidden = false;
                self.cursor_error_logged = false;
            }
            Err(err) => {
                if !self.cursor_error_logged {
                    eprintln!("limina-bridge: could not restore cursor: {err}");
                    self.cursor_error_logged = true;
                }
            }
        }
    }

    fn bar_index_for_surface(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.bars
            .iter()
            .position(|entry| entry.layer.wl_surface() == surface)
    }

    fn enter_bar(&mut self, index: usize, position: (f64, f64)) {
        let Some(entry) = self.bars.get(index) else {
            return;
        };
        let bar = entry.bar;
        let Some(geometry) = self.geometry.get(usize::from(bar.output)) else {
            return;
        };
        let x = bar.x + clamp_position(position.0, bar.width);
        let y = bar.y + clamp_position(position.1, bar.height);
        let hit = EdgeHit {
            output: bar.output,
            side: bar.side.as_str(),
            x,
            y,
            width: geometry.width,
            height: geometry.height,
        };
        self.pointer_bar = Some(PointerState {
            surface: entry.layer.wl_surface().id(),
            hit,
        });
        self.attempt_edge(Instant::now(), true);
    }

    fn update_pointer_position(&mut self, surface: &wl_surface::WlSurface, position: (f64, f64)) {
        let Some(index) = self.bar_index_for_surface(surface) else {
            return;
        };
        let bar = self.bars[index].bar;
        let Some(geometry) = self.geometry.get(usize::from(bar.output)) else {
            return;
        };
        let Some(state) = self.pointer_bar.as_mut() else {
            return;
        };
        if state.surface != surface.id() {
            return;
        }
        state.hit.x = bar.x + clamp_position(position.0, bar.width);
        state.hit.y = bar.y + clamp_position(position.1, bar.height);
        state.hit.width = geometry.width;
        state.hit.height = geometry.height;
    }

    fn leave_bar(&mut self) {
        self.pointer_bar = None;
        let _ = self.edge_gate.update(None, Instant::now());
        // A pending daemon-side dwell must be cancelled when the pointer
        // leaves the bar; the daemon has no local input stream while it owns
        // focus.
        if self.edge_active {
            self.edge_active = false;
            let _ = self.control.request(&edge_cancel_payload());
        }
    }

    fn attempt_edge(&mut self, now: Instant, prepare: bool) {
        let Some(hit) = self.pointer_bar.as_ref().map(|state| state.hit) else {
            let _ = self.edge_gate.update(None, now);
            return;
        };
        if self.edge_gate.update(Some(hit), now).is_none() {
            return;
        }
        if prepare {
            let _ = self.control.request(&json!({ "cmd": "edge_prepare" }));
        }
        let accepted = self
            .control
            .request(&edge_payload(
                hit.output, hit.side, hit.x, hit.y, hit.width, hit.height,
            ))
            .is_some_and(|reply| reply.ok);
        let now = Instant::now();
        if accepted {
            self.edge_gate.accept(hit);
            self.edge_active = true;
        } else {
            self.edge_gate.reject(hit, now, self.edge_repeat);
            self.edge_active = false;
        }
    }

    fn shutdown(&mut self) {
        self.leave_bar();
        self.reconcile_cursor();
        self.bars.clear();
        let _ = self.conn.flush();
    }
}

impl Drop for LayerShellState {
    fn drop(&mut self) {
        // Error paths (Wayland disconnect, protocol failure) drop the state
        // without calling shutdown. Destroy every bar and restore the cursor
        // before the pointer and seat objects disappear.
        self.leave_bar();
        self.show_cursor();
        self.bars.clear();
        let _ = self.conn.flush();
    }
}

fn same_geometry(tracked: &[TrackedOutput], applied: &[OutputGeometry]) -> bool {
    tracked.len() == applied.len()
        && tracked
            .iter()
            .zip(applied)
            .all(|(entry, expected)| entry.geometry == *expected)
}

fn buffer_bytes(bars: &[Bar]) -> Result<usize, LayerShellError> {
    let mut total = 0usize;
    for bar in bars {
        let width = usize::try_from(bar.width).unwrap_or(0);
        let height = usize::try_from(bar.height).unwrap_or(0);
        let bytes = width
            .checked_mul(4)
            .and_then(|stride| stride.checked_mul(height))
            .ok_or_else(|| {
                LayerShellError::Runtime("edge buffer size overflows usize".to_owned())
            })?;
        total = total.checked_add(bytes).ok_or_else(|| {
            LayerShellError::Runtime("edge buffer pool size overflows usize".to_owned())
        })?;
    }
    i32::try_from(total).map_err(|_| {
        LayerShellError::Runtime("edge buffer pool exceeds wl_shm size limits".to_owned())
    })?;
    Ok(total)
}

fn clamp_position(value: f64, extent: i32) -> i32 {
    if extent <= 0 {
        return 0;
    }
    let max = f64::from(extent - 1);
    value.floor().clamp(0.0, max) as i32
}

fn bind_viewporter(
    globals: &GlobalList,
    qh: &QueueHandle<LayerShellState>,
) -> Option<wp_viewporter::WpViewporter> {
    match globals.bind(qh, 1..=1, GlobalData) {
        Ok(viewporter) => Some(viewporter),
        Err(err) => {
            eprintln!(
                "limina-bridge: wp_viewporter unavailable ({err}); using sized transparent edge buffers"
            );
            None
        }
    }
}

/// Run the layer-shell backend until a shutdown signal arrives.
pub async fn run(socket: PathBuf, repeat: Duration) -> Result<(), LayerShellError> {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let mut worker = tokio::task::spawn_blocking(move || run_loop(socket, repeat, worker_stop));
    let signal = tokio::select! {
        result = &mut worker => {
            let outcome = result.map_err(|err| {
                LayerShellError::Runtime(format!("layer-shell worker stopped: {err}"))
            })?;
            return outcome;
        }
        signal = crate::shutdown_signal() => signal,
    };
    stop.store(true, Ordering::SeqCst);
    let outcome = match worker.await {
        Ok(result) => result,
        Err(err) => Err(LayerShellError::Runtime(format!(
            "layer-shell worker stopped: {err}"
        ))),
    };
    if let Err(err) = outcome {
        // Shutdown was requested. A Wayland or control-socket failure while
        // tearing down must not turn Ctrl-C into a headless fallback wait.
        eprintln!("limina-bridge: {err}");
    }
    signal.map_err(|err| LayerShellError::Runtime(format!("signal handler failed: {err}")))?;
    Ok(())
}

fn run_loop(
    socket: PathBuf,
    repeat: Duration,
    stop: Arc<AtomicBool>,
) -> Result<(), LayerShellError> {
    let conn = Connection::connect_to_env().map_err(|err| {
        LayerShellError::Unavailable(format!("cannot connect to the Wayland display: {err}"))
    })?;
    let (globals, event_queue) = registry_queue_init::<LayerShellState>(&conn)
        .map_err(|err| LayerShellError::Unavailable(format!("Wayland registry failed: {err}")))?;
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).map_err(|err| {
        LayerShellError::Unavailable(format!("wl_compositor is unavailable: {err}"))
    })?;
    let layer_shell = LayerShell::bind(&globals, &qh).map_err(|err| {
        LayerShellError::Unavailable(format!(
            "the compositor does not advertise zwlr_layer_shell_v1: {err}"
        ))
    })?;
    let shm = Shm::bind(&globals, &qh)
        .map_err(|err| LayerShellError::Unavailable(format!("wl_shm is unavailable: {err}")))?;
    let viewporter = bind_viewporter(&globals, &qh);

    let mut transparent_pool = RawPool::new(4, &shm).map_err(|err| {
        LayerShellError::Runtime(format!("cannot allocate transparent buffer: {err}"))
    })?;
    transparent_pool.mmap()[..4].fill(0);
    let transparent = transparent_pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, (), &qh);
    drop(transparent_pool);

    let mut state = LayerShellState {
        conn: conn.clone(),
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        compositor,
        layer_shell,
        viewporter,
        transparent,
        bars: Vec::new(),
        tracked: Vec::new(),
        geometry: Vec::new(),
        outputs_dirty: false,
        force_rebuild: false,
        last_rebuild: Instant::now(),
        last_reported: None,
        report_retry_at: Instant::now(),
        report_error_logged: false,
        socket: socket.clone(),
        control: ControlLink::with_timeout(socket, EDGE_REQUEST_TIMEOUT),
        status_connection: None,
        next_status: Instant::now(),
        remote_focus: None,
        status_misses: 0,
        seat_pointer: None,
        pointer_bar: None,
        edge_gate: EdgeGate::default(),
        edge_active: false,
        edge_repeat: repeat,
        cursor_hidden: false,
        cursor_restorable: false,
        cursor_error_logged: false,
    };

    let mut event_loop = EventLoop::try_new()
        .map_err(|err| LayerShellError::Runtime(format!("cannot start event loop: {err}")))?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|err| {
            LayerShellError::Runtime(format!("cannot add Wayland event source: {err:?}"))
        })?;

    while !stop.load(Ordering::Relaxed) {
        event_loop.dispatch(TICK, &mut state).map_err(|err| {
            LayerShellError::Runtime(format!("Wayland event dispatch failed: {err}"))
        })?;
        state.tick(&qh)?;
    }
    state.shutdown();
    Ok(())
}

impl CompositorHandler for LayerShellState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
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
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for LayerShellState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        self.outputs_dirty = true;
    }
}

impl ShmHandler for LayerShellState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for LayerShellState {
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
        if capability != Capability::Pointer || self.seat_pointer.is_some() {
            return;
        }
        let surface = self.compositor.create_surface(qh);
        match self.seat_state.get_pointer_with_theme(
            qh,
            &seat,
            self.shm.wl_shm(),
            surface,
            ThemeSpec::System,
        ) {
            Ok(pointer) => self.seat_pointer = Some(pointer),
            Err(err) => eprintln!("limina-bridge: could not create Wayland pointer: {err}"),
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
            self.release_pointer();
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
        self.release_pointer();
    }
}

impl LayerShellState {
    fn release_pointer(&mut self) {
        self.leave_bar();
        self.show_cursor();
        self.seat_pointer = None;
        self.cursor_hidden = false;
        self.cursor_restorable = false;
        let _ = self.conn.flush();
    }
}

impl LayerShellHandler for LayerShellState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        let Some(index) = self.bars.iter().position(|entry| entry.layer == *layer) else {
            return;
        };
        let surface = self.bars[index].layer.wl_surface().id();
        if self
            .pointer_bar
            .as_ref()
            .is_some_and(|state| state.surface == surface)
        {
            self.leave_bar();
            self.reconcile_cursor();
        }
        let removed = self.bars.remove(index);
        drop(removed);
        // A compositor-closed bar must come back even when the output
        // geometry is unchanged; same_geometry alone would leave the edge
        // permanently missing.
        self.force_rebuild = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        _configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(entry) = self.bars.iter_mut().find(|entry| entry.layer == *layer) else {
            return;
        };
        if entry.configured {
            return;
        }
        if let Some(viewport) = entry.viewport.as_ref() {
            viewport.set_destination(entry.bar.width.max(1), entry.bar.height.max(1));
        }
        entry.layer.attach(Some(&entry.buffer), 0, 0);
        entry.layer.commit();
        entry.configured = true;
    }
}

impl PointerHandler for LayerShellState {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut changed = false;
        for event in events {
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(index) = self.bar_index_for_surface(&event.surface) {
                        self.enter_bar(index, event.position);
                        changed = true;
                    }
                }
                PointerEventKind::Leave { .. }
                    if self
                        .pointer_bar
                        .as_ref()
                        .is_some_and(|state| state.surface == event.surface.id()) =>
                {
                    self.leave_bar();
                    changed = true;
                }
                PointerEventKind::Motion { .. }
                    if self
                        .pointer_bar
                        .as_ref()
                        .is_some_and(|state| state.surface == event.surface.id()) =>
                {
                    self.update_pointer_position(&event.surface, event.position);
                }
                _ => {}
            }
        }
        if changed {
            self.reconcile_cursor();
        }
    }
}

impl ProvidesRegistryState for LayerShellState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState, SeatState];
}

impl Dispatch<wl_buffer::WlBuffer, (), LayerShellState> for LayerShellState {
    fn event(
        _state: &mut Self,
        _buffer: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // The buffers are never modified or reused, so wl_buffer.release is
        // informational only.
    }
}

impl Dispatch<wp_viewporter::WpViewporter, GlobalData, LayerShellState> for LayerShellState {
    fn event(
        _state: &mut Self,
        _viewporter: &wp_viewporter::WpViewporter,
        _event: wp_viewporter::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, GlobalData, LayerShellState> for LayerShellState {
    fn event(
        _state: &mut Self,
        _viewport: &wp_viewport::WpViewport,
        _event: wp_viewport::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_compositor!(LayerShellState);
delegate_output!(LayerShellState);
delegate_seat!(LayerShellState);
delegate_pointer!(LayerShellState);
delegate_shm!(LayerShellState);
delegate_layer!(LayerShellState);
delegate_registry!(LayerShellState);

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: i32, y: i32, width: i32, height: i32) -> OutputGeometry {
        OutputGeometry {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
            scale_milli: 1000,
        }
    }

    fn sides(bars: &[Bar], output: u16, side: Side) -> Vec<Bar> {
        bars.iter()
            .copied()
            .filter(|bar| bar.output == output && bar.side == side)
            .collect()
    }

    fn full(
        bars: &[Bar],
        output: u16,
        side: Side,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> bool {
        sides(bars, output, side)
            == [Bar {
                output,
                side,
                x,
                y,
                width,
                height,
            }]
    }

    #[test]
    fn single_output_gets_full_outer_edges() {
        let outputs = [output("eDP-1", 0, 0, 1920, 1080)];
        let bars = generate_bars(&outputs);
        assert_eq!(bars.len(), 4);
        assert!(full(&bars, 0, Side::Left, 0, 0, 1, 1080));
        assert!(full(&bars, 0, Side::Right, 1919, 0, 1, 1080));
        assert!(full(&bars, 0, Side::Top, 0, 0, 1920, 1));
        assert!(full(&bars, 0, Side::Bottom, 0, 1079, 1920, 1));
    }

    #[test]
    fn display_change_matrix_rebuilds_bars_for_hotplug_rotation_scale_and_reload() {
        // Hotplug: one output -> two -> unplug back to one.
        let single = [output("eDP-1", 0, 0, 1920, 1080)];
        assert_eq!(generate_bars(&single).len(), 4);
        let mut two = single.to_vec();
        two.push(output("DP-1", 1920, 0, 2560, 1440));
        assert_eq!(generate_bars(&two).len(), 7);
        assert_eq!(generate_bars(&single).len(), 4);

        // Rotation: the compositor reports logical dimensions swapped.
        let portrait = [output("eDP-1", 0, 0, 1080, 1920)];
        let bars = generate_bars(&portrait);
        assert!(full(&bars, 0, Side::Right, 1079, 0, 1, 1920));
        assert!(full(&bars, 0, Side::Bottom, 0, 1919, 1080, 1));

        // Scale switch: logical size and scale metadata move together, and
        // the bar geometry is rebuilt from the new logical rectangle.
        let scaled = [OutputGeometry {
            name: "eDP-1".to_owned(),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            scale_milli: 1500,
        }];
        let payload = report_outputs_payload(&scaled);
        assert_eq!(payload["outputs"][0]["width"], 1280);
        assert_eq!(payload["outputs"][0]["scale_milli"], 1500);
        assert_eq!(generate_bars(&scaled).len(), 4);

        // Screen off / compositor restart can publish an empty list; it must
        // not panic or retain stale bars. Recovery republishes geometry.
        assert!(generate_bars(&[]).is_empty());
        assert_eq!(generate_bars(&single).len(), 4);
    }

    #[test]
    fn horizontal_neighbours_block_the_shared_seam() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 1920, 0, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert!(sides(&bars, 0, Side::Right).is_empty());
        assert!(sides(&bars, 1, Side::Left).is_empty());
        assert!(full(&bars, 0, Side::Left, 0, 0, 1, 1080));
        assert!(full(&bars, 1, Side::Right, 1919, 0, 1, 1080));
        assert_eq!(bars.len(), 6);
    }

    #[test]
    fn vertical_neighbours_block_the_shared_seam() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 0, 1080, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert!(sides(&bars, 0, Side::Bottom).is_empty());
        assert!(sides(&bars, 1, Side::Top).is_empty());
        assert!(full(&bars, 0, Side::Top, 0, 0, 1920, 1));
        assert!(full(&bars, 1, Side::Bottom, 0, 1079, 1920, 1));
        assert_eq!(bars.len(), 6);
    }

    #[test]
    fn partial_overlap_only_blocks_the_shared_span() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 1920, 100, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert_eq!(
            sides(&bars, 0, Side::Right),
            [Bar {
                output: 0,
                side: Side::Right,
                x: 1919,
                y: 0,
                width: 1,
                height: 100,
            }]
        );
        assert_eq!(
            sides(&bars, 1, Side::Left),
            [Bar {
                output: 1,
                side: Side::Left,
                x: 0,
                y: 980,
                width: 1,
                height: 100,
            }]
        );
    }

    #[test]
    fn partial_vertical_overlap_only_blocks_the_shared_span() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 0, 1080, 1000, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert_eq!(
            sides(&bars, 0, Side::Bottom),
            [Bar {
                output: 0,
                side: Side::Bottom,
                x: 1000,
                y: 1079,
                width: 920,
                height: 1,
            }]
        );
        assert!(sides(&bars, 1, Side::Top).is_empty());
        assert!(full(&bars, 0, Side::Top, 0, 0, 1920, 1));
        assert!(full(&bars, 1, Side::Bottom, 0, 1079, 1000, 1));
    }

    #[test]
    fn multiple_neighbours_can_split_one_side_into_segments() {
        let outputs = [
            output("DP-1", 0, 0, 1000, 600),
            output("DP-2", 0, -100, 200, 100),
            output("DP-3", 400, -100, 200, 100),
        ];
        let bars = generate_bars(&outputs);
        assert_eq!(
            sides(&bars, 0, Side::Top),
            [
                Bar {
                    output: 0,
                    side: Side::Top,
                    x: 200,
                    y: 0,
                    width: 200,
                    height: 1,
                },
                Bar {
                    output: 0,
                    side: Side::Top,
                    x: 600,
                    y: 0,
                    width: 400,
                    height: 1,
                },
            ]
        );
    }

    #[test]
    fn separated_outputs_keep_every_outer_edge() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 2020, 0, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert!(full(&bars, 0, Side::Right, 1919, 0, 1, 1080));
        assert!(full(&bars, 1, Side::Left, 0, 0, 1, 1080));
        assert_eq!(bars.len(), 8);
    }

    #[test]
    fn corner_neighbours_do_not_block_either_side() {
        let outputs = [
            output("DP-1", 0, 0, 100, 100),
            output("DP-2", 100, 100, 100, 100),
        ];
        let bars = generate_bars(&outputs);
        assert!(full(&bars, 0, Side::Right, 99, 0, 1, 100));
        assert!(full(&bars, 0, Side::Bottom, 0, 99, 100, 1));
        assert!(full(&bars, 1, Side::Left, 0, 0, 1, 100));
        assert!(full(&bars, 1, Side::Top, 0, 0, 100, 1));
        assert_eq!(bars.len(), 8);
    }

    #[test]
    fn mirrored_outputs_do_not_block_each_other() {
        let outputs = [
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-2", 0, 0, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert_eq!(bars.len(), 8);
        for id in 0..2 {
            assert!(full(&bars, id, Side::Left, 0, 0, 1, 1080));
            assert!(full(&bars, id, Side::Right, 1919, 0, 1, 1080));
            assert!(full(&bars, id, Side::Top, 0, 0, 1920, 1));
            assert!(full(&bars, id, Side::Bottom, 0, 1079, 1920, 1));
        }
    }

    #[test]
    fn negative_coordinates_are_handled() {
        let outputs = [
            output("DP-1", -1920, 0, 1920, 1080),
            output("DP-2", 0, 0, 1920, 1080),
        ];
        let bars = generate_bars(&outputs);
        assert!(sides(&bars, 0, Side::Right).is_empty());
        assert!(sides(&bars, 1, Side::Left).is_empty());
        assert!(full(&bars, 0, Side::Left, 0, 0, 1, 1080));
        assert!(full(&bars, 1, Side::Right, 1919, 0, 1, 1080));
    }

    #[test]
    fn bars_stay_one_logical_pixel_at_any_scale() {
        let outputs = [OutputGeometry {
            name: "eDP-1".to_owned(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_milli: 2000,
        }];
        let bars = generate_bars(&outputs);
        assert!(full(&bars, 0, Side::Left, 0, 0, 1, 720));
        assert!(full(&bars, 0, Side::Right, 1279, 0, 1, 720));
        assert!(full(&bars, 0, Side::Top, 0, 0, 1280, 1));
        assert!(full(&bars, 0, Side::Bottom, 0, 719, 1280, 1));
    }

    #[test]
    fn physical_dimensions_convert_to_logical_pixels() {
        assert_eq!(logical_dimension(3840, 2000), 1920);
        assert_eq!(logical_dimension(2160, 2000), 1080);
        assert_eq!(logical_dimension(1600, 1500), 1067);
        assert_eq!(logical_dimension(0, 1000), 0);
        assert_eq!(scale_milli(1), 1000);
        assert_eq!(scale_milli(2), 2000);
        assert_eq!(scale_milli(0), 1000);
    }

    #[test]
    fn output_geometry_prefers_xdg_logical_values() {
        let geometry = output_geometry(
            "eDP-1".to_owned(),
            (0, 0),
            (3840, 2160),
            Some((10, 20)),
            Some((1920, 1080)),
            2,
        )
        .expect("valid geometry");
        assert_eq!(geometry.x, 10);
        assert_eq!(geometry.y, 20);
        assert_eq!(geometry.width, 1920);
        assert_eq!(geometry.height, 1080);
        assert_eq!(geometry.scale_milli, 2000);
    }

    #[test]
    fn output_geometry_falls_back_to_scaled_physical_size() {
        let geometry = output_geometry("eDP-1".to_owned(), (0, 0), (3840, 2160), None, None, 2)
            .expect("valid geometry");
        assert_eq!(geometry.width, 1920);
        assert_eq!(geometry.height, 1080);
        assert_eq!(geometry.scale_milli, 2000);
        assert!(output_geometry("bad".to_owned(), (0, 0), (0, 0), None, None, 1).is_none());
    }

    #[test]
    fn output_sort_assigns_ids_left_to_right_then_top_to_bottom() {
        let mut outputs = vec![
            output("DP-2", 1920, 0, 1920, 1080),
            output("DP-1", 0, 0, 1920, 1080),
            output("DP-0", -1920, 0, 1920, 1080),
        ];
        sort_outputs(&mut outputs);
        assert_eq!(
            outputs
                .iter()
                .map(|output| output.name.as_str())
                .collect::<Vec<_>>(),
            ["DP-0", "DP-1", "DP-2"]
        );
        let bars = generate_bars(&outputs);
        assert!(sides(&bars, 0, Side::Left).iter().any(|bar| bar.x == 0));
        assert!(sides(&bars, 2, Side::Right).iter().any(|bar| bar.x == 1919));
    }

    #[test]
    fn report_payload_uses_sorted_output_ids_and_scale() {
        let outputs = [
            OutputGeometry {
                name: "DP-0".to_owned(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
            },
            OutputGeometry {
                name: "DP-1".to_owned(),
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                scale_milli: 2000,
            },
        ];
        let payload = report_outputs_payload(&outputs);
        assert_eq!(
            payload,
            json!({
                "cmd": "report_outputs",
                "outputs": [
                    {
                        "id": 0,
                        "x": -1920,
                        "y": 0,
                        "width": 1920,
                        "height": 1080,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                    {
                        "id": 1,
                        "x": 0,
                        "y": 0,
                        "width": 1280,
                        "height": 720,
                        "scale_milli": 2000,
                        "seat": "seat0",
                    },
                ],
            })
        );
    }

    #[test]
    fn bar_anchors_and_margins_follow_the_outer_side() {
        let left = Bar {
            output: 0,
            side: Side::Left,
            x: 0,
            y: 240,
            width: 1,
            height: 400,
        };
        assert_eq!(left.anchor(), Anchor::LEFT | Anchor::TOP);
        assert_eq!(left.margins(), (240, 0, 0, 0));

        let right = Bar {
            side: Side::Right,
            x: 1919,
            ..left
        };
        assert_eq!(right.anchor(), Anchor::RIGHT | Anchor::TOP);
        assert_eq!(right.margins(), (240, 0, 0, 0));

        let top = Bar {
            side: Side::Top,
            x: 300,
            y: 0,
            width: 400,
            height: 1,
            ..left
        };
        assert_eq!(top.anchor(), Anchor::TOP | Anchor::LEFT);
        assert_eq!(top.margins(), (0, 0, 0, 300));

        let bottom = Bar {
            side: Side::Bottom,
            y: 1079,
            ..top
        };
        assert_eq!(bottom.anchor(), Anchor::BOTTOM | Anchor::LEFT);
        assert_eq!(bottom.margins(), (0, 0, 0, 300));
    }
}
