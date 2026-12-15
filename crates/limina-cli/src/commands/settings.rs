use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, SettingsPatch};

use crate::cli::{BlockCommand, ConflictCommand, EmergencyCommand, NameCommand, WatchdogCommand};
use crate::support::{
    emergency_shortcut_label, fail_for, fetch_status_detailed, json_or_fail, send_reply,
};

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
            let shortcut = shortcut.trim();
            if shortcut.is_empty() {
                return fail_for(json, "shortcut must not be empty");
            }
            if !shortcuts.iter().any(|existing| existing == shortcut) {
                shortcuts.push(shortcut.to_owned());
            }
            send_settings(socket, shortcuts.clone(), json)
        }
        BlockCommand::Remove { shortcut, .. } => {
            let shortcut = shortcut.trim();
            shortcuts.retain(|existing| existing != shortcut);
            send_settings(socket, shortcuts.clone(), json)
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

pub(crate) fn update_focus_lock(socket: &Path, locked: bool, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                focus_lock: Some(locked),
                ..SettingsPatch::default()
            },
        },
        json,
    )
}

pub(crate) fn update_remote_unlock(socket: &Path, enabled: bool, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                remote_unlock: Some(enabled),
                ..SettingsPatch::default()
            },
        },
        json,
    )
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

fn conflict_json(status: &limina_ipc::Status) -> serde_json::Value {
    serde_json::json!({
        "mode": status.conflict_mode,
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
                    println!("mode:              {}", status.conflict_mode);
                    println!("cooldown_ms:       {}", status.conflict_cooldown_ms);
                    println!("pointer_preempts:  {}", status.conflict_pointer_preempts);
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

pub(crate) fn emergency_command(socket: &Path, action: EmergencyCommand) -> ExitCode {
    match action {
        EmergencyCommand::Get { json } => match fetch_status_detailed(socket) {
            Ok(status) => {
                let value = serde_json::json!({
                    "shortcut": status.emergency_shortcut,
                    "effective_shortcut": emergency_shortcut_label(&status),
                    "single_key": status.emergency_single_key,
                    "hold_ms": status.emergency_hold_ms,
                    "double_tap_ms": status.emergency_double_tap_ms,
                    "trigger_mode": status.emergency_trigger_mode,
                    "tap_count": status.emergency_tap_count,
                    "allow_inactive": status.emergency_allow_inactive,
                    "behavior": "active",
                });
                if json {
                    json_or_fail(&value)
                } else {
                    println!("shortcut:      {}", emergency_shortcut_label(&status));
                    println!("single_key:    {}", status.emergency_single_key);
                    println!("hold_ms:       {}", status.emergency_hold_ms);
                    println!("double_tap_ms: {}", status.emergency_double_tap_ms);
                    println!("trigger_mode:  {}", status.emergency_trigger_mode);
                    println!("tap_count:     {}", status.emergency_tap_count);
                    println!("allow_inactive: {}", status.emergency_allow_inactive);
                    println!("behavior:      active");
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
        "last_action": status.watchdog_last_action,
        "behavior": watchdog_behavior(status),
    })
}

fn watchdog_lines(status: &limina_ipc::Status) -> Vec<String> {
    vec![
        format!("enabled:    {}", status.watchdog_enabled),
        format!("timeout_ms: {}", status.watchdog_timeout_ms),
        format!("threshold:  {}", status.watchdog_threshold),
        format!("last_action: {}", status.watchdog_last_action),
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
        assert!(!lines.contains("behavior:   active"));

        status.watchdog_enabled = true;
        assert_eq!(watchdog_json(&status)["behavior"], "active");
        assert!(
            watchdog_lines(&status)
                .join("\n")
                .contains("behavior:   active")
        );
    }
}
