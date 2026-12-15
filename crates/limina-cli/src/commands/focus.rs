use std::path::Path;
use std::process::ExitCode;

use limina_ipc::Status;

use crate::support::{device_label, fetch_status_detailed, json_or_fail};

fn focus_lines(status: &Status) -> Vec<String> {
    let focus = if status.peer.is_some() {
        "remote"
    } else {
        "self"
    };
    let peer = status
        .peer
        .as_deref()
        .map(|peer| device_label(status, peer))
        .unwrap_or_else(|| "none".to_owned());
    vec![
        format!("focus: {focus}"),
        format!("peer: {peer}"),
        format!("mode: {}", status.mode),
        format!("epoch: {}", status.epoch),
        format!("presence: {}", status.presence),
        format!("session: {}", status.session),
    ]
}

pub(crate) fn focus_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    let focus = status.peer.as_deref().map_or("self", |_| "remote");
    if json {
        return json_or_fail(&serde_json::json!({
            "focus": focus,
            "peer": status.peer,
            "mode": status.mode,
            "epoch": status.epoch,
            "presence": status.presence,
            "session": status.session,
        }));
    }
    for line in focus_lines(&status) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_lines_use_consistent_spacing() {
        let status = Status {
            mode: "Focus: self".to_owned(),
            presence: "active".to_owned(),
            session: "allowed".to_owned(),
            ..Status::default()
        };
        let lines = focus_lines(&status);
        assert!(lines.iter().any(|line| line == "focus: self"));
        assert!(lines.iter().any(|line| line == "peer: none"));
        assert!(lines.iter().any(|line| line == "presence: active"));
        assert!(lines.iter().any(|line| line == "session: allowed"));
        assert!(lines.iter().all(|line| !line.contains(":  ")));
    }
}
