//! X11 bridge: XRandR monitor geometry for edge hints and XFixes cursor
//! visibility.
//! The blocking poll loop runs on its own thread. A stop flag lets the async
//! dispatcher end it on SIGTERM/Ctrl-C; an RAII guard always restores the
//! cursor, including error paths.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use limina_ipc::{
    VISUAL_CUE_BLUE, VISUAL_CUE_GREEN, VISUAL_CUE_RED, VISUAL_EDGE_THICKNESS, VISUAL_RING_STROKE,
    VisualCue, VisualCueKind, VisualRect, cue_alpha, edge_flash_rect, ring_radius,
};
use limina_proto::Side;
use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::SK;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    CapStyle, ChangeGCAux, Colormap, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, EventMask, Gcontext, JoinStyle, Rectangle, Screen, Segment,
    StackMode, VisualClass, Window, WindowClass,
};

use crate::control::{ControlLink, StatusConnection, read_status};
use crate::{edge_cancel_payload, edge_payload, screens_payload};

const POLL_INTERVAL: Duration = Duration::from_millis(16);
const SCREEN_POLL: Duration = Duration::from_millis(250);
const STATUS_POLL: Duration = Duration::from_millis(50);
/// Follow live calibration at the mesh cadence instead of 20 Hz.
const CALIBRATION_STATUS_POLL: Duration = Duration::from_millis(33);
const REPORT_RETRY: Duration = Duration::from_millis(1000);
/// Opaque pink used by the passive visual-cue overlay.
const VISUAL_CUE_RGB: (u8, u8, u8) = (VISUAL_CUE_RED, VISUAL_CUE_GREEN, VISUAL_CUE_BLUE);
const VISUAL_CALIBRATION_RGB: (u8, u8, u8) = (80, 210, 255);
const VISUAL_CALIBRATION_PROTECTED_RGB: (u8, u8, u8) = (145, 150, 165);
const VISUAL_CUE_MAX_ALPHA: u8 = 255;
const RING_SEGMENTS: usize = 48;
/// XFixes 2.0 introduced `SetWindowShapeRegion` with `ShapeInput`.
const XFIXES_SHAPE_MAJOR: u32 = 2;

/// Pixels of pointer travel that still count as resting on an edge.
const EDGE_TOLERANCE: i32 = 1;
/// RandR rectangles can round by a pixel or two on scaled outputs.
const SEAM_TOLERANCE: i32 = 2;
/// Consecutive status misses before a hidden cursor is restored.
const STATUS_MISS_LIMIT: u8 = 2;

/// A logical X11 monitor rectangle in root coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Monitor {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

/// One outer-edge hit, relative to the monitor that owns the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeHit {
    pub output: u16,
    pub side: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// One-shot edge latch. A successful `edge` hint disarms that side until the
/// pointer leaves it, matching the KWin script: a parked pointer must not keep
/// handing focus back after the peer returns it. A rejected hint is retried
/// after the repeat interval.
#[derive(Debug, Default)]
pub struct EdgeGate {
    latched: Option<(u16, &'static str)>,
    rejected: Option<(Instant, u16, &'static str)>,
}

impl EdgeGate {
    /// Returns a hit only when it should be sent. Call [`accept`](Self::accept)
    /// or [`reject`](Self::reject) with the request result.
    pub fn update(&mut self, hit: Option<EdgeHit>, now: Instant) -> Option<EdgeHit> {
        let Some(hit) = hit else {
            self.latched = None;
            self.rejected = None;
            return None;
        };
        let key = (hit.output, hit.side);
        if self.latched == Some(key) {
            return None;
        }
        if let Some((until, output, side)) = self.rejected {
            if (output, side) == key && now < until {
                return None;
            }
        }
        self.rejected = None;
        Some(hit)
    }

    pub fn accept(&mut self, hit: EdgeHit) {
        self.latched = Some((hit.output, hit.side));
        self.rejected = None;
    }

    pub fn reject(&mut self, hit: EdgeHit, now: Instant, repeat: Duration) {
        self.latched = None;
        self.rejected = Some((now + repeat, hit.output, hit.side));
    }
}

/// Put monitors in the same order as the KWin script: left to right, then top
/// to bottom, then by name. The index in this order is the output id the
/// daemon sees.
pub fn sort_monitors(monitors: &mut [Monitor]) {
    monitors.sort_by(|a, b| (a.x, a.y, &a.name).cmp(&(b.x, b.y, &b.name)));
}

/// Build a `report_outputs` control frame from the sorted monitor list.
pub fn report_outputs_payload(monitors: &[Monitor]) -> Value {
    let outputs = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            json!({
                "id": output_id(index),
                "x": monitor.x,
                "y": monitor.y,
                "width": output_dimension(monitor.width),
                "height": output_dimension(monitor.height),
                "scale_milli": 1000,
                "seat": "seat0",
            })
        })
        .collect::<Vec<_>>();
    screens_payload(Value::Array(outputs))
}

/// Find the workspace outer edge at a root-coordinate pointer position.
/// A boundary shared with another monitor on the same along-range is an
/// internal seam and produces no hit. Monitor rectangles are expected to be
/// sorted by [`sort_monitors`].
pub fn edge_at(monitors: &[Monitor], root_x: i32, root_y: i32) -> Option<EdgeHit> {
    let index = monitor_at(monitors, root_x, root_y)?;
    let monitor = &monitors[index];
    for side in ["left", "right", "top", "bottom"] {
        if !on_side(monitor, side, root_x, root_y)
            || has_neighbour(monitors, index, side, root_x, root_y)
        {
            continue;
        }
        return Some(EdgeHit {
            output: output_id(index),
            side,
            x: root_x - monitor.x,
            y: root_y - monitor.y,
            width: monitor.width,
            height: monitor.height,
        });
    }
    None
}

fn monitor_at(monitors: &[Monitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|monitor| {
        x >= monitor.x && x < monitor.right() && y >= monitor.y && y < monitor.bottom()
    })
}

fn on_side(monitor: &Monitor, side: &str, x: i32, y: i32) -> bool {
    match side {
        "left" => x <= monitor.x + EDGE_TOLERANCE,
        "right" => x >= monitor.right() - 1 - EDGE_TOLERANCE,
        "top" => y <= monitor.y + EDGE_TOLERANCE,
        "bottom" => y >= monitor.bottom() - 1 - EDGE_TOLERANCE,
        _ => false,
    }
}

fn has_neighbour(monitors: &[Monitor], index: usize, side: &str, x: i32, y: i32) -> bool {
    let monitor = &monitors[index];
    monitors.iter().enumerate().any(|(other_index, other)| {
        if other_index == index || same_rect(monitor, other) {
            return false;
        }
        let adjacent = match side {
            "left" => (monitor.x - other.right()).abs() <= SEAM_TOLERANCE,
            "right" => (other.x - monitor.right()).abs() <= SEAM_TOLERANCE,
            "top" => (monitor.y - other.bottom()).abs() <= SEAM_TOLERANCE,
            "bottom" => (other.y - monitor.bottom()).abs() <= SEAM_TOLERANCE,
            _ => return false,
        };
        if !adjacent {
            return false;
        }
        match side {
            "left" | "right" => {
                y >= other.y - SEAM_TOLERANCE && y <= other.bottom() + SEAM_TOLERANCE
            }
            _ => x >= other.x - SEAM_TOLERANCE && x <= other.right() + SEAM_TOLERANCE,
        }
    })
}

fn same_rect(a: &Monitor, b: &Monitor) -> bool {
    a.x == b.x && a.y == b.y && a.width == b.width && a.height == b.height
}

fn output_id(index: usize) -> u16 {
    u16::try_from(index).unwrap_or(u16::MAX)
}

fn output_dimension(value: i32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Cursor state derived from daemon status polling.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CursorVisibility {
    hidden: bool,
    status_misses: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAction {
    Hide,
    Show,
    None,
}

impl CursorVisibility {
    /// Feed one status poll. `Some(remote)` means the status was read and
    /// reports whether a remote peer owns focus; `None` means the daemon was
    /// unavailable.
    pub fn update(&mut self, remote: Option<bool>) -> CursorAction {
        match remote {
            Some(remote) => {
                self.status_misses = 0;
                match (remote, self.hidden) {
                    (true, false) => {
                        self.hidden = true;
                        CursorAction::Hide
                    }
                    (false, true) => {
                        self.hidden = false;
                        CursorAction::Show
                    }
                    _ => CursorAction::None,
                }
            }
            None => {
                self.status_misses = self.status_misses.saturating_add(1);
                if self.hidden && self.status_misses >= STATUS_MISS_LIMIT {
                    self.hidden = false;
                    CursorAction::Show
                } else {
                    CursorAction::None
                }
            }
        }
    }

    /// Record the real cursor state after a failed XFixes request so the next
    /// poll retries in the right direction.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    #[cfg(test)]
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }
}

struct HiddenCursor<'a, C: Connection + ?Sized> {
    connection: &'a C,
    window: Window,
    hidden: bool,
}

impl<'a, C: Connection + ?Sized> HiddenCursor<'a, C> {
    fn new(connection: &'a C, window: Window) -> Self {
        Self {
            connection,
            window,
            hidden: false,
        }
    }

    fn hide(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.hidden {
            return Ok(());
        }
        x11rb::protocol::xfixes::hide_cursor(self.connection, self.window)?.check()?;
        self.connection.flush()?;
        self.hidden = true;
        Ok(())
    }

    fn show(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !self.hidden {
            return Ok(());
        }
        x11rb::protocol::xfixes::show_cursor(self.connection, self.window)?.check()?;
        self.connection.flush()?;
        self.hidden = false;
        Ok(())
    }

    fn is_hidden(&self) -> bool {
        self.hidden
    }
}

impl<C: Connection + ?Sized> Drop for HiddenCursor<'_, C> {
    fn drop(&mut self) {
        // Every hide path (normal exit, daemon loss, signal, error) funnels
        // through here, so a visible cursor is never left behind.
        if self.hidden {
            let _ = x11rb::protocol::xfixes::show_cursor(self.connection, self.window);
            let _ = self.connection.flush();
        }
    }
}

fn query_monitors<C: Connection>(
    connection: &C,
    root: Window,
) -> Result<Vec<Monitor>, Box<dyn std::error::Error + Send + Sync>> {
    let reply = connection.randr_get_monitors(root, true)?.reply()?;
    let mut monitors = Vec::with_capacity(reply.monitors.len());
    for info in reply.monitors {
        let name = match connection.get_atom_name(info.name)?.reply() {
            Ok(reply) => String::from_utf8_lossy(&reply.name).into_owned(),
            Err(_) => String::new(),
        };
        monitors.push(Monitor {
            name,
            x: i32::from(info.x),
            y: i32::from(info.y),
            width: i32::from(info.width),
            height: i32::from(info.height),
        });
    }
    sort_monitors(&mut monitors);
    Ok(monitors)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingShape {
    pub cx: i32,
    pub cy: i32,
    pub radius: i32,
    pub stroke: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueFrame {
    pub window: VisualRect,
    pub alpha: u8,
    pub bands: [VisualRect; 4],
    pub band_count: usize,
    pub ring: Option<RingShape>,
    pub calibration: Option<CalibrationShape>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalibrationShape {
    pub protected: VisualRect,
    pub band: VisualRect,
    pub laser: Option<VisualRect>,
}

fn empty_rect() -> VisualRect {
    VisualRect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    }
}

fn push_band(frame: &mut CueFrame, output: VisualRect, side: Side) -> Option<()> {
    let band = edge_flash_rect(output, side, VISUAL_EDGE_THICKNESS)?;
    if frame.band_count >= frame.bands.len() {
        return None;
    }
    frame.bands[frame.band_count] = band;
    frame.band_count += 1;
    Some(())
}

fn calibration_band(
    output: VisualRect,
    side: Side,
    start: u16,
    end: u16,
    thickness: i32,
) -> Option<VisualRect> {
    if !output.is_valid() || start >= end || end > 1000 {
        return None;
    }
    let (extent, offset) = match side {
        Side::Left | Side::Right => (output.height, output.y),
        Side::Top | Side::Bottom => (output.width, output.x),
    };
    let extent = extent.max(1);
    let begin = offset + i32::from(start) * extent / 1000;
    let length = (offset + i32::from(end) * extent / 1000 - begin).max(1);
    let thickness = thickness.min(output.width.min(output.height)).max(1);
    Some(match side {
        Side::Left => VisualRect {
            x: output.x,
            y: begin,
            width: thickness,
            height: length,
        },
        Side::Right => VisualRect {
            x: output.x + output.width - thickness,
            y: begin,
            width: thickness,
            height: length,
        },
        Side::Top => VisualRect {
            x: begin,
            y: output.y,
            width: length,
            height: thickness,
        },
        Side::Bottom => VisualRect {
            x: begin,
            y: output.y + output.height - thickness,
            width: length,
            height: thickness,
        },
    })
}

fn calibration_laser(
    output: VisualRect,
    side: Side,
    cursor: u16,
    thickness: i32,
) -> Option<VisualRect> {
    if !output.is_valid() || cursor > 1000 {
        return None;
    }
    let thickness = thickness.clamp(1, output.width.min(output.height));
    let length = 34.min(match side {
        Side::Left | Side::Right => output.width,
        Side::Top | Side::Bottom => output.height,
    });
    Some(match side {
        Side::Left => VisualRect {
            x: output.x,
            y: output.y + i32::from(cursor) * output.height.max(1) / 1000,
            width: length,
            height: thickness,
        },
        Side::Right => VisualRect {
            x: output.x + output.width - length,
            y: output.y + i32::from(cursor) * output.height.max(1) / 1000,
            width: length,
            height: thickness,
        },
        Side::Top => VisualRect {
            x: output.x + i32::from(cursor) * output.width.max(1) / 1000,
            y: output.y,
            width: thickness,
            height: length,
        },
        Side::Bottom => VisualRect {
            x: output.x + i32::from(cursor) * output.width.max(1) / 1000,
            y: output.y + output.height - length,
            width: thickness,
            height: length,
        },
    })
}

/// Compute the root-coordinate shapes for one animation frame of a cue.
/// Enter cues draw both the edge band on the entry side and the expanding ring.
pub fn cue_frame(cue: &VisualCue, output: VisualRect, elapsed_ms: u32) -> Option<CueFrame> {
    if !cue.valid() || !output.is_valid() || elapsed_ms >= cue.duration_ms {
        return None;
    }
    let envelope = if cue.kind == VisualCueKind::Calibration {
        1.0
    } else {
        cue_alpha(elapsed_ms, cue.duration_ms)
    };
    if envelope <= 0.0 {
        return None;
    }
    let alpha = if cue.kind == VisualCueKind::Calibration {
        VISUAL_CUE_MAX_ALPHA
    } else {
        (envelope * f32::from(VISUAL_CUE_MAX_ALPHA))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    if alpha == 0 {
        return None;
    }
    let mut frame = CueFrame {
        window: output,
        alpha,
        bands: [empty_rect(); 4],
        band_count: 0,
        ring: None,
        calibration: None,
    };
    match cue.kind {
        VisualCueKind::Calibration => {
            let side = cue.side?;
            let calibration = cue.calibration?;
            frame.alpha = VISUAL_CUE_MAX_ALPHA;
            frame.calibration = Some(CalibrationShape {
                protected: edge_flash_rect(output, side, 2)?,
                band: calibration_band(output, side, calibration.start, calibration.end, 8)?,
                laser: calibration
                    .cursor
                    .and_then(|cursor| calibration_laser(output, side, cursor, 2)),
            });
        }
        VisualCueKind::EdgeFlash => {
            push_band(&mut frame, output, cue.side?)?;
        }
        VisualCueKind::IdentifyScreen => {
            for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
                push_band(&mut frame, output, side)?;
            }
        }
        VisualCueKind::Enter => {
            push_band(&mut frame, output, cue.side?)?;
            let x = cue.x?;
            let y = cue.y?;
            let phase = elapsed_ms as f32 / cue.duration_ms as f32;
            frame.ring = Some(RingShape {
                cx: output.x + x,
                cy: output.y + y,
                radius: ring_radius(phase),
                stroke: VISUAL_RING_STROKE,
            });
        }
    }
    Some(frame)
}

#[derive(Debug, Default)]
pub struct VisualCueState {
    last_sequence: Option<u64>,
    active: Option<ActiveCue>,
}

#[derive(Debug)]
struct ActiveCue {
    cue: VisualCue,
    started: Instant,
}

impl VisualCueState {
    /// Consume one successful status poll. `enabled` mirrors
    /// `Status.visual_cues`; when disabled or absent any active cue stops
    /// immediately and the sequence baseline resets so a later re-enable is
    /// accepted.
    pub fn observe(&mut self, enabled: bool, cue: Option<&VisualCue>, now: Instant) {
        let cue = if enabled || cue.is_some_and(|cue| cue.kind == VisualCueKind::Calibration) {
            cue
        } else {
            None
        };
        let Some(cue) = cue else {
            self.active = None;
            self.last_sequence = None;
            return;
        };
        if !cue.valid() {
            return;
        }
        if self.last_sequence.is_some_and(|last| cue.sequence <= last) {
            return;
        }
        self.last_sequence = Some(cue.sequence);
        self.active = Some(ActiveCue {
            cue: cue.clone(),
            started: now,
        });
    }

    pub fn frame(&mut self, monitors: &[Monitor], now: Instant) -> Option<CueFrame> {
        let elapsed = {
            let active = self.active.as_ref()?;
            let elapsed = now.saturating_duration_since(active.started);
            if elapsed >= Duration::from_millis(u64::from(active.cue.duration_ms)) {
                self.active = None;
                return None;
            }
            elapsed
        };
        let active = self.active.as_ref()?;
        let monitor = monitors.get(usize::from(active.cue.output))?;
        let output = VisualRect {
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
        };
        let elapsed_ms = u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX);
        cue_frame(&active.cue, output, elapsed_ms)
    }

    #[cfg(test)]
    pub fn active_sequence(&self) -> Option<u64> {
        self.active.as_ref().map(|active| active.cue.sequence)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArgbVisual {
    visual_id: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
}

fn rgb_masks_supported(red: u32, green: u32, blue: u32) -> bool {
    let combined = red | green | blue;
    red != 0
        && green != 0
        && blue != 0
        && (combined & 0xff00_0000) == 0
        && (red & green) == 0
        && (red & blue) == 0
        && (green & blue) == 0
}

fn select_argb_visual(screen: &Screen) -> Option<ArgbVisual> {
    screen
        .allowed_depths
        .iter()
        .filter(|depth| depth.depth == 32)
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| {
            visual.class == VisualClass::TRUE_COLOR
                && rgb_masks_supported(visual.red_mask, visual.green_mask, visual.blue_mask)
        })
        .map(|visual| ArgbVisual {
            visual_id: visual.visual_id,
            red_mask: visual.red_mask,
            green_mask: visual.green_mask,
            blue_mask: visual.blue_mask,
        })
}

fn scale_channel(value: u8, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    let scaled = (u32::from(value) * max + 127) / 255;
    (scaled << shift) & mask
}

fn argb_pixel(visual: ArgbVisual, alpha: u8) -> u32 {
    argb_pixel_rgb(visual, VISUAL_CUE_RGB, alpha)
}

fn argb_pixel_rgb(visual: ArgbVisual, color: (u8, u8, u8), alpha: u8) -> u32 {
    let (red, green, blue) = color;
    // X11 ARGB windows are composited with premultiplied colour channels.
    let premultiply = |value: u8| {
        u8::try_from((u32::from(value) * u32::from(alpha) + 127) / 255).unwrap_or(u8::MAX)
    };
    scale_channel(premultiply(red), visual.red_mask)
        | scale_channel(premultiply(green), visual.green_mask)
        | scale_channel(premultiply(blue), visual.blue_mask)
        | (u32::from(alpha) << 24)
}

fn compositor_available<C: Connection + ?Sized>(
    connection: &C,
    screen_num: usize,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let name = format!("_NET_WM_CM_S{screen_num}");
    let atom = connection
        .intern_atom(false, name.as_bytes())?
        .reply()?
        .atom;
    let owner = connection.get_selection_owner(atom)?.reply()?.owner;
    Ok(owner != 0)
}

fn x11_window_geometry(rect: VisualRect) -> Option<(i16, i16, u16, u16)> {
    if !rect.is_valid() {
        return None;
    }
    Some((
        i16::try_from(rect.x).ok()?,
        i16::try_from(rect.y).ok()?,
        u16::try_from(rect.width).ok()?,
        u16::try_from(rect.height).ok()?,
    ))
}

fn local_rect(rect: VisualRect, window: VisualRect) -> Option<Rectangle> {
    Some(Rectangle {
        x: i16::try_from(rect.x.checked_sub(window.x)?).ok()?,
        y: i16::try_from(rect.y.checked_sub(window.y)?).ok()?,
        width: u16::try_from(rect.width).ok()?,
        height: u16::try_from(rect.height).ok()?,
    })
}

fn ring_segments(ring: RingShape, window: VisualRect) -> Option<[Segment; RING_SEGMENTS]> {
    let cx = f32::from(i16::try_from(ring.cx.checked_sub(window.x)?).ok()?);
    let cy = f32::from(i16::try_from(ring.cy.checked_sub(window.y)?).ok()?);
    let radius = ring.radius as f32;
    let step = std::f32::consts::TAU / RING_SEGMENTS as f32;
    let mut segments = [Segment::default(); RING_SEGMENTS];
    for (index, segment) in segments.iter_mut().enumerate() {
        let start = step * index as f32;
        let end = start + step;
        let point = |angle: f32| -> Option<(i16, i16)> {
            let x = i16::try_from((cx + radius * angle.cos()).round() as i32).ok()?;
            let y = i16::try_from((cy + radius * angle.sin()).round() as i32).ok()?;
            Some((x, y))
        };
        let (x1, y1) = point(start)?;
        let (x2, y2) = point(end)?;
        *segment = Segment { x1, y1, x2, y2 };
    }
    Some(segments)
}

struct VisualOverlay<'a, C: Connection + ?Sized> {
    connection: &'a C,
    window: Window,
    region: u32,
    colormap: Colormap,
    clear_gc: Gcontext,
    draw_gc: Gcontext,
    rect: VisualRect,
    visual: ArgbVisual,
}

impl<'a, C: Connection + ?Sized> VisualOverlay<'a, C> {
    fn create(
        connection: &'a C,
        root: Window,
        visual: ArgbVisual,
        rect: VisualRect,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let (x, y, width, height) =
            x11_window_geometry(rect).ok_or("visual cue geometry out of range")?;
        let window = connection
            .generate_id()
            .map_err(|err| format!("visual cue window id allocation failed: {err}"))?;
        let colormap = connection
            .generate_id()
            .map_err(|err| format!("visual cue colormap id allocation failed: {err}"))?;
        let clear_gc = connection
            .generate_id()
            .map_err(|err| format!("visual cue GC id allocation failed: {err}"))?;
        let draw_gc = connection
            .generate_id()
            .map_err(|err| format!("visual cue GC id allocation failed: {err}"))?;

        let mut region = 0u32;
        let mut colormap_created = false;
        let mut window_created = false;
        let mut region_created = false;
        let mut clear_gc_created = false;
        let mut draw_gc_created = false;
        let result: Result<(), Box<dyn std::error::Error + Send + Sync>> = (|| {
            connection
                .create_colormap(ColormapAlloc::NONE, colormap, root, visual.visual_id)?
                .check()?;
            colormap_created = true;

            let aux = CreateWindowAux::new()
                .background_pixel(0u32)
                .border_pixel(0u32)
                .override_redirect(1u32)
                .event_mask(EventMask::NO_EVENT)
                .do_not_propogate_mask(EventMask::NO_EVENT)
                .colormap(colormap);
            connection
                .create_window(
                    32,
                    window,
                    root,
                    x,
                    y,
                    width,
                    height,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    visual.visual_id,
                    &aux,
                )?
                .check()?;
            window_created = true;

            // Create an explicit EMPTY region resource. Passing 0/None to
            // XFixesSetWindowShapeRegion clears the input shape, which restores
            // the full window rectangle and would block pointer input.
            region = connection
                .generate_id()
                .map_err(|err| format!("visual cue input region id allocation failed: {err}"))?;
            connection.xfixes_create_region(region, &[])?.check()?;
            region_created = true;
            connection
                .xfixes_set_window_shape_region(window, SK::INPUT, 0, 0, region)?
                .check()?;

            let clear_aux = CreateGCAux::new().foreground(0u32).plane_mask(u32::MAX);
            connection
                .create_gc(clear_gc, window, &clear_aux)?
                .check()?;
            clear_gc_created = true;

            let draw_aux = CreateGCAux::new()
                .foreground(0u32)
                .plane_mask(u32::MAX)
                .line_width(VISUAL_RING_STROKE.max(1) as u32)
                .cap_style(CapStyle::ROUND)
                .join_style(JoinStyle::ROUND);
            connection.create_gc(draw_gc, window, &draw_aux)?.check()?;
            draw_gc_created = true;

            connection.map_window(window)?.check()?;
            connection
                .configure_window(
                    window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )?
                .check()?;
            connection.flush()?;
            Ok(())
        })();

        if let Err(err) = result {
            if draw_gc_created {
                let _ = connection.free_gc(draw_gc);
            }
            if clear_gc_created {
                let _ = connection.free_gc(clear_gc);
            }
            if window_created {
                let _ = connection.destroy_window(window);
            }
            if region_created {
                let _ = connection.xfixes_destroy_region(region);
            }
            if colormap_created {
                let _ = connection.free_colormap(colormap);
            }
            let _ = connection.flush();
            return Err(err);
        }

        Ok(Self {
            connection,
            window,
            region,
            colormap,
            clear_gc,
            draw_gc,
            rect,
            visual,
        })
    }

    fn reconfigure(
        &mut self,
        rect: VisualRect,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (x, y, width, height) =
            x11_window_geometry(rect).ok_or("visual cue geometry out of range")?;
        let aux = ConfigureWindowAux::new()
            .x(i32::from(x))
            .y(i32::from(y))
            .width(u32::from(width))
            .height(u32::from(height))
            .stack_mode(StackMode::ABOVE);
        self.connection
            .configure_window(self.window, &aux)?
            .check()?;
        self.connection.flush()?;
        self.rect = rect;
        Ok(())
    }

    fn draw(&self, frame: &CueFrame) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let width = u16::try_from(self.rect.width)?;
        let height = u16::try_from(self.rect.height)?;
        let full = Rectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        self.connection
            .poly_fill_rectangle(self.window, self.clear_gc, &[full])?;

        let pixel = argb_pixel(self.visual, frame.alpha);
        let mut gc_aux = ChangeGCAux::new().foreground(pixel);
        if let Some(ring) = frame.ring {
            gc_aux = gc_aux.line_width(u32::try_from(ring.stroke.max(1)).unwrap_or(1));
        }
        self.connection.change_gc(self.draw_gc, &gc_aux)?;

        let mut rects = [Rectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }; 4];
        let mut count = 0;
        for band in frame.bands.iter().take(frame.band_count) {
            if let Some(rect) = local_rect(*band, frame.window) {
                rects[count] = rect;
                count += 1;
            }
        }
        if count > 0 {
            self.connection
                .poly_fill_rectangle(self.window, self.draw_gc, &rects[..count])?;
        }

        if let Some(calibration) = frame.calibration {
            let draw_rect = |rect: VisualRect, color: (u8, u8, u8), alpha: u8| {
                if let Some(local) = local_rect(rect, frame.window) {
                    let pixel = argb_pixel_rgb(self.visual, color, alpha);
                    let aux = ChangeGCAux::new().foreground(pixel);
                    let _ = self.connection.change_gc(self.draw_gc, &aux);
                    let _ =
                        self.connection
                            .poly_fill_rectangle(self.window, self.draw_gc, &[local]);
                }
            };
            draw_rect(calibration.protected, VISUAL_CALIBRATION_PROTECTED_RGB, 70);
            draw_rect(calibration.band, VISUAL_CALIBRATION_RGB, 220);
            if let Some(laser) = calibration.laser {
                let glow = VisualRect {
                    width: laser.width + 2,
                    height: laser.height + 2,
                    x: laser.x.saturating_sub(1),
                    y: laser.y.saturating_sub(1),
                };
                draw_rect(glow, VISUAL_CALIBRATION_RGB, 70);
                draw_rect(laser, VISUAL_CALIBRATION_RGB, 255);
            }
        }
        if let Some(ring) = frame.ring {
            if let Some(segments) = ring_segments(ring, frame.window) {
                self.connection
                    .poly_segment(self.window, self.draw_gc, &segments)?;
            }
        }
        self.connection.flush()?;
        Ok(())
    }
}

impl<C: Connection + ?Sized> Drop for VisualOverlay<'_, C> {
    fn drop(&mut self) {
        let _ = self.connection.destroy_window(self.window);
        let _ = self.connection.xfixes_destroy_region(self.region);
        let _ = self.connection.free_gc(self.clear_gc);
        let _ = self.connection.free_gc(self.draw_gc);
        let _ = self.connection.free_colormap(self.colormap);
        let _ = self.connection.flush();
    }
}

/// Run the X11 backend until a shutdown signal arrives.
pub async fn run(
    socket: PathBuf,
    repeat: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let mut worker = tokio::task::spawn_blocking(move || run_loop(socket, repeat, worker_stop));
    let signal = tokio::select! {
        result = &mut worker => {
            result??;
            return Ok(());
        }
        signal = crate::shutdown_signal() => signal,
    };
    stop.store(true, Ordering::SeqCst);
    worker.await??;
    signal?;
    Ok(())
}

fn run_loop(
    socket: PathBuf,
    repeat: Duration,
    stop: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (connection, screen_num) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen_num].root;
    let randr_version = connection
        .randr_query_version(1, 5)?
        .reply()
        .map_err(|err| format!("XRandR 1.5 unavailable: {err}"))?;
    if randr_version.major_version < 1
        || (randr_version.major_version == 1 && randr_version.minor_version < 5)
    {
        return Err(format!(
            "XRandR 1.5 required for monitor geometry (server reports {}.{})",
            randr_version.major_version, randr_version.minor_version
        )
        .into());
    }
    // Missing XFixes is not fatal: only cursor hiding and the passive visual
    // overlay need it, and the edge bridge must keep running. The extension
    // check itself can fail before a cookie is returned, so handle both layers.
    let xfixes_version = match connection.xfixes_query_version(5, 0) {
        Ok(cookie) => match cookie.reply() {
            Ok(reply) => Some((reply.major_version, reply.minor_version)),
            Err(err) => {
                eprintln!("limina-bridge: XFixes unavailable, cursor hiding disabled: {err}");
                None
            }
        },
        Err(err) => {
            eprintln!("limina-bridge: XFixes unavailable, cursor hiding disabled: {err}");
            None
        }
    };
    let cursor_control = xfixes_version.is_some();

    let mut monitors = query_monitors(&connection, root)?;
    if monitors.is_empty() {
        return Err("XRandR reported no active monitors".into());
    }

    let mut link = ControlLink::new(socket.clone());
    let mut last_reported: Option<Vec<Monitor>> = None;
    let mut report_retry_at = Instant::now();
    let mut report_error_logged = false;
    let mut monitor_error_logged = false;
    let mut edge_gate = EdgeGate::default();
    let mut edge_active = false;
    let mut status_connection: Option<StatusConnection> = None;
    let mut next_status = Instant::now();
    let mut next_screens = Instant::now() + SCREEN_POLL;
    let mut visibility = CursorVisibility::default();
    let mut cursor = HiddenCursor::new(&connection, root);
    let mut cursor_error_logged = false;

    let mut overlay_visual = if xfixes_version.is_some_and(|(major, _)| major >= XFIXES_SHAPE_MAJOR)
    {
        let screen = &connection.setup().roots[screen_num];
        match select_argb_visual(screen) {
            Some(visual) => match compositor_available(&connection, screen_num) {
                Ok(true) => Some(visual),
                Ok(false) => {
                    eprintln!(
                        "limina-bridge: visual cues disabled: no compositing manager owns \
                         _NET_WM_CM_S{screen_num}; an ARGB overlay would not be transparent"
                    );
                    None
                }
                Err(err) => {
                    eprintln!(
                        "limina-bridge: visual cues disabled: could not query the compositing \
                         manager: {err}"
                    );
                    None
                }
            },
            None => {
                eprintln!(
                    "limina-bridge: visual cues disabled: X server has no 32-bit TrueColor \
                     ARGB visual"
                );
                None
            }
        }
    } else {
        eprintln!(
            "limina-bridge: visual cues disabled: XFixes {XFIXES_SHAPE_MAJOR}.0+ required for \
             input passthrough"
        );
        None
    };
    let mut cue_state = VisualCueState::default();
    let mut overlay: Option<VisualOverlay<'_, x11rb::rust_connection::RustConnection>> = None;
    let mut overlay_error_logged = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();

        if now >= next_screens {
            match query_monitors(&connection, root) {
                Ok(current) if !current.is_empty() => {
                    monitors = current;
                    monitor_error_logged = false;
                }
                Ok(_) => {}
                Err(err) => {
                    if !monitor_error_logged {
                        eprintln!("limina-bridge: monitor query failed: {err}");
                        monitor_error_logged = true;
                    }
                }
            }
            next_screens = now + SCREEN_POLL;
        }

        let needs_report = last_reported.as_ref() != Some(&monitors);
        if needs_report && now >= report_retry_at {
            if link
                .request(&report_outputs_payload(&monitors))
                .is_some_and(|reply| reply.ok)
            {
                last_reported = Some(monitors.clone());
                report_error_logged = false;
            } else {
                report_retry_at = Instant::now() + REPORT_RETRY;
                if !report_error_logged {
                    eprintln!("limina-bridge: could not report outputs to the daemon");
                    report_error_logged = true;
                }
            }
        }

        let pointer = connection.query_pointer(root)?.reply()?;
        let hit = if pointer.same_screen {
            edge_at(
                &monitors,
                i32::from(pointer.root_x),
                i32::from(pointer.root_y),
            )
        } else {
            None
        };
        if hit.is_some() {
            edge_active = true;
        } else if edge_active {
            edge_active = false;
            let _ = link.request(&edge_cancel_payload());
        }
        if let Some(hit) = edge_gate.update(hit, Instant::now()) {
            let accepted = link
                .request(&edge_payload(
                    hit.output, hit.side, hit.x, hit.y, hit.width, hit.height,
                ))
                .is_some_and(|reply| reply.ok);
            let now = Instant::now();
            if accepted {
                edge_gate.accept(hit);
            } else {
                edge_gate.reject(hit, now, repeat);
            }
        }

        if now >= next_status {
            let status = read_status(&socket, &mut status_connection);
            if let Some(status) = status.as_ref() {
                cue_state.observe(
                    status.visual_cues,
                    status.visual_cue.as_ref(),
                    Instant::now(),
                );
            }
            let calibration = status.as_ref().is_some_and(|status| {
                status
                    .visual_cue
                    .as_ref()
                    .is_some_and(|cue| cue.kind == VisualCueKind::Calibration)
            });
            next_status = now
                + if calibration {
                    CALIBRATION_STATUS_POLL
                } else {
                    STATUS_POLL
                };
            let remote = status
                .as_ref()
                .map(|status| status.enabled && status.peer.is_some());
            if cursor_control {
                match visibility.update(remote) {
                    CursorAction::Hide => {
                        if let Err(err) = cursor.hide() {
                            visibility.set_hidden(false);
                            if !cursor_error_logged {
                                eprintln!("limina-bridge: could not hide cursor: {err}");
                                cursor_error_logged = true;
                            }
                        } else {
                            cursor_error_logged = false;
                        }
                    }
                    CursorAction::Show => {
                        if let Err(err) = cursor.show() {
                            visibility.set_hidden(true);
                            if !cursor_error_logged {
                                eprintln!("limina-bridge: could not show cursor: {err}");
                                cursor_error_logged = true;
                            }
                        } else {
                            cursor_error_logged = false;
                        }
                    }
                    CursorAction::None => {}
                }
            }
        }

        match cue_state.frame(&monitors, Instant::now()) {
            Some(frame) => {
                if let Some(visual) = overlay_visual {
                    if x11_window_geometry(frame.window).is_none() {
                        overlay = None;
                    } else {
                        if let Some(existing) = overlay.as_mut() {
                            if existing.rect != frame.window {
                                if let Err(err) = existing.reconfigure(frame.window) {
                                    if !overlay_error_logged {
                                        eprintln!(
                                            "limina-bridge: visual cue overlay resize failed: {err}"
                                        );
                                        overlay_error_logged = true;
                                    }
                                    overlay = None;
                                }
                            }
                        }
                        if overlay.is_none() {
                            match VisualOverlay::create(&connection, root, visual, frame.window) {
                                Ok(created) => {
                                    overlay = Some(created);
                                    overlay_error_logged = false;
                                }
                                Err(err) => {
                                    if !overlay_error_logged {
                                        eprintln!(
                                            "limina-bridge: visual cue overlay unavailable: {err}"
                                        );
                                        overlay_error_logged = true;
                                    }
                                    overlay_visual = None;
                                }
                            }
                        }
                        if let Some(active) = overlay.as_ref() {
                            if let Err(err) = active.draw(&frame) {
                                if !overlay_error_logged {
                                    eprintln!("limina-bridge: visual cue draw failed: {err}");
                                    overlay_error_logged = true;
                                }
                                overlay = None;
                            }
                        }
                    }
                }
            }
            None => {
                overlay = None;
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }

    drop(overlay);
    if cursor.is_hidden() {
        if let Err(err) = cursor.show() {
            eprintln!("limina-bridge: failed to restore cursor: {err}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> Monitor {
        Monitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
        }
    }

    fn sorted(mut monitors: Vec<Monitor>) -> Vec<Monitor> {
        sort_monitors(&mut monitors);
        monitors
    }

    fn hit(output: u16, side: &'static str, x: i32, y: i32, width: i32, height: i32) -> EdgeHit {
        EdgeHit {
            output,
            side,
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn output_payload_sorts_monitors_and_assigns_stable_ids() {
        let monitors = sorted(vec![
            monitor("DP-1", 2560, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 2560, 1440),
        ]);
        assert_eq!(
            report_outputs_payload(&monitors),
            json!({
                "cmd": "report_outputs",
                "outputs": [
                    {
                        "id": 0,
                        "x": 0,
                        "y": 0,
                        "width": 2560,
                        "height": 1440,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                    {
                        "id": 1,
                        "x": 2560,
                        "y": 0,
                        "width": 1920,
                        "height": 1080,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                ],
            })
        );
    }

    #[test]
    fn output_payload_preserves_negative_offsets() {
        let monitors = sorted(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("DP-2", -2560, 120, 2560, 1440),
        ]);
        let payload = report_outputs_payload(&monitors);
        let outputs = payload["outputs"].as_array().expect("outputs array");
        assert_eq!(outputs[0]["x"], -2560);
        assert_eq!(outputs[0]["y"], 120);
        assert_eq!(outputs[1]["x"], 0);
    }

    #[test]
    fn single_monitor_reports_each_outer_edge_relative_to_the_monitor() {
        let monitors = [monitor("eDP-1", 0, 0, 1920, 1080)];
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 1919, 500),
            Some(hit(0, "right", 1919, 500, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 500, 0),
            Some(hit(0, "top", 500, 0, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 500, 1079),
            Some(hit(0, "bottom", 500, 1079, 1920, 1080))
        );
        assert_eq!(edge_at(&monitors, 500, 500), None);
    }

    #[test]
    fn horizontal_neighbour_is_an_internal_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 0, 2560, 1440),
        ]);
        assert_eq!(edge_at(&monitors, 1919, 700), None);
        assert_eq!(edge_at(&monitors, 1920, 700), None);
    }

    #[test]
    fn vertical_neighbour_is_an_internal_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 0, 1080, 1920, 1080),
        ]);
        assert_eq!(edge_at(&monitors, 500, 1079), None);
        assert_eq!(edge_at(&monitors, 500, 1080), None);
        assert_eq!(
            edge_at(&monitors, 500, 2159),
            Some(hit(1, "bottom", 500, 1079, 1920, 1080))
        );
    }

    #[test]
    fn diagonal_neighbour_does_not_cover_the_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 1080, 1920, 1080),
        ]);
        assert_eq!(
            edge_at(&monitors, 1919, 500),
            Some(hit(0, "right", 1919, 500, 1920, 1080))
        );
    }

    #[test]
    fn multi_output_offsets_produce_output_relative_coordinates() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 1080, 2560, 1440),
        ]);
        assert_eq!(
            edge_at(&monitors, 4479, 2000),
            Some(hit(1, "right", 2559, 920, 2560, 1440))
        );
        assert_eq!(
            edge_at(&monitors, 3000, 2519),
            Some(hit(1, "bottom", 1080, 1439, 2560, 1440))
        );
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
    }

    #[test]
    fn mirrored_monitors_do_not_create_a_seam() {
        let monitors = [
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 1920, 1080),
        ];
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
    }

    #[test]
    fn cursor_starts_visible_and_follows_remote_focus() {
        let mut cursor = CursorVisibility::default();
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert!(cursor.is_hidden());
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
    }

    #[test]
    fn cursor_restores_after_consecutive_status_misses() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert!(cursor.is_hidden());
        assert_eq!(cursor.update(None), CursorAction::Show);
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(None), CursorAction::None);
    }

    #[test]
    fn status_recovery_resets_the_miss_counter() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert_eq!(cursor.update(None), CursorAction::Show);
    }

    #[test]
    fn failed_hide_retries_on_the_next_remote_poll() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        cursor.set_hidden(false);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
    }

    #[test]
    fn failed_show_retries_on_the_next_local_poll() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        cursor.set_hidden(true);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
    }

    #[test]
    fn accepted_edge_is_latched_until_the_pointer_leaves() {
        let mut gate = EdgeGate::default();
        let edge = hit(0, "right", 1919, 500, 1920, 1080);
        let now = Instant::now();
        assert_eq!(gate.update(Some(edge), now), Some(edge));
        gate.accept(edge);
        assert_eq!(gate.update(Some(edge), now + Duration::from_secs(1)), None);
        assert_eq!(gate.update(None, now + Duration::from_secs(2)), None);
        assert_eq!(
            gate.update(Some(edge), now + Duration::from_secs(2)),
            Some(edge)
        );
    }

    #[test]
    fn rejected_edge_retries_after_the_repeat_interval() {
        let mut gate = EdgeGate::default();
        let edge = hit(0, "right", 1919, 500, 1920, 1080);
        let now = Instant::now();
        let repeat = Duration::from_millis(40);
        assert_eq!(gate.update(Some(edge), now), Some(edge));
        gate.reject(edge, now, repeat);
        assert_eq!(
            gate.update(Some(edge), now + Duration::from_millis(10)),
            None
        );
        assert_eq!(
            gate.update(Some(edge), now + repeat),
            Some(edge),
            "a rejected hint must be retried"
        );
    }

    #[test]
    fn a_different_edge_is_not_blocked_by_the_previous_latch() {
        let mut gate = EdgeGate::default();
        let right = hit(0, "right", 1919, 500, 1920, 1080);
        let top = hit(0, "top", 500, 0, 1920, 1080);
        let now = Instant::now();
        assert_eq!(gate.update(Some(right), now), Some(right));
        gate.accept(right);
        assert_eq!(
            gate.update(Some(top), now + Duration::from_millis(1)),
            Some(top)
        );
    }

    fn visual_rect(x: i32, y: i32, width: i32, height: i32) -> VisualRect {
        VisualRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn visual_cue_sequences_are_deduplicated_and_expire() {
        let monitors = [monitor("eDP-1", 0, 0, 1920, 1080)];
        let t0 = Instant::now();
        let cue = VisualCue::edge_flash(4, 0, Side::Right);
        let mut state = VisualCueState::default();
        state.observe(true, Some(&cue), t0);
        assert_eq!(state.active_sequence(), Some(4));
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(20))
                .is_some()
        );
        state.observe(true, Some(&cue), t0 + Duration::from_millis(100));
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(200))
                .is_some()
        );
        state.observe(true, Some(&cue), t0 + Duration::from_millis(350));
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(350))
                .is_none()
        );
        assert_eq!(state.active_sequence(), None);
    }

    #[test]
    fn visual_cue_stops_promptly_when_disabled_or_missing() {
        let monitors = [monitor("eDP-1", 0, 0, 1920, 1080)];
        let t0 = Instant::now();
        let cue = VisualCue::identify_screen(9, 0);
        let mut state = VisualCueState::default();
        state.observe(false, Some(&cue), t0);
        assert_eq!(state.active_sequence(), None);

        state.observe(true, Some(&cue), t0);
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(60))
                .is_some()
        );
        state.observe(false, Some(&cue), t0 + Duration::from_millis(80));
        assert_eq!(state.active_sequence(), None);
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(80))
                .is_none()
        );

        let next = VisualCue::edge_flash(1, 0, Side::Left);
        state.observe(true, Some(&next), t0 + Duration::from_millis(90));
        assert_eq!(state.active_sequence(), Some(1));
        state.observe(true, None, t0 + Duration::from_millis(100));
        assert_eq!(state.active_sequence(), None);
        assert!(
            state
                .frame(&monitors, t0 + Duration::from_millis(100))
                .is_none()
        );
    }

    #[test]
    fn visual_cue_ignores_stale_and_invalid_sequences() {
        let monitors = [monitor("eDP-1", 0, 0, 1920, 1080)];
        let t0 = Instant::now();
        let mut state = VisualCueState::default();
        let newer = VisualCue::edge_flash(5, 0, Side::Top);
        state.observe(true, Some(&newer), t0);
        let stale = VisualCue::edge_flash(4, 0, Side::Left);
        state.observe(true, Some(&stale), t0 + Duration::from_millis(10));
        let frame = state
            .frame(&monitors, t0 + Duration::from_millis(60))
            .expect("newer cue remains active");
        assert_eq!(
            frame.bands[0],
            edge_flash_rect(frame.window, Side::Top, VISUAL_EDGE_THICKNESS).unwrap()
        );

        let invalid = VisualCue {
            sequence: 9,
            kind: VisualCueKind::EdgeFlash,
            output: 0,
            side: None,
            x: None,
            y: None,
            calibration: None,
            duration_ms: 350,
        };
        state.observe(true, Some(&invalid), t0 + Duration::from_millis(70));
        assert_eq!(state.active_sequence(), Some(5));
    }

    #[test]
    fn calibration_frame_draws_range_band_and_laser() {
        let rect = visual_rect(100, 50, 1920, 1080);
        let cue = VisualCue::calibration(
            1,
            0,
            Side::Right,
            limina_ipc::VisualCalibration {
                start: 250,
                end: 750,
                cursor: Some(500),
            },
        );
        let frame = cue_frame(&cue, rect, 0).expect("calibration frame at start");
        assert_eq!(frame.alpha, VISUAL_CUE_MAX_ALPHA);
        let calibration = frame.calibration.expect("calibration shapes");
        assert_eq!(calibration.band.width, 8);
        assert!(calibration.laser.is_some());
    }

    #[test]
    fn edge_and_identify_frames_use_six_pixel_outer_bands() {
        let rect = visual_rect(100, 50, 1920, 1080);
        let edge = VisualCue::edge_flash(1, 0, Side::Right);
        let frame = cue_frame(&edge, rect, 60).expect("edge frame");
        assert_eq!(frame.window, rect);
        assert_eq!(frame.band_count, 1);
        assert_eq!(
            frame.bands[0],
            edge_flash_rect(rect, Side::Right, VISUAL_EDGE_THICKNESS).unwrap()
        );
        assert_eq!(frame.bands[0].width, VISUAL_EDGE_THICKNESS);
        assert_eq!(frame.alpha, VISUAL_CUE_MAX_ALPHA);
        assert!(frame.ring.is_none());

        let identify = VisualCue::identify_screen(2, 0);
        let frame = cue_frame(&identify, rect, 60).expect("identify frame");
        assert_eq!(frame.band_count, 4);
        for (index, side) in [Side::Left, Side::Right, Side::Top, Side::Bottom]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                frame.bands[index],
                edge_flash_rect(rect, side, VISUAL_EDGE_THICKNESS).unwrap()
            );
        }
    }

    #[test]
    fn enter_frame_combines_edge_band_and_expanding_ring() {
        let rect = visual_rect(1920, 0, 2560, 1440);
        let cue = VisualCue::enter(3, 1, Side::Left, 12, 300);
        let early = cue_frame(&cue, rect, 50).expect("early enter frame");
        let late = cue_frame(&cue, rect, 250).expect("late enter frame");
        assert_eq!(early.band_count, 1);
        assert_eq!(
            early.bands[0],
            edge_flash_rect(rect, Side::Left, VISUAL_EDGE_THICKNESS).unwrap()
        );
        assert_eq!(late.bands[0], early.bands[0]);
        let early_ring = early.ring.expect("early ring");
        let late_ring = late.ring.expect("late ring");
        assert_eq!((early_ring.cx, early_ring.cy), (1932, 300));
        assert_eq!(early_ring.stroke, VISUAL_RING_STROKE);
        assert_eq!(early_ring.radius, ring_radius(50.0 / 300.0));
        assert!(late_ring.radius > early_ring.radius);
    }

    #[test]
    fn cue_frame_rejects_zero_alpha_and_expired_cues() {
        let rect = visual_rect(0, 0, 1920, 1080);
        let cue = VisualCue::edge_flash(1, 0, Side::Bottom);
        assert!(cue_frame(&cue, rect, 0).is_none());
        assert!(cue_frame(&cue, rect, cue.duration_ms).is_none());
        assert!(cue_frame(&cue, rect, cue.duration_ms + 50).is_none());
        assert!(cue_frame(&cue, visual_rect(0, 0, 0, 0), 60).is_none());
    }

    #[test]
    fn argb_pixel_and_geometry_helpers_match_x11_requirements() {
        let visual = ArgbVisual {
            visual_id: 0x21,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        };
        assert_eq!(argb_pixel(visual, 0), 0x0000_0000);
        assert_eq!(argb_pixel(visual, 0x80), 0x8080_2e4f);
        assert_eq!(argb_pixel(visual, 0xff), 0xffff_5c9e);

        assert!(rgb_masks_supported(0x00ff_0000, 0x0000_ff00, 0x0000_00ff));
        assert!(!rgb_masks_supported(0x3ff0_0000, 0x000f_fc00, 0x0000_03ff));
        assert!(!rgb_masks_supported(0, 0xff00, 0xff));

        assert_eq!(
            x11_window_geometry(visual_rect(-1920, 0, 2560, 1440)),
            Some((-1920, 0, 2560, 1440))
        );
        assert_eq!(
            x11_window_geometry(visual_rect(40_000, 0, 1920, 1080)),
            None
        );
        assert_eq!(x11_window_geometry(visual_rect(0, 0, 0, 1080)), None);

        let window = visual_rect(100, 50, 1920, 1080);
        let band = local_rect(visual_rect(100, 50, 6, 1080), window).expect("local band");
        assert_eq!((band.x, band.y), (0, 0));
        assert_eq!((band.width, band.height), (6, 1080));
        let segments = ring_segments(
            RingShape {
                cx: 150,
                cy: 150,
                radius: 20,
                stroke: VISUAL_RING_STROKE,
            },
            window,
        )
        .expect("ring segments");
        assert_eq!(segments[0].x1, segments[RING_SEGMENTS - 1].x2);
        assert_eq!(segments[0].y1, segments[RING_SEGMENTS - 1].y2);
    }
}
