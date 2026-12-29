use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, Reply, Status};

use crate::support::{
    fail, fail_for, fail_reply_for, fetch_status_detailed, json_or_fail, output_summary_lines,
    send, short_id, status_detail_lines, status_summary_lines,
};

fn status_summary_reply_lines(reply: &Reply) -> Result<Vec<String>, String> {
    let status = reply
        .status
        .as_ref()
        .ok_or_else(|| "daemon returned no status".to_owned())?;
    Ok(status_summary_lines(status))
}

fn status_verbose_reply_lines(reply: &Reply) -> Vec<String> {
    let mut lines = vec![reply.message.clone()];
    if let Some(status) = reply.status.as_ref() {
        lines.extend(status_detail_lines(status));
    }
    lines
}

pub(crate) fn status_command(socket: &Path, json: bool, verbose: bool) -> ExitCode {
    let reply = match send(socket, &Command::Status) {
        Ok(reply) => reply,
        Err(err) => return fail_for(json, err),
    };
    if !reply.ok {
        return fail_reply_for(&reply, json);
    }
    if json {
        let Some(status) = reply.status.as_ref() else {
            return fail_for(json, "daemon returned no status");
        };
        return match status_json(status) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail_for(json, format!("status JSON: {err}")),
        };
    }
    if verbose {
        for line in status_verbose_reply_lines(&reply) {
            println!("{line}");
        }
        return ExitCode::SUCCESS;
    }
    match status_summary_reply_lines(&reply) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => fail(err),
    }
}

fn status_json(status: &Status) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(status)
}

pub(crate) fn peers_command(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    if json {
        return json_or_fail(&peers_json(&status));
    }
    for line in peer_lines(&status) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

fn peers_json(status: &Status) -> serde_json::Value {
    serde_json::json!({
        "local": {
            "peer_id": status.local_peer_id,
            "name": status
                .local_name
                .as_deref()
                .unwrap_or("Unnamed device"),
            "connected": true,
        },
        "peers": status.peers,
    })
}

fn fit_column(value: &str, width: usize) -> String {
    if value.chars().count() <= width {
        value.to_owned()
    } else {
        let mut out: String = value.chars().take(width.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn rtt_label(rtt_ms: u32) -> String {
    if rtt_ms == 0 {
        "<1 ms".to_owned()
    } else {
        format!("{rtt_ms} ms")
    }
}

fn peer_lines(status: &Status) -> Vec<String> {
    let mut lines = Vec::with_capacity(status.peers.len() + 2);
    lines.push(format!(
        "{:<16} {:<9} {:<8} {:<24}",
        "NAME", "STATUS", "SHORT ID", "ADDRESS"
    ));
    lines.push(format!(
        "{:<16} {:<9} {:<8} {:<24}",
        fit_column(status.local_name.as_deref().unwrap_or("Unnamed device"), 16),
        "connected",
        short_id(&status.local_peer_id),
        "-"
    ));
    for line in output_summary_lines(status, &status.local_peer_id) {
        lines.push(format!("  {line}"));
    }
    for peer in &status.peers {
        lines.push(format!(
            "{:<16} {:<9} {:<8} {:<24}",
            fit_column(&peer.name, 16),
            if peer.connected {
                "connected"
            } else {
                "offline"
            },
            short_id(&peer.peer_id),
            fit_column(peer.address.as_deref().unwrap_or("-"), 24)
        ));
        for line in output_summary_lines(status, &peer.peer_id) {
            lines.push(format!("  {line}"));
        }
        if peer.connected {
            if let Some(rtt_ms) = peer.rtt_ms {
                lines.push(format!("  latency: {}", rtt_label(rtt_ms)));
            }
            if let Some(version) = peer.app_version.as_deref()
                && limina_ipc::significant_version_difference(env!("CARGO_PKG_VERSION"), version)
            {
                lines.push(format!("  version: {version}"));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::{hex, short_id, status_summary_lines};
    use crate::test_support::peer;
    use limina_ipc::{LeaseView, NetworkView, PeerOutputs, PeerView};

    #[test]
    fn status_summary_uses_device_names_and_omits_raw_detail() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let network_id = "0123456789abcdef0123456789abcdef".to_owned();
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: Some("Studio".to_owned()),
            active_network: Some(network_id.clone()),
            networks: vec![NetworkView {
                id: network_id.clone(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            }],
            presence: "active".to_owned(),
            capture: "on".to_owned(),
            capture_effective: true,
            peer: Some(remote_id.clone()),
            outbound: Some(LeaseView {
                target: remote_id.clone(),
                source: local_id.clone(),
                epoch: 3,
                remaining_ms: 1_000,
                policy: "local_priority".to_owned(),
                state: "active".to_owned(),
            }),
            peers: vec![
                PeerView {
                    peer_id: remote_id.clone(),
                    name: "Desk".to_owned(),
                    address: Some("192.0.2.20:29381".to_owned()),
                    pinned_address: None,
                    connected: true,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
                PeerView {
                    peer_id: hex(&peer(3).0),
                    name: "Tablet".to_owned(),
                    address: None,
                    pinned_address: None,
                    connected: false,
                    app_version: None,
                    rtt_ms: None,
                    rttvar_ms: None,
                },
            ],
            ..Status::default()
        };
        let text = status_summary_lines(&status).join("\n");
        for expected in [
            "device: Studio",
            "network: Home",
            "presence: active",
            "capture: on",
            "focus: Desk",
            "target: Desk",
            "connected: 1",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        assert!(!text.contains(&local_id));
        assert!(!text.contains(&remote_id));
        assert!(!text.contains(&status.peers[1].peer_id));
        assert!(!text.contains(&network_id));
        assert!(!text.contains("role:"));
        assert!(!text.contains("capabilities:"));

        let local_focus = Status {
            peer: None,
            outbound: None,
            ..status.clone()
        };
        let text = status_summary_lines(&local_focus).join("\n");
        assert!(text.contains("focus: Studio"));
        assert!(text.contains("target: Studio"));

        let inactive_capture = Status {
            capture_effective: false,
            ..status.clone()
        };
        assert!(
            status_summary_lines(&inactive_capture)
                .join("\n")
                .contains("capture: on (not active)")
        );

        let unknown_id = hex(&peer(9).0);
        let unknown = Status {
            peer: Some(unknown_id.clone()),
            outbound: None,
            ..status
        };
        let text = status_summary_lines(&unknown).join("\n");
        assert!(text.contains(short_id(&unknown_id)));
        assert!(!text.contains(&unknown_id));
    }

    #[test]
    fn status_reply_modes_render_summary_verbose_and_json() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: Some("Studio".to_owned()),
            active_network: Some("0123456789abcdef0123456789abcdef".to_owned()),
            networks: vec![NetworkView {
                id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            }],
            presence: "active".to_owned(),
            capture: "on".to_owned(),
            capture_effective: true,
            peer: Some(remote_id.clone()),
            peers: vec![PeerView {
                peer_id: remote_id.clone(),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let reply = Reply::ok("status", Some(status.clone()));
        let summary = status_summary_reply_lines(&reply)
            .expect("summary lines")
            .join("\n");
        assert!(summary.contains("device: Studio"));
        assert!(summary.contains("network: Home"));
        assert!(summary.contains("focus: Desk"));
        assert!(!summary.contains("role:"));
        assert!(!summary.contains("capabilities:"));
        assert!(!summary.contains(&local_id));
        assert!(!summary.contains(&remote_id));

        let verbose = status_verbose_reply_lines(&reply).join("\n");
        assert!(verbose.starts_with("status\n"));
        assert!(verbose.contains("device:"));
        assert!(verbose.contains(&local_id));
        assert!(verbose.contains(&remote_id));
        assert!(!verbose.contains("role:"));
        assert!(!verbose.contains("capabilities:"));

        let json = status_json(&status).expect("status json");
        let value: serde_json::Value = serde_json::from_str(&json).expect("json value");
        assert!(value.get("role").is_none());
        assert!(value.get("capabilities").is_none());
    }

    #[test]
    fn status_detail_preserves_raw_fields_and_ids() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let third_id = hex(&peer(3).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: Some("Studio".to_owned()),
            mode: "Focus: Desk".to_owned(),
            peer: Some(remote_id.clone()),
            inbounds: vec![
                LeaseView {
                    target: local_id.clone(),
                    source: remote_id.clone(),
                    epoch: 4,
                    remaining_ms: 3000,
                    policy: "local_priority".to_owned(),
                    state: "active".to_owned(),
                },
                LeaseView {
                    target: local_id.clone(),
                    source: third_id.clone(),
                    epoch: 5,
                    remaining_ms: 2000,
                    policy: "blend".to_owned(),
                    state: "provisional".to_owned(),
                },
            ],
            watchdog_last_action: String::new(),
            ..Status::default()
        };
        let text = crate::support::status_detail_lines(&status).join("\n");
        assert!(!text.contains("role:"));
        assert!(text.contains(&local_id));
        assert!(text.contains(&remote_id));
        assert!(text.contains(&third_id));
        assert!(text.contains("inbounds:    "));
        assert!(text.contains("epoch 4"));
        assert!(text.contains("epoch 5"));
        assert!(text.contains(", provisional"));
        assert!(!text.contains("capabilities:"));
        assert!(text.contains("last action none"));
        assert!(!text.contains("last action \"\""));
    }

    #[test]
    fn status_json_is_the_status_object() {
        let local_id = hex(&peer(1).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            mode: "Focus: self".to_owned(),
            ..Status::default()
        };
        let text = status_json(&status).expect("status json");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json value");
        assert_eq!(
            value,
            serde_json::to_value(&status).expect("expected status object")
        );
        assert!(value.get("capabilities").is_none());
        assert!(value.get("role").is_none());
        assert_eq!(
            value.get("local_peer_id").and_then(|value| value.as_str()),
            Some(local_id.as_str())
        );
        assert!(value.get("ok").is_none());
        assert!(value.get("message").is_none());
        assert!(value.get("status").is_none());
        for removed in [
            "armed",
            "arm_required",
            "session_target",
            "auto_enable",
            "require_arm",
            "lease",
            "inbound",
            "lock_grant",
        ] {
            assert!(
                value.get(removed).is_none(),
                "unexpected legacy field {removed}"
            );
        }
        for field in [
            "presence",
            "capture",
            "capture_effective",
            "session",
            "outbound",
            "inbounds",
            "reject",
            "remote_lock_allowed",
            "conflict_cooldown_ms",
            "conflict_pointer_preempts",
            "conflict_mode",
            "emergency_shortcut",
            "emergency_single_key",
            "emergency_hold_ms",
            "emergency_double_tap_ms",
            "emergency_allow_inactive",
            "emergency_trigger_mode",
            "emergency_tap_count",
            "watchdog_enabled",
            "watchdog_last_action",
            "watchdog_timeout_ms",
            "watchdog_threshold",
            "local_name",
        ] {
            assert!(value.get(field).is_some(), "missing {field}");
        }
        let decoded: Status = serde_json::from_value(value).expect("status decode");
        assert_eq!(decoded, status);
    }

    #[test]
    fn peer_lines_include_local_and_remote_details() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: Some("studio".to_owned()),
            peers: vec![PeerView {
                peer_id: remote_id.clone(),
                name: "desk".to_owned(),
                address: Some("192.0.2.20:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let lines = peer_lines(&status);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.chars().count() <= 80));
        assert!(lines[1].contains("studio"));
        assert!(!lines[1].contains("local"));
        assert!(lines[1].contains(short_id(&local_id)));
        assert!(lines[2].contains("desk"));
        assert!(lines[2].contains(short_id(&remote_id)));
        assert!(!lines[2].contains(&remote_id));
        assert!(lines[2].contains("192.0.2.20:29381"));
        assert!(lines[2].contains("connected"));

        let unnamed = Status {
            local_peer_id: local_id,
            ..Status::default()
        };
        assert!(peer_lines(&unnamed)[1].contains("Unnamed device"));
    }

    #[test]
    fn peer_lines_show_latency_and_version_mismatch() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id,
            local_name: Some("Studio".to_owned()),
            peers: vec![PeerView {
                peer_id: remote_id,
                name: "Desk".to_owned(),
                address: Some("192.0.2.20:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: Some("0.5.0".to_owned()),
                rtt_ms: Some(0),
                rttvar_ms: Some(2),
            }],
            ..Status::default()
        };
        let text = peer_lines(&status).join("\n");
        assert!(text.contains("latency: <1 ms"), "{text}");
        assert!(text.contains("version: 0.5.0"), "{text}");

        let mut compatible = status;
        compatible.peers[0].app_version = Some(env!("CARGO_PKG_VERSION").to_owned());
        compatible.peers[0].rtt_ms = Some(12);
        let text = peer_lines(&compatible).join("\n");
        assert!(text.contains("latency: 12 ms"), "{text}");
        assert!(!text.contains("version:"), "{text}");
    }

    #[test]
    fn peer_lines_show_output_ids_and_resolutions() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: Some("Studio".to_owned()),
            peers: vec![PeerView {
                peer_id: remote_id.clone(),
                name: "Desk".to_owned(),
                address: Some("192.0.2.20:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            peer_outputs: vec![
                PeerOutputs {
                    peer_id: local_id.clone(),
                    revision: 1,
                    outputs: vec![limina_proto::OutputAnnounce {
                        id: 0,
                        x: 0,
                        y: 0,
                        width: 2560,
                        height: 1600,
                        scale_milli: 1500,
                        seat: "seat0".to_owned(),
                    }],
                },
                PeerOutputs {
                    peer_id: remote_id.clone(),
                    revision: 1,
                    outputs: vec![limina_proto::OutputAnnounce {
                        id: 1,
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        scale_milli: 1000,
                        seat: "seat0".to_owned(),
                    }],
                },
            ],
            ..Status::default()
        };
        let lines = peer_lines(&status);
        let text = lines.join("\n");
        assert!(text.contains("output 0: 2560x1600@150%"));
        assert!(text.contains("output 1: 1920x1080@100%"));
        assert!(lines.iter().all(|line| line.chars().count() <= 80));
        let verbose = crate::support::status_detail_lines(&status).join("\n");
        assert!(verbose.contains("Studio output 0: 2560x1600@150%"));
        assert!(verbose.contains("Desk output 1: 1920x1080@100%"));
    }

    #[test]
    fn peers_json_contains_local_device_and_peer_records() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            local_name: None,
            peers: vec![PeerView {
                peer_id: remote_id.clone(),
                name: "desk".to_owned(),
                address: Some("192.0.2.20:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let value = peers_json(&status);
        assert_eq!(value["local"]["peer_id"], local_id);
        assert_eq!(value["local"]["name"], "Unnamed device");
        assert_eq!(value["local"]["connected"], true);
        assert_eq!(value["peers"][0]["peer_id"], remote_id);
        assert_eq!(value["peers"][0]["name"], "desk");
        assert_eq!(value["peers"][0]["connected"], true);
    }
}
