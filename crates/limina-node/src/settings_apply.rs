//! Pure settings-patch validation and application outside the runtime tree.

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

use limina_config::LocalSettings;
use limina_input::shortcuts::{Shortcut, is_safe_single_key, parse_shortcut, shortcuts_conflict};
use limina_ipc::SettingsPatch;

pub(crate) fn apply_settings_patch(
    settings: LocalSettings,
    patch: &SettingsPatch,
) -> Result<(LocalSettings, Vec<Shortcut>), String> {
    apply_settings_patch_for(settings, patch, cfg!(windows))
}

/// Platform-parameterized settings validation so the Windows privileged
/// invariant can be unit-tested on every host.
pub(crate) fn apply_settings_patch_for(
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
    if let Some(push) = patch.edge_push_px {
        if !limina_config::EDGE_PUSH_LEVELS.contains(&push) {
            return Err(
                "edge push must be one of 0 (off), 60 (medium), or 120 (strong)".to_owned(),
            );
        }
        settings.edge_push_px = push;
    }
    if let Some(enabled) = patch.pause_edge_while_modifier_held {
        settings.pause_edge_while_modifier_held = enabled;
    }
    if let Some(enabled) = patch.prevent_sleep_while_active {
        settings.prevent_sleep_while_active = enabled;
    }
    if let Some(enabled) = patch.ignore_third_party_injected_input {
        settings.ignore_third_party_injected_input = enabled;
    }
    if let Some(enabled) = patch.capture_linux_touchpad {
        settings.capture_linux_touchpad = enabled;
    }
    if let Some(milli) = patch.pointer_scale_milli {
        if !(200..=5000).contains(&milli) {
            return Err("pointer scale must be between 0.2 and 5.0".to_owned());
        }
        settings.pointer_scale = f64::from(milli) / 1000.0;
    }
    settings.peer_pointer_scales = settings
        .peer_pointer_scales
        .iter()
        .map(|(peer, milli)| (peer.to_ascii_lowercase(), *milli))
        .collect();
    if let Some(scales) = patch.peer_pointer_scales.clone() {
        settings.peer_pointer_scales.clear();
        for (peer, milli) in scales {
            if peer.len() != 32 || !peer.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("peer pointer scale keys must be peer ids".to_owned());
            }
            if !(200..=5000).contains(&milli) {
                return Err("peer pointer scale must be between 0.2 and 5.0".to_owned());
            }
            settings
                .peer_pointer_scales
                .insert(peer.to_ascii_lowercase(), milli);
        }
    }
    crate::runtime_support::apply_peer_scroll_patch(&mut settings, patch)?;
    crate::clipboard_runtime::apply_settings_patch(&mut settings, patch)?;
    if let Some(shortcut) = patch.edge_suppress_shortcut.as_ref() {
        settings.edge_suppress_shortcut = shortcut.trim().to_owned();
    }
    if let Some(bindings) = patch.action_hotkeys.as_ref() {
        settings.action_hotkeys = bindings
            .iter()
            .map(|binding| limina_proto::ActionHotkeyBinding {
                shortcut: binding.shortcut.trim().to_owned(),
                action: match &binding.action {
                    limina_proto::HotkeyAction::JumpPeer { peer_id } => {
                        limina_proto::HotkeyAction::JumpPeer {
                            peer_id: peer_id.trim().to_ascii_lowercase(),
                        }
                    }
                    limina_proto::HotkeyAction::NextPeer
                    | limina_proto::HotkeyAction::ReturnHome
                    | limina_proto::HotkeyAction::ToggleEdgeSuppress
                    | limina_proto::HotkeyAction::ToggleCapture
                    | limina_proto::HotkeyAction::ToggleGameMode => binding.action.clone(),
                },
            })
            .collect();
    }
    if let Some(allow_admin_windows) = patch.allow_admin_windows {
        settings.allow_admin_windows = allow_admin_windows;
        if windows && !allow_admin_windows {
            // Re-enabling the privileged helper later must not silently
            // re-arm the lock/UAC secure-desktop opt-in.
            settings.remote_unlock = false;
            settings.remote_sas = false;
        }
    }
    if let Some(visual_cues) = patch.visual_cues {
        settings.visual_cues = visual_cues;
    }
    if let Some(shake_to_locate) = patch.shake_to_locate {
        settings.shake_to_locate = shake_to_locate;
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
    }
    if windows && !settings.allow_admin_windows {
        settings.remote_unlock = false;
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
        settings.emergency_trigger_mode = limina_config::EmergencyTriggerMode::parse(mode)
            .ok_or_else(|| "emergency trigger mode must be press, hold, or multi_tap".to_owned())?;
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
            "LCtrl+LAlt+LShift+F12".to_owned()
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
    let suppress_rule = crate::runtime::suppress::parse_shortcut_setting(&settings)?;
    if shortcuts_conflict(&suppress_rule, &emergency_rule) {
        return Err(
            "edge suppress shortcut cannot match or override the emergency shortcut".to_owned(),
        );
    }
    crate::action_hotkeys::ActionHotkeyRules::parse(
        &settings.action_hotkeys,
        &emergency_rule,
        &suppress_rule,
    )?;
    let mut rules = Vec::with_capacity(settings.blocked_shortcuts.len());
    for shortcut in &settings.blocked_shortcuts {
        let rule = parse_shortcut(shortcut).map_err(|err| err.to_string())?;
        if let Some(reason) = rule.reserved_reason() {
            return Err(format!("shortcut `{shortcut}` is reserved: {reason}"));
        }
        let unsafe_single = rule.keys.len() == 1 && !is_safe_single_key(&rule);
        if unsafe_single {
            return Err(format!(
                "shortcut `{shortcut}` is a forbidden single-key shortcut; use a modifier combination or a function/system key"
            ));
        }
        if shortcuts_conflict(&rule, &emergency_rule) {
            return Err(format!(
                "shortcut `{shortcut}` cannot match or override the emergency shortcut"
            ));
        }
        if shortcuts_conflict(&rule, &suppress_rule) {
            return Err(format!(
                "shortcut `{shortcut}` cannot match or override the edge suppress shortcut"
            ));
        }
        if rules
            .iter()
            .any(|existing: &Shortcut| existing.same_chord(&rule))
        {
            return Err(format!("shortcut `{shortcut}` duplicates another shortcut"));
        }
        rules.push(rule);
    }
    Ok((settings, rules))
}
