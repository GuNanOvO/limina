use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, Status};

use crate::support::{fail, fetch_status, print_reply, send, short_id, yes_no};

pub(crate) fn status_command(socket: &Path, json: bool) -> ExitCode {
    let reply = match send(socket, &Command::Status) {
        Ok(reply) => reply,
        Err(err) => return fail(err),
    };
    if !reply.ok {
        return fail(reply.message);
    }
    if json {
        let Some(status) = reply.status.as_ref() else {
            return fail("daemon returned no status");
        };
        return match status_json(status) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail(format!("status JSON: {err}")),
        };
    }
    print_reply(&reply);
    ExitCode::SUCCESS
}

fn status_json(status: &Status) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(status)?;
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "capabilities".to_owned(),
            crate::commands::diag::capability_json(),
        );
    }
    serde_json::to_string_pretty(&value)
}

pub(crate) fn peers_command(socket: &Path) -> ExitCode {
    match fetch_status(socket) {
        Ok(status) => {
            for line in peer_lines(&status) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => fail(err),
    }
}

fn peer_lines(status: &Status) -> Vec<String> {
    let mut lines = Vec::with_capacity(status.peers.len() + 2);
    lines.push(format!(
        "{:<16} {:<10} {:<34} {:<24} CONNECTED",
        "NAME", "SHORT ID", "PEER ID", "ADDRESS"
    ));
    lines.push(format!(
        "{:<16} {:<10} {:<34} {:<24} yes",
        status.local_name.as_deref().unwrap_or("Unnamed device"),
        short_id(&status.local_peer_id),
        status.local_peer_id,
        "-"
    ));
    for peer in &status.peers {
        lines.push(format!(
            "{:<16} {:<10} {:<34} {:<24} {}",
            peer.name,
            short_id(&peer.peer_id),
            peer.peer_id,
            peer.address.as_deref().unwrap_or("-"),
            yes_no(peer.connected)
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::hex;
    use crate::test_support::peer;
    use limina_ipc::PeerView;

    #[test]
    fn status_json_is_the_status_object() {
        let local_id = hex(&peer(1).0);
        let status = Status {
            role: "node".to_owned(),
            local_peer_id: local_id.clone(),
            mode: "Focus: self".to_owned(),
            ..Status::default()
        };
        let text = status_json(&status).expect("status json");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json value");
        assert_eq!(
            value.get("role").and_then(|value| value.as_str()),
            Some("node")
        );
        assert_eq!(
            value.get("local_peer_id").and_then(|value| value.as_str()),
            Some(local_id.as_str())
        );
        assert!(value.get("ok").is_none());
        assert!(value.get("message").is_none());
        assert!(value.get("status").is_none());
        for field in [
            "presence",
            "capture",
            "capture_effective",
            "session",
            "lease",
            "outbound",
            "inbound",
            "inbounds",
            "reject",
            "remote_lock_allowed",
            "lock_grant",
            "unlock_grace",
            "unlock_grace_expires_in_ms",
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
                address: Some("192.0.2.20:7381".to_owned()),
                connected: true,
            }],
            ..Status::default()
        };
        let lines = peer_lines(&status);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("studio"));
        assert!(!lines[1].contains("local"));
        assert!(lines[1].contains(&local_id));
        assert!(lines[2].contains("desk"));
        assert!(lines[2].contains(&remote_id));
        assert!(lines[2].contains("192.0.2.20:7381"));
        assert!(lines[2].contains("yes"));

        let unnamed = Status {
            local_peer_id: local_id,
            ..Status::default()
        };
        assert!(peer_lines(&unnamed)[1].contains("Unnamed device"));
    }
}
