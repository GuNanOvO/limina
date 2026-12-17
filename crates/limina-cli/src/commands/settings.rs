use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, SettingsPatch};

use crate::cli::{
    BlockCommand, ConflictCommand, EmergencyCommand, NameCommand, SuppressShortcutCommand,
    TuningCommand, WatchdogCommand,
};
use crate::support::{
    emergency_shortcut_label, fail_for, fetch_status_detailed, json_or_fail, send_reply,
};

fn parse_blocked_shortcut(input: &str) -> Result<limina_input::shortcuts::Shortcut, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("shortcut must not be empty".to_owned());
    }
    limina_input::shortcuts::parse_shortcut(trimmed).map_err(|err| err.to_string())
}

fn add_blocked_shortcut(shortcuts: &mut Vec<String>, input: &str) -> Result<(), String> {
    let parsed = parse_blocked_shortcut(input)?;
    let normalized = parsed.chord();
    let duplicate = shortcuts.iter().any(|existing| {
        existing == &normalized
            || limina_input::shortcuts::parse_shortcut(existing)
                .is_ok_and(|existing| existing.same_chord(&parsed))
    });
    if !duplicate {
        shortcuts.push(normalized);
    }
    Ok(())
}

fn remove_blocked_shortcut(shortcuts: &mut Vec<String>, input: &str) -> Result<bool, String> {
    let parsed = parse_blocked_shortcut(input)?;
    let normalized = parsed.chord();
    let before = shortcuts.len();
    shortcuts.retain(|existing| {
        if existing == &normalized {
            return false;
        }
        match limina_input::shortcuts::parse_shortcut(existing) {
            Ok(existing) => !existing.same_chord(&parsed),
            Err(_) => true,
        }
    });
    Ok(shortcuts.len() != before)
}

pub(crate) fn block_command(socket: &Path, action: BlockCommand) -> ExitCode {
    let json = match &action {
        BlockCommand::List { json }
        | BlockCommand::Add { json, .. }
        | BlockCommand::Remove { json, .. } => *json,
    };
    let mut status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    let shortcuts = &mut status.blocked_shortcuts;
    match action {
        BlockCommand::List { .. } => {
            if json {
                return json_or_fail(&serde_json::json!({
                    "blocked_shortcuts": shortcuts,
                }));
            }
            if shortcuts.is_empty() {
                println!("No blocked shortcuts.");
            } else {
                for shortcut in shortcuts {
                    println!("{shortcut}");
                }
            }
            ExitCode::SUCCESS
        }
        BlockCommand::Add { shortcut, .. } => {
            if let Err(err) = add_blocked_shortcut(shortcuts, &shortcut) {
                return fail_for(json, err);
            }
            send_settings(socket, shortcuts.clone(), json)
        }
        BlockCommand::Remove { shortcut, .. } => {
            let normalized = match parse_blocked_shortcut(&shortcut) {
                Ok(parsed) => parsed.chord(),
                Err(err) => return fail_for(json, err),
            };
            match remove_blocked_shortcut(shortcuts, &shortcut) {
                Ok(true) => send_settings(socket, shortcuts.clone(), json),
                Ok(false) => fail_for(
                    json,
                    format!("shortcut `{normalized}` is not currently blocked"),
                ),
                Err(err) => fail_for(json, err),
            }
        }
    }
}

fn send_settings(socket: &Path, shortcuts: Vec<String>, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                blocked_shortcuts: Some(shortcuts),
                ..SettingsPatch::default()
            },
        },
        json,
    )
}

pub(crate) fn update_suppress(socket: &Path, suppressed: bool, json: bool) -> ExitCode {
    send_reply(socket, &Command::SetEdgeSuppress { suppressed }, json)
}

pub(crate) fn suppress_shortcut_command(
    socket: &Path,
    action: SuppressShortcutCommand,
) -> ExitCode {
    match action {
        SuppressShortcutCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                let value = serde_json::json!({
                    "shortcut": status.edge_suppress_shortcut,
                    "suppressed": status.edge_suppressed,
                });
                if json {
                    json_or_fail(&value)
                } else {
                    println!("shortcut:   {}", status.edge_suppress_shortcut);
                    println!("suppressed: {}", status.edge_suppressed);
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        SuppressShortcutCommand::Set { shortcut, json } => {
            let parsed = match parse_blocked_shortcut(&shortcut) {
                Ok(parsed) => parsed.chord(),
                Err(err) => return fail_for(json, err),
            };
            send_reply(
                socket,
                &Command::UpdateSettings {
                    patch: SettingsPatch {
                        edge_suppress_shortcut: Some(parsed),
                        ..SettingsPatch::default()
                    },
                },
                json,
            )
        }
    }
}

fn remote_unlock_patch(
    enabled: bool,
    keep_after_unlock: Option<bool>,
    grace_ms: Option<u64>,
) -> Result<SettingsPatch, String> {
    if !enabled && keep_after_unlock == Some(true) {
        return Err("--keep-after-unlock is only valid with `remote-unlock on`".to_owned());
    }
    if !enabled && grace_ms.is_some() {
        return Err("--grace-ms is only valid with `remote-unlock on`".to_owned());
    }
    if grace_ms.is_some_and(|milliseconds| milliseconds > 300_000) {
        return Err("--grace-ms must be between 0 and 300000 milliseconds".to_owned());
    }
    // Omitted means "leave the existing value alone". Turning remote unlock
    // off always clears the follow-up option in the daemon; keep the patch
    // explicit so a later `on` cannot resurrect it.
    let keep_after_unlock = if enabled {
        keep_after_unlock
    } else {
        Some(false)
    };
    Ok(SettingsPatch {
        remote_unlock: Some(enabled),
        remote_unlock_grace_ms: grace_ms,
        remote_unlock_keep_after_unlock: keep_after_unlock,
        ..SettingsPatch::default()
    })
}

pub(crate) fn update_remote_unlock(
    socket: &Path,
    enabled: bool,
    keep_after_unlock: Option<bool>,
    grace_ms: Option<u64>,
    json: bool,
) -> ExitCode {
    let patch = match remote_unlock_patch(enabled, keep_after_unlock, grace_ms) {
        Ok(patch) => patch,
        Err(err) => return fail_for(json, err),
    };
    send_reply(socket, &Command::UpdateSettings { patch }, json)
}

pub(crate) fn update_visual_cues(socket: &Path, enabled: bool, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                visual_cues: Some(enabled),
                ..SettingsPatch::default()
            },
        },
        json,
    )
}

pub(crate) fn update_remote_sas(socket: &Path, enabled: bool, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                remote_sas: Some(enabled),
                ..SettingsPatch::default()
            },
        },
        json,
    )
}

pub(crate) fn update_admin_windows(socket: &Path, enabled: bool, json: bool) -> ExitCode {
    let patch = if enabled {
        SettingsPatch {
            allow_admin_windows: Some(true),
            ..SettingsPatch::default()
        }
    } else {
        SettingsPatch {
            allow_admin_windows: Some(false),
            remote_unlock: Some(false),
            remote_unlock_keep_after_unlock: Some(false),
            ..SettingsPatch::default()
        }
    };
    send_reply(socket, &Command::UpdateSettings { patch }, json)
}

pub(crate) fn name_command(socket: &Path, action: NameCommand) -> ExitCode {
    match action {
        NameCommand::Show { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                let name = status
                    .local_name
                    .unwrap_or_else(|| "Unnamed device".to_owned());
                if json {
                    json_or_fail(&serde_json::json!({ "name": name }))
                } else {
                    println!("{name}");
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        NameCommand::Set { name, json } => {
            let command = Command::SetDeviceName { name };
            send_reply(socket, &command, json)
        }
    }
}

fn shown_or_none(value: &str) -> &str {
    let value = value.trim();
    if value.is_empty() { "none" } else { value }
}

fn conflict_lines(status: &limina_ipc::Status) -> Vec<String> {
    vec![
        format!(
            "mode:              {}",
            shown_or_none(&status.conflict_mode)
        ),
        format!("cooldown_ms:       {} ms", status.conflict_cooldown_ms),
        format!("pointer_preempts:  {}", status.conflict_pointer_preempts),
    ]
}

fn conflict_json(status: &limina_ipc::Status) -> serde_json::Value {
    serde_json::json!({
        "mode": shown_or_none(&status.conflict_mode),
        "cooldown_ms": status.conflict_cooldown_ms,
        "pointer_preempts": status.conflict_pointer_preempts,
    })
}

pub(crate) fn conflict_command(socket: &Path, action: ConflictCommand) -> ExitCode {
    match action {
        ConflictCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                let value = conflict_json(&status);
                if json {
                    json_or_fail(&value)
                } else {
                    for line in conflict_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        ConflictCommand::Set {
            mode,
            cooldown_ms,
            pointer_preempts,
            json,
        } => {
            if mode.is_none() && cooldown_ms.is_none() && pointer_preempts.is_none() {
                return fail_for(
                    json,
                    "conflict set requires --mode, --cooldown-ms, or --pointer-preempts",
                );
            }
            let command = Command::UpdateSettings {
                patch: SettingsPatch {
                    conflict_cooldown_ms: cooldown_ms,
                    conflict_pointer_preempts: pointer_preempts,
                    conflict_mode: mode,
                    ..SettingsPatch::default()
                },
            };
            send_reply(socket, &command, json)
        }
    }
}

fn emergency_lines(status: &limina_ipc::Status) -> Vec<String> {
    vec![
        format!("shortcut:      {}", emergency_shortcut_label(status)),
        format!("single_key:    {}", status.emergency_single_key),
        format!("hold_ms:       {} ms", status.emergency_hold_ms),
        format!("double_tap_ms: {} ms", status.emergency_double_tap_ms),
        format!(
            "trigger_mode:  {}",
            shown_or_none(&status.emergency_trigger_mode)
        ),
        format!("tap_count:     {}", status.emergency_tap_count),
        format!("allow_inactive: {}", status.emergency_allow_inactive),
        "behavior:      active".to_owned(),
    ]
}

pub(crate) fn emergency_command(socket: &Path, action: EmergencyCommand) -> ExitCode {
    match action {
        EmergencyCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                let trigger_mode = shown_or_none(&status.emergency_trigger_mode);
                let value = serde_json::json!({
                    "shortcut": status.emergency_shortcut,
                    "effective_shortcut": emergency_shortcut_label(&status),
                    "single_key": status.emergency_single_key,
                    "hold_ms": status.emergency_hold_ms,
                    "double_tap_ms": status.emergency_double_tap_ms,
                    "trigger_mode": trigger_mode,
                    "tap_count": status.emergency_tap_count,
                    "allow_inactive": status.emergency_allow_inactive,
                    "behavior": "active",
                });
                if json {
                    json_or_fail(&value)
                } else {
                    for line in emergency_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        EmergencyCommand::Set {
            shortcut,
            single_key,
            hold_ms,
            double_tap_ms,
            trigger_mode,
            tap_count,
            allow_inactive,
            json,
        } => {
            if shortcut.is_none()
                && single_key.is_none()
                && hold_ms.is_none()
                && double_tap_ms.is_none()
                && trigger_mode.is_none()
                && tap_count.is_none()
                && allow_inactive.is_none()
            {
                return fail_for(json, "emergency set requires at least one field");
            }
            send_reply(
                socket,
                &Command::UpdateSettings {
                    patch: SettingsPatch {
                        emergency_shortcut: shortcut,
                        emergency_single_key: single_key,
                        emergency_hold_ms: hold_ms,
                        emergency_double_tap_ms: double_tap_ms,
                        emergency_trigger_mode: trigger_mode,
                        emergency_tap_count: tap_count,
                        emergency_allow_inactive: allow_inactive,
                        ..SettingsPatch::default()
                    },
                },
                json,
            )
        }
    }
}

fn tuning_json(status: &limina_ipc::Status) -> serde_json::Value {
    serde_json::json!({
        "corner_deadzone_px": status.corner_deadzone_px,
        "edge_dwell_ms": status.edge_dwell_ms,
        "pointer_scale": f64::from(status.pointer_scale_milli) / 1000.0,
    })
}

fn tuning_lines(status: &limina_ipc::Status) -> Vec<String> {
    vec![
        format!("corner_deadzone_px: {}", status.corner_deadzone_px),
        format!("edge_dwell_ms:     {}", status.edge_dwell_ms),
        format!(
            "pointer_scale:     {:.3}",
            f64::from(status.pointer_scale_milli) / 1000.0
        ),
    ]
}

fn tuning_patch(
    corner_deadzone_px: Option<u16>,
    edge_dwell_ms: Option<u64>,
    pointer_scale: Option<f64>,
) -> Result<SettingsPatch, String> {
    if corner_deadzone_px.is_none() && edge_dwell_ms.is_none() && pointer_scale.is_none() {
        return Err(
            "tuning set requires --corner-deadzone-px, --edge-dwell-ms, or --pointer-scale"
                .to_owned(),
        );
    }
    if corner_deadzone_px.is_some_and(|value| value > 512) {
        return Err("--corner-deadzone-px must be between 0 and 512".to_owned());
    }
    if edge_dwell_ms.is_some_and(|value| value > 5000) {
        return Err("--edge-dwell-ms must be between 0 and 5000".to_owned());
    }
    let pointer_scale_milli = match pointer_scale {
        Some(scale) => {
            if !scale.is_finite() || !(0.1..=4.0).contains(&scale) {
                return Err("--pointer-scale must be between 0.1 and 4.0".to_owned());
            }
            Some((scale * 1000.0).round() as u16)
        }
        None => None,
    };
    Ok(SettingsPatch {
        corner_deadzone_px,
        edge_dwell_ms,
        pointer_scale_milli,
        ..SettingsPatch::default()
    })
}

pub(crate) fn tuning_command(socket: &Path, action: TuningCommand) -> ExitCode {
    match action {
        TuningCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                if json {
                    json_or_fail(&tuning_json(&status))
                } else {
                    for line in tuning_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        TuningCommand::Set {
            corner_deadzone_px,
            edge_dwell_ms,
            pointer_scale,
            json,
        } => {
            let patch = match tuning_patch(corner_deadzone_px, edge_dwell_ms, pointer_scale) {
                Ok(patch) => patch,
                Err(err) => return fail_for(json, err),
            };
            send_reply(socket, &Command::UpdateSettings { patch }, json)
        }
    }
}

fn watchdog_behavior(status: &limina_ipc::Status) -> &'static str {
    if status.watchdog_enabled {
        "active"
    } else {
        "disabled"
    }
}

fn watchdog_json(status: &limina_ipc::Status) -> serde_json::Value {
    serde_json::json!({
        "enabled": status.watchdog_enabled,
        "timeout_ms": status.watchdog_timeout_ms,
        "threshold": status.watchdog_threshold,
        "last_action": shown_or_none(&status.watchdog_last_action),
        "behavior": watchdog_behavior(status),
    })
}

fn watchdog_lines(status: &limina_ipc::Status) -> Vec<String> {
    vec![
        format!("enabled:    {}", status.watchdog_enabled),
        format!("timeout_ms: {} ms", status.watchdog_timeout_ms),
        format!("threshold:  {}", status.watchdog_threshold),
        format!(
            "last_action: {}",
            shown_or_none(&status.watchdog_last_action)
        ),
        format!("behavior:   {}", watchdog_behavior(status)),
    ]
}

pub(crate) fn watchdog_command(socket: &Path, action: WatchdogCommand) -> ExitCode {
    match action {
        WatchdogCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                if json {
                    json_or_fail(&watchdog_json(&status))
                } else {
                    for line in watchdog_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
            }
            Err(err) => err.exit(json),
        },
        WatchdogCommand::Set {
            enabled,
            timeout_ms,
            threshold,
            json,
        } => {
            if enabled.is_none() && timeout_ms.is_none() && threshold.is_none() {
                return fail_for(json, "watchdog set requires at least one field");
            }
            send_reply(
                socket,
                &Command::UpdateSettings {
                    patch: SettingsPatch {
                        watchdog_enabled: enabled,
                        watchdog_timeout_ms: timeout_ms,
                        watchdog_threshold: threshold,
                        ..SettingsPatch::default()
                    },
                },
                json,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_get_reports_mode_and_existing_fields() {
        let status = limina_ipc::Status {
            conflict_mode: "blend".to_owned(),
            conflict_cooldown_ms: 1500,
            conflict_pointer_preempts: true,
            ..limina_ipc::Status::default()
        };
        let value = conflict_json(&status);
        assert_eq!(value["mode"], "blend");
        assert_eq!(value["cooldown_ms"], 1500);
        assert_eq!(value["pointer_preempts"], true);
        let empty = limina_ipc::Status::default();
        assert_eq!(conflict_json(&empty)["mode"], "none");
        let lines = conflict_lines(&empty).join("\n");
        assert!(lines.contains("mode:              none"));
        assert!(lines.contains("cooldown_ms:       0 ms"));
    }

    #[test]
    fn watchdog_get_reports_truthful_behavior() {
        let mut status = limina_ipc::Status {
            watchdog_enabled: false,
            watchdog_timeout_ms: 2000,
            watchdog_threshold: 6,
            watchdog_last_action: "focus ping-pong".to_owned(),
            ..limina_ipc::Status::default()
        };
        assert_eq!(watchdog_json(&status)["behavior"], "disabled");
        let lines = watchdog_lines(&status).join("\n");
        assert!(lines.contains("behavior:   disabled"));
        assert!(lines.contains("timeout_ms: 2000 ms"));
        assert!(!lines.contains("behavior:   active"));

        status.watchdog_last_action.clear();
        assert_eq!(watchdog_json(&status)["last_action"], "none");
        assert!(
            watchdog_lines(&status)
                .join("\n")
                .contains("last_action: none")
        );

        status.watchdog_enabled = true;
        assert_eq!(watchdog_json(&status)["behavior"], "active");
        assert!(
            watchdog_lines(&status)
                .join("\n")
                .contains("behavior:   active")
        );
    }

    #[test]
    fn emergency_get_formats_units_and_none_placeholders() {
        let lines = emergency_lines(&limina_ipc::Status::default()).join("\n");
        assert!(lines.contains("hold_ms:       0 ms"));
        assert!(lines.contains("double_tap_ms: 0 ms"));
        assert!(lines.contains("trigger_mode:  none"));
    }

    #[test]
    fn remote_unlock_patch_round_trips_keep_after_unlock_and_rejects_off_flag() {
        let patch = remote_unlock_patch(true, Some(true), None).expect("keep enabled");
        assert_eq!(patch.remote_unlock, Some(true));
        assert_eq!(patch.remote_unlock_keep_after_unlock, Some(true));
        assert_eq!(patch.remote_unlock_grace_ms, None);
        let patch = remote_unlock_patch(true, None, None).expect("preserve keep");
        assert_eq!(patch.remote_unlock_keep_after_unlock, None);
        let patch = remote_unlock_patch(false, None, None).expect("off path");
        assert_eq!(patch.remote_unlock, Some(false));
        assert_eq!(patch.remote_unlock_keep_after_unlock, Some(false));
        assert_eq!(patch.remote_unlock_grace_ms, None);
        let error = remote_unlock_patch(false, Some(true), None).expect_err("off with keep flag");
        assert!(error.contains("--keep-after-unlock"));
        let patch =
            remote_unlock_patch(false, Some(false), None).expect("off with explicit keep false");
        assert_eq!(patch.remote_unlock_keep_after_unlock, Some(false));
    }

    #[test]
    fn remote_unlock_grace_is_optional_bounded_and_rejected_with_off() {
        let patch = remote_unlock_patch(true, Some(false), Some(0)).expect("zero grace");
        assert_eq!(patch.remote_unlock, Some(true));
        assert_eq!(patch.remote_unlock_keep_after_unlock, Some(false));
        assert_eq!(patch.remote_unlock_grace_ms, Some(0));
        let patch = remote_unlock_patch(true, Some(true), Some(300_000)).expect("maximum grace");
        assert_eq!(patch.remote_unlock, Some(true));
        assert_eq!(patch.remote_unlock_keep_after_unlock, Some(true));
        assert_eq!(patch.remote_unlock_grace_ms, Some(300_000));
        let patch = remote_unlock_patch(true, None, Some(5_000)).expect("preserve keep");
        assert_eq!(patch.remote_unlock_keep_after_unlock, None);
        assert_eq!(patch.remote_unlock_grace_ms, Some(5_000));
        let patch = remote_unlock_patch(true, Some(false), None).expect("preserve grace");
        assert_eq!(patch.remote_unlock_grace_ms, None);
        let error = remote_unlock_patch(true, Some(false), Some(300_001)).expect_err("too large");
        assert!(error.contains("--grace-ms"));
        assert!(error.contains("300000"));
        let error = remote_unlock_patch(false, None, Some(1000)).expect_err("off with grace");
        assert!(error.contains("--grace-ms"));
        assert!(error.contains("remote-unlock on"));
    }

    #[test]
    fn tuning_get_and_patch_convert_milli_and_validate_ranges() {
        let status = limina_ipc::Status {
            corner_deadzone_px: 24,
            edge_dwell_ms: 250,
            pointer_scale_milli: 1250,
            ..limina_ipc::Status::default()
        };
        let value = tuning_json(&status);
        assert_eq!(value["corner_deadzone_px"], 24);
        assert_eq!(value["edge_dwell_ms"], 250);
        assert_eq!(value["pointer_scale"], 1.25);
        let lines = tuning_lines(&status).join("\n");
        assert!(lines.contains("corner_deadzone_px: 24"));
        assert!(lines.contains("edge_dwell_ms:     250"));
        assert!(lines.contains("pointer_scale:     1.250"));

        let patch = tuning_patch(Some(0), Some(0), Some(0.1)).expect("minimum tuning");
        assert_eq!(patch.corner_deadzone_px, Some(0));
        assert_eq!(patch.edge_dwell_ms, Some(0));
        assert_eq!(patch.pointer_scale_milli, Some(100));
        let patch = tuning_patch(None, None, Some(4.0)).expect("maximum scale");
        assert_eq!(patch.pointer_scale_milli, Some(4000));
        let patch = tuning_patch(None, None, Some(1.25)).expect("fractional scale");
        assert_eq!(patch.pointer_scale_milli, Some(1250));
        assert_eq!(
            tuning_patch(None, None, None).expect_err("no fields"),
            "tuning set requires --corner-deadzone-px, --edge-dwell-ms, or --pointer-scale"
        );
        assert!(tuning_patch(Some(513), None, None).is_err());
        assert!(tuning_patch(None, Some(5001), None).is_err());
        assert!(tuning_patch(None, None, Some(0.05)).is_err());
        assert!(tuning_patch(None, None, Some(f64::NAN)).is_err());
    }

    #[test]
    fn block_shortcuts_are_parsed_normalized_and_deduplicated() {
        let mut shortcuts = vec!["Super+L".to_owned()];
        add_blocked_shortcut(&mut shortcuts, "  super+l  ").expect("valid duplicate");
        assert_eq!(shortcuts, vec!["Super+L".to_owned()]);

        add_blocked_shortcut(&mut shortcuts, "Alt+ctrl+Delete").expect("valid normalized chord");
        assert_eq!(shortcuts.len(), 2);
        assert_ne!(shortcuts[1], "Alt+ctrl+Delete");
        assert!(
            limina_input::shortcuts::parse_shortcut(&shortcuts[1])
                .expect("normalized chord parses")
                .same_chord(
                    &limina_input::shortcuts::parse_shortcut("Alt+ctrl+Delete")
                        .expect("input parses")
                )
        );
        add_blocked_shortcut(&mut shortcuts, "Delete+Ctrl+Alt").expect("equivalent chord");
        assert_eq!(shortcuts.len(), 2);

        assert!(remove_blocked_shortcut(&mut shortcuts, "Delete+Alt+Ctrl").expect("removal"));
        assert_eq!(shortcuts, vec!["Super+L".to_owned()]);
        assert!(remove_blocked_shortcut(&mut shortcuts, "super+l").expect("normalized removal"));
        assert!(shortcuts.is_empty());
        assert!(!remove_blocked_shortcut(&mut shortcuts, "Super+L").expect("missing removal"));
        assert!(add_blocked_shortcut(&mut shortcuts, "NotAKey").is_err());
        assert!(remove_blocked_shortcut(&mut shortcuts, "  ").is_err());
    }
}
