use std::path::{Path, PathBuf};
use std::process::ExitCode;

use limina_ipc::{BlockingControlClient, Command, LeaseView, Reply, Status};
use limina_proto::PeerId;

pub(crate) fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf, String> {
    socket
        .or_else(limina_ipc::default_control_socket)
        .ok_or_else(|| "no control socket configured".to_owned())
}

pub(crate) fn send_to_socket(control_socket: Option<PathBuf>, command: &Command) -> ExitCode {
    match resolve_socket(control_socket) {
        Ok(socket) => send_and_print(&socket, command),
        Err(err) => fail(err),
    }
}

pub(crate) fn send_and_print(socket: &Path, command: &Command) -> ExitCode {
    match send(socket, command) {
        Ok(reply) => {
            print_reply(&reply);
            if reply.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => fail(err),
    }
}

pub(crate) fn send_reply(socket: &Path, command: &Command, json: bool) -> ExitCode {
    match send(socket, command) {
        Ok(reply) => {
            if json {
                match serde_json::to_string_pretty(&reply) {
                    Ok(text) => println!("{text}"),
                    Err(err) => return fail(format!("json reply: {err}")),
                }
            } else {
                print_reply(&reply);
            }
            if reply.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => fail(err),
    }
}

pub(crate) fn json_or_fail(value: &serde_json::Value) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => fail(format!("json output: {err}")),
    }
}

pub(crate) fn fetch_status(socket: &Path) -> Result<Status, String> {
    let reply = send(socket, &Command::Status).map_err(|err| err.to_string())?;
    if !reply.ok {
        return Err(reply.message);
    }
    reply
        .status
        .ok_or_else(|| "daemon returned no status".to_owned())
}

pub(crate) fn send(socket: &Path, command: &Command) -> Result<Reply, Box<dyn std::error::Error>> {
    let mut client = BlockingControlClient::connect(socket)?;
    let response = client.request(&serde_json::to_string(command)?)?;
    Ok(serde_json::from_str(response.trim())?)
}

pub(crate) fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("limina: {message}");
    ExitCode::FAILURE
}

pub(crate) fn print_reply(reply: &Reply) {
    println!("{}", reply.message);
    if let Some(status) = &reply.status {
        print_status(status);
    }
}

pub(crate) fn print_status(status: &Status) {
    println!("role:        {}", status.role);
    println!(
        "device:      {}",
        status.local_name.as_deref().unwrap_or("Unnamed device")
    );
    println!("mode:        {}", status.mode);
    println!("presence:    {}", status.presence);
    println!(
        "capture:     {} (effective {})",
        status.capture, status.capture_effective
    );
    println!("session:     {}", status.session);
    println!("lock:        {}", status.lock);
    println!("peer:        {}", status.peer.as_deref().unwrap_or("none"));
    println!("epoch:       {}", status.epoch);
    println!("enabled:     {}", status.enabled);
    println!("connected:   {}", status.connected);
    println!(
        "remote unlock: {} (grant: {})",
        status.remote_unlock, status.remote_lock_allowed
    );
    match status.outbound.as_ref() {
        Some(lease) => println!(
            "outbound:    {} epoch {} ({} ms{})",
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        ),
        None => println!("outbound:    none"),
    }
    match status.inbound.as_ref() {
        Some(lease) => println!(
            "inbound:     {} epoch {} ({} ms{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        ),
        None => println!("inbound:     none"),
    }
    for lease in &status.inbounds {
        println!(
            "inbounds:    {} epoch {} ({} ms{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        );
    }
    if let Some(lease) = status.lease.as_ref() {
        println!(
            "lease:       {} -> {} epoch {} ({} ms, {}{})",
            lease.source,
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        );
    } else {
        println!("lease:       none");
    }
    if let Some(reject) = status.reject.as_ref() {
        println!(
            "last reject: {} epoch {} ({})",
            reject.peer, reject.epoch, reject.reason
        );
    }
    println!(
        "conflict:    mode {}, cooldown {} ms, pointer preempts {}",
        status.conflict_mode, status.conflict_cooldown_ms, status.conflict_pointer_preempts
    );
    println!(
        "emergency:   {} (single key {}, mode {}, tap count {}, hold {} ms, double tap {} ms, inactive allowed {})",
        emergency_shortcut_label(status),
        status.emergency_single_key,
        status.emergency_trigger_mode,
        status.emergency_tap_count,
        status.emergency_hold_ms,
        status.emergency_double_tap_ms,
        status.emergency_allow_inactive
    );
    println!(
        "watchdog:    enabled {}, timeout {} ms, threshold {}, last action {:?})",
        status.watchdog_enabled,
        status.watchdog_timeout_ms,
        status.watchdog_threshold,
        status.watchdog_last_action
    );
    if status.arm_required {
        println!("armed:       {}", status.armed);
    }
    crate::commands::diag::print_capabilities();
}

pub(crate) fn emergency_shortcut_label(status: &Status) -> &str {
    if !status.emergency_shortcut.is_empty() {
        &status.emergency_shortcut
    } else if status.emergency_single_key {
        "F12"
    } else {
        "Ctrl+Alt+Shift+F12"
    }
}

pub(crate) fn lease_state_suffix(lease: &LeaseView) -> String {
    lease
        .state
        .as_deref()
        .map(|state| format!(", {state}"))
        .unwrap_or_default()
}

pub(crate) fn parse_peer_id(text: &str) -> Option<PeerId> {
    if !text.is_ascii() || text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub(crate) fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergency_shortcut_label_tracks_effective_shortcut() {
        let mut status = Status::default();
        assert_eq!(emergency_shortcut_label(&status), "Ctrl+Alt+Shift+F12");
        status.emergency_single_key = true;
        assert_eq!(emergency_shortcut_label(&status), "F12");
        status.emergency_shortcut = "RShift".to_owned();
        assert_eq!(emergency_shortcut_label(&status), "RShift");
    }
}
