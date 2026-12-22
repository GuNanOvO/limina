//! Network-wide interactive seam calibration overlays.
//!
//! Every online node renders all seams that touch its local outputs from the
//! authoritative `Status.calibration_session` draft table. Each endpoint edits
//! only its own side range; the node service merges the two revisions and
//! broadcasts the full table. Rays are computed by `limina_layout::screen_rays`
//! from the live pointer and every seam range.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, Lang, lang, t};
use crate::model::{
    Action, CalibrationDrag, CalibrationSeamDraft, CalibrationUi, Model, OverlayRestore,
};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::theme::*;
use super::calibration_geometry::{
    HandleGeometry, HandleKind, LABEL_HEIGHT, OutputLayout, SeamLayoutInput, layout_output,
};
use super::layout::calibratable_seams;

const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);
const DRAG_THRESHOLD_PX: f32 = 4.0;
const MIN_SPAN_PX: f32 = 80.0;
const RAY_GAP_PX: f32 = 10.0;
const HUD_FADE_OPACITY: f32 = 0.12;
const HUD_POINTER_MARGIN: f32 = 40.0;
const HUD_RAY_MARGIN: f32 = 24.0;
const HUD_FULL_WIDTH: f32 = 356.0;
const HUD_FULL_HEIGHT: f32 = 156.0;
const HUD_FULL_NOTE_HEIGHT: f32 = 182.0;
const HUD_COMPACT_WIDTH: f32 = 300.0;
const HUD_COMPACT_HEIGHT: f32 = 34.0;
const HUD_SMALL_WIDTH: f32 = 640.0;
const HUD_SMALL_HEIGHT: f32 = 420.0;
const HUD_TINY_WIDTH: f32 = 360.0;
const HUD_TINY_HEIGHT: f32 = 240.0;

fn tr(en: &'static str, zh: &'static str) -> &'static str {
    match lang() {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

fn screen_title(output_id: u16) -> String {
    format!("{} {}", t(Key::LayoutCalibrationScreen), output_id + 1)
}

fn measured_button_width(ctx: &egui::Context, raw: &str, min_width: f32) -> f32 {
    let (icon, label) = icons::split_label(raw);
    let text_font = egui::FontId::new(ControlSize::Standard.font_size(), semibold_family());
    let content = match icon {
        Some(icon) => {
            let mut job = egui::text::LayoutJob::default();
            job.append(
                icon.ch(),
                0.0,
                egui::TextFormat {
                    font_id: icons::font(ControlSize::Standard.icon_size()),
                    color: egui::Color32::PLACEHOLDER,
                    valign: egui::Align::Center,
                    ..Default::default()
                },
            );
            job.append(
                " ",
                0.0,
                egui::TextFormat {
                    font_id: text_font.clone(),
                    color: egui::Color32::PLACEHOLDER,
                    valign: egui::Align::Center,
                    ..Default::default()
                },
            );
            job.append(
                label,
                0.0,
                egui::TextFormat {
                    font_id: text_font,
                    color: egui::Color32::PLACEHOLDER,
                    valign: egui::Align::Center,
                    ..Default::default()
                },
            );
            ctx.fonts(|fonts| fonts.layout_job(job)).size().x
        }
        None => {
            ctx.fonts(|fonts| {
                fonts.layout_no_wrap(label.to_owned(), text_font, egui::Color32::PLACEHOLDER)
            })
            .size()
            .x
        }
    };
    min_width.max(content + 2.0 * ControlSize::Standard.padding().x)
}

fn calibration_bar_outer_width(ctx: &egui::Context, title: &str, buttons: [&str; 3]) -> f32 {
    let title_width = ctx
        .fonts(|fonts| fonts.layout_no_wrap(title.to_owned(), TypeRole::Label.font_id(), ink()))
        .size()
        .x;
    let button_widths: Vec<f32> = buttons
        .into_iter()
        .map(|raw| measured_button_width(ctx, raw, ControlWidth::Regular.resolve(0.0)))
        .collect();
    let gap = SPACE_2;
    let content = title_width + 1.0 + 4.0 * gap + button_widths.iter().sum::<f32>();
    content + 2.0 * SPACE_3 + 2.0
}

fn wayland_fallback_active(model: &Model) -> bool {
    model.calibration.fallback_applied
        && model
            .server
            .status
            .layout
            .as_ref()
            .is_some_and(|layout| layout.outputs.len() > 1)
}

fn wayland_fallback_note(model: &Model) -> Option<&'static str> {
    wayland_fallback_active(model).then(|| t(Key::LayoutCalibrationWaylandFallback))
}

fn with_alpha(color: egui::Color32, alpha: u8) -> egui::Color32 {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

fn scale_alpha(color: egui::Color32, factor: f32) -> egui::Color32 {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let alpha = (f32::from(a) * factor.clamp(0.0, 1.0)).round() as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

fn blend(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let [ar, ag, ab, aa] = a.to_srgba_unmultiplied();
    let [br, bg, bb, ba] = b.to_srgba_unmultiplied();
    let lerp = |x: u8, y: u8| -> u8 {
        (f32::from(x) + (f32::from(y) - f32::from(x)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    egui::Color32::from_rgba_unmultiplied(lerp(ar, br), lerp(ag, bg), lerp(ab, bb), lerp(aa, ba))
}

fn is_light(color: egui::Color32) -> bool {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b) > 150.0
}

fn overlaps(a: egui::Rect, b: egui::Rect) -> bool {
    let width = (a.right().min(b.right()) - a.left().max(b.left())).max(0.0);
    let height = (a.bottom().min(b.bottom()) - a.top().max(b.top())).max(0.0);
    width * height > 0.01
}

fn snap_to_pixel_center(value: f32, ppp: f32) -> f32 {
    let ppp = ppp.max(0.01);
    ((value * ppp).floor() + 0.5) / ppp
}

fn snap_edge_along(along: f32, rect: egui::Rect, side: limina_proto::Side) -> f32 {
    let extent = match side {
        limina_proto::Side::Left | limina_proto::Side::Right => rect.height().max(1.0),
        limina_proto::Side::Top | limina_proto::Side::Bottom => rect.width().max(1.0),
    };
    let threshold = (DRAG_THRESHOLD_PX / extent).max(0.004);
    if along <= threshold {
        0.0
    } else if along >= 1.0 - threshold {
        1.0
    } else {
        along
    }
}

fn selected_fill_color(
    colors: CalibrationColors,
    seam: egui::Color32,
    active: bool,
    hovered: bool,
) -> egui::Color32 {
    let base = blend(colors.selected_fill, seam, 0.25);
    let alpha = if active {
        156
    } else if hovered {
        122
    } else {
        78
    };
    with_alpha(base, alpha)
}

fn band_color(
    colors: CalibrationColors,
    side: limina_proto::Side,
    track: u8,
    active: bool,
    hovered: bool,
) -> egui::Color32 {
    let (base, hover) = seam_palette(colors, side, track);
    if active || hovered { hover } else { base }
}

fn seam_palette(
    colors: CalibrationColors,
    side: limina_proto::Side,
    track: u8,
) -> (egui::Color32, egui::Color32) {
    let (base, hover) = match side {
        limina_proto::Side::Left => (colors.start, colors.start_hover),
        limina_proto::Side::Top => (
            blend(colors.start, colors.band, 0.55),
            blend(colors.start_hover, colors.band, 0.55),
        ),
        limina_proto::Side::Right => (colors.end, colors.end_hover),
        limina_proto::Side::Bottom => (
            blend(colors.end, colors.band, 0.55),
            blend(colors.end_hover, colors.band, 0.55),
        ),
    };
    if track == 0 {
        (base, hover)
    } else {
        let shift = (f32::from(track) * 0.14).min(0.5);
        (
            blend(base, colors.selected_fill, shift),
            blend(hover, colors.selected_fill, shift * 0.5),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CalibrationOutputOverlay {
    pub(crate) output: limina_proto::OutputAnnounce,
    pub(crate) seams: Vec<CalibrationSeamOverlay>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CalibrationSeamOverlay {
    pub(crate) key: limina_layout::SeamKey,
    pub(crate) side: limina_proto::Side,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OverlayFrameState {
    pub(crate) rect: egui::Rect,
    pub(crate) pixels_per_point: f32,
    pub(crate) top_avoid: Option<egui::Rect>,
    pub(crate) local_drafts: Vec<(limina_layout::SeamKey, f32, f32)>,
    pub(crate) effective_rays: Option<limina_layout::ScreenRays>,
    pub(crate) cursor: Option<egui::Pos2>,
    pub(crate) pointer: Option<egui::Pos2>,
    pub(crate) active: Vec<Option<CalibrationDrag>>,
    pub(crate) visual_hovered: Vec<Option<CalibrationDrag>>,
    pub(crate) bar_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OverlayFingerprint {
    pub(crate) frame: OverlayFrameState,
    pub(crate) theme: crate::settings::ThemePreference,
    pub(crate) system_dark: bool,
}

const OVERLAY_FRAME_STATE_ID: &str = "limina-calibration-overlay-frame-state";

pub(crate) fn overlay_frame_state(ctx: &egui::Context) -> Option<OverlayFrameState> {
    ctx.data(|data| data.get_temp::<OverlayFrameState>(egui::Id::new(OVERLAY_FRAME_STATE_ID)))
}

fn store_overlay_frame_state(ctx: &egui::Context, state: OverlayFrameState) {
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new(OVERLAY_FRAME_STATE_ID), state);
    });
}

fn calibration_bar_notice(model: &Model) -> Option<String> {
    if let Some(error) = model.server.status.calibration_error {
        Some(calibration_error_text(error).to_owned())
    } else {
        model.notice.clone()
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DebugOverlaySnapshot {
    rect: egui::Rect,
    ppp: f32,
    top_avoid: Option<egui::Rect>,
    seams: Vec<(f32, f32)>,
    visual_hovered: Vec<Option<CalibrationDrag>>,
    ray_count: usize,
}

thread_local! {
    static DEBUG_OVERLAY_FRAMES: RefCell<HashMap<(u16, u64), DebugOverlaySnapshot>> =
        RefCell::new(HashMap::new());
}

fn debug_trace_overlay_frame(session: u64, output_id: u16, state: &OverlayFrameState) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let snapshot = DebugOverlaySnapshot {
        rect: state.rect,
        ppp: state.pixels_per_point,
        top_avoid: state.top_avoid,
        seams: state
            .local_drafts
            .iter()
            .map(|(_, start, end)| (*start, *end))
            .collect(),
        visual_hovered: state.visual_hovered.clone(),
        ray_count: state
            .effective_rays
            .as_ref()
            .map_or(0, |rays| rays.horizontal.len() + rays.vertical.len()),
    };
    DEBUG_OVERLAY_FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        let key = (output_id, session);
        let changed = frames.get(&key) != Some(&snapshot);
        if changed {
            tracing::debug!(
                output = output_id,
                rect = ?snapshot.rect,
                ppp = snapshot.ppp,
                top_avoid = ?snapshot.top_avoid,
                seams = ?snapshot.seams,
                visual_hovered = ?snapshot.visual_hovered,
                ray_count = snapshot.ray_count,
                "calibration overlay frame changed"
            );
            frames.insert(key, snapshot);
        }
    });
}

fn parse_peer_id(text: &str) -> Option<limina_proto::PeerId> {
    limina_proto::parse_peer_id_hex(text)
}

/// Every local physical output in the active session, each with exactly the
/// seams that touch it. Outputs without a seam still participate so rays and
/// pointer reporting cover the whole local desktop.
pub(crate) fn calibration_outputs(model: &Model) -> Vec<CalibrationOutputOverlay> {
    if !model.calibration_active() {
        return Vec::new();
    }
    let Some(session) = model.server.status.calibration_session.as_ref() else {
        return Vec::new();
    };
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        return Vec::new();
    };
    let Some(layout) = model.server.status.layout.as_ref() else {
        return Vec::new();
    };
    let edges = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
        .map(|topology| {
            calibratable_seams(
                &topology,
                local,
                Some(layout),
                &model.server.status.peer_outputs,
                &model.server.status.peers,
            )
        })
        .unwrap_or_default();
    let session_drafts: HashMap<_, _> = session
        .drafts
        .iter()
        .map(|draft| (draft.seam_key.clone(), draft))
        .collect();
    let mut grouped: BTreeMap<u16, Vec<CalibrationSeamOverlay>> = BTreeMap::new();
    for edge in edges {
        if !layout
            .outputs
            .iter()
            .any(|candidate| candidate.id == edge.from_output)
        {
            continue;
        }
        let key = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: edge.from_output,
                side: edge.side,
            },
            limina_layout::SeamEnd {
                peer: edge.to,
                output: edge.to_output,
                side: edge.side.opposite(),
            },
        );
        if !session_drafts.contains_key(&key) {
            continue;
        }
        grouped
            .entry(edge.from_output)
            .or_default()
            .push(CalibrationSeamOverlay {
                key,
                side: edge.side,
            });
    }
    layout
        .outputs
        .iter()
        .map(|output| {
            let mut seams = grouped.remove(&output.id).unwrap_or_default();
            seams.sort_by_key(|seam| seam.side as u8);
            CalibrationOutputOverlay {
                output: output.clone(),
                seams,
            }
        })
        .collect()
}

pub(crate) fn has_overlay_outputs(model: &Model) -> bool {
    !calibration_outputs(model).is_empty()
}

/// Align local editing state with the authoritative session table. A pending
/// local edit keeps its optimistic range until the daemon echoes a revision at
/// least as new, or a short fallback timeout expires.
pub(crate) fn sync_calibration_session(model: &mut Model) {
    let Some(session) = model.server.status.calibration_session.clone() else {
        let still_opening = model
            .calibration
            .open_requested_at
            .is_some_and(|since| since.elapsed() < Duration::from_secs(2));
        if !still_opening
            && (model.calibration.session != 0 || !model.calibration.drafts.is_empty())
        {
            model.calibration.reset_for_closed_session();
        }
        return;
    };
    model.calibration.adopt_session(session.session_id);
    model.calibration.opened_locally = !model.server.status.local_peer_id.is_empty()
        && session
            .opened_by
            .eq_ignore_ascii_case(&model.server.status.local_peer_id);
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        return;
    };
    let now = Instant::now();
    let error_active = model.server.status.calibration_error.is_some();
    let mut live_keys = Vec::with_capacity(session.drafts.len());
    for view in &session.drafts {
        let key = view.seam_key.clone();
        let local_first = key.first.peer == local;
        if !local_first && key.second.peer != local {
            continue;
        }
        live_keys.push(key.clone());
        let (local_start, local_end) = if local_first {
            (view.u0, view.u1)
        } else {
            (view.v0, view.v1)
        };
        let state = model.calibration.draft_mut(&key);
        let pending = !error_active
            && state.pending_local_edit_seq != 0
            && state.has_pending_local_edit(now)
            && view.seq < state.pending_local_edit_seq;
        if !pending {
            let (start, end) = if local_start < local_end {
                (
                    f32::from(local_start) / 1000.0,
                    f32::from(local_end) / 1000.0,
                )
            } else {
                (0.0, 1.0)
            };
            if state.drag.is_none() && state.grabbed.is_none() {
                state.start = start;
                state.end = end;
                state.last_sent_range = Some((local_start, local_end));
            }
            if state.pending_local_edit_seq != 0
                && (error_active
                    || view.seq >= state.pending_local_edit_seq
                    || !state.has_pending_local_edit(now))
            {
                state.pending_local_edit_seq = 0;
                state.pending_since = None;
            }
        }
        state.local_edit_seq = state.local_edit_seq.max(view.seq);
    }
    model.calibration.drafts.retain(|key, draft| {
        live_keys.contains(key)
            || draft.grabbed.is_some()
            || draft.drag.is_some()
            || draft.pending_local_edit_seq != 0
    });
}

/// Drop the optimistic pending flag if its timeout expired.
pub(crate) fn expire_pending_edits(model: &mut Model) {
    let now = Instant::now();
    for draft in model.calibration.drafts.values_mut() {
        if draft.pending_local_edit_seq != 0 && !draft.has_pending_local_edit(now) {
            draft.pending_local_edit_seq = 0;
            draft.pending_since = None;
        }
    }
}

/// Cancel exactly once per active session. Safe to call repeatedly while the
/// close request is in flight or when any overlay window is dismissed.
pub(crate) fn cancel_calibration(model: &mut Model, actions: &UnboundedSender<Action>) {
    if model.server.status.calibration_session.is_none()
        && model.calibration.open_requested_at.is_some()
    {
        let session = model.calibration.session;
        if session != 0 {
            let _ = actions.send(Action::RelayCalibration {
                session,
                action: "cancel".to_owned(),
            });
        }
        model.calibration.open_requested_at = None;
        model.calibration.session = 0;
        return;
    }
    let Some(session) = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)
    else {
        if model.calibration.session != 0 {
            model.calibration.reset_for_closed_session();
        }
        return;
    };
    if model.calibration.cancel_in_flight(session) {
        return;
    }
    model.calibration.cancel_sent_for = session;
    model.calibration.cancel_sent_at = Some(Instant::now());
    let _ = actions.send(Action::RelayCalibration {
        session,
        action: "cancel".to_owned(),
    });
    if model.calibration.gesture_sent || model.calibration.any_gesture() {
        let _ = actions.send(Action::CalibrationGesture {
            session,
            dragging: false,
        });
        model.calibration.gesture_sent = false;
    }
}

fn label_pair(side: limina_proto::Side) -> (&'static str, &'static str) {
    match side {
        limina_proto::Side::Left => (
            t(Key::LayoutCalibrationLeftTop),
            t(Key::LayoutCalibrationLeftBottom),
        ),
        limina_proto::Side::Right => (
            t(Key::LayoutCalibrationRightTop),
            t(Key::LayoutCalibrationRightBottom),
        ),
        limina_proto::Side::Top => (
            t(Key::LayoutCalibrationTopLeft),
            t(Key::LayoutCalibrationTopRight),
        ),
        limina_proto::Side::Bottom => (
            t(Key::LayoutCalibrationBottomLeft),
            t(Key::LayoutCalibrationBottomRight),
        ),
    }
}

fn calibration_error_text(error: limina_ipc::CalibrationErrorView) -> &'static str {
    use limina_ipc::CalibrationErrorView as Error;
    match error {
        Error::Conflict => t(Key::LayoutCalibrationErrorConflict),
        Error::InvalidRange => t(Key::LayoutCalibrationErrorInvalidRange),
        Error::StaleRevision => t(Key::LayoutCalibrationErrorStaleRevision),
        Error::TableFull => t(Key::LayoutCalibrationErrorTableFull),
        Error::GeometryUnavailable => t(Key::LayoutCalibrationErrorGeometryUnavailable),
        Error::NotOwner => t(Key::LayoutCalibrationErrorNotOwner),
        Error::Unknown => t(Key::LayoutCalibrationErrorUnknown),
    }
}

fn seek_value(rect: egui::Rect, side: limina_proto::Side, pos: egui::Pos2) -> f32 {
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => {
            ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0)
        }
        limina_proto::Side::Top | limina_proto::Side::Bottom => {
            ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0)
        }
    }
}

fn min_span(rect: egui::Rect, side: limina_proto::Side) -> f32 {
    let extent = match side {
        limina_proto::Side::Left | limina_proto::Side::Right => rect.height().max(1.0),
        limina_proto::Side::Top | limina_proto::Side::Bottom => rect.width().max(1.0),
    };
    let min_px = (extent * 0.1).max(MIN_SPAN_PX).min(extent);
    let units = ((min_px * 1000.0) / extent).ceil().clamp(1.0, 1000.0);
    units / 1000.0
}

fn drag_kind(kind: HandleKind) -> CalibrationDrag {
    match kind {
        HandleKind::Start => CalibrationDrag::Start,
        HandleKind::End => CalibrationDrag::End,
    }
}

fn handle_kind(drag: CalibrationDrag) -> Option<HandleKind> {
    match drag {
        CalibrationDrag::Start => Some(HandleKind::Start),
        CalibrationDrag::End => Some(HandleKind::End),
        CalibrationDrag::Band => None,
    }
}

fn measure_label_size(painter: &egui::Painter, text: &str) -> egui::Vec2 {
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        TypeRole::Label.font_id(),
        egui::Color32::PLACEHOLDER,
    );
    egui::vec2((galley.size().x + 12.0).max(28.0), LABEL_HEIGHT)
}

fn build_inputs<'a>(
    painter: &egui::Painter,
    seams: &'a [CalibrationSeamOverlay],
    model: &Model,
    active: &[Option<CalibrationDrag>],
    hovered: &[Option<CalibrationDrag>],
) -> Vec<SeamLayoutInput<'a>> {
    seams
        .iter()
        .enumerate()
        .map(|(index, seam)| {
            let draft = model.calibration.draft(&seam.key);
            let (start, end) = draft
                .map(|draft| (draft.start, draft.end))
                .unwrap_or((0.0, 1.0));
            let (label_start, label_end) = label_pair(seam.side);
            SeamLayoutInput {
                side: seam.side,
                start: start.clamp(0.0, 1.0),
                end: end.clamp(0.0, 1.0),
                label_start,
                label_end,
                label_start_size: Some(measure_label_size(painter, label_start)),
                label_end_size: Some(measure_label_size(painter, label_end)),
                active: active.get(index).copied().flatten().and_then(handle_kind),
                hovered: hovered.get(index).copied().flatten().and_then(handle_kind),
            }
        })
        .collect()
}

fn quantize_range(start: f32, end: f32) -> (u16, u16) {
    let start = (start.clamp(0.0, 1.0) * 1000.0).round() as u16;
    let mut start = start.min(999);
    let mut end = (end.clamp(0.0, 1.0) * 1000.0).round() as u16;
    end = end.clamp(1, 1000);
    if end <= start {
        if start < 999 {
            start = end.saturating_sub(1);
        } else {
            end = 1000;
            start = 999;
        }
    }
    (start, end)
}

fn send_draft_update(
    draft: &mut CalibrationSeamDraft,
    key: &limina_layout::SeamKey,
    session: u64,
    actions: &UnboundedSender<Action>,
    force: bool,
) -> bool {
    let (start, end) = quantize_range(draft.start, draft.end);
    let changed = draft.last_sent_range != Some((start, end));
    if !changed && !draft.pending_preview {
        return false;
    }
    let now = Instant::now();
    let due = force || draft.last_send.elapsed() >= PREVIEW_INTERVAL;
    if !due {
        draft.pending_preview = true;
        return false;
    }
    draft.pending_preview = false;
    let Some(revision) = draft.local_edit_seq.checked_add(1) else {
        return false;
    };
    draft.local_edit_seq = revision;
    draft.pending_local_edit_seq = revision;
    draft.pending_since = Some(now);
    draft.last_sent_range = Some((start, end));
    draft.last_send = now;
    let _ = actions.send(Action::CalibrationDraft {
        session,
        seam: key.clone(),
        start,
        end,
        revision,
    });
    true
}

fn flush_pending_drafts(model: &mut Model, actions: &UnboundedSender<Action>, session: u64) {
    let keys: Vec<_> = model.calibration.drafts.keys().cloned().collect();
    for key in keys {
        if let Some(draft) = model.calibration.drafts.get_mut(&key) {
            let _ = send_draft_update(draft, &key, session, actions, true);
        }
    }
}

fn drag_handle_state(draft: &CalibrationSeamDraft) -> Option<CalibrationDrag> {
    draft.grabbed.or(draft.drag)
}

#[derive(Debug, Clone)]
#[cfg_attr(not(test), allow(dead_code))]
struct CalibrationBarChrome {
    bar_rect: egui::Rect,
    notice_rect: Option<egui::Rect>,
    title_center_y: f32,
    button_centers_y: [f32; 3],
    button_heights: [f32; 3],
    wayland_note_visible: bool,
}

impl CalibrationBarChrome {
    fn blocking_rect(&self) -> egui::Rect {
        let rect = self
            .notice_rect
            .map_or(self.bar_rect, |notice| self.bar_rect.union(notice));
        rect.expand(4.0)
    }
}

fn calibration_bar(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
) -> Option<CalibrationBarChrome> {
    let session = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)?;
    let screen = screen_title(output.output.id);
    let wayland_note_visible = wayland_fallback_active(model);
    let notice = if let Some(error) = model.server.status.calibration_error {
        Some((calibration_error_text(error).to_owned(), error_tone()))
    } else {
        model.notice.clone().map(|notice| (notice, muted_tone()))
    };
    let mut bar_rect = None;
    let mut notice_rect = None;
    let mut title_center_y = 0.0_f32;
    let mut button_centers_y = [0.0_f32; 3];
    let mut button_heights = [0.0_f32; 3];
    let row_height = ControlSize::Standard.height();
    let save_text = icons::with_text(Glyph::Check, t(Key::LayoutCalibrationSave));
    let reset_text = icons::with_text(Glyph::Refresh, t(Key::LayoutCalibrationReset));
    let cancel_text = icons::with_text(Glyph::Close, t(Key::LayoutCalibrationCancel));
    let outer_width =
        calibration_bar_outer_width(ctx, &screen, [&save_text, &reset_text, &cancel_text]);
    let area = egui::Area::new(egui::Id::new(("limina-calibration-bar", output.output.id)))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, SPACE_3))
        .default_size(egui::vec2(outer_width, 0.0))
        .show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                let frame = egui::Frame::NONE
                    .fill(card_bg())
                    .stroke(egui::Stroke::new(1.0_f32, divider()))
                    .corner_radius(2.0)
                    .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_2 as i8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(SPACE_2, 0.0);
                            ui.spacing_mut().interact_size.y = row_height;
                            let title_galley = ui.painter().layout_no_wrap(
                                screen.clone(),
                                TypeRole::Label.font_id(),
                                ink(),
                            );
                            let (title_rect, _) = ui.allocate_exact_size(
                                egui::vec2(title_galley.size().x, row_height),
                                egui::Sense::hover(),
                            );
                            title_center_y = title_rect.center().y;
                            ui.painter().galley(
                                egui::pos2(
                                    title_rect.left(),
                                    title_rect.center().y - title_galley.size().y * 0.5,
                                ),
                                title_galley,
                                ink(),
                            );
                            let (divider_rect, _) = ui.allocate_exact_size(
                                egui::vec2(1.0, row_height),
                                egui::Sense::hover(),
                            );
                            ui.painter().line_segment(
                                [
                                    egui::pos2(
                                        divider_rect.center().x,
                                        divider_rect.center().y - 9.0,
                                    ),
                                    egui::pos2(
                                        divider_rect.center().x,
                                        divider_rect.center().y + 9.0,
                                    ),
                                ],
                                egui::Stroke::new(1.0_f32, divider()),
                            );
                            let save = AgentApp::primary_button_width_enabled(
                                ui,
                                &save_text,
                                ControlWidth::Regular,
                                true,
                            );
                            button_centers_y[0] = save.rect.center().y;
                            button_heights[0] = save.rect.height();
                            if save.clicked() {
                                flush_pending_drafts(model, actions, session);
                                let _ = actions.send(Action::RelayCalibration {
                                    session,
                                    action: "save".to_owned(),
                                });
                            }
                            let reset = AgentApp::secondary_button_width_enabled(
                                ui,
                                &reset_text,
                                ControlWidth::Regular,
                                true,
                            );
                            button_centers_y[1] = reset.rect.center().y;
                            button_heights[1] = reset.rect.height();
                            if reset.clicked() {
                                let _ = actions.send(Action::RelayCalibration {
                                    session,
                                    action: "reset".to_owned(),
                                });
                            }
                            let cancel = AgentApp::secondary_button_width_enabled(
                                ui,
                                &cancel_text,
                                ControlWidth::Regular,
                                true,
                            );
                            button_centers_y[2] = cancel.rect.center().y;
                            button_heights[2] = cancel.rect.height();
                            if cancel.clicked() {
                                cancel_calibration(model, actions);
                            }
                        });
                    });
                bar_rect = Some(frame.response.rect);
                if let Some((text, color)) = notice {
                    ui.add_space(SPACE_2);
                    let pill = egui::Frame::NONE
                        .fill(card_bg())
                        .stroke(egui::Stroke::new(1.0_f32, with_alpha(color, 170)))
                        .corner_radius(2.0)
                        .inner_margin(egui::Margin::symmetric(SPACE_3 as i8, SPACE_1 as i8))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(text).size(SECONDARY_SIZE).color(color));
                        });
                    notice_rect = Some(pill.response.rect);
                }
            });
        });
    let bar_rect = bar_rect.unwrap_or(area.response.rect);
    Some(CalibrationBarChrome {
        bar_rect,
        notice_rect,
        title_center_y,
        button_centers_y,
        button_heights,
        wayland_note_visible,
    })
}

fn draw_overlay_background(painter: &egui::Painter, rect: egui::Rect, colors: CalibrationColors) {
    let background = egui::Color32::from_rgba_unmultiplied(
        colors.background.r(),
        colors.background.g(),
        colors.background.b(),
        150,
    );
    painter.rect_filled(rect, 0.0, background);
    // A subtle inner frame keeps the active screen bounds legible over light
    // and dark wallpapers without introducing a full-screen line.
    painter.rect_stroke(
        rect.shrink(0.5),
        0.0,
        egui::Stroke::new(1.0_f32, colors.grid),
        egui::StrokeKind::Inside,
    );
}

#[derive(Debug, Clone)]
struct ActiveRayOverlay {
    rays: limina_layout::ScreenRays,
    cursor: Option<egui::Pos2>,
}

fn paint_ray_segment(
    painter: &egui::Painter,
    segment: [egui::Pos2; 2],
    colors: CalibrationColors,
    ppp: f32,
    light_background: bool,
) {
    let [_, _, _, glow_alpha] = colors.ray_glow.to_srgba_unmultiplied();
    let outer = with_alpha(colors.ray_glow, glow_alpha.clamp(32, 72));
    let middle = with_alpha(colors.ray_glow, glow_alpha.clamp(88, 108));
    if light_background {
        painter.line_segment(
            segment,
            egui::Stroke::new(4.0_f32, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 28)),
        );
    }
    painter.line_segment(segment, egui::Stroke::new(4.0_f32, outer));
    painter.line_segment(segment, egui::Stroke::new(2.0_f32, middle));
    let core_width = 1.1_f32.max(1.0 / ppp.max(0.01));
    painter.line_segment(segment, egui::Stroke::new(core_width, colors.ray_core));
}

fn draw_rays(
    painter: &egui::Painter,
    rect: egui::Rect,
    overlay: &ActiveRayOverlay,
    colors: CalibrationColors,
) {
    let ppp = painter.pixels_per_point().max(0.01);
    let light_background = is_light(colors.background);
    let tick_width = 1.0_f32.max(1.0 / ppp);
    let tick_stroke = egui::Stroke::new(tick_width, colors.ray_core);
    for &y_norm in &overlay.rays.horizontal {
        let raw_y = rect.top() + rect.height() * f32::from(y_norm) / 1000.0;
        let y = snap_to_pixel_center(raw_y, ppp);
        if !(rect.top() - 0.5..=rect.bottom() + 0.5).contains(&y) {
            continue;
        }
        let segments = match overlay.cursor {
            Some(cursor) => {
                let gap_left = snap_to_pixel_center(cursor.x - RAY_GAP_PX, ppp);
                let gap_right = snap_to_pixel_center(cursor.x + RAY_GAP_PX, ppp);
                let mut segments = Vec::with_capacity(2);
                if gap_left > rect.left() {
                    segments.push([
                        egui::pos2(rect.left(), y),
                        egui::pos2(gap_left.min(rect.right()), y),
                    ]);
                }
                if gap_right < rect.right() {
                    segments.push([
                        egui::pos2(gap_right.max(rect.left()), y),
                        egui::pos2(rect.right(), y),
                    ]);
                }
                segments
            }
            None => vec![[egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)]],
        };
        for segment in segments {
            paint_ray_segment(painter, segment, colors, ppp, light_background);
        }
        if let Some(cursor) = overlay.cursor {
            for gap_x in [
                snap_to_pixel_center(cursor.x - RAY_GAP_PX, ppp),
                snap_to_pixel_center(cursor.x + RAY_GAP_PX, ppp),
            ] {
                if gap_x >= rect.left() && gap_x <= rect.right() {
                    let top = snap_to_pixel_center(y - 2.0, ppp);
                    let bottom = snap_to_pixel_center(y + 2.0, ppp);
                    painter.line_segment(
                        [egui::pos2(gap_x, top), egui::pos2(gap_x, bottom)],
                        tick_stroke,
                    );
                }
            }
        }
    }
    for &x_norm in &overlay.rays.vertical {
        let raw_x = rect.left() + rect.width() * f32::from(x_norm) / 1000.0;
        let x = snap_to_pixel_center(raw_x, ppp);
        if !(rect.left() - 0.5..=rect.right() + 0.5).contains(&x) {
            continue;
        }
        let segments = match overlay.cursor {
            Some(cursor) => {
                let gap_top = snap_to_pixel_center(cursor.y - RAY_GAP_PX, ppp);
                let gap_bottom = snap_to_pixel_center(cursor.y + RAY_GAP_PX, ppp);
                let mut segments = Vec::with_capacity(2);
                if gap_top > rect.top() {
                    segments.push([
                        egui::pos2(x, rect.top()),
                        egui::pos2(x, gap_top.min(rect.bottom())),
                    ]);
                }
                if gap_bottom < rect.bottom() {
                    segments.push([
                        egui::pos2(x, gap_bottom.max(rect.top())),
                        egui::pos2(x, rect.bottom()),
                    ]);
                }
                segments
            }
            None => vec![[egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())]],
        };
        for segment in segments {
            paint_ray_segment(painter, segment, colors, ppp, light_background);
        }
        if let Some(cursor) = overlay.cursor {
            for gap_y in [
                snap_to_pixel_center(cursor.y - RAY_GAP_PX, ppp),
                snap_to_pixel_center(cursor.y + RAY_GAP_PX, ppp),
            ] {
                if gap_y >= rect.top() && gap_y <= rect.bottom() {
                    let left = snap_to_pixel_center(x - 2.0, ppp);
                    let right = snap_to_pixel_center(x + 2.0, ppp);
                    painter.line_segment(
                        [egui::pos2(left, gap_y), egui::pos2(right, gap_y)],
                        tick_stroke,
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum HudPresentation {
    Hidden,
    Compact(egui::Rect),
    Full(egui::Rect),
}

fn hud_rect(rect: egui::Rect, has_note: bool, compact: bool) -> egui::Rect {
    let (width, height) = if compact {
        (HUD_COMPACT_WIDTH, HUD_COMPACT_HEIGHT)
    } else if has_note {
        (HUD_FULL_WIDTH, HUD_FULL_NOTE_HEIGHT)
    } else {
        (HUD_FULL_WIDTH, HUD_FULL_HEIGHT)
    };
    let max_width = (rect.width() - SPACE_4 * 2.0).max(120.0);
    let max_height = (rect.height() - SPACE_4 * 2.0).max(24.0);
    egui::Rect::from_center_size(
        rect.center(),
        egui::vec2(width.min(max_width), height.min(max_height)),
    )
}

fn hud_presentation(rect: egui::Rect, labels: &[egui::Rect], has_note: bool) -> HudPresentation {
    if rect.width() < HUD_TINY_WIDTH || rect.height() < HUD_TINY_HEIGHT {
        return HudPresentation::Hidden;
    }
    let full = hud_rect(rect, has_note, false);
    let small = rect.width() < HUD_SMALL_WIDTH || rect.height() < HUD_SMALL_HEIGHT;
    let crowded = labels
        .iter()
        .any(|label| overlaps(full.expand(SPACE_2), *label));
    if small || crowded {
        let compact = hud_rect(rect, has_note, true);
        if labels
            .iter()
            .any(|label| overlaps(compact.expand(SPACE_1), *label))
        {
            HudPresentation::Hidden
        } else {
            HudPresentation::Compact(compact)
        }
    } else {
        HudPresentation::Full(full)
    }
}

fn rays_cross_rect(rect: egui::Rect, rays: &limina_layout::ScreenRays, target: egui::Rect) -> bool {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return false;
    }
    for &y_norm in &rays.horizontal {
        let y = rect.top() + rect.height() * f32::from(y_norm) / 1000.0;
        if y >= target.top() && y <= target.bottom() {
            return true;
        }
    }
    for &x_norm in &rays.vertical {
        let x = rect.left() + rect.width() * f32::from(x_norm) / 1000.0;
        if x >= target.left() && x <= target.right() {
            return true;
        }
    }
    false
}

fn hud_opacity(
    rect: egui::Rect,
    card: egui::Rect,
    pointer: Option<egui::Pos2>,
    rays: Option<&limina_layout::ScreenRays>,
    dragging: bool,
) -> f32 {
    if dragging {
        return HUD_FADE_OPACITY;
    }
    if pointer.is_some_and(|pos| card.expand(HUD_POINTER_MARGIN).contains(pos)) {
        return HUD_FADE_OPACITY;
    }
    if rays.is_some_and(|rays| rays_cross_rect(rect, rays, card.expand(HUD_RAY_MARGIN))) {
        return HUD_FADE_OPACITY;
    }
    1.0
}

struct GuidanceHud<'a> {
    title: &'a str,
    wayland_note: Option<&'a str>,
    pointer: Option<egui::Pos2>,
    rays: Option<&'a limina_layout::ScreenRays>,
    dragging: bool,
    labels: &'a [egui::Rect],
}

fn draw_guidance_hud(painter: &egui::Painter, rect: egui::Rect, hud: &GuidanceHud<'_>) {
    let GuidanceHud {
        title,
        wayland_note,
        pointer,
        rays,
        dragging,
        labels,
    } = *hud;
    let has_note = wayland_note.is_some();
    let presentation = hud_presentation(rect, labels, has_note);
    let (card, compact) = match presentation {
        HudPresentation::Hidden => return,
        HudPresentation::Compact(card) => (card, true),
        HudPresentation::Full(card) => (card, false),
    };
    let opacity = hud_opacity(rect, card, pointer, rays, dragging);
    let card_fill = with_alpha(card_bg(), (236.0 * opacity).round().clamp(0.0, 255.0) as u8);
    let card_stroke = scale_alpha(divider(), opacity);
    painter.rect_filled(card, 2.0, card_fill);
    painter.rect_stroke(
        card,
        2.0,
        egui::Stroke::new(1.0_f32, card_stroke),
        egui::StrokeKind::Inside,
    );
    if compact {
        let line = format!(
            "{}  ·  {}",
            title,
            tr("Drag or click an edge to adjust", "拖动或点击边缘进行调整")
        );
        let color = scale_alpha(ink(), opacity);
        let galley = painter.layout_no_wrap(line, TypeRole::Label.font_id(), color);
        painter.galley(
            egui::pos2(
                card.center().x - galley.size().x * 0.5,
                card.center().y - galley.size().y * 0.5,
            ),
            galley,
            color,
        );
        return;
    }
    let padding = SPACE_4;
    let left = card.left() + padding;
    let title_color = scale_alpha(ink(), opacity);
    let text_color = scale_alpha(ink(), opacity);
    let muted_color = scale_alpha(muted_tone(), opacity);
    let keycap_fill = with_alpha(
        blend(card_bg(), ink(), 0.08),
        (190.0 * opacity).round().clamp(0.0, 255.0) as u8,
    );
    let keycap_stroke = scale_alpha(divider(), opacity);
    let title_galley = painter.layout_no_wrap(
        title.to_owned(),
        TypeRole::SectionTitle.font_id(),
        title_color,
    );
    let title_height = title_galley.size().y;
    painter.galley(
        egui::pos2(left, card.top() + padding),
        title_galley,
        title_color,
    );
    let hints = [
        (
            tr("Drag / click edge", "拖动 / 点击边缘"),
            tr("Adjust crossable range", "调整可跨越范围"),
        ),
        (
            tr("Move mouse", "移动鼠标"),
            tr("Check laser alignment", "核对激光对齐线"),
        ),
        (
            tr("Right-click / Esc", "右键 / Esc"),
            tr("Undo drag or exit", "撤销拖动或退出"),
        ),
    ];
    let keycap_galleys: Vec<_> = hints
        .iter()
        .map(|(keycap, _)| {
            painter.layout_no_wrap((*keycap).to_owned(), TypeRole::Label.font_id(), title_color)
        })
        .collect();
    let max_keycap_width = keycap_galleys
        .iter()
        .map(|galley| galley.size().x + 12.0)
        .fold(0.0_f32, f32::max);
    let row_height = 22.0_f32;
    let mut row_y = card.top() + padding + title_height + SPACE_3;
    for (keycap_galley, &(_, phrase)) in keycap_galleys.into_iter().zip(hints.iter()) {
        let keycap_rect = egui::Rect::from_min_size(
            egui::pos2(left, row_y + (row_height - 20.0) * 0.5),
            egui::vec2(max_keycap_width, 20.0),
        );
        painter.rect_filled(keycap_rect, 2.0, keycap_fill);
        painter.rect_stroke(
            keycap_rect,
            2.0,
            egui::Stroke::new(1.0_f32, keycap_stroke),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                keycap_rect.center().x - keycap_galley.size().x * 0.5,
                keycap_rect.center().y - keycap_galley.size().y * 0.5,
            ),
            keycap_galley,
            title_color,
        );
        let phrase_galley = painter.layout_no_wrap(
            (*phrase).to_owned(),
            TypeRole::Caption.font_id(),
            text_color,
        );
        painter.galley(
            egui::pos2(
                keycap_rect.right() + SPACE_2,
                keycap_rect.center().y - phrase_galley.size().y * 0.5,
            ),
            phrase_galley,
            text_color,
        );
        row_y += row_height + SPACE_1;
    }
    if let Some(note) = wayland_note {
        let note_galley = ellipsize_galley(
            painter,
            note,
            TypeRole::Caption.font_id(),
            muted_color,
            card.width() - padding * 2.0,
        );
        let note_y = (card.bottom() - padding - note_galley.size().y).max(row_y);
        painter.galley(egui::pos2(left, note_y), note_galley, muted_color);
    }
}

fn vertex_badge_rect(
    rect: egui::Rect,
    handle: &HandleGeometry,
    size: egui::Vec2,
) -> Option<egui::Rect> {
    let label = handle.label_rect;
    let min = match handle.side {
        limina_proto::Side::Left => {
            egui::pos2(label.right() + SPACE_1, label.center().y - size.y * 0.5)
        }
        limina_proto::Side::Right => egui::pos2(
            label.left() - SPACE_1 - size.x,
            label.center().y - size.y * 0.5,
        ),
        limina_proto::Side::Top => {
            egui::pos2(label.center().x - size.x * 0.5, label.bottom() + SPACE_1)
        }
        limina_proto::Side::Bottom => egui::pos2(
            label.center().x - size.x * 0.5,
            label.top() - SPACE_1 - size.y,
        ),
    };
    let badge = egui::Rect::from_min_size(min, size);
    rect.contains_rect(badge).then_some(badge)
}

fn draw_handle(
    painter: &egui::Painter,
    rect: egui::Rect,
    handle: &HandleGeometry,
    active: bool,
    hovered: bool,
    colors: CalibrationColors,
    track: u8,
) {
    let (base, hover) = seam_palette(colors, handle.side, track);
    let color = if active || hovered { hover } else { base };
    let thickness = if active {
        2.5_f32
    } else if hovered {
        2.0_f32
    } else {
        1.5_f32
    };
    painter.line_segment(handle.tick_line, egui::Stroke::new(thickness, color));
    let cap_half = 4.0_f32;
    let cap = match handle.side {
        limina_proto::Side::Left | limina_proto::Side::Right => [
            egui::pos2(handle.tick_line[1].x, handle.tick_line[1].y - cap_half),
            egui::pos2(handle.tick_line[1].x, handle.tick_line[1].y + cap_half),
        ],
        limina_proto::Side::Top | limina_proto::Side::Bottom => [
            egui::pos2(handle.tick_line[1].x - cap_half, handle.tick_line[1].y),
            egui::pos2(handle.tick_line[1].x + cap_half, handle.tick_line[1].y),
        ],
    };
    painter.line_segment(cap, egui::Stroke::new(thickness.max(1.5_f32), color));
    if let Some(guide) = handle.label_guide {
        painter.line_segment(guide, egui::Stroke::new(1.0_f32, with_alpha(color, 150)));
    }
    let anchor = handle.anchor;
    let grip_points = match handle.side {
        limina_proto::Side::Left => [
            egui::pos2(
                rect.left(),
                (anchor.y - 6.0).clamp(rect.top(), rect.bottom()),
            ),
            egui::pos2(
                rect.left(),
                (anchor.y + 6.0).clamp(rect.top(), rect.bottom()),
            ),
            egui::pos2((rect.left() + 12.0).min(rect.right()), anchor.y),
        ],
        limina_proto::Side::Right => [
            egui::pos2(
                rect.right(),
                (anchor.y - 6.0).clamp(rect.top(), rect.bottom()),
            ),
            egui::pos2(
                rect.right(),
                (anchor.y + 6.0).clamp(rect.top(), rect.bottom()),
            ),
            egui::pos2((rect.right() - 12.0).max(rect.left()), anchor.y),
        ],
        limina_proto::Side::Top => [
            egui::pos2(
                (anchor.x - 6.0).clamp(rect.left(), rect.right()),
                rect.top(),
            ),
            egui::pos2(
                (anchor.x + 6.0).clamp(rect.left(), rect.right()),
                rect.top(),
            ),
            egui::pos2(anchor.x, (rect.top() + 12.0).min(rect.bottom())),
        ],
        limina_proto::Side::Bottom => [
            egui::pos2(
                (anchor.x - 6.0).clamp(rect.left(), rect.right()),
                rect.bottom(),
            ),
            egui::pos2(
                (anchor.x + 6.0).clamp(rect.left(), rect.right()),
                rect.bottom(),
            ),
            egui::pos2(anchor.x, (rect.bottom() - 12.0).max(rect.top())),
        ],
    };
    painter.add(egui::Shape::convex_polygon(
        grip_points.to_vec(),
        color,
        egui::Stroke::new(1.0_f32, with_alpha(colors.label_bg, 180)),
    ));
    if handle.is_at_edge_vertex {
        let dx = if anchor.x <= rect.center().x {
            1.0
        } else {
            -1.0
        };
        let dy = if anchor.y <= rect.center().y {
            1.0
        } else {
            -1.0
        };
        let arm = 16.0_f32;
        painter.line_segment(
            [
                anchor,
                egui::pos2(
                    (anchor.x + dx * arm).clamp(rect.left(), rect.right()),
                    anchor.y,
                ),
            ],
            egui::Stroke::new(2.0_f32, color),
        );
        painter.line_segment(
            [
                anchor,
                egui::pos2(
                    anchor.x,
                    (anchor.y + dy * arm).clamp(rect.top(), rect.bottom()),
                ),
            ],
            egui::Stroke::new(2.0_f32, color),
        );
        painter.circle_filled(anchor, 3.5, color);
    }
    let label_fill = if active {
        hover
    } else if hovered {
        blend(colors.label_bg, hover, 0.35)
    } else {
        colors.label_bg
    };
    let label_border = if active || hovered { hover } else { base };
    let border_width = if active {
        2.0_f32
    } else if hovered {
        1.5_f32
    } else {
        1.0_f32
    };
    painter.rect_filled(handle.label_rect, 2.0, label_fill);
    painter.rect_stroke(
        handle.label_rect,
        2.0,
        egui::Stroke::new(border_width, label_border),
        egui::StrokeKind::Inside,
    );
    let text_color = if active {
        colors.label_bg
    } else {
        colors.label_text
    };
    painter.text(
        handle.label_rect.center(),
        egui::Align2::CENTER_CENTER,
        &handle.label,
        TypeRole::Label.font_id(),
        text_color,
    );
    let arrow_color = if active {
        colors.label_bg
    } else {
        label_border
    };
    let label = handle.label_rect;
    let cy = label.center().y;
    let arrow = match handle.kind {
        HandleKind::Start => vec![
            egui::pos2(label.left() + 2.0, cy),
            egui::pos2(label.left() + 5.0, cy - 3.0),
            egui::pos2(label.left() + 5.0, cy + 3.0),
        ],
        HandleKind::End => vec![
            egui::pos2(label.right() - 2.0, cy),
            egui::pos2(label.right() - 5.0, cy - 3.0),
            egui::pos2(label.right() - 5.0, cy + 3.0),
        ],
    };
    painter.add(egui::Shape::convex_polygon(
        arrow,
        arrow_color,
        egui::Stroke::NONE,
    ));
    if handle.is_at_edge_vertex {
        let text = if handle.true_along <= 0.5 {
            "0%"
        } else {
            "100%"
        };
        let badge_text_color = if active || hovered { hover } else { base };
        let galley = painter.layout_no_wrap(
            text.to_owned(),
            TypeRole::Caption.font_id(),
            badge_text_color,
        );
        let size = egui::vec2(galley.size().x + SPACE_2, galley.size().y + 2.0);
        if let Some(badge) = vertex_badge_rect(rect, handle, size) {
            let badge_fill = if active || hovered {
                blend(colors.label_bg, hover, 0.35)
            } else {
                colors.label_bg
            };
            painter.rect_filled(badge, 2.0, badge_fill);
            painter.rect_stroke(
                badge,
                2.0,
                egui::Stroke::new(1.0_f32, badge_text_color),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                egui::pos2(
                    badge.center().x - galley.size().x * 0.5,
                    badge.center().y - galley.size().y * 0.5,
                ),
                galley,
                badge_text_color,
            );
        }
    }
}

fn draw_layout(
    painter: &egui::Painter,
    rect: egui::Rect,
    layout: &OutputLayout,
    active: &[Option<CalibrationDrag>],
    hovered: &[Option<CalibrationDrag>],
    colors: CalibrationColors,
) {
    for seam in &layout.seams {
        for protected_rect in &seam.protected_rects {
            painter.rect_filled(*protected_rect, 0.0, with_alpha(colors.protected, 115));
            let (start, end) = if protected_rect.width() < protected_rect.height() {
                (
                    egui::pos2(protected_rect.center().x, protected_rect.top()),
                    egui::pos2(protected_rect.center().x, protected_rect.bottom()),
                )
            } else {
                (
                    egui::pos2(protected_rect.left(), protected_rect.center().y),
                    egui::pos2(protected_rect.right(), protected_rect.center().y),
                )
            };
            painter.add(egui::Shape::dashed_line(
                &[start, end],
                egui::Stroke::new(1.0_f32, with_alpha(colors.protected, 220)),
                4.0,
                3.0,
            ));
        }
    }
    for (index, seam) in layout.seams.iter().enumerate() {
        let active_drag = active.get(index).copied().flatten();
        let hovered_drag = hovered.get(index).copied().flatten();
        let band_active = active_drag == Some(CalibrationDrag::Band);
        let band_hovered = hovered_drag == Some(CalibrationDrag::Band);
        let any_hover = hovered_drag.is_some();
        let side = seam.start_handle.side;
        let (base, _) = seam_palette(colors, side, seam.track);
        let fill = selected_fill_color(
            colors,
            base,
            band_active,
            band_hovered || (any_hover && !band_hovered),
        );
        painter.rect_filled(seam.selected_fill_rect, 1.0, fill);
        let band_rect = if band_active || band_hovered {
            seam.band_active_rect
        } else {
            seam.band_rect
        };
        let color = band_color(
            colors,
            side,
            seam.track,
            band_active,
            band_hovered || any_hover,
        );
        painter.rect_filled(band_rect, 0.0, color);
        if band_active || band_hovered {
            painter.rect_stroke(
                band_rect,
                0.0,
                egui::Stroke::new(1.0_f32, blend(color, colors.label_text, 0.35)),
                egui::StrokeKind::Inside,
            );
        }
    }
    let mut handles: Vec<(bool, bool, &HandleGeometry, u8)> = Vec::new();
    for (index, seam) in layout.seams.iter().enumerate() {
        let active_drag = active.get(index).copied().flatten();
        let hovered_drag = hovered.get(index).copied().flatten();
        for handle in [&seam.start_handle, &seam.end_handle] {
            let drag = drag_kind(handle.kind);
            handles.push((
                active_drag == Some(drag),
                hovered_drag == Some(drag),
                handle,
                seam.track,
            ));
        }
    }
    handles.sort_by_key(|(active_here, hovered_here, handle, _)| {
        (*active_here || *hovered_here, handle.layer)
    });
    for (active_here, hovered_here, handle, track) in handles {
        draw_handle(
            painter,
            rect,
            handle,
            active_here,
            hovered_here,
            colors,
            track,
        );
    }
}

fn effective_ray_drafts(model: &Model) -> HashMap<limina_layout::SeamKey, limina_layout::RayRange> {
    let Some(session) = model.server.status.calibration_session.as_ref() else {
        return HashMap::new();
    };
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        return HashMap::new();
    };
    let mut drafts: HashMap<_, _> = session
        .drafts
        .iter()
        .map(|view| {
            (
                view.seam_key.clone(),
                limina_layout::RayRange {
                    u0: view.u0,
                    u1: view.u1,
                    v0: view.v0,
                    v1: view.v1,
                },
            )
        })
        .collect();
    for (key, draft) in &model.calibration.drafts {
        let Some(range) = drafts.get_mut(key) else {
            continue;
        };
        let (start, end) = quantize_range(draft.start, draft.end);
        if key.first.peer == local {
            range.u0 = start;
            range.u1 = end;
        } else if key.second.peer == local {
            range.v0 = start;
            range.v1 = end;
        }
    }
    drafts
}

fn active_pointer_layouts(
    model: &Model,
) -> (
    Vec<limina_proto::TopologyEdge>,
    HashMap<limina_proto::PeerId, Vec<limina_proto::OutputAnnounce>>,
) {
    let mut edges = Vec::new();
    if let Some(session) = model.server.status.calibration_session.as_ref() {
        for draft in &session.drafts {
            let key = &draft.seam_key;
            edges.push(limina_proto::TopologyEdge {
                from: key.first.peer,
                from_output: key.first.output,
                side: key.first.side,
                to: key.second.peer,
                to_output: key.second.output,
            });
            edges.push(limina_proto::TopologyEdge {
                from: key.second.peer,
                from_output: key.second.output,
                side: key.second.side,
                to: key.first.peer,
                to_output: key.first.output,
            });
        }
    }
    edges.sort_by_key(|edge| {
        (
            edge.from.0,
            edge.from_output,
            edge.side as u8,
            edge.to.0,
            edge.to_output,
        )
    });
    edges.dedup();
    let mut layouts = HashMap::new();
    if let Some(local) = parse_peer_id(&model.server.status.local_peer_id)
        && let Some(layout) = model.server.status.layout.as_ref()
    {
        layouts.insert(local, layout.outputs.clone());
    }
    for report in &model.server.status.peer_outputs {
        if let Some(peer) = parse_peer_id(&report.peer_id) {
            layouts.insert(peer, report.outputs.clone());
        }
    }
    (edges, layouts)
}

fn active_draft_for_output(
    model: &Model,
    output_id: u16,
) -> Option<(limina_proto::Side, &CalibrationSeamDraft)> {
    let local = parse_peer_id(&model.server.status.local_peer_id)?;
    model.calibration.drafts.iter().find_map(|(key, draft)| {
        if draft.drag.is_none() && draft.grabbed.is_none() {
            return None;
        }
        let end = if key.first.peer == local && key.first.output == output_id {
            key.first
        } else if key.second.peer == local && key.second.output == output_id {
            key.second
        } else {
            return None;
        };
        Some((end.side, draft))
    })
}

fn clamp_pointer_to_active_draft(
    model: &Model,
    output_id: u16,
    x_norm: u16,
    y_norm: u16,
) -> (u16, u16) {
    let Some((side, draft)) = active_draft_for_output(model, output_id) else {
        return (x_norm, y_norm);
    };
    let (start, end) = quantize_range(draft.start, draft.end);
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => (x_norm, y_norm.clamp(start, end)),
        limina_proto::Side::Top | limina_proto::Side::Bottom => (x_norm.clamp(start, end), y_norm),
    }
}

fn clamp_pointer_to_session_draft(
    model: &Model,
    owner: limina_proto::PeerId,
    pointer_output: u16,
    x_norm: u16,
    y_norm: u16,
) -> (u16, u16) {
    let Some(session) = model.server.status.calibration_session.as_ref() else {
        return (x_norm, y_norm);
    };
    for view in &session.drafts {
        let (side, start, end) =
            if view.seam_key.first.peer == owner && view.seam_key.first.output == pointer_output {
                (view.seam_key.first.side, view.u0, view.u1)
            } else if view.seam_key.second.peer == owner
                && view.seam_key.second.output == pointer_output
            {
                (view.seam_key.second.side, view.v0, view.v1)
            } else {
                continue;
            };
        if start >= end {
            return (x_norm, y_norm);
        }
        return match side {
            limina_proto::Side::Left | limina_proto::Side::Right => {
                (x_norm, y_norm.clamp(start, end))
            }
            limina_proto::Side::Top | limina_proto::Side::Bottom => {
                (x_norm.clamp(start, end), y_norm)
            }
        };
    }
    (x_norm, y_norm)
}

fn active_ray_overlay(
    rect: egui::Rect,
    model: &Model,
    output: &CalibrationOutputOverlay,
) -> Option<ActiveRayOverlay> {
    let pointer = model
        .server
        .status
        .calibration_session
        .as_ref()
        .and_then(|session| session.pointer.as_ref())?;
    let owner = parse_peer_id(&pointer.peer)?;
    let local = parse_peer_id(&model.server.status.local_peer_id)?;
    let owner_here = owner == local && pointer.output == output.output.id;
    let rays = if owner_here {
        limina_layout::ScreenRays {
            horizontal: vec![pointer.y_norm],
            vertical: vec![pointer.x_norm],
        }
    } else {
        let (x_norm, y_norm) =
            if owner == local && active_draft_for_output(model, pointer.output).is_some() {
                clamp_pointer_to_active_draft(model, pointer.output, pointer.x_norm, pointer.y_norm)
            } else {
                clamp_pointer_to_session_draft(
                    model,
                    owner,
                    pointer.output,
                    pointer.x_norm,
                    pointer.y_norm,
                )
            };
        let active = limina_layout::ActivePointer {
            owner_peer: owner,
            owner_output: pointer.output,
            x_norm,
            y_norm,
        };
        let drafts = effective_ray_drafts(model);
        let (edges, layouts) = active_pointer_layouts(model);
        limina_layout::screen_rays(&edges, &drafts, &layouts, &active, local, output.output.id)
    };
    let cursor = owner_here.then(|| {
        egui::pos2(
            rect.left() + rect.width() * f32::from(pointer.x_norm) / 1000.0,
            rect.top() + rect.height() * f32::from(pointer.y_norm) / 1000.0,
        )
    });
    Some(ActiveRayOverlay { rays, cursor })
}

fn hovered_drag_for(
    layout: &OutputLayout,
    rect: egui::Rect,
    pointer: Option<egui::Pos2>,
    over_bar: bool,
    seam_count: usize,
) -> Vec<Option<CalibrationDrag>> {
    let mut hovered: Vec<Option<CalibrationDrag>> = vec![None; seam_count];
    if over_bar {
        return hovered;
    }
    let Some(pos) = pointer.filter(|pos| rect.contains(*pos)) else {
        return hovered;
    };
    if let Some((index, kind)) = layout.hit_test(rect, pos) {
        if index < hovered.len() {
            hovered[index] = Some(drag_kind(kind));
        }
    } else if let Some((index, _)) = layout
        .seams
        .iter()
        .enumerate()
        .find(|(_, seam)| seam.band_rect.expand(4.0).contains(pos))
        && index < hovered.len()
    {
        hovered[index] = Some(CalibrationDrag::Band);
    }
    hovered
}

fn report_local_pointer(
    ui: &egui::Ui,
    model: &Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
    rect: egui::Rect,
    session: u64,
    paired_with_draft: bool,
) {
    if model.server.status.outbound.is_some() {
        return;
    }
    let gesturing = model.calibration.any_gesture();
    if gesturing
        && model
            .calibration
            .drafts
            .values()
            .any(|draft| draft.pending_preview)
    {
        return;
    }
    let Some(pos) = ui.input(|input| input.pointer.hover_pos()) else {
        return;
    };
    if !rect.contains(pos) {
        return;
    }
    let moved = ui.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    if !moved && !paired_with_draft {
        return;
    }
    let mut x_norm = (((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u16;
    let mut y_norm = (((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u16;
    (x_norm, y_norm) = clamp_pointer_to_active_draft(model, output.output.id, x_norm, y_norm);
    let _ = actions.send(Action::CalibrationPointer {
        session,
        output: output.output.id,
        x_norm,
        y_norm,
    });
}

fn cursor_icon(side: limina_proto::Side) -> egui::CursorIcon {
    match side {
        limina_proto::Side::Left | limina_proto::Side::Right => egui::CursorIcon::ResizeVertical,
        limina_proto::Side::Top | limina_proto::Side::Bottom => egui::CursorIcon::ResizeHorizontal,
    }
}

fn clamp_handle_value(
    kind: HandleKind,
    along: f32,
    start: f32,
    end: f32,
    min_span: f32,
) -> (f32, f32) {
    match kind {
        HandleKind::Start => (along.clamp(0.0, (end - min_span).max(0.0)), end),
        HandleKind::End => (start, along.clamp(start + min_span, 1.0)),
    }
}

/// One output's overlay frame. Returns true when the shared session is
/// terminal and every overlay must disappear.
pub(crate) fn calibration_output_ui(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
    close_requested: bool,
) -> bool {
    if close_requested {
        cancel_calibration(model, actions);
        return true;
    }
    sync_calibration_session(model);
    expire_pending_edits(model);
    if !model.calibration_active() {
        return true;
    }
    let Some(session) = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)
    else {
        return true;
    };
    let chrome = calibration_bar(ctx, model, actions, output);
    let still_active = model.server.status.calibration_session.is_some();
    if !still_active {
        return true;
    }
    let session_after_bar = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)
        .unwrap_or(session);
    let top_avoid = chrome.as_ref().map(CalibrationBarChrome::blocking_rect);
    let mut escape_consumed = false;
    let mut any_pending = false;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            let colors = calibration_colors();
            let painter = ui.painter().clone();
            draw_overlay_background(&painter, rect, colors);

            let empty_active = vec![None; output.seams.len()];
            let empty_hovered = vec![None; output.seams.len()];
            let pre_inputs = build_inputs(
                &painter,
                &output.seams,
                model,
                &empty_active,
                &empty_hovered,
            );
            let pre_layout = layout_output(rect, &pre_inputs, top_avoid);

            let pointer_pos =
                ui.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()));
            let escape_pressed = ui.input(|input| input.key_pressed(egui::Key::Escape));
            let secondary_clicked = ui.input(|input| input.pointer.secondary_clicked());
            let primary_pressed = ui.input(|input| input.pointer.primary_pressed());
            let primary_released = ui.input(|input| input.pointer.primary_released());
            let over_bar = chrome
                .as_ref()
                .zip(pointer_pos)
                .is_some_and(|(chrome, pos)| chrome.blocking_rect().contains(pos));
            let hit_hovered =
                hovered_drag_for(&pre_layout, rect, pointer_pos, over_bar, output.seams.len());
            let local_pointer_moved = ui.input(|input| {
                input.pointer.delta() != egui::Vec2::ZERO
                    || input
                        .events
                        .iter()
                        .any(|event| matches!(event, egui::Event::PointerMoved(_)))
            });
            let local_pointer_owned = parse_peer_id(&model.server.status.local_peer_id)
                .is_some_and(|local| {
                    model
                        .server
                        .status
                        .calibration_session
                        .as_ref()
                        .and_then(|session| session.pointer.as_ref())
                        .and_then(|pointer| parse_peer_id(&pointer.peer))
                        .is_some_and(|peer| peer == local)
                });
            let visual_hovered =
                if local_pointer_moved || model.calibration.any_gesture() || local_pointer_owned {
                    hit_hovered.clone()
                } else {
                    vec![None; output.seams.len()]
                };

            let active_seam = output.seams.iter().position(|seam| {
                model
                    .calibration
                    .draft(&seam.key)
                    .is_some_and(|draft| draft.grabbed.is_some() || draft.drag.is_some())
            });
            let mut pointer_consumed = false;
            let mut draft_sent = false;
            for (index, _seam_layout) in pre_layout.seams.iter().enumerate() {
                if active_seam.is_some_and(|active| active != index) {
                    continue;
                }
                let seam = &output.seams[index];
                let min_span = min_span(rect, seam.side);
                let Some(draft) = model.calibration.drafts.get_mut(&seam.key) else {
                    continue;
                };
                let mut force_send = false;
                let mut changed = false;
                let along = pointer_pos
                    .map(|pos| seek_value(rect, seam.side, pos))
                    .map(|along| snap_edge_along(along, rect, seam.side));

                if let Some(grabbed) = draft.grabbed {
                    if escape_pressed || secondary_clicked {
                        if let Some([orig_start, orig_end]) = draft.grab_origin.take() {
                            draft.start = orig_start;
                            draft.end = orig_end;
                            changed = true;
                        }
                        draft.grabbed = None;
                        draft.just_grabbed = false;
                        draft.grab_press_along = None;
                        escape_consumed |= escape_pressed;
                        pointer_consumed = true;
                        force_send = true;
                    } else {
                        if !over_bar && let Some(along) = along {
                            let kind = handle_kind(grabbed).unwrap_or(HandleKind::Start);
                            let (new_start, new_end) =
                                clamp_handle_value(kind, along, draft.start, draft.end, min_span);
                            if (new_start, new_end) != (draft.start, draft.end) {
                                draft.start = new_start;
                                draft.end = new_end;
                                changed = true;
                            }
                        }
                        if !draft.just_grabbed && primary_pressed && !over_bar {
                            draft.grabbed = None;
                            draft.grab_origin = None;
                            draft.grab_press_along = None;
                            pointer_consumed = true;
                            force_send = true;
                        } else if primary_released && !draft.just_grabbed {
                            let moved =
                                draft.grab_press_along.zip(along).is_some_and(|(from, to)| {
                                    (to - from).abs()
                                        * match seam.side {
                                            limina_proto::Side::Left
                                            | limina_proto::Side::Right => rect.height(),
                                            limina_proto::Side::Top
                                            | limina_proto::Side::Bottom => rect.width(),
                                        }
                                        >= DRAG_THRESHOLD_PX
                                });
                            if moved {
                                draft.grabbed = None;
                                draft.grab_origin = None;
                                draft.grab_press_along = None;
                                force_send = true;
                            }
                        }
                    }
                } else if let Some(drag) = draft.drag {
                    if escape_pressed || secondary_clicked {
                        if let Some([orig_start, orig_end]) = draft.grab_origin.take() {
                            draft.start = orig_start;
                            draft.end = orig_end;
                            changed = true;
                        }
                        draft.drag = None;
                        draft.drag_last = None;
                        escape_consumed |= escape_pressed;
                        force_send = true;
                    } else {
                        if let Some(along) = along {
                            match drag {
                                CalibrationDrag::Band => {
                                    if let Some(last) = draft.drag_last {
                                        let span = draft.end - draft.start;
                                        let next_start =
                                            (draft.start + (along - last)).clamp(0.0, 1.0 - span);
                                        if (next_start, next_start + span)
                                            != (draft.start, draft.end)
                                        {
                                            draft.start = next_start;
                                            draft.end = next_start + span;
                                            changed = true;
                                        }
                                    }
                                }
                                CalibrationDrag::Start | CalibrationDrag::End => {}
                            }
                            draft.drag_last = Some(along);
                        }
                        if primary_released || !ui.input(|input| input.pointer.any_down()) {
                            draft.drag = None;
                            draft.drag_last = None;
                            draft.grab_origin = None;
                            force_send = true;
                            pointer_consumed = true;
                        }
                    }
                } else if primary_pressed
                    && !pointer_consumed
                    && !over_bar
                    && let Some(drag) = hit_hovered[index]
                {
                    match drag {
                        CalibrationDrag::Start | CalibrationDrag::End => {
                            draft.grabbed = Some(drag);
                            draft.grab_origin = Some([draft.start, draft.end]);
                            draft.grab_press_along = along;
                            draft.just_grabbed = true;
                            pointer_consumed = true;
                        }
                        CalibrationDrag::Band => {
                            draft.drag = Some(CalibrationDrag::Band);
                            draft.grab_origin = Some([draft.start, draft.end]);
                            draft.drag_last = along;
                            pointer_consumed = true;
                        }
                    }
                }

                if draft.just_grabbed {
                    draft.just_grabbed = false;
                }
                if draft.pending_preview {
                    any_pending = true;
                }
                if changed || force_send || draft.pending_preview {
                    if send_draft_update(draft, &seam.key, session_after_bar, actions, force_send) {
                        any_pending = false;
                        draft_sent = true;
                    }
                    if draft.pending_preview {
                        any_pending = true;
                    }
                }
            }

            let active: Vec<Option<CalibrationDrag>> = output
                .seams
                .iter()
                .map(|seam| {
                    model
                        .calibration
                        .draft(&seam.key)
                        .and_then(drag_handle_state)
                })
                .collect();
            let final_inputs =
                build_inputs(&painter, &output.seams, model, &active, &visual_hovered);
            let final_layout = layout_output(rect, &final_inputs, top_avoid);
            let wayland_note = wayland_fallback_note(model);
            let ray_overlay = active_ray_overlay(rect, model, output);
            let labels: Vec<egui::Rect> = final_layout
                .handles()
                .map(|(_, handle)| handle.label_rect)
                .collect();
            let hud = GuidanceHud {
                title: &screen_title(output.output.id),
                wayland_note,
                pointer: pointer_pos,
                rays: ray_overlay.as_ref().map(|overlay| &overlay.rays),
                dragging: active.iter().any(Option::is_some),
                labels: &labels,
            };
            draw_guidance_hud(&painter, rect, &hud);
            if let Some(overlay) = &ray_overlay {
                draw_rays(&painter, rect, overlay, colors);
            }
            draw_layout(
                &painter,
                rect,
                &final_layout,
                &active,
                &visual_hovered,
                colors,
            );

            if let Some(drag) = active.iter().flatten().next().copied() {
                let index = active
                    .iter()
                    .position(|candidate| *candidate == Some(drag))
                    .unwrap_or(0);
                let side = output.seams[index].side;
                ui.ctx().set_cursor_icon(cursor_icon(side));
            } else if let Some(drag) = visual_hovered.iter().flatten().next().copied() {
                let _ = drag;
                if let Some((index, _)) =
                    visual_hovered.iter().enumerate().find(|(_, h)| h.is_some())
                {
                    ui.ctx()
                        .set_cursor_icon(cursor_icon(output.seams[index].side));
                }
            }

            report_local_pointer(
                ui,
                model,
                actions,
                output,
                rect,
                session_after_bar,
                draft_sent,
            );
            let local_drafts = output
                .seams
                .iter()
                .filter_map(|seam| {
                    model
                        .calibration
                        .draft(&seam.key)
                        .map(|draft| (seam.key.clone(), draft.start, draft.end))
                })
                .collect();
            let frame_state = OverlayFrameState {
                rect,
                pixels_per_point: ui.ctx().pixels_per_point(),
                top_avoid,
                local_drafts,
                effective_rays: ray_overlay.as_ref().map(|overlay| overlay.rays.clone()),
                cursor: ray_overlay.as_ref().and_then(|overlay| overlay.cursor),
                pointer: pointer_pos,
                active: active.clone(),
                visual_hovered: visual_hovered.clone(),
                bar_notice: calibration_bar_notice(model),
            };
            store_overlay_frame_state(ui.ctx(), frame_state.clone());
            debug_trace_overlay_frame(session_after_bar, output.output.id, &frame_state);

            if escape_pressed && !escape_consumed {
                cancel_calibration(model, actions);
            }
        });
    if any_pending {
        ctx.request_repaint_after(PREVIEW_INTERVAL);
    }
    model.server.status.calibration_session.is_none()
}

/// Shared session tick: coalesced draft flush, gesture state notification, and
/// pending edit timeout. There is no idle heartbeat or periodic repaint.
pub(crate) fn calibration_overlay_tick(model: &mut Model, actions: &UnboundedSender<Action>) {
    expire_pending_edits(model);
    if model.server.status.calibration_session.is_some() && !model.calibration_active() {
        if model.calibration.gesture_sent {
            model.calibration.gesture_sent = false;
        }
        return;
    }
    let Some(session) = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)
    else {
        if model.calibration.gesture_sent {
            model.calibration.gesture_sent = false;
        }
        return;
    };
    let gesturing = model.calibration.any_gesture();
    let keys: Vec<_> = model.calibration.drafts.keys().cloned().collect();
    for key in keys {
        let Some(draft) = model.calibration.drafts.get_mut(&key) else {
            continue;
        };
        if !gesturing && draft.pending_preview && draft.last_send.elapsed() >= PREVIEW_INTERVAL {
            let _ = send_draft_update(draft, &key, session, actions, false);
        }
    }
    let active = model.calibration.any_gesture();
    if active != model.calibration.gesture_sent {
        let _ = actions.send(Action::CalibrationGesture {
            session,
            dragging: active,
        });
        model.calibration.gesture_sent = active;
    }
}

/// Undo the Wayland single-window fallback. Multi-output platforms never
/// enter this path because each output has its own native window.
pub(crate) fn restore_fallback_overlay(ctx: &egui::Context, model: &mut Model) {
    let state = &mut model.calibration;
    if !state.fallback_applied {
        return;
    }
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::Normal,
    ));
    if let Some(restore) = state.fallback_restore.as_ref() {
        if let Some([width, height]) = restore.size {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
        }
        if let Some([x, y]) = restore.position {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
        }
    }
    state.fallback_restore_attempts = state.fallback_restore_attempts.saturating_add(1);
    if state.fallback_restore_attempts < 3 {
        ctx.request_repaint_after(Duration::from_millis(16));
        return;
    }
    state.fallback_applied = false;
    state.fallback_target = None;
    state.fallback_restore = None;
    state.fallback_restore_attempts = 0;
}

/// Wayland does not let a toplevel choose its output or exact geometry, so the
/// existing single-window overlay is retained: one fullscreen surface on
/// whichever output the compositor assigns. This is deliberately not reported
/// as multi-output support.
fn apply_fallback_viewport(
    ctx: &egui::Context,
    state: &mut CalibrationUi,
    output: &limina_proto::OutputAnnounce,
    window_size: [f32; 2],
) {
    let target = (output.id, output.x, output.y, output.width, output.height);
    if state.fallback_applied {
        state.fallback_target = Some(target);
        return;
    }
    let viewport = ctx.input(|input| input.viewport().clone());
    let fallback = ctx.screen_rect();
    let size = viewport
        .inner_rect
        .map(|rect| [rect.width(), rect.height()])
        .unwrap_or(window_size);
    let position = viewport
        .outer_rect
        .map(|rect| [rect.min.x, rect.min.y])
        .or(Some([fallback.min.x, fallback.min.y]));
    state.fallback_restore = Some(OverlayRestore {
        size: Some(size),
        position,
    });
    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::AlwaysOnTop,
    ));
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
    state.fallback_applied = true;
    state.fallback_target = Some(target);
}

/// Wayland fallback entry point: one fullscreen main-window overlay for the
/// first participating output. Windows/X11 render dedicated per-output windows.
pub(crate) fn fallback_calibration_overlay(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
) {
    let outputs = calibration_outputs(model);
    let Some(output) = outputs.first() else {
        if model.calibration.fallback_applied {
            restore_fallback_overlay(ctx, model);
        }
        return;
    };
    apply_fallback_viewport(
        ctx,
        &mut model.calibration,
        &output.output,
        model.normal_window_size,
    );
    let _ = calibration_output_ui(ctx, model, actions, output, false);
    calibration_overlay_tick(model, actions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::layout::peer_hex;
    use limina_ipc::{CalibrationSeamDraftView, CalibrationSessionView, PeerOutputs};

    fn output(id: u16, x: i32, width: u16, height: u16) -> limina_proto::OutputAnnounce {
        limina_proto::OutputAnnounce {
            id,
            x,
            y: 0,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn seam() -> limina_layout::SeamKey {
        limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: limina_proto::PeerId([1; 16]),
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: limina_proto::PeerId([2; 16]),
                output: 0,
                side: limina_proto::Side::Left,
            },
        )
    }

    fn model_with_session() -> Model {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut model = Model::default();
        model.server.status.local_peer_id = peer_hex(local);
        model.server.status.active_network = Some("net".to_owned());
        let layout = limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(0, 0, 800, 600)],
            edges: Vec::new(),
        };
        model.server.status.layout = Some(layout);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(remote, "remote").unwrap();
        let announce = topology
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .unwrap();
        model.server.status.topology = Some(announce);
        model.server.status.peer_outputs = vec![PeerOutputs {
            peer_id: peer_hex(remote),
            revision: 1,
            outputs: vec![output(0, 800, 800, 600)],
        }];
        model.server.status.calibration_session = Some(CalibrationSessionView {
            session_id: 7,
            opened_by: peer_hex(local),
            network: "net".to_owned(),
            drafts: vec![CalibrationSeamDraftView {
                seam_key: seam(),
                u0: 0,
                u1: 1000,
                v0: 0,
                v1: 1000,
                seq: 0,
            }],
            pointer: None,
        });
        model
    }

    #[test]
    fn active_pointer_layouts_follow_offline_failover_draft_seam() {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([3; 16]);
        let seam_ac = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: remote,
                output: 0,
                side: limina_proto::Side::Left,
            },
        );
        let mut model = Model::default();
        model.server.status.local_peer_id = peer_hex(local);
        model.server.status.active_network = Some("net".to_owned());
        model.server.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: vec![output(0, 0, 800, 600)],
            edges: Vec::new(),
        });
        model.server.status.peer_outputs = vec![PeerOutputs {
            peer_id: peer_hex(remote),
            revision: 1,
            outputs: vec![output(0, 0, 800, 600)],
        }];
        model.server.status.calibration_session = Some(CalibrationSessionView {
            session_id: 9,
            opened_by: peer_hex(local),
            network: "net".to_owned(),
            drafts: vec![CalibrationSeamDraftView {
                seam_key: seam_ac.clone(),
                u0: 0,
                u1: 1000,
                v0: 0,
                v1: 1000,
                seq: 0,
            }],
            pointer: None,
        });
        let (edges, layouts) = active_pointer_layouts(&model);
        assert!(
            edges
                .iter()
                .any(|edge| edge.from == local && edge.to == remote),
            "session drafts must drive active overlay pointer edges"
        );
        let drafts = effective_ray_drafts(&model);
        assert!(drafts.contains_key(&seam_ac));
        let active = limina_layout::ActivePointer {
            owner_peer: local,
            owner_output: 0,
            x_norm: 500,
            y_norm: 500,
        };
        let rays = limina_layout::screen_rays(&edges, &drafts, &layouts, &active, remote, 0);
        assert!(
            !rays.horizontal.is_empty() || !rays.vertical.is_empty(),
            "offline failover draft must produce cross-screen rays"
        );
    }

    fn session_draft(model: &Model) -> CalibrationSeamDraftView {
        model
            .server
            .status
            .calibration_session
            .as_ref()
            .and_then(|session| session.drafts.first())
            .cloned()
            .unwrap()
    }

    #[test]
    fn sync_keeps_pending_local_range_until_its_revision_echoes() {
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        {
            let draft = model
                .calibration
                .drafts
                .get_mut(&seam())
                .expect("local draft");
            assert_eq!((draft.start, draft.end), (0.0, 1.0));
            draft.start = 0.25;
            draft.end = 0.75;
            draft.local_edit_seq = 2;
            draft.pending_local_edit_seq = 2;
            draft.pending_since = Some(Instant::now());
            draft.last_sent_range = Some((250, 750));
        }
        let mut stale = session_draft(&model);
        stale.u0 = 100;
        stale.u1 = 900;
        stale.seq = 1;
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .drafts[0] = stale;
        sync_calibration_session(&mut model);
        {
            let draft = model.calibration.drafts.get(&seam()).unwrap();
            assert_eq!((draft.start, draft.end), (0.25, 0.75));
            assert_eq!(draft.pending_local_edit_seq, 2);
        }
        let mut echoed = session_draft(&model);
        echoed.u0 = 250;
        echoed.u1 = 750;
        echoed.seq = 2;
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .drafts[0] = echoed;
        sync_calibration_session(&mut model);
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        assert_eq!((draft.start, draft.end), (0.25, 0.75));
        assert_eq!(draft.pending_local_edit_seq, 0);
        assert_eq!(draft.last_sent_range, Some((250, 750)));
    }

    #[test]
    fn outputs_include_only_local_seams_in_the_session_table() {
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let outputs = calibration_outputs(&model);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].output.id, 0);
        assert_eq!(outputs[0].seams.len(), 1);
        assert_eq!(outputs[0].seams[0].key, seam());
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .drafts
            .clear();
        let outputs = calibration_outputs(&model);
        assert_eq!(
            outputs.len(),
            1,
            "the local output still hosts rays and the bar"
        );
        assert!(outputs[0].seams.is_empty());
    }

    #[test]
    fn cancel_request_timeout_restores_overlay_and_allows_retry() {
        let mut model = model_with_session();
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        cancel_calibration(&mut model, &actions);
        assert!(!model.calibration_active());
        assert!(received.try_recv().is_ok());
        // A lost request must not strand the node in a hidden session.
        model.calibration.cancel_sent_at = Some(Instant::now() - Duration::from_secs(3));
        assert!(model.calibration_active());
        cancel_calibration(&mut model, &actions);
        assert!(
            matches!(received.try_recv(), Ok(Action::RelayCalibration { action, .. }) if action == "cancel"),
            "the expired cancel request must be re-sent"
        );
    }

    fn overlay_frame(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
    ) {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                let output = calibration_outputs(model)
                    .into_iter()
                    .next()
                    .expect("overlay output");
                let _ = calibration_output_ui(ctx, model, actions, &output, false);
            },
        );
    }

    fn flatten_shapes(shape: &egui::Shape, out: &mut Vec<egui::Shape>) {
        match shape {
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    flatten_shapes(shape, out);
                }
            }
            other => out.push(other.clone()),
        }
    }

    fn shape_colors(shape: &egui::Shape, colors: &mut Vec<egui::Color32>) {
        match shape {
            egui::Shape::Rect(rect) => colors.push(rect.fill),
            egui::Shape::LineSegment { stroke, .. } => colors.push(stroke.color),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    shape_colors(shape, colors);
                }
            }
            _ => {}
        }
    }

    fn overlay_shapes(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
    ) -> Vec<egui::Shape> {
        overlay_shapes_with_native_ppp(ctx, screen, model, actions, events, None)
    }

    fn overlay_shapes_with_native_ppp(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
        events: Vec<egui::Event>,
        native_ppp: Option<f32>,
    ) -> Vec<egui::Shape> {
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        if let Some(ppp) = native_ppp
            && let Some(viewport) = raw.viewports.get_mut(&egui::ViewportId::ROOT)
        {
            viewport.native_pixels_per_point = Some(ppp);
        }
        let full = ctx.run(raw, |ctx| {
            let output = calibration_outputs(model)
                .into_iter()
                .next()
                .expect("overlay output");
            let _ = calibration_output_ui(ctx, model, actions, &output, false);
        });
        let mut shapes = Vec::new();
        for clipped in &full.shapes {
            flatten_shapes(&clipped.shape, &mut shapes);
        }
        shapes
    }

    fn bar_chrome(
        ctx: &egui::Context,
        screen: egui::Rect,
        model: &mut Model,
        actions: &UnboundedSender<Action>,
    ) -> CalibrationBarChrome {
        let output = calibration_outputs(model)
            .into_iter()
            .next()
            .expect("overlay output");
        let mut chrome = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                chrome = calibration_bar(ctx, model, actions, &output);
            },
        );
        chrome.expect("bar chrome")
    }

    #[test]
    fn top_action_bar_centers_title_and_buttons_on_one_row() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let chrome = bar_chrome(&ctx, screen, &mut model, &actions);
        for (index, center) in chrome.button_centers_y.iter().enumerate() {
            assert!(
                (*center - chrome.title_center_y).abs() <= 0.5,
                "button {index} center {center} vs title {}",
                chrome.title_center_y
            );
            assert!(
                (chrome.button_heights[index] - ControlSize::Standard.height()).abs() <= 0.5,
                "button {index} height {}",
                chrome.button_heights[index]
            );
        }
        assert!(
            (chrome.bar_rect.center().x - screen.center().x).abs() <= 1.0,
            "action bar must stay centered: bar={:?} screen={screen:?}",
            chrome.bar_rect
        );
    }

    #[test]
    fn notice_and_error_pills_sit_below_the_action_bar() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        model.notice = Some("Copied".to_owned());
        let chrome = bar_chrome(&ctx, screen, &mut model, &actions);
        let notice = chrome.notice_rect.expect("notice pill");
        assert!(notice.top() >= chrome.bar_rect.bottom() + SPACE_2 - 0.01);
        model.notice = None;
        model.server.status.calibration_error = Some(limina_ipc::CalibrationErrorView::Unknown);
        let chrome = bar_chrome(&ctx, screen, &mut model, &actions);
        let error = chrome.notice_rect.expect("error pill");
        assert!(error.top() >= chrome.bar_rect.bottom() + SPACE_2 - 0.01);
    }

    #[test]
    fn single_screen_wayland_fallback_note_is_hidden() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        model.calibration.fallback_applied = true;
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let chrome = bar_chrome(&ctx, screen, &mut model, &actions);
        assert!(!chrome.wayland_note_visible);
        let shapes = overlay_shapes(&ctx, screen, &mut model, &actions, Vec::new());
        let note = t(Key::LayoutCalibrationWaylandFallback);
        assert!(
            !shapes.iter().any(
                |shape| matches!(shape, egui::Shape::Text(text) if text.galley.text().contains(note))
            ),
            "single-screen fallback must not show the multi-output note"
        );
        model
            .server
            .status
            .layout
            .as_mut()
            .unwrap()
            .outputs
            .push(output(1, 1000, 1000, 600));
        let chrome = bar_chrome(&ctx, screen, &mut model, &actions);
        assert!(chrome.wayland_note_visible);
    }

    #[test]
    fn action_bar_excludes_underlying_handle_hover() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        let inputs = [SeamLayoutInput {
            side: limina_proto::Side::Right,
            start: 0.0,
            end: 1.0,
            label_start: "R-Top",
            label_end: "R-Bottom",
            label_start_size: None,
            label_end_size: None,
            active: None,
            hovered: None,
        }];
        let layout = layout_output(screen, &inputs, None);
        let handle_pos = layout.seams[0].start_handle.hit_rect.center();
        assert!(
            hovered_drag_for(&layout, screen, Some(handle_pos), false, 1)[0].is_some(),
            "handle normally highlights"
        );
        assert!(
            hovered_drag_for(&layout, screen, Some(handle_pos), true, 1)[0].is_none(),
            "hovering the action bar must suppress handle highlight"
        );
    }

    #[test]
    fn active_pointer_draws_pixel_snapped_laser_without_opaque_halo() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let ppp = 1.25_f32;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        let local = limina_proto::PeerId([1; 16]);
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(local),
            output: 0,
            x_norm: 500,
            y_norm: 500,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let shapes = overlay_shapes_with_native_ppp(
            &ctx,
            screen,
            &mut model,
            &actions,
            Vec::new(),
            Some(ppp),
        );
        let palette = calibration_colors();
        let mut colors = Vec::new();
        for shape in &shapes {
            shape_colors(shape, &mut colors);
        }
        assert!(colors.contains(&palette.ray_core));
        assert!(
            !colors.contains(&egui::Color32::BLACK),
            "laser ray must never use an opaque black halo"
        );
        let expected_x = snap_to_pixel_center(400.0, ppp);
        let expected_y = snap_to_pixel_center(300.0, ppp);
        let core_lines: Vec<[egui::Pos2; 2]> = shapes
            .iter()
            .filter_map(|shape| match shape {
                egui::Shape::LineSegment { points, stroke } if stroke.color == palette.ray_core => {
                    Some(*points)
                }
                _ => None,
            })
            .collect();
        assert!(
            core_lines
                .iter()
                .any(|points| (points[0].y - points[1].y).abs() < 0.01 && points[0].y == expected_y),
            "horizontal ray must snap to pixel centers: expected_y={expected_y} ppp={ppp} core={core_lines:?}"
        );
        assert!(
            core_lines
                .iter()
                .any(|points| (points[0].x - points[1].x).abs() < 0.01 && points[0].x == expected_x),
            "vertical ray must snap to pixel centers"
        );
        assert!(core_lines.len() >= 8, "expected ray segments and gap ticks");
        let glow_rgb = palette.ray_glow.to_srgba_unmultiplied();
        assert!(
            shapes.iter().any(|shape| match shape {
                egui::Shape::LineSegment { stroke, .. } => {
                    let [r, g, b, _] = stroke.color.to_srgba_unmultiplied();
                    u8::abs_diff(r, glow_rgb[0]) <= 2
                        && u8::abs_diff(g, glow_rgb[1]) <= 2
                        && u8::abs_diff(b, glow_rgb[2]) <= 2
                }
                _ => false,
            }),
            "laser glow must reuse the ray_glow token color"
        );
    }

    #[test]
    fn hud_draws_before_rays_and_fades_on_proximity_or_ray_crossing() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        let local = limina_proto::PeerId([1; 16]);
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(local),
            output: 0,
            x_norm: 125,
            y_norm: 167,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let shapes = overlay_shapes(&ctx, screen, &mut model, &actions, Vec::new());
        let palette = calibration_colors();
        let hud_hint = tr("Adjust crossable range", "调整可跨越范围");
        let background_color = with_alpha(palette.background, 150);
        let background_index = shapes
            .iter()
            .position(
                |shape| matches!(shape, egui::Shape::Rect(rect) if rect.fill == background_color),
            )
            .expect("overlay background");
        let hud_index = shapes
            .iter()
            .position(|shape| {
                matches!(shape, egui::Shape::Text(text) if text.galley.text().contains(hud_hint))
            })
            .expect("guidance hud text");
        let ray_index = shapes
            .iter()
            .position(|shape| {
                matches!(shape, egui::Shape::LineSegment { stroke, .. } if stroke.color == palette.ray_core)
            })
            .expect("ray core");
        assert!(
            background_index < hud_index && hud_index < ray_index,
            "order must be background ({background_index}) < hud ({hud_index}) < rays ({ray_index})"
        );
        assert!(
            shapes.iter().any(
                |shape| matches!(shape, egui::Shape::Text(text) if text.galley.text() == "0%")
            ),
            "corner handles must show the vertex badge"
        );
        assert!(
            shapes.iter().any(
                |shape| matches!(shape, egui::Shape::Text(text) if text.galley.text() == "100%")
            ),
            "corner handles must show the vertex badge"
        );

        let HudPresentation::Full(card) = hud_presentation(screen, &[], false) else {
            panic!("expected full hud on desktop screen");
        };
        assert_eq!(
            hud_opacity(screen, card, Some(card.center()), None, false),
            HUD_FADE_OPACITY
        );
        assert_eq!(
            hud_opacity(
                screen,
                card,
                Some(egui::pos2(
                    card.left() - HUD_POINTER_MARGIN + 1.0,
                    card.center().y
                )),
                None,
                false
            ),
            HUD_FADE_OPACITY
        );
        assert_eq!(
            hud_opacity(screen, card, Some(egui::pos2(20.0, 20.0)), None, false),
            1.0
        );
        let crossing_ray = limina_layout::ScreenRays {
            horizontal: vec![500],
            vertical: Vec::new(),
        };
        assert_eq!(
            hud_opacity(screen, card, None, Some(&crossing_ray), false),
            HUD_FADE_OPACITY
        );
        assert_eq!(
            hud_opacity(screen, card, None, None, true),
            HUD_FADE_OPACITY
        );
        let small_screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0));
        assert!(matches!(
            hud_presentation(small_screen, &[], false),
            HudPresentation::Compact(_)
        ));
        let tiny_screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 220.0));
        assert_eq!(
            hud_presentation(tiny_screen, &[], false),
            HudPresentation::Hidden
        );
        assert!(matches!(
            hud_presentation(screen, &[card], false),
            HudPresentation::Compact(_) | HudPresentation::Hidden
        ));

        let mut remote_model = model_with_session();
        remote_model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(limina_proto::PeerId([2; 16])),
            output: 0,
            x_norm: 200,
            y_norm: 500,
            seq: 1,
        });
        sync_calibration_session(&mut remote_model);
        let output = calibration_outputs(&remote_model)
            .into_iter()
            .next()
            .unwrap();
        let remote_overlay = active_ray_overlay(screen, &remote_model, &output)
            .expect("remote pointer produces rays");
        assert!(remote_overlay.cursor.is_none());
        assert!(remote_overlay.rays.horizontal.contains(&500));
        assert_eq!(
            hud_opacity(
                screen,
                card,
                Some(egui::pos2(20.0, 20.0)),
                Some(&remote_overlay.rays),
                false
            ),
            HUD_FADE_OPACITY,
            "remote laser rays crossing the hud must fade it"
        );
    }

    #[test]
    fn selected_fill_and_band_highlight_on_hover_and_drag() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        let mut ranged = session_draft(&model);
        ranged.u0 = 250;
        ranged.u1 = 750;
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .drafts[0] = ranged;
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let palette = calibration_colors();
        let (base, _) = seam_palette(palette, limina_proto::Side::Right, 0);
        let normal_fill = selected_fill_color(palette, base, false, false);
        let hover_fill = selected_fill_color(palette, base, false, true);
        let active_fill = selected_fill_color(palette, base, true, true);

        let shapes = overlay_shapes(&ctx, screen, &mut model, &actions, Vec::new());
        let mut colors = Vec::new();
        for shape in &shapes {
            shape_colors(shape, &mut colors);
        }
        assert!(
            colors.contains(&normal_fill),
            "selected_fill must paint the selected range"
        );
        assert!(!colors.contains(&hover_fill));

        let band_pos = egui::pos2(797.0, 300.0);
        let shapes = overlay_shapes(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(band_pos)],
        );
        let mut hover_colors = Vec::new();
        for shape in &shapes {
            shape_colors(shape, &mut hover_colors);
        }
        assert!(
            hover_colors.contains(&hover_fill),
            "hovering the selected range must brighten selected_fill"
        );

        let shapes = overlay_shapes(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![
                egui::Event::PointerMoved(band_pos),
                pointer_button(band_pos, true),
            ],
        );
        let mut active_colors = Vec::new();
        for shape in &shapes {
            shape_colors(shape, &mut active_colors);
        }
        assert!(
            active_colors.contains(&active_fill),
            "dragging the selected range must highlight selected_fill"
        );
    }

    #[test]
    fn drag_snaps_to_edge_vertices() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        assert_eq!(
            snap_edge_along(0.006, screen, limina_proto::Side::Right),
            0.0
        );
        assert_eq!(
            snap_edge_along(0.994, screen, limina_proto::Side::Right),
            1.0
        );
        assert_eq!(snap_edge_along(0.1, screen, limina_proto::Side::Right), 0.1);
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        let near_top = egui::pos2(770.0, 2.0);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(egui::pos2(772.0, 300.0))],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(near_top)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(near_top, false)],
        );
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        assert_eq!(draft.start, 0.0, "near-edge drag must dock to 0%");
        let last = drain_last_draft(&mut received).expect("draft action");
        assert_eq!(last.0, 0);
        assert_eq!(last.1, 1000);
    }

    fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn drain_actions(received: &mut tokio::sync::mpsc::UnboundedReceiver<Action>) -> Vec<Action> {
        let mut actions = Vec::new();
        while let Ok(action) = received.try_recv() {
            actions.push(action);
        }
        actions
    }

    #[test]
    fn remote_pointer_drag_hides_local_hover_but_primary_press_still_grabs() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        model
            .server
            .status
            .calibration_session
            .as_mut()
            .unwrap()
            .pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(limina_proto::PeerId([2; 16])),
            output: 0,
            x_norm: 500,
            y_norm: 500,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        let state = overlay_frame_state(&ctx).expect("stored frame state");
        assert!(
            state.visual_hovered.iter().all(Option::is_none),
            "remote pointer activity must not drive local hover rendering: {:?}",
            state.visual_hovered
        );
        assert!(
            model
                .calibration
                .drafts
                .get(&seam())
                .is_some_and(|draft| draft.grabbed.is_some()),
            "primary press must still hit and grab the handle"
        );
    }

    #[test]
    fn dragging_pairs_draft_and_pointer_and_clamps_endpoint_pointer() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        let moved1 = egui::pos2(770.0, 120.0);
        let moved2 = egui::pos2(770.0, 260.0);

        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        let _ = drain_actions(&mut received);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(egui::pos2(700.0, 10.0))],
        );
        let perpendicular = drain_actions(&mut received);
        assert!(
            perpendicular
                .iter()
                .any(|action| matches!(action, Action::CalibrationPointer { .. })),
            "pointer updates must continue when no draft preview is pending"
        );
        model.calibration.drafts.get_mut(&seam()).unwrap().last_send =
            Instant::now() - PREVIEW_INTERVAL - Duration::from_millis(1);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(moved1)],
        );
        let emitted = drain_actions(&mut received);
        let draft_index = emitted
            .iter()
            .position(|action| matches!(action, Action::CalibrationDraft { .. }))
            .expect("due drag emits a draft");
        let pointer_index = emitted
            .iter()
            .position(|action| matches!(action, Action::CalibrationPointer { .. }))
            .expect("paired drag emits a pointer");
        assert!(draft_index < pointer_index);
        let (x_norm, y_norm) = emitted
            .iter()
            .find_map(|action| match action {
                Action::CalibrationPointer { x_norm, y_norm, .. } => Some((*x_norm, *y_norm)),
                _ => None,
            })
            .expect("pointer coordinates");
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        let (start, end) = quantize_range(draft.start, draft.end);
        assert!((start..=end).contains(&y_norm));
        assert_eq!(
            clamp_pointer_to_active_draft(&model, 0, 500, 0),
            (500, start)
        );
        assert_eq!(
            clamp_pointer_to_active_draft(&model, 0, 500, 1000),
            (500, end)
        );
        let active = limina_layout::ActivePointer {
            owner_peer: local,
            owner_output: 0,
            x_norm,
            y_norm,
        };
        let ray_drafts = effective_ray_drafts(&model);
        let (edges, layouts) = active_pointer_layouts(&model);
        let rays = limina_layout::screen_rays(&edges, &ray_drafts, &layouts, &active, remote, 0);
        assert!(
            !rays.horizontal.is_empty(),
            "paired pointer must stay in range and produce a continuous ray"
        );

        model.calibration.drafts.get_mut(&seam()).unwrap().last_send =
            Instant::now() + Duration::from_secs(10);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(moved2)],
        );
        let throttled = drain_actions(&mut received);
        assert!(
            model
                .calibration
                .drafts
                .get(&seam())
                .unwrap()
                .pending_preview
        );
        assert!(
            throttled
                .iter()
                .all(|action| !matches!(action, Action::CalibrationPointer { .. })),
            "pending preview must not emit a lone pointer: {throttled:?}"
        );

        model.calibration.drafts.get_mut(&seam()).unwrap().last_send =
            Instant::now() - PREVIEW_INTERVAL - Duration::from_millis(1);
        overlay_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let paired = drain_actions(&mut received);
        let draft_index = paired
            .iter()
            .position(|action| matches!(action, Action::CalibrationDraft { .. }))
            .expect("pending preview eventually emits a draft");
        let pointer_index = paired
            .iter()
            .position(|action| matches!(action, Action::CalibrationPointer { .. }))
            .expect("pending preview emits its paired pointer");
        assert!(draft_index < pointer_index);
    }

    #[test]
    fn owner_pointer_indicator_keeps_following_outside_seam_range() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        let local = limina_proto::PeerId([1; 16]);
        let mut ranged = session_draft(&model);
        ranged.u0 = 200;
        ranged.u1 = 800;
        let session = model.server.status.calibration_session.as_mut().unwrap();
        session.drafts[0] = ranged;
        session.pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(local),
            output: 0,
            x_norm: 500,
            y_norm: 50,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("overlay output");
        let overlay =
            active_ray_overlay(screen, &model, &output).expect("owner pointer produces rays");
        assert_eq!(overlay.rays.horizontal, vec![50]);
        assert_eq!(overlay.rays.vertical, vec![500]);
        assert_eq!(overlay.cursor, Some(egui::pos2(400.0, 30.0)));
    }

    #[test]
    fn remote_pointer_is_clamped_to_authoritative_session_draft() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        let remote = limina_proto::PeerId([2; 16]);
        let mut ranged = session_draft(&model);
        ranged.u0 = 400;
        ranged.u1 = 600;
        ranged.v0 = 400;
        ranged.v1 = 600;
        let session = model.server.status.calibration_session.as_mut().unwrap();
        session.drafts[0] = ranged;
        session.pointer = Some(limina_ipc::CalibrationPointerView {
            peer: peer_hex(remote),
            output: 0,
            x_norm: 500,
            y_norm: 100,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let output = calibration_outputs(&model)
            .into_iter()
            .next()
            .expect("overlay output");
        let overlay =
            active_ray_overlay(screen, &model, &output).expect("remote pointer produces rays");
        assert!(
            overlay.rays.horizontal.contains(&400),
            "remote pointer must clamp into the authoritative draft range: {:?}",
            overlay.rays
        );
    }

    #[test]
    fn overlay_frame_state_tracks_visual_changes() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        overlay_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let first = overlay_frame_state(&ctx).expect("first frame state");
        overlay_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let second = overlay_frame_state(&ctx).expect("second frame state");
        assert_eq!(first, second);
        let fingerprint = OverlayFingerprint {
            frame: first.clone(),
            theme: crate::settings::ThemePreference::System,
            system_dark: false,
        };
        assert_eq!(
            fingerprint,
            OverlayFingerprint {
                frame: second,
                theme: crate::settings::ThemePreference::System,
                system_dark: false,
            }
        );
        model.notice = Some("changed".to_owned());
        overlay_frame(&ctx, screen, &mut model, &actions, Vec::new());
        let third = overlay_frame_state(&ctx).expect("third frame state");
        assert_ne!(first, third);
    }

    fn drain_last_draft(
        received: &mut tokio::sync::mpsc::UnboundedReceiver<Action>,
    ) -> Option<(u16, u16, u64)> {
        let mut last = None;
        while let Ok(action) = received.try_recv() {
            if let Action::CalibrationDraft {
                start,
                end,
                revision,
                ..
            } = action
            {
                last = Some((start, end, revision));
            }
        }
        last
    }

    #[test]
    fn drag_handle_updates_endpoint_and_releases_with_a_draft() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        let moved_pos = egui::pos2(770.0, 100.0);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        assert!(
            model
                .calibration
                .drafts
                .get(&seam())
                .unwrap()
                .grabbed
                .is_some(),
            "pressing a handle grabs it"
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(moved_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(moved_pos, false)],
        );
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        assert!(draft.grabbed.is_none(), "drag release drops the handle");
        assert!(
            (draft.start - 100.0 / 600.0).abs() < 0.02,
            "start follows the pointer, got {}",
            draft.start
        );
        let last = drain_last_draft(&mut received).expect("draft action");
        assert_eq!(last.2, 1);
        assert!(
            (last.0 as i32 - 167).abs() <= 1,
            "quantized start was {}",
            last.0
        );
        assert_eq!(last.1, 1000);
    }

    #[test]
    fn click_grab_then_click_places_without_losing_the_edit() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        let target_pos = egui::pos2(770.0, 250.0);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, false)],
        );
        assert!(
            model
                .calibration
                .drafts
                .get(&seam())
                .unwrap()
                .grabbed
                .is_some(),
            "click without movement leaves the handle grabbed"
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(target_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(target_pos, true)],
        );
        assert!(
            model
                .calibration
                .drafts
                .get(&seam())
                .unwrap()
                .grabbed
                .is_none(),
            "second press places the grabbed handle"
        );
        let last = drain_last_draft(&mut received).expect("placed draft");
        assert!(
            (last.0 as i32 - 417).abs() <= 2,
            "placed start was {}",
            last.0
        );
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        assert!(draft.pending_local_edit_seq >= last.2);
    }

    #[test]
    fn escape_restores_a_grabbed_handle_before_cancelling() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut model = model_with_session();
        sync_calibration_session(&mut model);
        let (actions, mut received) = tokio::sync::mpsc::unbounded_channel();
        let start_pos = egui::pos2(770.0, 10.0);
        let target_pos = egui::pos2(770.0, 250.0);
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(start_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, true)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![pointer_button(start_pos, false)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::PointerMoved(target_pos)],
        );
        overlay_frame(
            &ctx,
            screen,
            &mut model,
            &actions,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        let draft = model.calibration.drafts.get(&seam()).unwrap();
        assert!(draft.grabbed.is_none());
        assert_eq!((draft.start, draft.end), (0.0, 1.0));
        assert_eq!(model.calibration.cancel_sent_for, 0);
        let mut closed = false;
        while let Ok(action) = received.try_recv() {
            if matches!(action, Action::RelayCalibration { .. }) {
                closed = true;
            }
        }
        assert!(
            !closed,
            "Escape consumed by the handle must not close the session"
        );
    }
}
