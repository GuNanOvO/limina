use std::path::Path;
use std::process::ExitCode;

use limina_ipc::Status;

use crate::support::{device_label, fetch_status_detailed, json_or_fail, lease_state_suffix};

fn lease_lines(status: &Status) -> Vec<String> {
    let mut lines = Vec::new();
    match status.outbound.as_ref() {
        Some(lease) => lines.push(format!(
            "outbound: {} epoch {} ({} ms, {}{})",
            device_label(status, &lease.target),
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        )),
        None => lines.push("outbound: none".to_owned()),
    }
    match status.inbound.as_ref() {
        Some(lease) => lines.push(format!(
            "inbound: {} epoch {} ({} ms, {}{})",
            device_label(status, &lease.source),
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        )),
        None => lines.push("inbound: none".to_owned()),
    }
    for lease in &status.inbounds {
        lines.push(format!(
            "inbounds: {} epoch {} ({} ms, {}{})",
            device_label(status, &lease.source),
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        ));
    }
    match status.lease.as_ref() {
        Some(lease) => {
            lines.push(format!("target: {}", device_label(status, &lease.target)));
            lines.push(format!("source: {}", device_label(status, &lease.source)));
            lines.push(format!("epoch: {}", lease.epoch));
            if let Some(state) = lease.state.as_deref() {
                lines.push(format!("state: {state}"));
            }
            lines.push(format!("remaining: {} ms", lease.remaining_ms));
            lines.push(format!("policy: {}", lease.policy));
        }
        None => lines.push("lease: none".to_owned()),
    }
    match status.reject.as_ref() {
        Some(reject) => lines.push(format!(
            "last reject: {} epoch {} ({})",
            device_label(status, &reject.peer),
            reject.epoch,
            reject.reason
        )),
        None => lines.push("last reject: none".to_owned()),
    }
    lines.push(format!("presence: {}", status.presence));
    lines.push(format!("capture: {}", status.capture));
    lines
}

pub(crate) fn lease_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    if json {
        return json_or_fail(&serde_json::json!({
            "outbound": status.outbound,
            "inbound": status.inbound,
            "inbounds": status.inbounds,
            "lease": status.lease,
            "reject": status.reject,
            "presence": status.presence,
            "capture": status.capture,
        }));
    }
    for line in lease_lines(&status) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::LeaseView;

    #[test]
    fn lease_lines_use_consistent_spacing() {
        let lease = LeaseView {
            target: "desk".to_owned(),
            source: "studio".to_owned(),
            epoch: 4,
            remaining_ms: 500,
            policy: "local_priority".to_owned(),
            state: Some("active".to_owned()),
        };
        let status = Status {
            outbound: Some(lease.clone()),
            lease: Some(lease),
            presence: "active".to_owned(),
            capture: "on".to_owned(),
            ..Status::default()
        };
        let lines = lease_lines(&status);
        assert!(
            lines
                .iter()
                .any(|line| line == "outbound: desk epoch 4 (500 ms, local_priority, active)")
        );
        assert!(lines.iter().any(|line| line == "remaining: 500 ms"));
        assert!(lines.iter().any(|line| line == "presence: active"));
        assert!(lines.iter().all(|line| !line.contains(":  ")));
    }
}
