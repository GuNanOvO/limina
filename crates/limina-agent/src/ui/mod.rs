mod canvas;
pub(crate) mod icons;
mod modals;
mod theme;
pub(crate) mod views;
mod widgets;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use crate::i18n::{Key, t};
use crate::model::{Action, Model, ReceiverSettings, View};
use crate::settings::Settings;

use theme::{CONTENT_MAX_WIDTH, TypeRole, canvas, divider, scrim, type_text};

/// Keep egui's per-context visuals in sync with the shared design tokens.
///
/// The theme tokens are process-wide, but each top-level window owns a
/// separate `egui::Context` with its own `Visuals`. `AgentApp::apply_theme`
/// only repaints visuals when the global theme value changes, so a second
/// window would otherwise keep stale visuals after a light/dark switch. Track
/// the applied theme per context and briefly force the change detection when
/// another context already updated the global value.
pub(crate) fn apply_theme_for_context(
    ctx: &egui::Context,
    preference: crate::settings::ThemePreference,
    system_dark: bool,
) {
    let resolved = theme::resolve_theme(preference, system_dark);
    let applied_id = egui::Id::new("limina-context-applied-theme");
    let previous = ctx.data(|data| data.get_temp::<theme::ResolvedTheme>(applied_id));
    if previous == Some(resolved) && theme::active_theme() == resolved {
        return;
    }
    if theme::active_theme() == resolved && previous != Some(resolved) {
        let opposite = match resolved {
            theme::ResolvedTheme::Light => theme::ResolvedTheme::Dark,
            theme::ResolvedTheme::Dark => theme::ResolvedTheme::Light,
        };
        theme::set_active_theme(opposite);
    }
    let _ = AgentApp::apply_theme(ctx, preference, system_dark);
    ctx.data_mut(|data| data.insert_temp(applied_id, resolved));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToastKind {
    Success,
    Error,
    Hint,
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    kind: ToastKind,
    expires_at: Option<f64>,
}

pub struct AgentApp {
    model: Arc<Mutex<Model>>,
    actions: UnboundedSender<Action>,
    log_path: std::path::PathBuf,
    close_prompt: bool,
    diagnostics_error: Option<String>,
    quitting: bool,
    was_visible: bool,
    native_wayland: bool,
    focused: bool,
    toasts: Vec<Toast>,
    last_error: Option<String>,
    last_notice: Option<String>,
    last_edge_suppress_notice: Option<u64>,
}

pub(crate) fn canvas_clear_color() -> [f32; 4] {
    let color = theme::canvas();
    [
        f32::from(color.r()) / 255.0,
        f32::from(color.g()) / 255.0,
        f32::from(color.b()) / 255.0,
        1.0,
    ]
}

fn content_metrics(width: f32) -> (f32, f32) {
    let horizontal_pad = if width >= 600.0 { 28.0 } else { 16.0 };
    let content_width = (width - horizontal_pad * 2.0).clamp(200.0, CONTENT_MAX_WIDTH);
    let left = ((width - content_width) / 2.0).max(horizontal_pad);
    (left, content_width)
}

impl AgentApp {
    pub fn new(
        model: Arc<Mutex<Model>>,
        actions: UnboundedSender<Action>,
        log_path: std::path::PathBuf,
        initially_visible: bool,
        native_wayland: bool,
    ) -> Self {
        Self {
            model,
            actions,
            log_path,
            close_prompt: false,
            diagnostics_error: None,
            quitting: false,
            was_visible: initially_visible,
            native_wayland,
            focused: false,
            toasts: Vec::new(),
            last_error: None,
            last_notice: None,
            last_edge_suppress_notice: None,
        }
    }

    pub(crate) fn is_native_wayland(&self) -> bool {
        self.native_wayland
    }

    pub(crate) fn calibration_overlay_active(&self) -> bool {
        self.model
            .lock()
            .map(|model| model.calibration_active() || model.calibration.fallback_applied)
            .unwrap_or(false)
    }

    pub(crate) fn note_normal_window_size(&self, size: [f32; 2]) {
        if let Ok(mut model) = self.model.lock() {
            model.normal_window_size = size;
        }
    }

    fn sync_toasts(&mut self, ctx: &egui::Context, model: &mut Model) {
        let now = ctx.input(|input| input.time);
        if let Some(notice) = model.server.status.edge_suppress_notice.clone()
            && self.last_edge_suppress_notice != Some(notice.sequence)
        {
            self.last_edge_suppress_notice = Some(notice.sequence);
            let key = if notice.enabled {
                Key::SettingsStatusEdgePause
            } else {
                Key::SettingsStatusEdgeResume
            };
            let seconds = (f64::from(notice.remaining_ms) / 1000.0).max(0.5);
            self.toasts.push(Toast {
                text: t(key).to_owned(),
                kind: ToastKind::Hint,
                expires_at: Some(now + seconds),
            });
        }
        match model.error.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => {
                if self.last_error.as_deref() != Some(text) {
                    self.toasts.retain(|toast| toast.kind != ToastKind::Error);
                    self.toasts.push(Toast {
                        text: text.to_owned(),
                        kind: ToastKind::Error,
                        expires_at: None,
                    });
                    self.last_error = Some(text.to_owned());
                }
            }
            _ => self.last_error = None,
        }
        match model.notice.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => {
                if self.last_notice.as_deref() != Some(text) {
                    self.toasts.push(Toast {
                        text: text.to_owned(),
                        kind: ToastKind::Success,
                        expires_at: Some(now + 3.5),
                    });
                    self.last_notice = Some(text.to_owned());
                }
                model.notice = None;
            }
            _ => self.last_notice = None,
        }
        self.toasts
            .retain(|toast| toast.expires_at.is_none_or(|expires| expires > now));
    }

    fn render_toasts(&mut self, ctx: &egui::Context, below_nav: bool, model: &mut Model) {
        if self.toasts.is_empty() {
            return;
        }
        let top = if below_nav { 88.0 } else { 44.0 };
        let screen_width = ctx.screen_rect().width();
        let max_width = (screen_width - 32.0).clamp(220.0, 420.0);
        let mut dismiss: Option<usize> = None;
        let firewall_hint = t(Key::ErrorFirewallPairingHint);
        let firewall_cmd = if model
            .error
            .as_deref()
            .is_some_and(|text| text.contains(firewall_hint))
        {
            if model.ensure_firewall_status() {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
            model.firewall_hint_command()
        } else {
            None
        };
        let mut copy_firewall: Option<String> = None;
        egui::Area::new(egui::Id::new("limina-toasts"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-16.0, top))
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_max_width(max_width);
                for (index, toast) in self.toasts.iter().enumerate() {
                    let (glyph, tone, fill, stroke) = match toast.kind {
                        ToastKind::Success => (
                            icons::Glyph::Check,
                            theme::success(),
                            theme::success_soft(),
                            theme::success(),
                        ),
                        ToastKind::Error => (
                            icons::Glyph::Warning,
                            theme::error_tone(),
                            theme::error_soft(),
                            theme::error_tone(),
                        ),
                        ToastKind::Hint => (
                            icons::Glyph::Info,
                            theme::muted_tone(),
                            theme::card_bg(),
                            theme::border(),
                        ),
                    };
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(egui::Stroke::new(theme::HAIRLINE, stroke))
                        .corner_radius(theme::CORNER_RADIUS)
                        .inner_margin(egui::Margin::symmetric(
                            theme::SPACE_3 as i8,
                            theme::SPACE_2 as i8,
                        ))
                        .show(ui, |ui| {
                            ui.horizontal_top(|ui| {
                                ui.label(
                                    egui::RichText::new(glyph.ch())
                                        .family(icons::family())
                                        .size(icons::SIZE)
                                        .color(tone),
                                );
                                let text_width = (max_width - 88.0).max(120.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(text_width, 0.0),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        ui.set_width(text_width);
                                        ui.add(
                                            egui::Label::new(type_text(
                                                theme::TypeRole::Body,
                                                &toast.text,
                                            ))
                                            .wrap(),
                                        );
                                        if let Some(command) = firewall_cmd.as_deref()
                                            && toast.text.contains(firewall_hint)
                                            && AgentApp::compact_button(
                                                ui,
                                                icons::with_text(
                                                    icons::Glyph::Copy,
                                                    t(Key::DiagnosticsFirewallCopy),
                                                ),
                                            )
                                            .clicked()
                                        {
                                            copy_firewall = Some(command.to_owned());
                                        }
                                    },
                                );
                                let close = AgentApp::icon_button(
                                    ui,
                                    icons::Glyph::Close,
                                    t(Key::CommonClose),
                                );
                                if close.clicked() {
                                    dismiss = Some(index);
                                }
                            });
                        });
                    ui.add_space(theme::SPACE_2);
                }
            });
        if let Some(index) = dismiss {
            self.dismiss_toast(index, model);
        }
        if let Some(command) = copy_firewall {
            ctx.copy_text(command);
            model.notice = Some(t(Key::DiagnosticsCopied).to_owned());
        }
        let next_expiry = self
            .toasts
            .iter()
            .filter_map(|toast| toast.expires_at)
            .min_by(|a, b| a.total_cmp(b));
        if let Some(expires) = next_expiry {
            let now = ctx.input(|input| input.time);
            let delay = (expires - now).max(0.0);
            ctx.request_repaint_after(Duration::from_secs_f64(delay.min(1.0)));
        }
    }

    fn dismiss_toast(&mut self, index: usize, model: &mut Model) {
        if index >= self.toasts.len() {
            return;
        }
        let toast = self.toasts.remove(index);
        if toast.kind == ToastKind::Error {
            self.last_error = None;
            if model.error.as_deref().map(str::trim) == Some(toast.text.as_str()) {
                model.error = None;
            }
        }
    }

    fn paint_topbar_edge(ctx: &egui::Context, rect: egui::Rect) {
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new("limina-topbar-edge"),
        ));
        painter.line_segment(
            [
                egui::pos2(rect.left(), rect.bottom() - 0.5),
                egui::pos2(rect.right(), rect.bottom() - 0.5),
            ],
            egui::Stroke::new(1.0_f32, divider()),
        );
    }

    pub(crate) fn paint_window_frame(ctx: &egui::Context, focused: bool) {
        let rect = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("limina-window-frame"),
        ));
        let outer = if focused {
            theme::outline_outer()
        } else {
            theme::outline_outer_unfocused()
        };
        let inner = if focused {
            theme::outline_inner()
        } else {
            theme::outline_inner_unfocused()
        };
        if cfg!(windows) {
            painter.rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0_f32, outer),
                egui::StrokeKind::Inside,
            );
        } else {
            painter.rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0_f32, outer),
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                rect.shrink(1.0),
                0.0,
                egui::Stroke::new(1.0_f32, inner),
                egui::StrokeKind::Inside,
            );
        }
    }
}

fn merge_changed<T: PartialEq + Clone>(target: &mut T, before: &T, after: &T) {
    if *target == *before && after != before {
        *target = after.clone();
    }
}

fn merge_btree_map_changes<K, V>(
    target: &mut std::collections::BTreeMap<K, V>,
    before: &std::collections::BTreeMap<K, V>,
    after: &std::collections::BTreeMap<K, V>,
) where
    K: Ord + Clone,
    V: PartialEq + Clone,
{
    let keys: std::collections::BTreeSet<&K> = before.keys().chain(after.keys()).collect();
    for key in keys {
        let before_value = before.get(key);
        let after_value = after.get(key);
        if before_value == after_value {
            continue;
        }
        let target_value = target.get(key);
        if target_value != before_value {
            continue;
        }
        match after_value {
            Some(value) => {
                target.insert(key.clone(), value.clone());
            }
            None => {
                target.remove(key);
            }
        }
    }
}

fn merge_receiver_changes(
    real: &mut ReceiverSettings,
    before: &ReceiverSettings,
    after: &ReceiverSettings,
) {
    merge_changed(
        &mut real.blocked_shortcuts,
        &before.blocked_shortcuts,
        &after.blocked_shortcuts,
    );
    merge_changed(
        &mut real.action_hotkeys,
        &before.action_hotkeys,
        &after.action_hotkeys,
    );
    merge_changed(
        &mut real.emergency_shortcut,
        &before.emergency_shortcut,
        &after.emergency_shortcut,
    );
    merge_changed(
        &mut real.emergency_single_key,
        &before.emergency_single_key,
        &after.emergency_single_key,
    );
    merge_changed(
        &mut real.emergency_trigger_mode,
        &before.emergency_trigger_mode,
        &after.emergency_trigger_mode,
    );
    merge_changed(
        &mut real.emergency_tap_count,
        &before.emergency_tap_count,
        &after.emergency_tap_count,
    );
    merge_changed(
        &mut real.emergency_hold_ms,
        &before.emergency_hold_ms,
        &after.emergency_hold_ms,
    );
    merge_changed(
        &mut real.emergency_double_tap_ms,
        &before.emergency_double_tap_ms,
        &after.emergency_double_tap_ms,
    );
    merge_changed(
        &mut real.emergency_allow_inactive,
        &before.emergency_allow_inactive,
        &after.emergency_allow_inactive,
    );
    merge_changed(
        &mut real.corner_deadzone_px,
        &before.corner_deadzone_px,
        &after.corner_deadzone_px,
    );
    merge_changed(
        &mut real.edge_dwell_ms,
        &before.edge_dwell_ms,
        &after.edge_dwell_ms,
    );
    merge_changed(
        &mut real.edge_push_px,
        &before.edge_push_px,
        &after.edge_push_px,
    );
    merge_changed(
        &mut real.pause_edge_while_modifier_held,
        &before.pause_edge_while_modifier_held,
        &after.pause_edge_while_modifier_held,
    );
    merge_changed(
        &mut real.ignore_third_party_injected_input,
        &before.ignore_third_party_injected_input,
        &after.ignore_third_party_injected_input,
    );
    merge_changed(
        &mut real.capture_linux_touchpad,
        &before.capture_linux_touchpad,
        &after.capture_linux_touchpad,
    );
    merge_changed(
        &mut real.pointer_scale_milli,
        &before.pointer_scale_milli,
        &after.pointer_scale_milli,
    );
    merge_changed(
        &mut real.peer_pointer_scales,
        &before.peer_pointer_scales,
        &after.peer_pointer_scales,
    );
    merge_changed(
        &mut real.peer_scroll_scales,
        &before.peer_scroll_scales,
        &after.peer_scroll_scales,
    );
    merge_changed(
        &mut real.peer_natural_scroll,
        &before.peer_natural_scroll,
        &after.peer_natural_scroll,
    );
    merge_changed(
        &mut real.edge_suppress_shortcut,
        &before.edge_suppress_shortcut,
        &after.edge_suppress_shortcut,
    );
    merge_changed(
        &mut real.allow_admin_windows,
        &before.allow_admin_windows,
        &after.allow_admin_windows,
    );
    merge_changed(
        &mut real.visual_cues,
        &before.visual_cues,
        &after.visual_cues,
    );
    merge_changed(
        &mut real.shake_to_locate,
        &before.shake_to_locate,
        &after.shake_to_locate,
    );
    merge_changed(
        &mut real.remote_unlock,
        &before.remote_unlock,
        &after.remote_unlock,
    );
    merge_changed(
        &mut real.clipboard_mode,
        &before.clipboard_mode,
        &after.clipboard_mode,
    );
    merge_changed(
        &mut real.conflict_mode,
        &before.conflict_mode,
        &after.conflict_mode,
    );
    merge_changed(
        &mut real.conflict_cooldown_ms,
        &before.conflict_cooldown_ms,
        &after.conflict_cooldown_ms,
    );
    merge_changed(
        &mut real.conflict_pointer_preempts,
        &before.conflict_pointer_preempts,
        &after.conflict_pointer_preempts,
    );
    merge_changed(
        &mut real.watchdog_enabled,
        &before.watchdog_enabled,
        &after.watchdog_enabled,
    );
    merge_changed(
        &mut real.watchdog_timeout_ms,
        &before.watchdog_timeout_ms,
        &after.watchdog_timeout_ms,
    );
    merge_changed(
        &mut real.watchdog_threshold,
        &before.watchdog_threshold,
        &after.watchdog_threshold,
    );
}

pub(crate) fn merge_ui_changes(real: &mut Model, before: &Model, after: &Model) {
    // Merge per field instead of dropping the whole draft on a background
    // version bump: worker-synced fields win (real != before), while untouched
    // fields keep same-frame user edits or rollbacks.
    merge_receiver_changes(
        &mut real.draft.receiver,
        &before.draft.receiver,
        &after.draft.receiver,
    );
    merge_changed(
        &mut real.commute_hint_dismissed,
        &before.commute_hint_dismissed,
        &after.commute_hint_dismissed,
    );
    merge_changed(
        &mut real.dismissed_connection_issue,
        &before.dismissed_connection_issue,
        &after.dismissed_connection_issue,
    );
    merge_changed(
        &mut real.draft.device_name_draft,
        &before.draft.device_name_draft,
        &after.draft.device_name_draft,
    );
    merge_btree_map_changes(
        &mut real.draft.peer_pinned_address_drafts,
        &before.draft.peer_pinned_address_drafts,
        &after.draft.peer_pinned_address_drafts,
    );
    let network_name_unchanged = real.draft.network_name_draft == before.draft.network_name_draft
        && real.draft.network_name_target == before.draft.network_name_target;
    let network_name_edited = after.draft.network_name_draft != before.draft.network_name_draft
        || after.draft.network_name_target != before.draft.network_name_target;
    if network_name_unchanged && network_name_edited {
        real.draft.network_name_draft = after.draft.network_name_draft.clone();
        real.draft.network_name_target = after.draft.network_name_target.clone();
    }
    merge_changed(&mut real.visible, &before.visible, &after.visible);
    merge_changed(&mut real.view, &before.view, &after.view);
    merge_changed(&mut real.pairing, &before.pairing, &after.pairing);
    merge_changed(
        &mut real.pairing_expired,
        &before.pairing_expired,
        &after.pairing_expired,
    );
    merge_changed(
        &mut real.pairing_start_pending,
        &before.pairing_start_pending,
        &after.pairing_start_pending,
    );
    merge_changed(
        &mut real.pairing_mode,
        &before.pairing_mode,
        &after.pairing_mode,
    );
    merge_changed(
        &mut real.pairing_auto_address,
        &before.pairing_auto_address,
        &after.pairing_auto_address,
    );
    merge_changed(
        &mut real.pending_action,
        &before.pending_action,
        &after.pending_action,
    );
    merge_changed(&mut real.error, &before.error, &after.error);
    if after.notice != before.notice {
        match (&before.notice, &after.notice) {
            (Some(old), None) if real.notice.as_ref() == Some(old) => real.notice = None,
            (_, Some(_)) => real.notice = after.notice.clone(),
            _ => {}
        }
    }
    merge_changed(&mut real.address, &before.address, &after.address);
    merge_changed(&mut real.code, &before.code, &after.code);
    merge_changed(
        &mut real.tray_available,
        &before.tray_available,
        &after.tray_available,
    );
    merge_changed(
        &mut real.last_pairing_result,
        &before.last_pairing_result,
        &after.last_pairing_result,
    );
    merge_changed(&mut real.discovered, &before.discovered, &after.discovered);
    merge_changed(
        &mut real.discovery_busy,
        &before.discovery_busy,
        &after.discovery_busy,
    );
    merge_changed(
        &mut real.discovery_completed,
        &before.discovery_completed,
        &after.discovery_completed,
    );
    merge_changed(&mut real.link_error, &before.link_error, &after.link_error);
    merge_changed(
        &mut real.control_backend,
        &before.control_backend,
        &after.control_backend,
    );
    merge_changed(
        &mut real.windows_service_installed,
        &before.windows_service_installed,
        &after.windows_service_installed,
    );
    merge_changed(
        &mut real.public_network,
        &before.public_network,
        &after.public_network,
    );
    merge_changed(&mut real.confirm, &before.confirm, &after.confirm);
    merge_changed(
        &mut real.network_switcher_open,
        &before.network_switcher_open,
        &after.network_switcher_open,
    );
    merge_changed(
        &mut real.update_check,
        &before.update_check,
        &after.update_check,
    );
    merge_changed(
        &mut real.auto_resume_pending,
        &before.auto_resume_pending,
        &after.auto_resume_pending,
    );
    merge_changed(
        &mut real.pairing_return,
        &before.pairing_return,
        &after.pairing_return,
    );
    merge_changed(
        &mut real.diagnostics_open,
        &before.diagnostics_open,
        &after.diagnostics_open,
    );
    merge_changed(
        &mut real.node_log_tail,
        &before.node_log_tail,
        &after.node_log_tail,
    );
    merge_changed(
        &mut real.node_log_loading,
        &before.node_log_loading,
        &after.node_log_loading,
    );
    let local_log_changed = after.local_log_tail != before.local_log_tail
        || after.local_log_loading != before.local_log_loading
        || after.local_log_loaded != before.local_log_loaded;
    let real_log_unchanged = real.local_log_tail == before.local_log_tail
        && real.local_log_loading == before.local_log_loading
        && real.local_log_loaded == before.local_log_loaded;
    if local_log_changed && real_log_unchanged {
        real.local_log_tail = after.local_log_tail.clone();
        real.local_log_loading = after.local_log_loading;
        real.local_log_loaded = after.local_log_loaded;
    }
    merge_changed(
        &mut real.close_request,
        &before.close_request,
        &after.close_request,
    );
    merge_changed(
        &mut real.shortcut_capture,
        &before.shortcut_capture,
        &after.shortcut_capture,
    );
    merge_changed(
        &mut real.emergency_capture,
        &before.emergency_capture,
        &after.emergency_capture,
    );
    merge_changed(
        &mut real.shortcut_recording,
        &before.shortcut_recording,
        &after.shortcut_recording,
    );
    merge_changed(
        &mut real.shortcut_text_focused,
        &before.shortcut_text_focused,
        &after.shortcut_text_focused,
    );
    merge_changed(
        &mut real.raw_shortcut_events,
        &before.raw_shortcut_events,
        &after.raw_shortcut_events,
    );
    merge_changed(
        &mut real.shortcut_child_active,
        &before.shortcut_child_active,
        &after.shortcut_child_active,
    );
    merge_changed(
        &mut real.shortcut_edit_backup,
        &before.shortcut_edit_backup,
        &after.shortcut_edit_backup,
    );
    merge_changed(
        &mut real.shortcuts_window_open,
        &before.shortcuts_window_open,
        &after.shortcuts_window_open,
    );
    merge_changed(
        &mut real.shortcuts_tab,
        &before.shortcuts_tab,
        &after.shortcuts_tab,
    );
    merge_changed(
        &mut real.shortcut_snapshot,
        &before.shortcut_snapshot,
        &after.shortcut_snapshot,
    );
    merge_changed(
        &mut real.shortcut_blocked_row,
        &before.shortcut_blocked_row,
        &after.shortcut_blocked_row,
    );
    merge_changed(
        &mut real.shortcut_window_available,
        &before.shortcut_window_available,
        &after.shortcut_window_available,
    );
    merge_changed(
        &mut real.topology_reset_generation,
        &before.topology_reset_generation,
        &after.topology_reset_generation,
    );
    merge_changed(
        &mut real.topology_reset_network,
        &before.topology_reset_network,
        &after.topology_reset_network,
    );
    merge_changed(
        &mut real.topology_reset_revision,
        &before.topology_reset_revision,
        &after.topology_reset_revision,
    );
    merge_changed(
        &mut real.calibration,
        &before.calibration,
        &after.calibration,
    );
    // The Wayland fallback viewport state is process-local and must survive
    // the background status merge even when another calibration field changed.
    if real.calibration.fallback_applied != after.calibration.fallback_applied {
        real.calibration.fallback_applied = after.calibration.fallback_applied;
    }
    if real.calibration.fallback_target != after.calibration.fallback_target {
        real.calibration.fallback_target = after.calibration.fallback_target;
    }
    if real.calibration.fallback_restore != after.calibration.fallback_restore {
        real.calibration.fallback_restore = after.calibration.fallback_restore.clone();
    }
    real.calibration.fallback_restore_attempts = after.calibration.fallback_restore_attempts;
}

impl AgentApp {
    pub fn update_with_focus(
        &mut self,
        ctx: &egui::Context,
        settings: &mut Settings,
        modifier_mask: u8,
        focused: bool,
        system_dark: bool,
    ) {
        crate::platform::store_shortcut_modifier_mask(ctx, modifier_mask);
        theme::begin_modal_frame(ctx);
        self.focused = focused;
        apply_theme_for_context(ctx, settings.theme, system_dark);
        let model_arc = Arc::clone(&self.model);
        if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if let Ok(mut real) = model_arc.lock() {
                views::calibration_overlay::cancel_calibration(&mut real, &self.actions);
            }
            #[cfg(windows)]
            {
                // The custom title-bar close button applies the configured
                // close behavior; a foreign WM_CLOSE here is the installer,
                // Restart Manager, or session shutdown and must terminate the
                // whole process.
                if !self.quitting {
                    self.quitting = true;
                    let _ = self.actions.send(Action::Quit { force: true });
                }
                ctx.request_repaint();
            }
            #[cfg(not(windows))]
            {
                let tray_available = model_arc
                    .lock()
                    .map(|model| model.tray_available)
                    .unwrap_or(false);
                let action = crate::model::close_action(
                    settings.close_behavior,
                    tray_available,
                    self.native_wayland,
                );
                let _ = self.actions.send(action);
            }
        }
        let mut model = {
            let Ok(mut guard) = model_arc.lock() else {
                return;
            };
            if guard.close_request {
                guard.close_request = false;
                views::calibration_overlay::cancel_calibration(&mut guard, &self.actions);
                self.close_prompt = true;
            }
            if guard.quit_confirm {
                self.close_prompt = false;
            }
            if !guard.visible && self.native_wayland {
                // winit cannot hide/unminimize a native Wayland toplevel. Treat
                // a Hide request as the close prompt instead of freezing this
                // frame.
                guard.visible = true;
                self.was_visible = true;
                self.close_prompt = true;
            }
            guard.clone()
        };
        let before = model.clone();
        views::calibration_overlay::sync_calibration_session(&mut model);
        if model.calibration_active() && !model.visible {
            model.visible = true;
            self.was_visible = true;
            if let Ok(mut real) = model_arc.lock() {
                real.visible = true;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
        }
        if model.shortcuts_window_open
            && (model.calibration_active()
                || !model.visible
                || model.quit_confirm
                || self.close_prompt)
        {
            views::settings::shortcuts::cancel_shortcut_window(&mut model);
            if let Ok(mut real) = model_arc.lock()
                && real.shortcuts_window_open
            {
                views::settings::shortcuts::cancel_shortcut_window(&mut real);
            }
        }
        if model.view != View::Layout
            && model.calibration.opened_locally
            && model.calibration_active()
            && let Ok(mut real) = model_arc.lock()
        {
            views::calibration_overlay::cancel_calibration(&mut real, &self.actions);
            model.calibration = real.calibration.clone();
        }
        if model.visible != self.was_visible {
            if model.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                if !self.native_wayland {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            } else {
                // Hide to the tray. Native Wayland cannot unmap this
                // toplevel, so the close path asks instead of reaching here.
                if !self.native_wayland {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
            }
            self.was_visible = model.visible;
        }
        if !model.visible {
            if let Ok(mut real) = model_arc.lock() {
                views::calibration_overlay::cancel_calibration(&mut real, &self.actions);
            }
            return;
        }
        if model.calibration_active() && views::calibration_overlay::has_overlay_outputs(&model) {
            if self.native_wayland {
                // Wayland cannot position independent overlay surfaces, so it
                // keeps the single fullscreen main-window fallback. Windows
                // and X11 render dedicated per-output windows from the shell.
                views::calibration_overlay::fallback_calibration_overlay(
                    ctx,
                    &mut model,
                    &self.actions,
                );
            }
            if let Ok(mut real) = model_arc.lock() {
                merge_ui_changes(&mut real, &before, &model);
            }
            return;
        }
        if model.calibration.fallback_applied {
            views::calibration_overlay::restore_fallback_overlay(ctx, &mut model);
        }
        self.sync_toasts(ctx, &mut model);

        let show_nav = !matches!(model.view, View::Pairing);
        let titlebar = egui::TopBottomPanel::top("limina-titlebar")
            .exact_height(36.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(theme::topbar())
                    .inner_margin(egui::Margin::same(0)),
            )
            .show(ctx, |ui| {
                Self::title_bar(
                    ui,
                    ctx,
                    &model,
                    &self.actions,
                    self.native_wayland,
                    settings.close_behavior,
                );
            });
        let mut topbar_rect = titlebar.response.rect;
        if show_nav {
            let nav = egui::TopBottomPanel::top("limina-nav")
                .exact_height(44.0)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(theme::topbar())
                        .inner_margin(egui::Margin::same(0)),
                )
                .show(ctx, |ui| {
                    Self::nav_bar(ui, &model, &self.actions);
                });
            topbar_rect = nav.response.rect;
        }
        if let Some((network_id, network_name, signature)) = crate::model::commute_candidate(&model)
            && model.commute_hint_dismissed.as_deref() != Some(signature.as_str())
        {
            egui::TopBottomPanel::top("limina-commute-hint")
                .frame(
                    egui::Frame::NONE
                        .fill(theme::topbar())
                        .inner_margin(egui::Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(type_text(
                            theme::TypeRole::BodyMuted,
                            crate::i18n::format(
                                Key::SettingsCommuteHint,
                                &[("network", &network_name)],
                            ),
                        ));
                        if AgentApp::compact_button(ui, t(Key::SettingsCommuteSwitch)).clicked() {
                            model.commute_hint_dismissed = Some(signature.clone());
                            let _ = self
                                .actions
                                .send(Action::NetworkActivate(network_id.clone()));
                        }
                        if AgentApp::compact_button(ui, t(Key::SettingsCommuteDismiss)).clicked() {
                            model.commute_hint_dismissed = Some(signature.clone());
                        }
                    });
                });
        }
        if let Some(offer) = model.server.status.clipboard_pending_offer.clone() {
            let (left, content_width) = content_metrics(ctx.screen_rect().width());
            let mut action = None;
            egui::TopBottomPanel::top("limina-clipboard-offer")
                .frame(
                    egui::Frame::NONE
                        .fill(theme::canvas())
                        .inner_margin(egui::Margin::symmetric(0, theme::SPACE_2 as i8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(left);
                        ui.allocate_ui_with_layout(
                            egui::vec2(content_width, 0.0),
                            egui::Layout::top_down(egui::Align::LEFT),
                            |ui| {
                                ui.set_width(content_width);
                                action = views::clipboard_card::clipboard_offer_banner(ui, &offer);
                            },
                        );
                    });
                });
            match action {
                Some(views::clipboard_card::NoticeAction::Accept) => {
                    let _ = self
                        .actions
                        .send(Action::ClipboardAcceptOffer(offer.offer_id));
                }
                Some(views::clipboard_card::NoticeAction::Decline) => {
                    let _ = self
                        .actions
                        .send(Action::ClipboardDeclineOffer(offer.offer_id));
                }
                _ => {}
            }
        }
        if !model.server.status.pending_direct_offers.is_empty() {
            let offers = model.server.status.pending_direct_offers.clone();
            let (left, content_width) = content_metrics(ctx.screen_rect().width());
            let mut responses = Vec::<([u8; 16], views::clipboard_card::NoticeAction)>::new();
            egui::TopBottomPanel::top("limina-direct-file-offers")
                .frame(
                    egui::Frame::NONE
                        .fill(theme::canvas())
                        .inner_margin(egui::Margin::symmetric(0, theme::SPACE_2 as i8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(left);
                        ui.allocate_ui_with_layout(
                            egui::vec2(content_width, 0.0),
                            egui::Layout::top_down(egui::Align::LEFT),
                            |ui| {
                                ui.set_width(content_width);
                                for (index, offer) in offers.iter().enumerate() {
                                    if let Some(action) =
                                        views::clipboard_card::direct_offer_banner(ui, offer)
                                    {
                                        responses.push((offer.offer_id, action));
                                    }
                                    if index + 1 < offers.len() {
                                        ui.add_space(theme::SPACE_2);
                                    }
                                }
                            },
                        );
                    });
                });
            for (offer_id, action) in responses {
                match action {
                    views::clipboard_card::NoticeAction::Accept => {
                        let _ = self.actions.send(Action::RespondDirectFileOffer {
                            offer_id,
                            accepted: true,
                        });
                    }
                    views::clipboard_card::NoticeAction::Decline => {
                        let _ = self.actions.send(Action::RespondDirectFileOffer {
                            offer_id,
                            accepted: false,
                        });
                    }
                    _ => {}
                }
            }
        }
        if let Some(transfer) = model
            .server
            .status
            .clipboard_transfer
            .clone()
            .filter(|transfer| transfer.error.is_none() && !transfer.completed)
        {
            let (left, content_width) = content_metrics(ctx.screen_rect().width());
            let mut action = None;
            egui::TopBottomPanel::top("limina-clipboard-transfer")
                .frame(
                    egui::Frame::NONE
                        .fill(theme::canvas())
                        .inner_margin(egui::Margin::symmetric(0, theme::SPACE_2 as i8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(left);
                        ui.allocate_ui_with_layout(
                            egui::vec2(content_width, 0.0),
                            egui::Layout::top_down(egui::Align::LEFT),
                            |ui| {
                                ui.set_width(content_width);
                                action =
                                    views::clipboard_card::clipboard_transfer_banner(ui, &transfer);
                            },
                        );
                    });
                });
            if action == Some(views::clipboard_card::NoticeAction::Cancel) {
                let _ = self
                    .actions
                    .send(Action::ClipboardCancelTransfer(transfer.transfer_id));
            }
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(canvas()))
            .show(ctx, |ui| {
                let body_rect = ui.max_rect();
                let (left, content_width) = content_metrics(body_rect.width());
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(left);
                            ui.vertical(|ui| {
                                ui.set_width(content_width);
                                match model.view {
                                    View::Pairing => {
                                        Self::pairing_view(ui, &mut model, &self.actions)
                                    }
                                    View::Layout => {
                                        views::layout::layout_view(ui, &mut model, &self.actions)
                                    }
                                    View::Networks => views::networks::networks_view(
                                        ui,
                                        &mut model,
                                        &self.actions,
                                    ),
                                    View::Settings => {
                                        let was_open = model.shortcuts_window_open;
                                        let mut shortcuts_open = model.shortcuts_window_open;
                                        let mut shortcut_snapshot = model.shortcut_snapshot.clone();
                                        Self::settings_view(
                                            ui,
                                            &mut model,
                                            settings,
                                            &self.actions,
                                            ctx,
                                            system_dark,
                                            &mut shortcuts_open,
                                            &mut shortcut_snapshot,
                                        );
                                        model.shortcuts_window_open = shortcuts_open;
                                        model.shortcut_snapshot = shortcut_snapshot;
                                        if model.shortcuts_window_open && !was_open {
                                            views::settings::shortcuts::prepare_shortcut_session(
                                                &mut model,
                                            );
                                        }
                                    }
                                    View::About => views::about::about_view(
                                        ui,
                                        &mut model,
                                        &self.actions,
                                        &self.log_path,
                                    ),
                                    View::Status => {
                                        Self::status_view(ui, &mut model, &self.actions)
                                    }
                                }
                                ui.add_space(20.0);
                            });
                        });
                    });
            });
        Self::paint_topbar_edge(ctx, topbar_rect);
        if model.diagnostics_open && !model.local_log_loaded && !model.local_log_loading {
            model.local_log_loading = true;
            let _ = self
                .actions
                .send(Action::LoadLocalLog(self.log_path.clone()));
        }
        modals::network_confirm_dialog(ctx, &mut model, &self.actions);
        modals::network_switcher_modal(ctx, &mut model, &self.actions);
        modals::diagnostics_dialog(
            &self.log_path,
            &mut self.diagnostics_error,
            ctx,
            &mut model,
            &self.actions,
        );
        views::settings::shortcuts::shortcut_settings_modal(ctx, &mut model, &self.actions);
        if self.quitting {
            let width = (ctx.screen_rect().width() - 32.0).clamp(240.0, 300.0);
            egui::Modal::new(egui::Id::new("quitting-modal"))
                .backdrop_color(scrim())
                .frame(theme::modal_frame())
                .show(ctx, |ui| {
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(type_text(TypeRole::SectionTitle, t(Key::AppStopping)));
                    });
                });
        }
        Self::paint_window_frame(ctx, focused);
        self.render_toasts(ctx, show_nav, &mut model);
        if self.close_prompt {
            self.close_dialog(ctx);
        }
        if model.quit_confirm {
            self.quit_confirm_dialog(ctx);
        }
        theme::enforce_modal_focus_trap(ctx);
        let busy = model.busy;
        let has_success_toast = self.toasts.iter().any(|toast| toast.expires_at.is_some());
        if let Ok(mut real) = model_arc.lock() {
            merge_ui_changes(&mut real, &before, &model);
        }
        drop(model);
        if self.quitting || busy || has_success_toast {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
pub(crate) fn assert_text_fits_horizontally(output: &egui::FullOutput, context: &str) {
    fn visit(shape: &egui::Shape, clip: egui::Rect, context: &str) {
        match shape {
            egui::Shape::Text(text) => {
                if text.galley.text().is_empty() {
                    return;
                }
                for section in &text.galley.job.sections {
                    let size = section.format.font_id.size;
                    assert!(
                        size >= 11.5,
                        "{context}: text {:?} is below the readable type floor: {size}",
                        text.galley.text()
                    );
                }
                let rect = text.visual_bounding_rect();
                assert!(
                    rect.left() >= clip.left() - 1.0 && rect.right() <= clip.right() + 1.0,
                    "{context}: text {:?} overflows horizontally: {rect:?} vs clip {clip:?}",
                    text.galley.text()
                );
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    visit(shape, clip, context);
                }
            }
            _ => {}
        }
    }
    for clipped in &output.shapes {
        visit(&clipped.shape, clipped.clip_rect, context);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::LeaseView;

    #[test]
    fn merge_preserves_wayland_fallback_viewport_state() {
        let before = Model::default();
        let mut after = before.clone();
        after.calibration.fallback_applied = true;
        after.calibration.fallback_restore = Some(crate::model::OverlayRestore {
            size: Some([620.0, 760.0]),
            position: Some([0.0, 0.0]),
        });
        let mut real = before.clone();
        // A concurrent calibration field differs from the snapshot, which
        // used to make the generic calibration merge skip the viewport fields.
        real.calibration.session = 1;
        merge_ui_changes(&mut real, &before, &after);
        assert!(real.calibration.fallback_applied);
        assert_eq!(
            real.calibration
                .fallback_restore
                .as_ref()
                .and_then(|value| value.size),
            Some([620.0, 760.0])
        );
    }

    #[test]
    fn merge_persists_connection_issue_dismissal() {
        let before = Model::default();
        let mut after = before.clone();
        after.dismissed_connection_issue = Some(crate::model::DismissedConnectionIssue {
            fingerprint: crate::model::ConnectionIssueFingerprint {
                last_peer: Some(crate::model::PeerErrorIdentity {
                    timestamp_ms: 1_700_000_000_000,
                    code: limina_proto::PeerErrorCode::VersionMismatch,
                    peer_id: None,
                    peer_version: Some("0.3.0".to_owned()),
                    local_version: "0.4.0".to_owned(),
                }),
                network_sync: None,
            },
        });
        let mut real = before.clone();
        merge_ui_changes(&mut real, &before, &after);
        assert!(real.dismissed_connection_issue.is_some());
    }

    #[test]
    fn merge_does_not_restore_ui_busy_over_worker_completion() {
        let before = Model::default();
        let mut after = before.clone();
        after.busy = true;
        let mut real = before.clone();
        real.busy = false;
        merge_ui_changes(&mut real, &before, &after);
        assert!(!real.busy, "worker completion must survive the frame merge");
    }

    #[test]
    fn merge_commits_touchpad_and_security_toggles_and_daemon_false() {
        let before = Model::default();
        let mut after = before.clone();
        after.draft.receiver.capture_linux_touchpad = false;
        after.draft.receiver.pause_edge_while_modifier_held = true;
        after.draft.receiver.ignore_third_party_injected_input = true;
        let mut real = before.clone();
        merge_ui_changes(&mut real, &before, &after);
        assert!(!real.draft.receiver.capture_linux_touchpad);
        assert!(real.draft.receiver.pause_edge_while_modifier_held);
        assert!(real.draft.receiver.ignore_third_party_injected_input);

        let before = Model::default();
        let mut after = before.clone();
        after.draft.receiver.capture_linux_touchpad = false;
        let mut real = before.clone();
        real.draft.receiver.capture_linux_touchpad = true;
        merge_ui_changes(&mut real, &before, &after);
        assert!(
            !real.draft.receiver.capture_linux_touchpad,
            "daemon-started false must render false"
        );
    }

    #[test]
    fn merge_commits_shake_to_locate_toggle() {
        let before = Model::default();
        let mut after = before.clone();
        after.draft.receiver.shake_to_locate = false;
        let mut real = before.clone();
        merge_ui_changes(&mut real, &before, &after);
        assert!(!real.draft.receiver.shake_to_locate);
    }

    #[test]
    fn merge_preserves_worker_sync_and_unconflicted_same_frame_edits() {
        let before = Model::default();
        let mut after = before.clone();
        after.draft.receiver.conflict_mode = "blend".to_owned();
        after.draft.receiver.corner_deadzone_px = 10;
        after.draft.receiver.edge_push_px = 120;
        let mut real = before.clone();
        real.draft.receiver_version = 7;
        real.draft.receiver.visual_cues = true;
        real.draft.receiver.corner_deadzone_px = 5;
        merge_ui_changes(&mut real, &before, &after);
        assert_eq!(
            real.draft.receiver.conflict_mode, "blend",
            "unconflicted user edit must survive a background version bump"
        );
        assert!(
            real.draft.receiver.visual_cues,
            "worker-synced visual_cues must be preserved"
        );
        assert_eq!(
            real.draft.receiver.corner_deadzone_px, 5,
            "conflicting worker field must win over the stale local clone"
        );
        assert_eq!(
            real.draft.receiver.edge_push_px, 120,
            "edge push changes must merge from the worker snapshot"
        );
    }

    #[test]
    fn rolled_back_shortcut_fields_survive_a_receiver_version_bump() {
        let mut before = Model::default();
        before.draft.receiver.emergency_shortcut =
            crate::model::ShortcutRow::from_chord("Ctrl+Alt+F11");
        before.draft.receiver.visual_cues = true;
        let mut after = before.clone();
        after.draft.receiver.emergency_shortcut = ReceiverSettings::default().emergency_shortcut;
        let mut real = before.clone();
        real.draft.receiver_version = 9;
        merge_ui_changes(&mut real, &before, &after);
        assert_eq!(
            real.draft.receiver.emergency_shortcut.chord(),
            ReceiverSettings::default().emergency_shortcut.chord(),
            "cancel rollback should apply even when receiver_version changed"
        );
        assert!(real.draft.receiver.visual_cues);
    }

    #[test]
    fn merge_propagates_shortcut_recording_queue_and_child_state() {
        let before = Model::default();
        let mut after = before.clone();
        after.shortcut_recording = true;
        after.raw_shortcut_events.push(("LCtrl".to_owned(), true));
        after.shortcut_child_active = true;
        after.shortcut_edit_backup = Some(ReceiverSettings::default());
        let mut real = before.clone();
        merge_ui_changes(&mut real, &before, &after);
        assert!(real.shortcut_recording);
        assert_eq!(real.raw_shortcut_events, after.raw_shortcut_events);
        assert!(real.shortcut_child_active);
        assert_eq!(real.shortcut_edit_backup, after.shortcut_edit_backup);

        let before = real.clone();
        let mut drained = before.clone();
        drained.raw_shortcut_events.clear();
        merge_ui_changes(&mut real, &before, &drained);
        assert!(
            real.raw_shortcut_events.is_empty(),
            "child frame draining the queue must clear the shared queue"
        );
        let before = real.clone();
        let mut recording_off = before.clone();
        recording_off.shortcut_recording = false;
        merge_ui_changes(&mut real, &before, &recording_off);
        assert!(!real.shortcut_recording);
    }

    #[test]
    fn leaving_layout_cancels_the_calibration_session() {
        let session = 77_u64;
        let model = Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Layout,
            ..Default::default()
        }));
        {
            let mut guard = model
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.server.status.local_peer_id = "01".repeat(16);
            guard.server.status.calibration_session = Some(limina_ipc::CalibrationSessionView {
                session_id: session,
                opened_by: "01".repeat(16),
                network: "network".to_owned(),
                drafts: Vec::new(),
                pointer: None,
            });
        }
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        assert!(
            model
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .calibration_active()
        );
        let _ = receiver.try_recv();

        model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .view = View::Status;
        let _ = ctx.run(input, |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        let mut ended = None;
        while let Ok(action) = receiver.try_recv() {
            if let Action::RelayCalibration {
                session: ended_session,
                action,
            } = action
                && action == "cancel"
            {
                ended = Some(ended_session);
            }
        }
        assert_eq!(
            ended,
            Some(session),
            "leaving Layout must request cancellation of the shared calibration session"
        );
        let guard = model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(guard.calibration.cancel_sent_for, session);
    }

    #[test]
    fn remote_calibration_session_is_not_cancelled_from_another_view() {
        let session = 88_u64;
        let local = "01".repeat(16);
        let model = Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Status,
            ..Default::default()
        }));
        {
            let mut guard = model
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.server.status.local_peer_id = local;
            guard.server.status.calibration_session = Some(limina_ipc::CalibrationSessionView {
                session_id: session,
                opened_by: "02".repeat(16),
                network: "network".to_owned(),
                drafts: Vec::new(),
                pointer: None,
            });
        }
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        let mut cancelled = false;
        while let Ok(action) = receiver.try_recv() {
            if matches!(
                action,
                Action::RelayCalibration { session: ended, action } if ended == session && action == "cancel"
            ) {
                cancelled = true;
            }
        }
        assert!(!cancelled, "a peer on another view must keep the session");
        let guard = model
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!guard.calibration.opened_locally);
        assert!(guard.calibration_active());
    }

    #[test]
    fn shortcut_session_survives_page_changes_and_closes_when_hidden() {
        let model = Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Settings,
            shortcuts_window_open: true,
            shortcut_snapshot: Some(ReceiverSettings::default()),
            ..Default::default()
        }));
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        assert!(
            model
                .lock()
                .map(|model| model.shortcuts_window_open)
                .unwrap_or(false),
            "shortcut session stays open on Settings"
        );
        if let Ok(mut model) = model.lock() {
            model.view = View::Layout;
        }
        let _ = ctx.run(input.clone(), |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        assert!(
            model
                .lock()
                .map(|model| model.shortcuts_window_open)
                .unwrap_or(false),
            "switching main tabs must not close the independent shortcut window"
        );
        if let Ok(mut model) = model.lock() {
            model.visible = false;
        }
        let _ = ctx.run(input, |ctx| {
            app.update_with_focus(ctx, &mut settings, 0, true, false);
        });
        let model = model.lock().expect("model");
        assert!(
            !model.shortcuts_window_open,
            "hiding the main window must close and clean up the shortcut session"
        );
        assert!(model.shortcut_snapshot.is_none());
    }

    #[test]
    fn clear_color_tracks_the_active_theme_canvas() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        AgentApp::apply_resolved_theme(&ctx, theme::ResolvedTheme::Light);
        let light = theme::canvas();
        assert_eq!(
            canvas_clear_color(),
            [
                f32::from(light.r()) / 255.0,
                f32::from(light.g()) / 255.0,
                f32::from(light.b()) / 255.0,
                1.0
            ]
        );
        AgentApp::apply_resolved_theme(&ctx, theme::ResolvedTheme::Dark);
        let dark = theme::canvas();
        assert_eq!(
            canvas_clear_color(),
            [
                f32::from(dark.r()) / 255.0,
                f32::from(dark.g()) / 255.0,
                f32::from(dark.b()) / 255.0,
                1.0
            ]
        );
        assert_ne!(light, dark);
        AgentApp::apply_resolved_theme(&ctx, theme::ResolvedTheme::Light);
    }

    #[test]
    fn dismissing_an_error_toast_allows_the_same_error_to_toast_again() {
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        {
            let mut model = model.lock().expect("model");
            model.error = Some("Could not save".to_owned());
        }
        let run = |when: f64, model: &Arc<Mutex<Model>>, app: &mut AgentApp| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 560.0),
                )),
                time: Some(when),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                let mut model = model.lock().expect("model");
                app.sync_toasts(ctx, &mut model);
            });
        };
        run(1.0, &model, &mut app);
        assert_eq!(app.toasts.len(), 1);
        assert_eq!(app.toasts[0].kind, ToastKind::Error);
        {
            let mut model = model.lock().expect("model");
            app.dismiss_toast(0, &mut model);
            assert!(model.error.is_none(), "dismissed error should clear state");
        }
        assert!(app.toasts.is_empty());
        assert!(app.last_error.is_none());
        run(1.1, &model, &mut app);
        assert!(app.toasts.is_empty(), "dismissed error must stay dismissed");
        {
            let mut model = model.lock().expect("model");
            model.error = Some("Could not save".to_owned());
        }
        run(1.2, &model, &mut app);
        assert_eq!(
            app.toasts.len(),
            1,
            "retrying the same error must toast again"
        );
        assert_eq!(app.toasts[0].kind, ToastKind::Error);
    }

    fn run_view(ctx: &egui::Context, draw: impl FnOnce(&mut egui::Ui)) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            ..Default::default()
        };
        let mut draw = Some(draw);
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(draw) = draw.take() {
                        draw(ui);
                    }
                });
            });
        })
    }

    fn strip_placeholders(text: &str) -> String {
        let mut output = String::with_capacity(text.len());
        let mut in_placeholder = false;
        for ch in text.chars() {
            match ch {
                '{' => in_placeholder = true,
                '}' => in_placeholder = false,
                _ if !in_placeholder => output.push(ch),
                _ => {}
            }
        }
        output.to_lowercase()
    }

    fn primary_locale_tables(text: &str) -> toml::value::Table {
        let value: toml::Value = toml::from_str(text).expect("parse locale");
        let root = value.as_table().expect("locale root table");
        [
            "app",
            "nav",
            "title",
            "tray",
            "common",
            "status",
            "layout",
            "pairing",
            "networks",
            "settings",
            "dialog",
            "network",
            "setup",
            "notice",
            "diagnostics",
            "about",
            "error",
        ]
        .iter()
        .filter_map(|name| {
            root.get(*name)
                .cloned()
                .map(|table| ((*name).to_owned(), table))
        })
        .collect()
    }

    #[test]
    fn primary_locale_tables_avoid_internal_jargon_and_capability_copy() {
        let en_text = include_str!("../../locales/en.toml");
        let zh_text = include_str!("../../locales/zh-CN.toml");
        let en_root: toml::Value = toml::from_str(en_text).expect("parse English locale");
        let zh_root: toml::Value = toml::from_str(zh_text).expect("parse Chinese locale");
        for root in [&en_root, &zh_root] {
            if let Some(legacy) = root.get("capabilities").and_then(toml::Value::as_table) {
                assert!(legacy.get("hardware_pending").is_none());
                assert!(legacy.get("title").is_none());
                assert!(legacy.get("note").is_none());
            }
        }
        let en = primary_locale_tables(en_text);
        let zh = primary_locale_tables(zh_text);
        let forbidden_en = [
            "daemon",
            "helper",
            "mesh",
            "peer",
            "node",
            "lease",
            "grace",
            "sudo",
            "pkexec",
            "controller",
            "receiver",
            "capabilities",
            "hardware pending",
            "device verification pending",
            "topology",
            "capture",
            "focus",
            "emergency",
            "conflict",
            "cooldown",
            "threshold",
            "policy",
            "boundary",
            "deadzone",
            "dwell",
            "session",
            "service",
            "diagnostics",
        ];
        let forbidden_zh = [
            "后台服务",
            "输入助手",
            "助手",
            "对端",
            "节点",
            "租约",
            "宽限",
            "拓扑",
            "控制端",
            "接收端",
            "sudo",
            "pkexec",
            "平台能力",
            "待实机验证",
            "输入冲突",
            "输入冲突与恢复",
            "输入策略",
            "冷却",
            "冷却时间",
            "失败阈值",
            "捕获",
            "捕获请求",
            "捕获生效",
            "焦点",
            "紧急",
            "本机输入与边界",
            "边界",
            "请求",
            "生效",
            "会话",
            "指针",
            "服务",
            "布局",
            "诊断",
            "配置",
        ];
        for (table_name, table) in &en {
            let values = table.as_table().expect("locale table");
            for (key, value) in values {
                let visible = strip_placeholders(value.as_str().expect("locale string"));
                let service_ui = table_name == "status"
                    && matches!(
                        key.as_str(),
                        "start_service" | "daemon_offline_detail_windows_service"
                    );
                for word in forbidden_en {
                    if service_ui && word == "service" {
                        continue;
                    }
                    assert!(
                        !visible.contains(word),
                        "English {table_name}.{key} contains `{word}`: {visible}"
                    );
                }
            }
        }
        for (table_name, table) in &zh {
            let values = table.as_table().expect("locale table");
            for (key, value) in values {
                let visible = strip_placeholders(value.as_str().expect("locale string"));
                let service_ui = table_name == "status"
                    && matches!(
                        key.as_str(),
                        "start_service" | "daemon_offline_detail_windows_service"
                    );
                for word in forbidden_zh {
                    if service_ui && word == "服务" {
                        continue;
                    }
                    assert!(
                        !visible.contains(word),
                        "Chinese {table_name}.{key} contains `{word}`: {visible}"
                    );
                }
            }
        }
    }

    #[test]
    fn english_pairing_instruction_matches_chinese_direction() {
        let en =
            crate::i18n::text(crate::i18n::Lang::En, Key::PairingShowCode).to_ascii_lowercase();
        let zh = crate::i18n::text(crate::i18n::Lang::Zh, Key::PairingShowCode);
        assert!(en.contains("enter this code on the other device"));
        assert!(!en.contains("show this code on the other"));
        assert_eq!(zh, "在另一台设备上输入此配对码");
    }

    #[test]
    fn wayland_quit_detail_does_not_promise_tray_hide() {
        let en = crate::i18n::text(
            crate::i18n::Lang::En,
            crate::i18n::Key::DialogQuitDetailWayland,
        );
        let zh = crate::i18n::text(
            crate::i18n::Lang::Zh,
            crate::i18n::Key::DialogQuitDetailWayland,
        );
        assert!(!en.contains("Stay in tray"));
        assert!(en.contains("Cancel keeps Limina running"));
        assert!(!zh.contains("留在托盘或取消"));
        assert!(zh.contains("取消则保持 Limina 运行"));
    }

    #[test]
    fn narrow_scaled_status_and_settings_render() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        ctx.set_pixels_per_point(1.5);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.enabled = true;
        model.server.status.connected = true;
        model.server.status.presence = "active".to_owned();
        model.server.status.capture = "on".to_owned();
        model.server.status.capture_effective = true;
        model.server.status.session = "allowed".to_owned();
        model.server.status.remote_lock_allowed = true;
        model.server.status.inbounds = vec![LeaseView {
            target: "02020202020202020202020202020202".to_owned(),
            source: "01010101010101010101010101010101".to_owned(),
            epoch: 3,
            remaining_ms: 4_000,
            policy: "local_priority".to_owned(),
            state: "provisional".to_owned(),
        }];
        let output = run_view(&ctx, |ui| {
            AgentApp::status_view(ui, &mut model, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow status");
        model.draft.receiver.blocked_shortcuts =
            vec![crate::model::ShortcutRow::from_chord("Ctrl+Alt+a+b+c")];
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: String::new(),
            captured: Vec::new(),
        });
        let mut settings = Settings::default();
        let mut shortcuts_open = false;
        let mut shortcut_snapshot = None;
        let output = run_view(&ctx, |ui| {
            AgentApp::settings_view(
                ui,
                &mut model,
                &mut settings,
                &actions,
                &ctx,
                false,
                &mut shortcuts_open,
                &mut shortcut_snapshot,
            );
        });
        assert_text_fits_horizontally(&output, "narrow settings");
        model.shortcut_capture = Some(crate::model::ShortcutCapture {
            row: 0,
            slot: 0,
            filter: "not-a-key".to_owned(),
            captured: Vec::new(),
        });
        let output = run_view(&ctx, |ui| {
            AgentApp::settings_view(
                ui,
                &mut model,
                &mut settings,
                &actions,
                &ctx,
                false,
                &mut shortcuts_open,
                &mut shortcut_snapshot,
            );
        });
        assert_text_fits_horizontally(&output, "narrow settings capture");
    }

    #[test]
    fn toast_queue_keeps_errors_and_expires_success() {
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        {
            let mut model = model.lock().expect("model");
            model.notice = Some("Saved".to_owned());
            model.error = Some("Could not save".to_owned());
        }
        fn run(ctx: &egui::Context, when: f64, model: &Arc<Mutex<Model>>, app: &mut AgentApp) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(540.0, 560.0),
                )),
                time: Some(when),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                let mut model = model.lock().expect("model");
                app.sync_toasts(ctx, &mut model);
            });
        }
        run(&ctx, 10.0, &model, &mut app);
        assert_eq!(app.toasts.len(), 2);
        assert!(
            app.toasts
                .iter()
                .any(|toast| toast.kind == ToastKind::Error && toast.expires_at.is_none())
        );
        assert!(
            app.toasts
                .iter()
                .any(|toast| toast.kind == ToastKind::Success && toast.expires_at == Some(13.5))
        );
        run(&ctx, 13.6, &model, &mut app);
        assert_eq!(app.toasts.len(), 1);
        assert_eq!(app.toasts[0].kind, ToastKind::Error);
        {
            let mut model = model.lock().expect("model");
            model.error = None;
            model.notice = None;
        }
        run(&ctx, 14.0, &model, &mut app);
        assert_eq!(app.toasts.len(), 1, "errors stay until dismissed manually");
    }

    #[test]
    fn chinese_single_device_sentence_uses_correct_grammar() {
        let zh_text = include_str!("../../locales/zh-CN.toml");
        let root: toml::Value = toml::from_str(zh_text).expect("parse Chinese locale");
        assert_eq!(
            root["status"]["sentence_single"].as_str(),
            Some("「{network}」中目前只有本机。")
        );
    }

    #[test]
    fn chinese_away_terminology_is_unified() {
        let zh_text = include_str!("../../locales/zh-CN.toml");
        let root: toml::Value = toml::from_str(zh_text).expect("parse Chinese locale");
        assert_eq!(root["status"]["away"].as_str(), Some("暂时离开网络"));
        assert_eq!(root["status"]["resume_network"].as_str(), Some("回到网络"));
        assert_eq!(
            root["status"]["participating_away"].as_str(),
            Some("暂时离开网络")
        );
        assert_eq!(root["tray"]["pause_network"].as_str(), Some("暂时离开网络"));
        assert_eq!(root["tray"]["resume_network"].as_str(), Some("回到网络"));
        assert_eq!(root["networks"]["away"].as_str(), Some("暂时离开网络"));
        assert_eq!(
            root["notice"]["network_paused"].as_str(),
            Some("已暂时离开网络")
        );
        assert!(
            !zh_text.contains("暂停网络")
                && !zh_text.contains("暂离网络")
                && !zh_text.contains("恢复网络"),
            "Away wording drifted in zh-CN.toml"
        );
    }

    #[test]
    fn title_bar_fits_narrow_widths_without_collisions() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut model = Model {
            tray_available: true,
            ..Default::default()
        };
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.capture = "on".to_owned();
        model.server.status.capture_effective = true;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(260.0, 80.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_width(260.0);
                    AgentApp::title_bar(
                        ui,
                        ctx,
                        &model,
                        &actions,
                        false,
                        crate::settings::CloseBehavior::default(),
                    );
                });
            },
        );
        assert_text_fits_horizontally(&output, "narrow title bar");
    }

    #[test]
    fn modal_width_clamps_to_viewport() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(320.0, 480.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            assert_eq!(theme::modal_content_width(ctx, 760.0), 248.0);
            assert_eq!(theme::modal_content_width(ctx, 220.0), 220.0);
        });
    }

    #[test]
    fn public_network_warning_renders_on_status_and_pairing() {
        fn shape_has_text(shape: &egui::Shape, needle: &str) -> bool {
            match shape {
                egui::Shape::Text(text) => text.galley.text().contains(needle),
                egui::Shape::Vec(shapes) => {
                    shapes.iter().any(|shape| shape_has_text(shape, needle))
                }
                _ => false,
            }
        }
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model {
            public_network: true,
            ..Default::default()
        };
        let warning = t(Key::StatusPublicNetworkWarning);
        let output = run_view(&ctx, |ui| {
            AgentApp::status_view(ui, &mut model, &actions);
        });
        assert!(
            output
                .shapes
                .iter()
                .any(|clipped| shape_has_text(&clipped.shape, warning)),
            "status view should show the public-network warning"
        );
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut model, &actions);
        });
        assert!(
            output
                .shapes
                .iter()
                .any(|clipped| shape_has_text(&clipped.shape, warning)),
            "pairing view should show the public-network warning"
        );
    }

    #[test]
    fn narrow_layout_pairing_and_diagnostics_text_fit() {
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let (actions, _rx) = tokio::sync::mpsc::unbounded_channel::<Action>();
        let mut model = Model::default();
        let local = limina_proto::PeerId([1; 16]);
        let topology = limina_layout::Topology::empty(local, "Studio").announcement();
        model.server.status.local_peer_id = "01".repeat(16);
        model.server.status.local_peer_id = crate::model::peer_hex(local);
        model.server.status.local_name = Some("Studio".to_owned());
        model.server.status.connected = true;
        model.server.status.active_network = Some("net-1".to_owned());
        model.server.status.networks = vec![limina_ipc::NetworkView {
            id: "net-1".to_owned(),
            name: "Home Studio".to_owned(),
            active: true,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: Some(topology.clone()),
        }];
        model.server.status.topology = Some(topology);
        let output = run_view(&ctx, |ui| {
            views::layout::layout_view(ui, &mut model, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow layout");

        let mut pairing = Model::default();
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut pairing, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow pairing idle");

        let mut pairing = Model {
            pairing: Some(limina_ipc::PairingInfo {
                code: "12345678".to_owned(),
                address: "192.0.2.200:29382".to_owned(),
                network_id: None,
                network_name: Some("Home Studio network".to_owned()),
                expires_at_unix_ms: Some(u64::MAX),
                source: Some("192.0.2.201".to_owned()),
                single_use: true,
            }),
            ..Default::default()
        };
        let output = run_view(&ctx, |ui| {
            AgentApp::pairing_view(ui, &mut pairing, &actions);
        });
        assert_text_fits_horizontally(&output, "narrow pairing active");

        let mut diagnostics = Model {
            diagnostics_open: true,
            ..Default::default()
        };
        let mut diagnostics_error = None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 720.0),
            )),
            ..Default::default()
        };
        let log_path = std::path::Path::new("limina-test.log");
        let mut render_diagnostics = || {
            ctx.run(input.clone(), |ctx| {
                modals::diagnostics_dialog(
                    log_path,
                    &mut diagnostics_error,
                    ctx,
                    &mut diagnostics,
                    &actions,
                );
            })
        };
        let _ = render_diagnostics();
        let output = render_diagnostics();
        assert_text_fits_horizontally(&output, "narrow diagnostics");
    }

    #[test]
    fn suppress_notice_creates_one_semi_transparent_hint_toast() {
        let model = Arc::new(Mutex::new(Model::default()));
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        {
            let mut model = model.lock().expect("model");
            model.server.status.edge_suppressed = true;
            model.server.status.edge_suppress_notice = Some(limina_ipc::EdgeSuppressNotice {
                sequence: 7,
                enabled: true,
                remaining_ms: 1500,
                remote: true,
            });
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(540.0, 560.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            let mut model = model.lock().expect("model");
            app.sync_toasts(ctx, &mut model);
        });
        assert_eq!(app.toasts.len(), 1);
        assert_eq!(app.toasts[0].kind, ToastKind::Hint);
        assert!(app.toasts[0].text.contains("temporarily paused"));
        // Re-observing the same sequence does not stack duplicate hints.
        let _ = ctx.run(
            egui::RawInput {
                time: Some(1.1),
                ..Default::default()
            },
            |ctx| {
                let mut model = model.lock().expect("model");
                app.sync_toasts(ctx, &mut model);
            },
        );
        assert_eq!(app.toasts.len(), 1);
    }

    #[test]
    fn pending_direct_offer_banner_accept_and_decline_send_actions() {
        fn collect_text_centers(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    crate::ui::icons::strip_label(text.galley.text()).to_owned(),
                    text.pos + text.galley.size() / 2.0,
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text_centers(shape, out);
                    }
                }
                _ => {}
            }
        }
        let offer_id = [0x55u8; 16];
        let model = Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Status,
            ..Default::default()
        }));
        {
            let mut guard = model.lock().expect("model");
            guard.server.status.local_peer_id = "11".repeat(16);
            guard.server.status.pending_direct_offers = vec![limina_ipc::PendingDirectOffer {
                offer_id,
                peer_id: limina_proto::PeerId([0x22; 16]),
                peer_name: "Desk".to_owned(),
                entries: 1,
                total_bytes: 1024,
                skipped_symlinks: 0,
                names: vec!["report.pdf".to_owned()],
            }];
        }
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 900.0));
        let mut centers = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(1.0),
                    ..Default::default()
                },
                |ctx| app.update_with_focus(ctx, &mut settings, 0, true, false),
            );
            centers.clear();
            for clipped in &output.shapes {
                collect_text_centers(&clipped.shape, &mut centers);
            }
        }
        while receiver.try_recv().is_ok() {}
        let accept_text = [
            crate::i18n::text(crate::i18n::Lang::En, Key::CardAccept).to_owned(),
            crate::i18n::text(crate::i18n::Lang::Zh, Key::CardAccept).to_owned(),
        ];
        let decline_text = [
            crate::i18n::text(crate::i18n::Lang::En, Key::CardDecline).to_owned(),
            crate::i18n::text(crate::i18n::Lang::Zh, Key::CardDecline).to_owned(),
        ];
        let accept_pos = centers
            .iter()
            .find(|(text, _)| accept_text.contains(text))
            .map(|(_, pos)| *pos)
            .expect("accept button");
        let decline_pos = centers
            .iter()
            .find(|(text, _)| decline_text.contains(text))
            .map(|(_, pos)| *pos)
            .expect("decline button");
        let click =
            |ctx: &egui::Context, app: &mut AgentApp, settings: &mut Settings, pos: egui::Pos2| {
                let modifiers = egui::Modifiers::default();
                for events in [
                    vec![egui::Event::PointerMoved(pos)],
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers,
                    }],
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers,
                    }],
                ] {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            time: Some(2.0),
                            events,
                            ..Default::default()
                        },
                        |ctx| app.update_with_focus(ctx, settings, 0, true, false),
                    );
                }
            };
        click(&ctx, &mut app, &mut settings, accept_pos);
        let mut accepted = None;
        while let Ok(action) = receiver.try_recv() {
            if let Action::RespondDirectFileOffer {
                offer_id: id,
                accepted: value,
            } = action
            {
                accepted = Some((id, value));
            }
        }
        assert_eq!(accepted, Some((offer_id, true)));
        click(&ctx, &mut app, &mut settings, decline_pos);
        let mut declined = None;
        while let Ok(action) = receiver.try_recv() {
            if let Action::RespondDirectFileOffer {
                offer_id: id,
                accepted: value,
            } = action
            {
                declined = Some((id, value));
            }
        }
        assert_eq!(declined, Some((offer_id, false)));
    }
    fn ui_collect_text_centers(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => out.push((
                icons::strip_label(text.galley.text()).to_owned(),
                text.pos + text.galley.size() / 2.0,
            )),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    ui_collect_text_centers(shape, out);
                }
            }
            _ => {}
        }
    }

    fn ui_frame(
        ctx: &egui::Context,
        app: &mut AgentApp,
        settings: &mut Settings,
        screen: egui::Rect,
        events: Vec<egui::Event>,
        time: &mut f64,
    ) -> egui::FullOutput {
        *time += 0.05;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(*time),
                events,
                ..Default::default()
            },
            |ctx| app.update_with_focus(ctx, settings, 0, true, false),
        )
    }

    fn ui_click_at(
        ctx: &egui::Context,
        app: &mut AgentApp,
        settings: &mut Settings,
        screen: egui::Rect,
        pos: egui::Pos2,
        time: &mut f64,
    ) {
        let modifiers = egui::Modifiers::default();
        let _ = ui_frame(
            ctx,
            app,
            settings,
            screen,
            vec![egui::Event::PointerMoved(pos)],
            time,
        );
        let _ = ui_frame(
            ctx,
            app,
            settings,
            screen,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            }],
            time,
        );
        let _ = ui_frame(
            ctx,
            app,
            settings,
            screen,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            }],
            time,
        );
    }

    fn ui_centers(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        let mut centers = Vec::new();
        for clipped in &output.shapes {
            ui_collect_text_centers(&clipped.shape, &mut centers);
        }
        centers
    }

    #[test]
    fn actions_page_edit_persists_across_frame_merge() {
        let model = Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Settings,
            shortcuts_window_open: true,
            shortcut_window_available: false,
            shortcuts_tab: crate::model::ShortcutSettingsTab::Actions,
            shortcut_snapshot: Some(ReceiverSettings::default()),
            ..Default::default()
        }));
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 900.0));
        let mut time = 1.0;
        let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        let output = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        let labels = [
            crate::i18n::text(crate::i18n::Lang::En, Key::SettingsShortcutsAddAction).to_owned(),
            crate::i18n::text(crate::i18n::Lang::Zh, Key::SettingsShortcutsAddAction).to_owned(),
        ];
        let add_pos = ui_centers(&output)
            .into_iter()
            .find(|(text, _)| labels.iter().any(|label| text.trim() == label))
            .map(|(_, pos)| pos)
            .expect("add action button");
        ui_click_at(&ctx, &mut app, &mut settings, screen, add_pos, &mut time);
        assert_eq!(
            model
                .lock()
                .expect("model")
                .draft
                .receiver
                .action_hotkeys
                .len(),
            1,
            "adding an action hotkey must survive the frame merge"
        );
        for _ in 0..2 {
            let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        }
        assert_eq!(
            model
                .lock()
                .expect("model")
                .draft
                .receiver
                .action_hotkeys
                .len(),
            1,
            "action hotkey edit must not be reset by a later frame clone"
        );
    }

    fn pinned_layout_model(initial_pin: Option<&str>) -> Arc<Mutex<Model>> {
        let local = limina_proto::PeerId([1; 16]);
        let remote = limina_proto::PeerId([2; 16]);
        let mut topology = limina_layout::Topology::empty(local, "Studio");
        topology.upsert_node(remote, "Desk").expect("remote node");
        let mut announce = topology
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .expect("edge");
        announce.revision = 2;
        let status = limina_ipc::Status {
            local_peer_id: "01".repeat(16),
            local_name: Some("Studio".to_owned()),
            presence: "active".to_owned(),
            connected: true,
            active_network: Some("net-1".to_owned()),
            networks: vec![limina_ipc::NetworkView {
                id: "net-1".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: Some(announce.clone()),
            }],
            topology: Some(announce),
            peers: vec![limina_ipc::PeerView {
                peer_id: "02".repeat(16),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: initial_pin.map(str::to_owned),
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..limina_ipc::Status::default()
        };
        Arc::new(Mutex::new(Model {
            visible: true,
            view: View::Layout,
            server: crate::model::ServerState { status },
            ..Default::default()
        }))
    }

    #[test]
    fn pinned_address_draft_persists_and_set_submits_current_value() {
        let model = pinned_layout_model(None);
        let peer_id = "02".repeat(16);
        let (actions, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1800.0));
        let mut time = 1.0;
        let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        let output = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        let details_labels = [
            crate::i18n::text(crate::i18n::Lang::En, Key::LayoutConnectionDetails).to_owned(),
            crate::i18n::text(crate::i18n::Lang::Zh, Key::LayoutConnectionDetails).to_owned(),
        ];
        let details_pos = ui_centers(&output)
            .into_iter()
            .find(|(text, _)| details_labels.iter().any(|label| text.trim() == label))
            .map(|(_, pos)| pos)
            .expect("connection details header");
        ui_click_at(
            &ctx,
            &mut app,
            &mut settings,
            screen,
            details_pos,
            &mut time,
        );
        let mut input_rect = None;
        for _ in 0..4 {
            let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
            if let Some(response) =
                ctx.read_response(egui::Id::new(("peer-pinned-address", peer_id.as_str())))
            {
                input_rect = Some(response.rect);
                break;
            }
        }
        let input_rect = input_rect.expect("pinned address input");
        ui_click_at(
            &ctx,
            &mut app,
            &mut settings,
            screen,
            input_rect.center(),
            &mut time,
        );
        let value = "203.0.113.20:29381";
        let _ = ui_frame(
            &ctx,
            &mut app,
            &mut settings,
            screen,
            vec![egui::Event::Text(value.to_owned())],
            &mut time,
        );
        assert_eq!(
            model
                .lock()
                .expect("model")
                .draft
                .peer_pinned_address_drafts
                .get(&peer_id)
                .map(String::as_str),
            Some(value),
            "typed pinned address must persist across the frame merge"
        );
        let output = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        assert_eq!(
            model
                .lock()
                .expect("model")
                .draft
                .peer_pinned_address_drafts
                .get(&peer_id)
                .map(String::as_str),
            Some(value),
            "pinned address draft must not reset on the next frame"
        );
        let set_labels = [
            crate::i18n::text(crate::i18n::Lang::En, Key::LayoutPinnedAddressSet).to_owned(),
            crate::i18n::text(crate::i18n::Lang::Zh, Key::LayoutPinnedAddressSet).to_owned(),
        ];
        let set_pos = ui_centers(&output)
            .into_iter()
            .find(|(text, _)| set_labels.iter().any(|label| text.trim() == label))
            .map(|(_, pos)| pos)
            .expect("set pinned address button");
        ui_click_at(&ctx, &mut app, &mut settings, screen, set_pos, &mut time);
        let mut submitted = None;
        while let Ok(action) = receiver.try_recv() {
            if let Action::SetPeerPinnedAddress {
                peer_id: id,
                address,
            } = action
            {
                submitted = Some((id, address));
            }
        }
        assert_eq!(
            submitted,
            Some((peer_id, Some(value.to_owned()))),
            "Set must submit the typed pinned address"
        );
    }

    #[test]
    fn pinned_address_daemon_status_syncs_when_not_edited() {
        let model = pinned_layout_model(Some("203.0.113.10:29381"));
        let peer_id = "02".repeat(16);
        {
            let mut guard = model.lock().expect("model");
            guard
                .draft
                .peer_pinned_address_drafts
                .insert(peer_id.clone(), "203.0.113.10:29381".to_owned());
        }
        let before = model.lock().expect("model").clone();
        let after = before.clone();
        let mut real = before.clone();
        let old_status = real.server.status.clone();
        if let Some(peer) = real.server.status.peers.first_mut() {
            peer.pinned_address = Some("203.0.113.30:29381".to_owned());
        }
        real.draft
            .sync_peer_pinned_addresses(&old_status, &real.server.status);
        merge_ui_changes(&mut real, &before, &after);
        assert_eq!(
            real.draft
                .peer_pinned_address_drafts
                .get(&peer_id)
                .map(String::as_str),
            Some("203.0.113.30:29381"),
            "uninteracted draft must follow the daemon pinned address"
        );
        let (actions, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut app = AgentApp::new(
            Arc::clone(&model),
            actions,
            std::path::PathBuf::from("limina-test.log"),
            true,
            false,
        );
        let ctx = egui::Context::default();
        AgentApp::install_style(&ctx);
        let mut settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 1800.0));
        let mut time = 1.0;
        *model.lock().expect("model") = real;
        let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        let _ = ui_frame(&ctx, &mut app, &mut settings, screen, Vec::new(), &mut time);
        assert_eq!(
            model
                .lock()
                .expect("model")
                .draft
                .peer_pinned_address_drafts
                .get(&peer_id)
                .map(String::as_str),
            Some("203.0.113.30:29381")
        );
        // `after` intentionally stays stale above; the daemon value must win.
    }

    #[test]
    fn merge_persists_action_hotkeys_and_clipboard_mode_and_merges_pinned_map_per_peer() {
        let before = Model::default();
        let mut after = before.clone();
        after
            .draft
            .receiver
            .action_hotkeys
            .push(crate::model::ActionHotkeyRow {
                shortcut: crate::model::ShortcutRow::from_chord("Ctrl+Alt+F9"),
                action: limina_proto::HotkeyAction::ToggleCapture,
            });
        after.draft.receiver.clipboard_mode = limina_proto::ClipboardMode::Off;
        after
            .draft
            .receiver
            .peer_scroll_scales
            .insert("22222222222222222222222222222222".to_owned(), 1500);
        after
            .draft
            .receiver
            .peer_natural_scroll
            .insert("22222222222222222222222222222222".to_owned(), true);
        after.draft.peer_pinned_address_drafts.insert(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            "203.0.113.20:29381".to_owned(),
        );
        let mut real = before.clone();
        real.draft.peer_pinned_address_drafts.insert(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            "203.0.113.21:29381".to_owned(),
        );
        merge_ui_changes(&mut real, &before, &after);
        assert_eq!(real.draft.receiver.action_hotkeys.len(), 1);
        assert_eq!(
            real.draft.receiver.clipboard_mode,
            limina_proto::ClipboardMode::Off
        );
        assert_eq!(
            real.draft
                .receiver
                .peer_scroll_scales
                .get("22222222222222222222222222222222"),
            Some(&1500)
        );
        assert_eq!(
            real.draft
                .receiver
                .peer_natural_scroll
                .get("22222222222222222222222222222222"),
            Some(&true)
        );
        assert_eq!(
            real.draft
                .peer_pinned_address_drafts
                .get("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .map(String::as_str),
            Some("203.0.113.20:29381")
        );
        assert_eq!(
            real.draft
                .peer_pinned_address_drafts
                .get("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
                .map(String::as_str),
            Some("203.0.113.21:29381"),
            "worker-synced draft for another peer must be preserved"
        );

        let before = real.clone();
        let mut after = before.clone();
        after.draft.peer_pinned_address_drafts.insert(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            "203.0.113.22:29381".to_owned(),
        );
        let mut real = before.clone();
        real.draft.peer_pinned_address_drafts.insert(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            "203.0.113.23:29381".to_owned(),
        );
        merge_ui_changes(&mut real, &before, &after);
        assert_eq!(
            real.draft
                .peer_pinned_address_drafts
                .get("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .map(String::as_str),
            Some("203.0.113.23:29381"),
            "same-key worker update must win over stale UI edit"
        );
    }
}
