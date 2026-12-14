use std::path::Path;
use std::process::ExitCode;

use crate::support::{fail, fetch_status, json_or_fail, lease_state_suffix};

pub(crate) fn lease_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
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
    match status.outbound.as_ref() {
        Some(lease) => println!(
            "outbound: {} epoch {} ({} ms, {}{})",
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        ),
        None => println!("outbound: none"),
    }
    match status.inbound.as_ref() {
        Some(lease) => println!(
            "inbound:  {} epoch {} ({} ms, {}{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        ),
        None => println!("inbound:  none"),
    }
    for lease in &status.inbounds {
        println!(
            "inbounds: {} epoch {} ({} ms, {}{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        );
    }
    match status.lease.as_ref() {
        Some(lease) => {
            println!("target:   {}", lease.target);
            println!("source:   {}", lease.source);
            println!("epoch:    {}", lease.epoch);
            if let Some(state) = lease.state.as_deref() {
                println!("state:    {state}");
            }
            println!("remaining:{} ms", lease.remaining_ms);
            println!("policy:   {}", lease.policy);
        }
        None => println!("lease: none"),
    }
    match status.reject.as_ref() {
        Some(reject) => println!(
            "last reject: {} epoch {} ({})",
            reject.peer, reject.epoch, reject.reason
        ),
        None => println!("last reject: none"),
    }
    println!("presence: {}", status.presence);
    println!("capture:  {}", status.capture);
    ExitCode::SUCCESS
}
