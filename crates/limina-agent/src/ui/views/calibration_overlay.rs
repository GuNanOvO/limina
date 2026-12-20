//! Network-wide interactive seam calibration overlays.
//!
//! Every online node renders all seams that touch its local outputs from the
//! authoritative `Status.calibration_session` draft table. Each endpoint edits
//! only its own side range; the node service merges the two revisions and
//! broadcasts the full table. Rays are computed by `limina_layout::screen_rays`
//! from the live pointer and every seam range.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{
    Action, CalibrationDrag, CalibrationSeamDraft, CalibrationUi, Model, OverlayRestore,
};

use super::super::AgentApp;
use super::super::icons::{self, Glyph};
use super::super::theme::*;
use super::calibration_geometry::{
    HandleGeometry, HandleKind, OutputLayout, SeamLayoutInput, layout_output,
};
use super::layout::calibratable_seams;

const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);
const DRAG_THRESHOLD_PX: f32 = 4.0;
const MIN_SPAN_PX: f32 = 80.0;
const RAY_GAP_PX: f32 = 10.0;

#[derive(Debug, Clone)]
pub(crate) struct CalibrationOutputOverlay {
    pub(crate) output: limina_proto::OutputAnnounce,
    pub(crate) seams: Vec<CalibrationSeamOverlay>,
}

#[derive(Debug, Clone)]
pub(crate) struct CalibrationSeamOverlay {
    pub(crate) key: limina_layout::SeamKey,
    pub(crate) side: limina_proto::Side,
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

fn build_inputs<'a>(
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

fn calibration_bar(
    ctx: &egui::Context,
    model: &mut Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
) -> Option<egui::Rect> {
    let session = model
        .server
        .status
        .calibration_session
        .as_ref()
        .map(|session| session.session_id)?;
    let screen = format!(
        "{} {}",
        t(Key::LayoutCalibrationScreen),
        output.output.id + 1
    );
    let area = egui::Area::new(egui::Id::new(("limina-calibration-bar", output.output.id)))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 12.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(card_bg())
                .stroke(egui::Stroke::new(1.0_f32, divider()))
                .corner_radius(2.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(secondary(screen));
                        if model.calibration.fallback_applied {
                            ui.label(secondary(t(Key::LayoutCalibrationWaylandFallback)));
                        }
                        if AgentApp::primary_button(
                            ui,
                            icons::with_text(Glyph::Check, t(Key::LayoutCalibrationSave)),
                            76.0,
                        )
                        .clicked()
                        {
                            flush_pending_drafts(model, actions, session);
                            let _ = actions.send(Action::RelayCalibration {
                                session,
                                action: "save".to_owned(),
                            });
                        }
                        if AgentApp::secondary_button(
                            ui,
                            icons::with_text(Glyph::Refresh, t(Key::LayoutCalibrationReset)),
                            86.0,
                        )
                        .clicked()
                        {
                            let _ = actions.send(Action::RelayCalibration {
                                session,
                                action: "reset".to_owned(),
                            });
                        }
                        if AgentApp::ghost_button(
                            ui,
                            icons::with_text(Glyph::Close, t(Key::LayoutCalibrationCancel)),
                        )
                        .clicked()
                        {
                            cancel_calibration(model, actions);
                        }
                        if let Some(error) = model.server.status.calibration_error {
                            ui.label(
                                egui::RichText::new(calibration_error_text(error))
                                    .size(SECONDARY_SIZE)
                                    .color(error_tone()),
                            );
                        } else if let Some(notice) = model.notice.as_deref() {
                            ui.label(
                                egui::RichText::new(notice)
                                    .size(SECONDARY_SIZE)
                                    .color(error_tone()),
                            );
                        }
                    });
                });
        });
    Some(area.response.rect)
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

fn draw_rays(
    painter: &egui::Painter,
    rect: egui::Rect,
    rays: &limina_layout::ScreenRays,
    owner_here: bool,
    pointer: Option<egui::Pos2>,
    colors: CalibrationColors,
) {
    let halo = egui::Stroke::new(3.5_f32, colors.ray_halo);
    let core = egui::Stroke::new(1.8_f32, colors.ray_core);
    for &y_norm in &rays.horizontal {
        let y = rect.top() + rect.height() * f32::from(y_norm) / 1000.0;
        if !(rect.top() - 0.5..=rect.bottom() + 0.5).contains(&y) {
            continue;
        }
        let segments: Vec<[egui::Pos2; 2]> = match pointer.filter(|_| owner_here) {
            Some(cursor) => {
                let gap = RAY_GAP_PX;
                let mut segments = Vec::new();
                if cursor.x - gap > rect.left() {
                    segments.push([
                        egui::pos2(rect.left(), y),
                        egui::pos2((cursor.x - gap).min(rect.right()), y),
                    ]);
                }
                if cursor.x + gap < rect.right() {
                    segments.push([
                        egui::pos2((cursor.x + gap).max(rect.left()), y),
                        egui::pos2(rect.right(), y),
                    ]);
                }
                segments
            }
            None => vec![[egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)]],
        };
        for segment in segments {
            painter.line_segment(segment, halo);
            painter.line_segment(segment, core);
        }
    }
    for &x_norm in &rays.vertical {
        let x = rect.left() + rect.width() * f32::from(x_norm) / 1000.0;
        if !(rect.left() - 0.5..=rect.right() + 0.5).contains(&x) {
            continue;
        }
        let segments: Vec<[egui::Pos2; 2]> = match pointer.filter(|_| owner_here) {
            Some(cursor) => {
                let gap = RAY_GAP_PX;
                let mut segments = Vec::new();
                if cursor.y - gap > rect.top() {
                    segments.push([
                        egui::pos2(x, rect.top()),
                        egui::pos2(x, (cursor.y - gap).min(rect.bottom())),
                    ]);
                }
                if cursor.y + gap < rect.bottom() {
                    segments.push([
                        egui::pos2(x, (cursor.y + gap).max(rect.top())),
                        egui::pos2(x, rect.bottom()),
                    ]);
                }
                segments
            }
            None => vec![[egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())]],
        };
        for segment in segments {
            painter.line_segment(segment, halo);
            painter.line_segment(segment, core);
        }
    }
}

fn draw_handle(
    painter: &egui::Painter,
    handle: &HandleGeometry,
    active: bool,
    hovered: bool,
    colors: CalibrationColors,
) {
    let (base, hover) = match handle.kind {
        HandleKind::Start => (colors.start, colors.start_hover),
        HandleKind::End => (colors.end, colors.end_hover),
    };
    let color = if active || hovered { hover } else { base };
    let thickness = if active {
        5.0
    } else if hovered {
        3.5
    } else {
        2.5_f32
    };
    painter.line_segment(handle.tick_line, egui::Stroke::new(thickness, color));
    painter.rect_filled(handle.grip_rect, 1.0, color);
    painter.rect_filled(handle.label_rect, 2.0, colors.label_bg);
    painter.rect_stroke(
        handle.label_rect,
        2.0,
        egui::Stroke::new(if active { 2.0_f32 } else { 1.5_f32 }, color),
        egui::StrokeKind::Inside,
    );
    painter.text(
        handle.label_rect.center(),
        egui::Align2::CENTER_CENTER,
        &handle.label,
        egui::FontId::new(12.0, semibold_family()),
        colors.label_text,
    );
}

fn draw_layout(
    painter: &egui::Painter,
    layout: &OutputLayout,
    active: &[Option<CalibrationDrag>],
    hovered: &[Option<CalibrationDrag>],
    colors: CalibrationColors,
) {
    let protected = egui::Color32::from_rgba_unmultiplied(
        colors.protected.r(),
        colors.protected.g(),
        colors.protected.b(),
        210,
    );
    let band = egui::Color32::from_rgba_unmultiplied(
        colors.band.r(),
        colors.band.g(),
        colors.band.b(),
        200,
    );
    for seam in &layout.seams {
        for rect in &seam.protected_rects {
            painter.rect_filled(*rect, 0.0, protected);
        }
    }
    for seam in &layout.seams {
        painter.rect_filled(seam.band_rect, 0.0, band);
    }
    let mut handles: Vec<(bool, bool, &HandleGeometry)> = Vec::new();
    for (index, seam) in layout.seams.iter().enumerate() {
        let active_drag = active.get(index).copied().flatten();
        let hovered_drag = hovered.get(index).copied().flatten();
        for handle in [&seam.start_handle, &seam.end_handle] {
            let drag = drag_kind(handle.kind);
            handles.push((
                active_drag == Some(drag),
                hovered_drag == Some(drag),
                handle,
            ));
        }
    }
    handles.sort_by_key(|(active_here, hovered_here, handle)| {
        (*active_here || *hovered_here, handle.layer)
    });
    for (active_here, hovered_here, handle) in handles {
        draw_handle(painter, handle, active_here, hovered_here, colors);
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
    let edges = model
        .server
        .status
        .topology
        .clone()
        .and_then(|announce| limina_layout::Topology::from_announcement(announce).ok())
        .map(|topology| topology.edges().to_vec())
        .unwrap_or_default();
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

fn draw_active_rays(
    painter: &egui::Painter,
    rect: egui::Rect,
    model: &Model,
    output: &CalibrationOutputOverlay,
    colors: CalibrationColors,
) {
    let Some(pointer) = model
        .server
        .status
        .calibration_session
        .as_ref()
        .and_then(|session| session.pointer.as_ref())
    else {
        return;
    };
    let Some(owner) = parse_peer_id(&pointer.peer) else {
        return;
    };
    let Some(local) = parse_peer_id(&model.server.status.local_peer_id) else {
        return;
    };
    let active = limina_layout::ActivePointer {
        owner_peer: owner,
        owner_output: pointer.output,
        x_norm: pointer.x_norm,
        y_norm: pointer.y_norm,
    };
    let drafts = effective_ray_drafts(model);
    let (edges, layouts) = active_pointer_layouts(model);
    let rays =
        limina_layout::screen_rays(&edges, &drafts, &layouts, &active, local, output.output.id);
    let owner_here = owner == local && pointer.output == output.output.id;
    let cursor = owner_here.then(|| {
        egui::pos2(
            rect.left() + rect.width() * f32::from(pointer.x_norm) / 1000.0,
            rect.top() + rect.height() * f32::from(pointer.y_norm) / 1000.0,
        )
    });
    draw_rays(painter, rect, &rays, owner_here, cursor, colors);
}

fn report_local_pointer(
    ui: &egui::Ui,
    model: &Model,
    actions: &UnboundedSender<Action>,
    output: &CalibrationOutputOverlay,
    rect: egui::Rect,
    session: u64,
) {
    if model.server.status.outbound.is_some() {
        return;
    }
    let Some(pos) = ui.input(|input| input.pointer.hover_pos()) else {
        return;
    };
    if !rect.contains(pos) {
        return;
    }
    let moved = ui.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    if !moved {
        return;
    }
    let x_norm = (((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u16;
    let y_norm = (((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0) * 1000.0)
        .round()
        .clamp(0.0, 1000.0) as u16;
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
    let bar_rect = calibration_bar(ctx, model, actions, output);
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
            let pre_inputs = build_inputs(&output.seams, model, &empty_active, &empty_hovered);
            let pre_layout = layout_output(rect, &pre_inputs);

            let pointer_pos =
                ui.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()));
            let hover_pos = ui.input(|input| input.pointer.hover_pos());
            let escape_pressed = ui.input(|input| input.key_pressed(egui::Key::Escape));
            let secondary_clicked = ui.input(|input| input.pointer.secondary_clicked());
            let primary_pressed = ui.input(|input| input.pointer.primary_pressed());
            let primary_released = ui.input(|input| input.pointer.primary_released());
            let over_bar = bar_rect
                .zip(pointer_pos)
                .is_some_and(|(bar, pos)| bar.contains(pos));

            let hit = hover_pos.and_then(|pos| {
                rect.contains(pos)
                    .then(|| pre_layout.hit_test(rect, pos))
                    .flatten()
            });
            let mut hovered: Vec<Option<CalibrationDrag>> = vec![None; output.seams.len()];
            if let Some((index, kind)) = hit {
                if index < hovered.len() {
                    hovered[index] = Some(drag_kind(kind));
                }
            } else if let Some(pos) = hover_pos.filter(|pos| rect.contains(*pos))
                && let Some((index, _)) = pre_layout
                    .seams
                    .iter()
                    .enumerate()
                    .find(|(_, seam)| seam.band_rect.expand(4.0).contains(pos))
                && index < hovered.len()
            {
                hovered[index] = Some(CalibrationDrag::Band);
            }

            let active_seam = output.seams.iter().position(|seam| {
                model
                    .calibration
                    .draft(&seam.key)
                    .is_some_and(|draft| draft.grabbed.is_some() || draft.drag.is_some())
            });
            let mut pointer_consumed = false;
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
                let along = pointer_pos.map(|pos| seek_value(rect, seam.side, pos));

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
                    && let Some(drag) = hovered[index]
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
            let final_inputs = build_inputs(&output.seams, model, &active, &hovered);
            let final_layout = layout_output(rect, &final_inputs);
            draw_active_rays(&painter, rect, model, output, colors);
            draw_layout(&painter, &final_layout, &active, &hovered, colors);

            if let Some(drag) = active.iter().flatten().next().copied() {
                let index = active
                    .iter()
                    .position(|candidate| *candidate == Some(drag))
                    .unwrap_or(0);
                let side = output.seams[index].side;
                ui.ctx().set_cursor_icon(cursor_icon(side));
            } else if let Some(drag) = hovered.iter().flatten().next().copied() {
                let _ = drag;
                if let Some((index, _)) = hovered.iter().enumerate().find(|(_, h)| h.is_some()) {
                    ui.ctx()
                        .set_cursor_icon(cursor_icon(output.seams[index].side));
                }
            }

            report_local_pointer(ui, model, actions, output, rect, session_after_bar);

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
    let keys: Vec<_> = model.calibration.drafts.keys().cloned().collect();
    for key in keys {
        let Some(draft) = model.calibration.drafts.get_mut(&key) else {
            continue;
        };
        if draft.pending_preview && draft.last_send.elapsed() >= PREVIEW_INTERVAL {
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

    #[test]
    fn active_pointer_draws_rose_ray_core_and_dark_halo() {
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
            x_norm: 500,
            y_norm: 500,
            seq: 1,
        });
        sync_calibration_session(&mut model);
        let (actions, _received) = tokio::sync::mpsc::unbounded_channel();
        let output = calibration_outputs(&model).into_iter().next().unwrap();
        let full = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let _ = calibration_output_ui(ctx, &mut model, &actions, &output, false);
            },
        );
        let mut colors = Vec::new();
        for clipped in &full.shapes {
            shape_colors(&clipped.shape, &mut colors);
        }
        let palette = calibration_colors();
        assert!(colors.contains(&palette.ray_core));
        assert!(colors.contains(&palette.ray_halo));
    }

    fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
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
