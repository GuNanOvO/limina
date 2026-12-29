//! Settings validation and application.

use super::*;
pub(super) use crate::settings_apply::apply_settings_patch;
#[cfg(test)]
pub(super) use crate::settings_apply::apply_settings_patch_for;

pub(super) fn configure_initial_action_hotkeys(runtime: &mut Runtime) {
    let Ok(emergency) = EmergencyConfig::from_settings(&runtime.settings) else {
        return;
    };
    let Ok(suppress_rule) = suppress::parse_shortcut_setting(&runtime.settings) else {
        return;
    };
    if let Ok(rules) = crate::action_hotkeys::ActionHotkeyRules::parse(
        &runtime.settings.action_hotkeys,
        &emergency.shortcut,
        &suppress_rule,
    ) {
        runtime.input_telemetry.action_hotkeys.configure(rules);
    }
}

impl Runtime {
    pub(super) async fn on_update_settings(
        &mut self,
        patch: SettingsPatch,
        reply: oneshot::Sender<Reply>,
    ) {
        if patch.remote_sas == Some(true) {
            if !self.input_telemetry.service_mode {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    "remote_sas requires the installed LocalSystem service".to_owned(),
                ));
                return;
            }
            if let Err(detail) = crate::platform::sas_readiness() {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("remote_sas unavailable: {detail}"),
                ));
                return;
            }
        }
        let (settings, rules) = match apply_settings_patch(self.settings.clone(), &patch) {
            Ok(value) => value,
            Err(err) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("settings rejected: {err}"),
                ));
                return;
            }
        };
        let suppress_rule = match suppress::parse_shortcut_setting(&settings) {
            Ok(rule) => rule,
            Err(err) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("settings rejected: {err}"),
                ));
                return;
            }
        };
        let mut next_scaler = self.pointer_scaler.clone();
        self.peer_pointer_scalers.clear();
        if let Some(milli) = patch.pointer_scale_milli
            && !next_scaler.set_scale(f64::from(milli) / 1000.0)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::InvalidSettings,
                "pointer_scale_milli is out of range",
            ));
            return;
        }
        let emergency = match EmergencyConfig::from_settings(&settings) {
            Ok(config) => EmergencyRouter::new(config),
            Err(err) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("emergency gesture rejected: {err}"),
                ));
                return;
            }
        };
        let action_rules = match crate::action_hotkeys::ActionHotkeyRules::parse(
            &settings.action_hotkeys,
            &emergency.config().shortcut,
            &suppress_rule,
        ) {
            Ok(rules) => rules,
            Err(err) => {
                let _ = reply.send(Reply::coded(ReplyCode::InvalidSettings, err));
                return;
            }
        };
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("settings not persisted: {err}"),
            ));
            return;
        }
        let previous_push_px = self.settings.edge_push_px;
        let previous_injection_policy = self.settings.ignore_third_party_injected_input;
        let previous_shake_to_locate = self.settings.shake_to_locate;
        let action_hotkeys_changed = self.settings.action_hotkeys != settings.action_hotkeys;
        let touchpad_patch = patch.capture_linux_touchpad;
        self.settings = settings.clone();
        self.pointer_scaler = next_scaler;
        self.input_telemetry.reset_scroll_scaler();
        if settings.shake_to_locate != previous_shake_to_locate || !settings.shake_to_locate {
            self.input_telemetry.reset_shake();
        }
        if settings.shake_to_locate != previous_shake_to_locate {
            let _ = send_helper(
                &self.helper,
                HelperCommand::SetShakeTracking(settings.shake_to_locate),
            )
            .await;
        }
        if self.settings.ignore_third_party_injected_input != previous_injection_policy {
            let _ = send_helper(
                &self.helper,
                HelperCommand::SetInjectionPolicy(self.settings.ignore_third_party_injected_input),
            )
            .await;
        }
        if action_hotkeys_changed {
            sync_action_side_buttons(&self.helper, &self.settings.action_hotkeys).await;
        }
        let touchpad_prefs = self
            .input_telemetry
            .touchpad_prefs
            .set_enabled(self.settings.capture_linux_touchpad);
        if touchpad_patch.is_some() {
            let _ = send_helper(
                &self.helper,
                HelperCommand::ConfigureTouchpad {
                    enabled: touchpad_prefs.enabled,
                    tap_to_click: touchpad_prefs.tap_to_click,
                    natural_scroll: touchpad_prefs.natural_scroll,
                },
            )
            .await;
        }
        if let Some(lease) = self.leases.outbound() {
            self.send_lease_policy(lease.target, lease.epoch).await;
        }
        if settings.edge_push_px != previous_push_px {
            if let Some(pending) = self.edge_state.pending_push.as_mut() {
                pending.push.set_threshold(settings.edge_push_px);
            }
            let ready = self
                .edge_state
                .pending_push
                .as_ref()
                .is_some_and(|pending| pending.push.crossed());
            if ready && let Some(pending) = self.edge_state.pending_push.take() {
                self.edge_state.push_tracking_armed = false;
                if let Some(helper) = self.helper.as_ref() {
                    let _ = helper.try_critical(HelperCommand::PushTrack(false));
                }
                self.on_edge_command(
                    pending.output,
                    pending.side,
                    pending.along,
                    pending.position,
                    pending.reply,
                    true,
                    true,
                    pending.helper_edge,
                )
                .await;
            }
        }
        if !settings.remote_sas {
            self.input_telemetry.sas_armed.clear();
            self.input_telemetry.lock_armed.clear();
        }
        if !settings.visual_cues
            && let Ok(mut status) = self.shared_status.lock()
        {
            status.visual_cue = None;
        }
        if let Ok(mut status) = self.shared_status.lock() {
            status.visual_cues = settings.visual_cues;
            status.shake_to_locate = settings.shake_to_locate;
        }
        self.shared_status.mark_dirty();
        self.pending_input_ack = None;
        self.edge_state.emergency = Some(emergency);
        self.edge_state.suppress.configure(suppress_rule);
        self.input_telemetry.action_hotkeys.configure(action_rules);
        self.focus_state.focus_watchdog.configure(
            settings.watchdog_enabled,
            settings.watchdog_timeout_ms,
            settings.watchdog_threshold,
        );
        self.shortcut_filter.set_rules(rules);
        if let Ok(mut status) = self.shared_status.lock() {
            status.blocked_shortcuts = settings.blocked_shortcuts.clone();
            status.corner_deadzone_px = settings.corner_deadzone_px;
            status.edge_dwell_ms = settings.edge_dwell_ms;
            status.edge_push_px = settings.edge_push_px;
            status.pointer_scale_milli = (settings.pointer_scale * 1000.0).round() as u16;
            status.peer_pointer_scales = settings.peer_pointer_scales.clone();
            status.peer_scroll_scales = settings.peer_scroll_scales.clone();
            status.peer_natural_scroll = settings.peer_natural_scroll.clone();
            status.edge_suppressed = self.edge_state.suppress.active();
            status.edge_suppress_shortcut = settings.effective_edge_suppress_shortcut();
            status.edge_suppress_notice = self.edge_state.suppress.notice(Instant::now());
            status.pause_edge_while_modifier_held = settings.pause_edge_while_modifier_held;
            status.ignore_third_party_injected_input = settings.ignore_third_party_injected_input;
            status.capture_linux_touchpad = settings.capture_linux_touchpad;
            status.emergency_shortcut = settings.emergency_shortcut.clone();
            status.emergency_single_key = settings.emergency_single_key;
            status.emergency_hold_ms = settings.emergency_hold_ms;
            status.emergency_double_tap_ms = settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = settings.emergency_allow_inactive;
            status.emergency_trigger_mode = settings.emergency_trigger_mode.as_str().to_owned();
            status.emergency_tap_count = settings.emergency_tap_count;
            status.watchdog_enabled = settings.watchdog_enabled;
            status.watchdog_timeout_ms = settings.watchdog_timeout_ms;
            status.watchdog_threshold = settings.watchdog_threshold;
            status.watchdog_last_action.clear();
            status.conflict_mode = settings.conflict_mode.as_str().to_owned();
        }
        self.conflict_cooldown_ms = settings.conflict_cooldown_ms;
        self.conflict_pointer_preempts = settings.conflict_pointer_preempts;
        self.conflict_mode = settings.conflict_mode;
        self.leases.set_conflict_mode(settings.conflict_mode);
        if settings.conflict_mode == limina_config::ConflictMode::LocalExclusive {
            let now_ms = Self::now_ms();
            let removed = self.leases.enforce_single_inbound(now_ms);
            if !removed.is_empty() {
                for lease in removed {
                    let reason = if lease.is_expired(now_ms) {
                        RejectReason::LeaseExpired
                    } else {
                        RejectReason::LeaseBusy
                    };
                    self.input_telemetry.sas_armed.remove(&lease.source);
                    self.input_telemetry.lock_armed.remove(&lease.source);
                    self.edge_state.clear_entry_edge_for(lease.source);
                    self.edge_state
                        .cancel_target_handoff_for_lease(lease.source, lease.epoch);
                    self.release_inbound_source_input(lease.source).await;
                    self.reject_input(lease.source, lease.epoch, 0, reason)
                        .await;
                }
                if self.leases.inbounds().is_empty() {
                    self.inbound_held.clear();
                    self.input_telemetry.sas_armed.clear();
                    self.input_telemetry.lock_armed.clear();
                    self.edge_state.clear_entry_edge();
                    self.shortcut_filter.reset();
                    send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                }
                self.focus_state.sync_projection(&self.leases);
                self.refresh_runtime_status();
            }
        }
        self.session_state.session.remote_lock_allowed =
            self.session_state.session.last_logind.is_some_and(|state| {
                remote_lock_input_allowed(
                    &state,
                    self.session_state.target_uid,
                    settings.remote_unlock,
                )
            });
        if let Ok(mut status) = self.shared_status.lock() {
            status.remote_unlock = settings.remote_unlock;
            status.allow_admin_windows = settings.allow_admin_windows;
            crate::clipboard_runtime::project_settings_status(&mut status, &settings);
        }
        if !self.session_state.session.remote_lock_allowed
            && self.session_state.session.logind_lockdown
        {
            // Turning the opt-in off while locked must not leave synthetic
            // keys held on the lock screen.
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.edge_state.clear_transient_input();
        }
        crate::clipboard_runtime::after_settings_change(self).await;
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok("settings updated", None));
    }
}
