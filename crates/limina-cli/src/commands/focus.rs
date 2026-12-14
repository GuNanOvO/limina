use std::path::Path;
use std::process::ExitCode;

use crate::support::{fail, fetch_status, json_or_fail};

pub(crate) fn focus_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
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
    println!("focus:   {focus}");
    println!("peer:    {}", status.peer.as_deref().unwrap_or("none"));
    println!("mode:    {}", status.mode);
    println!("epoch:   {}", status.epoch);
    println!("presence:{}", status.presence);
    println!("session: {}", status.session);
    ExitCode::SUCCESS
}
