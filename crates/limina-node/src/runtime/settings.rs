//! Settings validation and application.

use super::*;

pub(super) fn apply_settings_patch(
    settings: LocalSettings,
    patch: &SettingsPatch,
) -> Result<(LocalSettings, Vec<Shortcut>), String> {
    apply_settings_patch_for(settings, patch, cfg!(windows))
}

/// Platform-parameterized settings validation so the Windows privileged
/// invariant can be unit-tested on every host.
pub(super) fn apply_settings_patch_for(
    mut settings: LocalSettings,
    patch: &SettingsPatch,
    windows: bool,
) -> Result<(LocalSettings, Vec<Shortcut>), String> {
    if let Some(shortcuts) = &patch.blocked_shortcuts {
        let mut normalized = Vec::with_capacity(shortcuts.len());
        for shortcut in shortcuts {
            let shortcut = shortcut.trim();
            if shortcut.is_empty() {
                return Err("blocked shortcut must not be empty".to_owned());
            }
            if !normalized.iter().any(|existing| existing == shortcut) {
                normalized.push(shortcut.to_owned());
            }
        }
        settings.blocked_shortcuts = normalized;
    }
    if let Some(deadzone) = patch.corner_deadzone_px {
        settings.corner_deadzone_px = deadzone;
    }
    if let Some(dwell) = patch.edge_dwell_ms {
        settings.edge_dwell_ms = dwell;
    }
    if let Some(milli) = patch.pointer_scale_milli {
        if !(200..=5000).contains(&milli) {
            return Err("pointer scale must be between 0.2 and 5.0".to_owned());
        }
        settings.pointer_scale = f64::from(milli) / 1000.0;
    }
    if let Some(shortcut) = patch.edge_suppress_shortcut.as_ref() {
        settings.edge_suppress_shortcut = shortcut.trim().to_owned();
    }
    if let Some(allow_admin_windows) = patch.allow_admin_windows {
        settings.allow_admin_windows = allow_admin_windows;
        if windows && !allow_admin_windows {
            // Re-enabling the privileged helper later must not silently
            // re-arm the lock/UAC secure-desktop opt-in.
            settings.remote_unlock = false;
            settings.remote_unlock_keep_after_unlock = false;
            settings.remote_sas = false;
        }
    }
    if let Some(visual_cues) = patch.visual_cues {
        settings.visual_cues = visual_cues;
    }
    if let Some(remote_sas) = patch.remote_sas {
        if remote_sas && windows && !settings.allow_admin_windows {
            return Err("remote_sas requires allow_admin_windows on Windows".to_owned());
        }
        settings.remote_sas = remote_sas;
    }
    if let Some(remote_unlock) = patch.remote_unlock {
        if windows && remote_unlock && !settings.allow_admin_windows {
            return Err("remote_unlock requires allow_admin_windows on Windows".to_owned());
        }
        settings.remote_unlock = remote_unlock;
        if !remote_unlock {
            settings.remote_unlock_keep_after_unlock = false;
        }
    }
    if let Some(grace_ms) = patch.remote_unlock_grace_ms {
        settings.remote_unlock_grace_ms = grace_ms;
    }
    if let Some(keep_after_unlock) = patch.remote_unlock_keep_after_unlock {
        if keep_after_unlock && windows && !settings.allow_admin_windows {
            return Err(
                "remote_unlock_keep_after_unlock requires allow_admin_windows on Windows"
                    .to_owned(),
            );
        }
        if keep_after_unlock && !settings.remote_unlock {
            return Err("remote_unlock_keep_after_unlock requires remote_unlock".to_owned());
        }
        settings.remote_unlock_keep_after_unlock = keep_after_unlock;
    }
    if windows && !settings.allow_admin_windows {
        settings.remote_unlock = false;
        settings.remote_unlock_keep_after_unlock = false;
    }
    if let Some(shortcut) = patch.emergency_shortcut.clone() {
        settings.emergency_shortcut = shortcut;
    }
    if let Some(single_key) = patch.emergency_single_key {
        settings.emergency_single_key = single_key;
    }
    if let Some(hold_ms) = patch.emergency_hold_ms {
        settings.emergency_hold_ms = hold_ms;
    }
    if let Some(double_tap_ms) = patch.emergency_double_tap_ms {
        settings.emergency_double_tap_ms = double_tap_ms;
    }
    if let Some(allow_inactive) = patch.emergency_allow_inactive {
        settings.emergency_allow_inactive = allow_inactive;
    }
    if let Some(mode) = patch.emergency_trigger_mode.as_deref() {
        settings.emergency_trigger_mode = Some(
            limina_config::EmergencyTriggerMode::parse(mode).ok_or_else(|| {
                "emergency trigger mode must be press, hold, or multi_tap".to_owned()
            })?,
        );
    }
    if let Some(tap_count) = patch.emergency_tap_count {
        settings.emergency_tap_count = tap_count;
    }
    if let Some(enabled) = patch.watchdog_enabled {
        settings.watchdog_enabled = enabled;
    }
    if let Some(timeout_ms) = patch.watchdog_timeout_ms {
        settings.watchdog_timeout_ms = timeout_ms;
    }
    if let Some(threshold) = patch.watchdog_threshold {
        settings.watchdog_threshold = threshold;
    }
    if let Some(cooldown) = patch.conflict_cooldown_ms {
        settings.conflict_cooldown_ms = cooldown;
    }
    if let Some(pointer) = patch.conflict_pointer_preempts {
        settings.conflict_pointer_preempts = pointer;
    }
    if let Some(mode) = patch.conflict_mode.as_deref() {
        settings.conflict_mode = limina_config::ConflictMode::parse(mode)
            .ok_or_else(|| "conflict mode must be exclusive or blend".to_owned())?;
    }
    settings.validate().map_err(|err| err.to_string())?;
    let emergency_text = if settings.emergency_shortcut.trim().is_empty() {
        if settings.emergency_single_key {
            "F12".to_owned()
        } else {
            "Ctrl+Alt+Shift+F12".to_owned()
        }
    } else {
        settings.emergency_shortcut.trim().to_owned()
    };
    let emergency_rule = parse_shortcut(&emergency_text)
        .map_err(|err| format!("emergency shortcut is invalid: {err}"))?;
    if emergency_rule.keys.len() == 1 && !is_safe_single_key(&emergency_rule) {
        return Err(
            "single-key emergency must be a function key or system key; use a modifier combination otherwise"
                .to_owned(),
        );
    }
    if settings.emergency_single_key && emergency_rule.keys.len() != 1 {
        return Err("single-key emergency requires one key".to_owned());
    }
    let suppress_rule = suppress::parse_shortcut_setting(&settings)?;
    if shortcuts_conflict(&suppress_rule, &emergency_rule) {
        return Err(
            "edge suppress shortcut cannot match or override the emergency shortcut".to_owned(),
        );
    }
    let strict_shortcuts = patch.blocked_shortcuts.is_some();
    let emergency_changed =
        patch.emergency_shortcut.is_some() || patch.emergency_single_key.is_some();
    let suppress_changed = patch.edge_suppress_shortcut.is_some();
    let mut rules = Vec::with_capacity(settings.blocked_shortcuts.len());
    for shortcut in &settings.blocked_shortcuts {
        let rule = match parse_shortcut(shortcut) {
            Ok(rule) => rule,
            Err(err) => {
                if strict_shortcuts {
                    return Err(err.to_string());
                }
                tracing::warn!(target: "limina_node::runtime", %err, "ignoring invalid blocked shortcut");
                continue;
            }
        };
        if let Some(reason) = rule.reserved_reason() {
            if strict_shortcuts {
                return Err(format!("shortcut `{shortcut}` is reserved: {reason}"));
            }
            tracing::warn!(target: "limina_node::runtime", %shortcut, reason, "ignoring reserved blocked shortcut");
            continue;
        }
        let unsafe_single = rule.keys.len() == 1 && !is_safe_single_key(&rule);
        if unsafe_single {
            if strict_shortcuts {
                return Err(format!(
                    "shortcut `{shortcut}` is a forbidden single-key shortcut; use a modifier combination or a function/system key"
                ));
            }
            tracing::warn!(target: "limina_node::runtime", %shortcut, "ignoring forbidden single-key blocked shortcut");
            continue;
        }
        if shortcuts_conflict(&rule, &emergency_rule) {
            if strict_shortcuts || emergency_changed {
                return Err(format!(
                    "shortcut `{shortcut}` cannot match or override the emergency shortcut"
                ));
            }
            tracing::warn!(target: "limina_node::runtime", %shortcut, "ignoring blocked shortcut that conflicts with emergency shortcut");
            continue;
        }
        if shortcuts_conflict(&rule, &suppress_rule) {
            if strict_shortcuts || emergency_changed || suppress_changed {
                return Err(format!(
                    "shortcut `{shortcut}` cannot match or override the edge suppress shortcut"
                ));
            }
            tracing::warn!(target: "limina_node::runtime", %shortcut, "ignoring blocked shortcut that conflicts with edge suppress shortcut");
            continue;
        }
        if rules
            .iter()
            .any(|existing: &Shortcut| existing.same_chord(&rule))
        {
            if strict_shortcuts {
                return Err(format!("shortcut `{shortcut}` duplicates another shortcut"));
            }
            tracing::warn!(target: "limina_node::runtime", %shortcut, "ignoring duplicate blocked shortcut");
            continue;
        }
        rules.push(rule);
    }
    Ok((settings, rules))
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
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("settings not persisted: {err}"),
            ));
            return;
        }
        self.settings = settings.clone();
        if !settings.remote_sas {
            self.input_telemetry.sas_armed.clear();
        }
        if !settings.visual_cues {
            if let Ok(mut status) = self.shared_status.lock() {
                status.visual_cue = None;
            }
        }
        if let Ok(mut status) = self.shared_status.lock() {
            status.visual_cues = settings.visual_cues;
        }
        self.shared_status.mark_dirty();
        self.pending_input_ack = None;
        self.edge_state.emergency = Some(emergency);
        self.edge_state.suppress.configure(suppress_rule);
        self.focus_state.focus_watchdog.configure(
            settings.watchdog_enabled,
            settings.watchdog_timeout_ms,
            settings.watchdog_threshold,
        );
        self.shortcut_filter.set_rules(rules);
        if let Some(milli) = patch.pointer_scale_milli {
            if !self.pointer_scaler.set_scale(f64::from(milli) / 1000.0) {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    "pointer_scale_milli is out of range",
                ));
                return;
            }
        }
        if let Ok(mut status) = self.shared_status.lock() {
            status.blocked_shortcuts = settings.blocked_shortcuts.clone();
            status.corner_deadzone_px = settings.corner_deadzone_px;
            status.edge_dwell_ms = settings.edge_dwell_ms;
            status.pointer_scale_milli = (settings.pointer_scale * 1000.0).round() as u16;
            status.edge_suppressed = self.edge_state.suppress.active();
            status.edge_suppress_shortcut = settings.effective_edge_suppress_shortcut();
            status.edge_suppress_notice = self.edge_state.suppress.notice(Instant::now());
            status.emergency_shortcut = settings.emergency_shortcut.clone();
            status.emergency_single_key = settings.emergency_single_key;
            status.emergency_hold_ms = settings.emergency_hold_ms;
            status.emergency_double_tap_ms = settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = settings.emergency_allow_inactive;
            status.emergency_trigger_mode = settings
                .effective_emergency_trigger_mode()
                .as_str()
                .to_owned();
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
                    self.edge_state.clear_entry_edge_for(lease.source);
                    self.edge_state
                        .cancel_target_handoff_for_lease(lease.source, lease.epoch);
                    self.release_inbound_source_input(lease.source).await;
                    self.reject_input(lease.source, lease.epoch as u32, 0, reason)
                        .await;
                }
                if self.leases.inbounds().is_empty() {
                    self.inbound_held.clear();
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
            status.remote_unlock_keep_after_unlock = settings.remote_unlock_keep_after_unlock;
            status.remote_unlock_grace_ms = settings.remote_unlock_grace_ms;
            status.allow_admin_windows = settings.allow_admin_windows;
        }
        if !settings.remote_unlock {
            self.session_state
                .session
                .recover_unlock_from_explicit_command();
        } else if !settings.remote_unlock_keep_after_unlock {
            self.session_state.session.clear_kept_continuity();
        }
        if !self.session_state.session.remote_lock_allowed
            && self.session_state.session.logind_lockdown
        {
            // Turning the opt-in off while locked must not leave synthetic
            // keys held on the lock screen.
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.edge_state.deferred_pointer.clear();
            self.edge_state.warp_pending = false;
        }
        let _ = reply.send(Reply::ok("settings updated", None));
    }
}
