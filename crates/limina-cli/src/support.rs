use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use limina_ipc::{BlockingControlClient, Command, LeaseView, Reply, ReplyCode, Status};
use limina_proto::{OutputAnnounce, PeerId};

#[cfg(any(not(windows), test))]
pub(crate) fn missing_control_socket_error() -> String {
    "no control socket is configured (XDG_RUNTIME_DIR is not set and no system Limina socket was found). Start the Limina service or run `limina setup`, or pass `--control-socket <PATH>` / set `LIMINA_CONTROL_SOCKET` to the daemon's control socket, then check `limina diag`.".to_owned()
}

pub(crate) fn control_connection_error(socket: &Path, err: &io::Error) -> String {
    let path = socket.display();
    match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            let reason = if err.kind() == io::ErrorKind::NotFound {
                "socket not found"
            } else {
                "connection refused"
            };
            format!(
                "cannot connect to the Limina control socket at {path}: {reason}. The Limina service may not be running.\n  Start the Limina service (or run `limina setup` on first use), then check `limina diag` for details."
            )
        }
        io::ErrorKind::PermissionDenied => format!(
            "cannot access the Limina control socket at {path}: permission denied.\n  Linux: add your user to the `limina` group and ensure the service is running (log out and back in after a group change). Windows: run the Limina service or a portable daemon under the same user. Run `limina diag` for details."
        ),
        _ => format!(
            "cannot use the Limina control socket at {path}: {err}\n  Check that the Limina service is running and run `limina diag` for details."
        ),
    }
}

pub(crate) fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(socket) = socket {
        return Ok(socket);
    }
    #[cfg(windows)]
    {
        if let Some(path) = std::env::var_os("LIMINA_CONTROL_SOCKET") {
            Ok(PathBuf::from(path))
        } else {
            limina_ipc::resolve_default_control_socket().map_err(|err| {
                format!(
                    "cannot connect to the Limina service or portable daemon: {err}\n  Start the Limina service or a portable daemon, or pass `--control-socket <PATH>` / set `LIMINA_CONTROL_SOCKET`, then check `limina diag` for details."
                )
            })
        }
    }
    #[cfg(not(windows))]
    {
        limina_ipc::default_control_socket().ok_or_else(missing_control_socket_error)
    }
}

pub(crate) fn send_reply(socket: &Path, command: &Command, json: bool) -> ExitCode {
    match send(socket, command) {
        Ok(reply) => {
            if json {
                match reply_json_value(&reply)
                    .and_then(|value| serde_json::to_string_pretty(&value))
                {
                    Ok(text) => {
                        if reply.ok {
                            println!("{text}");
                        } else {
                            eprintln!("{text}");
                        }
                    }
                    Err(err) => return fail_for(json, format!("json reply: {err}")),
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
        Err(err) => fail_for(json, err),
    }
}

pub(crate) fn json_or_fail(value: &serde_json::Value) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => fail_json(format!("json output: {err}")),
    }
}

pub(crate) fn json_failure_message(message: impl Into<String>) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "message": message.into(),
    })
}

pub(crate) fn fail_json_value(value: &serde_json::Value) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            eprintln!("{text}");
            ExitCode::FAILURE
        }
        Err(err) => fail(format!("json error output: {err}")),
    }
}

pub(crate) fn fail_json(message: impl std::fmt::Display) -> ExitCode {
    fail_json_value(&json_failure_message(message.to_string()))
}

pub(crate) fn fail_for(json: bool, message: impl std::fmt::Display) -> ExitCode {
    if json {
        fail_json(message)
    } else {
        fail(message)
    }
}

fn reply_json_value(reply: &Reply) -> serde_json::Result<serde_json::Value> {
    let mut value = serde_json::to_value(reply)?;
    if !reply.ok
        && let Some(hint) = reply_next_step(reply)
        && let Some(object) = value.as_object_mut()
    {
        object.insert(
            "hint".to_owned(),
            serde_json::Value::String(hint.to_owned()),
        );
    }
    Ok(value)
}

pub(crate) fn fail_reply_for(reply: &Reply, json: bool) -> ExitCode {
    if json {
        match reply_json_value(reply) {
            Ok(value) => fail_json_value(&value),
            Err(err) => fail_json(format!("json reply: {err}")),
        }
    } else {
        print_reply(reply);
        ExitCode::FAILURE
    }
}

#[derive(Debug)]
pub(crate) enum StatusFailure {
    Reply(Box<Reply>),
    Message(String),
}

impl StatusFailure {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Reply(reply) => reply.message.clone(),
            Self::Message(message) => message.clone(),
        }
    }

    pub(crate) fn exit(self, json: bool) -> ExitCode {
        if json {
            match self {
                Self::Reply(reply) => fail_reply_for(reply.as_ref(), true),
                Self::Message(message) => fail_json(message),
            }
        } else {
            fail(self.message())
        }
    }
}

pub(crate) fn fetch_status_detailed(socket: &Path) -> Result<Status, StatusFailure> {
    let reply = send(socket, &Command::Status).map_err(StatusFailure::Message)?;
    if !reply.ok {
        return Err(StatusFailure::Reply(Box::new(reply)));
    }
    reply
        .status
        .ok_or_else(|| StatusFailure::Message("daemon returned no status".to_owned()))
}

pub(crate) fn confirmation_prompt(action: &str, target: &str, consequence: &str) -> String {
    format!("{action} {target}? {consequence} Continue? [y/N] ")
}

pub(crate) fn noninteractive_confirmation_error(
    action: &str,
    target: &str,
    consequence: &str,
) -> String {
    format!(
        "confirmation required to {action} {target}: {consequence} Rerun with --yes (-y) to proceed."
    )
}

pub(crate) fn confirmation_gate(
    yes: bool,
    interactive: bool,
    read_answer: impl FnOnce() -> Result<String, String>,
) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !interactive {
        return Err(
            "confirmation required in non-interactive mode; rerun with --yes (-y) to proceed."
                .to_owned(),
        );
    }
    let answer = read_answer()?;
    let answer = answer.trim();
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

pub(crate) fn stdin_is_terminal() -> bool {
    std::io::stdin().is_terminal()
}

pub(crate) fn confirm_destructive(
    action: &str,
    target: &str,
    consequence: &str,
    yes: bool,
) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !stdin_is_terminal() {
        return Err(noninteractive_confirmation_error(
            action,
            target,
            consequence,
        ));
    }
    eprint!("{}", confirmation_prompt(action, target, consequence));
    let _ = io::Write::flush(&mut io::stderr());
    confirmation_gate(false, true, || {
        let mut line = String::new();
        let read = io::stdin()
            .read_line(&mut line)
            .map_err(|err| format!("cannot read confirmation: {err}"))?;
        if read == 0 {
            return Ok(String::new());
        }
        Ok(line)
    })
}

pub(crate) fn require_confirmation(
    action: &str,
    target: &str,
    consequence: &str,
    yes: bool,
) -> Result<(), String> {
    if confirm_destructive(action, target, consequence, yes)? {
        Ok(())
    } else {
        Err(format!(
            "{action} {target} cancelled; no changes were made."
        ))
    }
}

pub(crate) fn resolve_network(status: &Status, target: &str) -> Result<String, String> {
    let needle = target.trim();
    if needle.is_empty() {
        return Err("network target must not be empty".to_owned());
    }
    let exact_ids: Vec<usize> = status
        .networks
        .iter()
        .enumerate()
        .filter(|(_, network)| network.id.eq_ignore_ascii_case(needle))
        .map(|(index, _)| index)
        .collect();
    if exact_ids.len() == 1 {
        return Ok(status.networks[exact_ids[0]].id.clone());
    }
    if exact_ids.len() > 1 {
        return Err(format!(
            "ambiguous network {target:?}; candidates: {}",
            network_candidates(&status.networks, &exact_ids)
        ));
    }
    let mut matches: Vec<usize> = status
        .networks
        .iter()
        .enumerate()
        .filter(|(_, network)| network.name.trim().eq_ignore_ascii_case(needle))
        .map(|(index, _)| index)
        .collect();
    let needle_lower = needle.to_ascii_lowercase();
    if needle_lower.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        for (index, network) in status.networks.iter().enumerate() {
            if network.id.to_ascii_lowercase().starts_with(&needle_lower)
                && !matches.contains(&index)
            {
                matches.push(index);
            }
        }
    }
    match matches.len() {
        1 => Ok(status.networks[matches[0]].id.clone()),
        count if count > 1 => Err(format!(
            "ambiguous network {target:?}; candidates: {}",
            network_candidates(&status.networks, &matches)
        )),
        _ => Err(format!(
            "unknown network {target:?}; available: {}",
            network_candidates(
                &status.networks,
                &(0..status.networks.len()).collect::<Vec<_>>()
            )
        )),
    }
}

pub(crate) fn resolve_network_target(
    status: &Status,
    target: Option<&str>,
) -> Result<String, String> {
    match target {
        Some(target) => resolve_network(status, target),
        None => status
            .active_network
            .clone()
            .ok_or_else(|| "no active network".to_owned()),
    }
}

fn network_candidates(networks: &[limina_ipc::NetworkView], indexes: &[usize]) -> String {
    if indexes.is_empty() {
        return "none".to_owned();
    }
    indexes
        .iter()
        .filter_map(|index| networks.get(*index))
        .map(|network| format!("{} ({})", network.name, network.id))
        .collect::<Vec<_>>()
        .join(", ")
}

fn add_device_candidate(entries: &mut Vec<(String, String)>, id: &str, name: &str) {
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return;
    }
    let name = name.trim();
    if let Some((_, existing_name)) = entries.iter_mut().find(|(existing, _)| *existing == id) {
        if existing_name.is_empty() && !name.is_empty() {
            *existing_name = name.to_owned();
        }
    } else {
        entries.push((id, name.to_owned()));
    }
}

fn device_entries(status: &Status) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    add_device_candidate(
        &mut entries,
        &status.local_peer_id,
        status.local_name.as_deref().unwrap_or(""),
    );
    for peer in &status.peers {
        add_device_candidate(&mut entries, &peer.peer_id, &peer.name);
    }
    if let Some(topology) = status.topology.as_ref() {
        for node in &topology.nodes {
            add_device_candidate(&mut entries, &hex(&node.peer.0), &node.name);
        }
    }
    for network in &status.networks {
        for member in &network.members {
            add_device_candidate(&mut entries, &member.peer_id, &member.name);
        }
    }
    entries
}

fn resolve_device_target(
    status: &Status,
    target: &str,
    local_error: impl Fn(&str) -> String,
) -> Result<String, String> {
    let needle = target.trim();
    if needle.is_empty() {
        return Err("device target must not be empty".to_owned());
    }
    let entries = device_entries(status);
    let local_id = status.local_peer_id.trim().to_ascii_lowercase();
    let reject_local = |id: &str| -> Result<String, String> {
        if !local_id.is_empty() && id == local_id {
            let label = candidate_label(entries.iter().find(|(candidate, _)| candidate == id));
            return Err(local_error(&label));
        }
        Ok(id.to_owned())
    };
    let name_matches: Vec<&(String, String)> = entries
        .iter()
        .filter(|(_, name)| !name.is_empty() && name.eq_ignore_ascii_case(needle))
        .collect();
    match name_matches.len() {
        1 => return reject_local(&name_matches[0].0),
        count if count > 1 => {
            return Err(format!(
                "ambiguous device {target:?}; candidates: {}",
                device_candidates(&name_matches)
            ));
        }
        _ => {}
    }
    let needle_lower = needle.to_ascii_lowercase();
    if needle_lower.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let prefix_matches: Vec<&(String, String)> = entries
            .iter()
            .filter(|(id, _)| id.starts_with(&needle_lower))
            .collect();
        match prefix_matches.len() {
            1 => return reject_local(&prefix_matches[0].0),
            count if count > 1 => {
                return Err(format!(
                    "ambiguous device ID prefix {target:?}; candidates: {}",
                    device_candidates(&prefix_matches)
                ));
            }
            _ => {}
        }
    }
    Err(format!(
        "unknown device {target:?}; candidates: {}",
        device_candidates(&entries.iter().collect::<Vec<_>>())
    ))
}

pub(crate) fn resolve_operate_target(status: &Status, target: &str) -> Result<String, String> {
    resolve_device_target(status, target, |label| {
        format!("cannot operate this device ({label}); use --release or another device")
    })
}

pub(crate) fn resolve_send_target(status: &Status, target: &str) -> Result<String, String> {
    let peer_id = resolve_device_target(status, target, |label| {
        format!("cannot send to this device ({label}); choose another device")
    })?;
    let peer = status
        .peers
        .iter()
        .find(|peer| peer.peer_id.eq_ignore_ascii_case(&peer_id));
    if peer.is_none_or(|peer| !peer.connected) {
        return Err(format!(
            "cannot send to {target:?}: device is offline; reconnect it and try again"
        ));
    }
    if let Some(topology) = status.topology.as_ref()
        && let Some(node) = topology
            .nodes
            .iter()
            .find(|node| hex(&node.peer.0).eq_ignore_ascii_case(&peer_id))
        && node.presence != limina_proto::NodePresence::Active
    {
        return Err(format!(
            "cannot send to {target:?}: device is away or unreachable; bring it online and try again"
        ));
    }
    Ok(peer_id)
}

pub(crate) fn resolve_peer_target(status: &Status, target: &str) -> Result<String, String> {
    resolve_device_target(status, target, |label| {
        format!("cannot pin this device ({label}); choose another device")
    })
}

fn candidate_label(entry: Option<&(String, String)>) -> String {
    entry.map_or_else(|| "this device".to_owned(), |entry| entry.1.clone())
}

fn device_candidates(entries: &[&(String, String)]) -> String {
    if entries.is_empty() {
        return "none".to_owned();
    }
    entries
        .iter()
        .map(|(id, name)| {
            if name.is_empty() {
                short_id(id).to_owned()
            } else {
                format!("{name} ({})", short_id(id))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn operate_request(
    status: Option<&Status>,
    target: Option<&str>,
    release: bool,
) -> Result<Command, String> {
    if release {
        return Ok(Command::ReleaseTarget);
    }
    let target =
        target.ok_or_else(|| "operate requires a device name or ID, or --release".to_owned())?;
    let status =
        status.ok_or_else(|| "status is required to resolve a device target".to_owned())?;
    let target = resolve_operate_target(status, target)?;
    Ok(Command::Operate { target })
}

pub(crate) fn operate_command(
    socket: &Path,
    target: Option<&str>,
    release: bool,
    json: bool,
) -> ExitCode {
    if release {
        return send_reply(socket, &Command::ReleaseTarget, json);
    }
    let Some(target) = target else {
        return fail_for(json, "operate requires a device name or ID, or --release");
    };
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail_for(json, err),
    };
    let command = match operate_request(Some(&status), Some(target), false) {
        Ok(command) => command,
        Err(err) => return fail_for(json, err),
    };
    send_reply(socket, &command, json)
}

pub(crate) fn fetch_status(socket: &Path) -> Result<Status, String> {
    fetch_status_detailed(socket).map_err(|failure| failure.message())
}

pub(crate) fn send(socket: &Path, command: &Command) -> Result<Reply, String> {
    let mut client = BlockingControlClient::connect(socket)
        .map_err(|err| control_connection_error(socket, &err))?;
    let hello = client
        .handshake(env!("CARGO_PKG_VERSION"))
        .map_err(|err| control_connection_error(socket, &err))?;
    if !hello.ok {
        return Err(if hello.code == Some(ReplyCode::VersionMismatch) {
            hello.message
        } else {
            format!("Limina version handshake failed: {}", hello.message)
        });
    }
    let request = serde_json::to_string(command)
        .map_err(|err| format!("cannot encode Limina command: {err}"))?;
    let response = client
        .request(&request)
        .map_err(|err| control_connection_error(socket, &err))?;
    serde_json::from_str(response.trim()).map_err(|err| {
        format!(
            "invalid reply from Limina at {}: {err}; run `limina diag` for details.",
            socket.display()
        )
    })
}

pub(crate) fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("limina: {message}");
    ExitCode::FAILURE
}

fn reply_next_step(reply: &Reply) -> Option<&'static str> {
    match reply.code? {
        ReplyCode::NoActiveNetwork => {
            Some("Add a device with `limina pair start`, or check `limina network list`.")
        }
        ReplyCode::NetworkNotActive => Some(
            "Check `limina network list`, then activate the network with `limina network activate <NAME>`.",
        ),
        ReplyCode::PairingCodeInvalid | ReplyCode::PairingCooldown => {
            Some("Generate a new one-time code with `limina pair start`.")
        }
        ReplyCode::PairingExpired | ReplyCode::PairingCancelled => Some(
            "Start pairing again with `limina pair start`, or join with `limina pair join <ADDRESS> <CODE>`.",
        ),
        ReplyCode::CaptureSuspended => Some("Resume local capture with `limina capture on`."),
        ReplyCode::EdgeSuppressed => Some(
            "Resume edge switching with `limina suppress off` or press the emergency shortcut.",
        ),
        ReplyCode::VersionMismatch => {
            Some("Restart the Limina interface or reinstall Limina so all program files match.")
        }
        ReplyCode::DaemonStopped => {
            Some("Start the Limina service (or run `limina setup`), then try again.")
        }
        ReplyCode::SettingsRejected | ReplyCode::InvalidSettings => {
            Some("Check the value and retry; run `limina diag` if the problem persists.")
        }
        ReplyCode::NotImplemented => {
            Some("Run `limina diag` to check platform support for this feature.")
        }
        _ => None,
    }
}

pub(crate) fn print_reply(reply: &Reply) {
    if reply.ok {
        println!("{}", reply.message);
        if let Some(status) = &reply.status {
            print_status_summary(status);
        }
    } else {
        eprintln!("limina: {}", reply.message);
        if let Some(hint) = reply_next_step(reply) {
            eprintln!("  Next: {hint}");
        }
    }
}

fn nonempty_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty()).then_some(name)
}

pub(crate) fn local_device_label(status: &Status) -> String {
    status
        .local_name
        .as_deref()
        .and_then(nonempty_name)
        .unwrap_or("Unnamed device")
        .to_owned()
}

pub(crate) fn device_label(status: &Status, peer_id: &str) -> String {
    let peer_id = peer_id.trim();
    if peer_id.is_empty() {
        return local_device_label(status);
    }
    if status.local_peer_id.trim().eq_ignore_ascii_case(peer_id) {
        return local_device_label(status);
    }
    if let Some(peer) = status
        .peers
        .iter()
        .find(|peer| peer.peer_id.trim().eq_ignore_ascii_case(peer_id))
        && let Some(name) = nonempty_name(&peer.name)
    {
        return name.to_owned();
    }
    if let Some(topology) = status.topology.as_ref()
        && let Some(node) = topology
            .nodes
            .iter()
            .find(|node| hex(&node.peer.0).eq_ignore_ascii_case(peer_id))
        && let Some(name) = nonempty_name(&node.name)
    {
        return name.to_owned();
    }
    for network in &status.networks {
        if let Some(member) = network
            .members
            .iter()
            .find(|member| member.peer_id.trim().eq_ignore_ascii_case(peer_id))
            && let Some(name) = nonempty_name(&member.name)
        {
            return name.to_owned();
        }
    }
    short_id(peer_id).to_owned()
}

pub(crate) fn active_network_label(status: &Status) -> Option<String> {
    let active_id = status
        .active_network
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            status
                .networks
                .iter()
                .find(|network| network.active && !network.closed)
                .map(|network| network.id.trim())
                .filter(|id| !id.is_empty())
        })?;
    let name = status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(active_id))
        .and_then(|network| nonempty_name(&network.name))
        .map(ToOwned::to_owned);
    Some(name.unwrap_or_else(|| short_id(active_id).to_owned()))
}

pub(crate) fn status_summary_lines(status: &Status) -> Vec<String> {
    let local = local_device_label(status);
    let network = active_network_label(status).unwrap_or_else(|| "none".to_owned());
    let presence = nonempty_name(&status.presence).unwrap_or("unknown");
    let capture = match nonempty_name(&status.capture) {
        Some("on") if !status.capture_effective => "on (not active)",
        Some(value) => value,
        None => "unknown",
    };
    let focus = status
        .peer
        .as_deref()
        .filter(|peer| !peer.trim().is_empty())
        .map_or_else(|| local.clone(), |peer| device_label(status, peer));
    let target = if let Some(outbound) = status.outbound.as_ref() {
        device_label(status, &outbound.target)
    } else {
        local.clone()
    };
    let connected = status.peers.iter().filter(|peer| peer.connected).count();
    vec![
        format!("device: {local}"),
        format!("network: {network}"),
        format!("presence: {presence}"),
        format!("capture: {capture}"),
        format!("focus: {focus}"),
        format!("target: {target}"),
        format!("connected: {connected}"),
    ]
}

pub(crate) fn print_status_summary(status: &Status) {
    for line in status_summary_lines(status) {
        println!("{line}");
    }
}

pub(crate) fn output_scale_label(scale_milli: u16) -> String {
    if scale_milli.is_multiple_of(10) {
        format!("{}%", scale_milli / 10)
    } else {
        format!("{:.1}%", f64::from(scale_milli) / 10.0)
    }
}

pub(crate) fn output_summary_lines(status: &Status, peer_id: &str) -> Vec<String> {
    let local = status
        .local_peer_id
        .trim()
        .eq_ignore_ascii_case(peer_id.trim());
    let outputs = if local {
        status
            .layout
            .as_ref()
            .map(|layout| layout.outputs.as_slice())
            .filter(|outputs| !outputs.is_empty())
            .or_else(|| {
                status
                    .peer_outputs
                    .iter()
                    .find(|view| view.peer_id.trim().eq_ignore_ascii_case(peer_id.trim()))
                    .map(|view| view.outputs.as_slice())
            })
    } else {
        status
            .peer_outputs
            .iter()
            .find(|view| view.peer_id.trim().eq_ignore_ascii_case(peer_id.trim()))
            .map(|view| view.outputs.as_slice())
    };
    let Some(outputs) = outputs else {
        return Vec::new();
    };
    outputs
        .iter()
        .map(|output: &OutputAnnounce| {
            format!(
                "output {}: {}x{}@{}",
                output.id,
                output.width,
                output.height,
                output_scale_label(output.scale_milli)
            )
        })
        .collect()
}

pub(crate) fn status_detail_lines(status: &Status) -> Vec<String> {
    let mut lines = vec![
        format!("device:      {}", local_device_label(status)),
        format!("local id:    {}", status.local_peer_id),
        format!("mode:        {}", status.mode),
        format!("presence:    {}", status.presence),
        format!(
            "capture:     {} (effective {})",
            status.capture, status.capture_effective
        ),
        format!("session:     {}", status.session),
        format!("lock:        {}", status.lock),
        format!("peer:        {}", status.peer.as_deref().unwrap_or("none")),
        format!("epoch:       {}", status.epoch),
        format!("enabled:     {}", status.enabled),
        format!("connected:   {}", status.connected),
        format!(
            "remote unlock: {} (grant: {})",
            status.remote_unlock, status.remote_lock_allowed
        ),
        format!("admin windows: {}", status.allow_admin_windows),
    ];
    if status.listen_port != 0 {
        lines.push(format!("mesh port:   {}", status.listen_port));
        if let Some(from) = status.port_fallback_from {
            lines.push(format!("port fallback: {from} -> {}", status.listen_port));
        }
    }
    let local_outputs = output_summary_lines(status, &status.local_peer_id);
    if !local_outputs.is_empty() {
        let name = device_label(status, &status.local_peer_id);
        for line in local_outputs {
            lines.push(format!("outputs:     {name} {line}"));
        }
    }
    for peer_output in &status.peer_outputs {
        if peer_output
            .peer_id
            .trim()
            .eq_ignore_ascii_case(status.local_peer_id.trim())
        {
            continue;
        }
        let name = device_label(status, &peer_output.peer_id);
        for line in output_summary_lines(status, &peer_output.peer_id) {
            lines.push(format!("outputs:     {name} {line}"));
        }
    }
    match status.outbound.as_ref() {
        Some(lease) => lines.push(format!(
            "outbound:    {} epoch {} ({} ms{})",
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        )),
        None => lines.push("outbound:    none".to_owned()),
    }
    match status.inbounds.as_slice() {
        [] => lines.push("inbounds:    none".to_owned()),
        leases => {
            for lease in leases {
                lines.push(format!(
                    "inbounds:    {} epoch {} ({} ms{})",
                    lease.source,
                    lease.epoch,
                    lease.remaining_ms,
                    lease_state_suffix(lease)
                ));
            }
        }
    }
    if let Some(reject) = status.reject.as_ref() {
        lines.push(format!(
            "last reject: {} epoch {} ({})",
            reject.peer, reject.epoch, reject.reason
        ));
    }
    lines.push(format!(
        "conflict:    mode {}, cooldown {} ms, pointer preempts {}",
        status.conflict_mode, status.conflict_cooldown_ms, status.conflict_pointer_preempts
    ));
    lines.push(format!(
        "emergency:   {} (single key {}, mode {}, tap count {}, hold {} ms, double tap {} ms, inactive allowed {})",
        emergency_shortcut_label(status),
        status.emergency_single_key,
        status.emergency_trigger_mode,
        status.emergency_tap_count,
        status.emergency_hold_ms,
        status.emergency_double_tap_ms,
        status.emergency_allow_inactive
    ));
    let last_action = status.watchdog_last_action.trim();
    let last_action = if last_action.is_empty() {
        "none"
    } else {
        last_action
    };
    lines.push(format!(
        "watchdog:    enabled {}, timeout {} ms, threshold {}, last action {}",
        status.watchdog_enabled, status.watchdog_timeout_ms, status.watchdog_threshold, last_action
    ));
    lines
}

pub(crate) fn emergency_shortcut_label(status: &Status) -> &str {
    if !status.emergency_shortcut.is_empty() {
        &status.emergency_shortcut
    } else if status.emergency_single_key {
        "F12"
    } else {
        "LCtrl+LAlt+LShift+F12"
    }
}

pub(crate) fn lease_state_suffix(lease: &LeaseView) -> String {
    format!(", {}", lease.state)
}

pub(crate) fn parse_peer_id(text: &str) -> Option<PeerId> {
    limina_proto::parse_peer_id_hex(text)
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
    use limina_ipc::PeerView;

    #[test]
    fn coded_replies_expose_actionable_next_steps() {
        let reply = Reply::coded(ReplyCode::NoActiveNetwork, "no active network");
        assert!(
            reply_next_step(&reply)
                .expect("hint")
                .contains("limina pair start")
        );
        let value = reply_json_value(&reply).expect("json reply");
        assert!(
            value["hint"]
                .as_str()
                .expect("json hint")
                .contains("limina network list")
        );
        assert!(reply_next_step(&Reply::error("plain")).is_none());
    }

    #[test]
    fn emergency_shortcut_label_tracks_effective_shortcut() {
        let mut status = Status::default();
        assert_eq!(emergency_shortcut_label(&status), "LCtrl+LAlt+LShift+F12");
        status.emergency_single_key = true;
        assert_eq!(emergency_shortcut_label(&status), "F12");
        status.emergency_shortcut = "RShift".to_owned();
        assert_eq!(emergency_shortcut_label(&status), "RShift");
    }

    #[test]
    fn explicit_control_socket_is_never_resolved_or_fallen_back() {
        let path = PathBuf::from(r"\\.\pipe\limina-control-explicit-missing");
        assert_eq!(
            resolve_socket(Some(path.clone())).expect("explicit path"),
            path
        );
    }

    fn peer_view(byte: u8, name: &str) -> PeerView {
        PeerView {
            peer_id: hex(&[byte; 16]),
            name: name.to_owned(),
            address: None,
            pinned_address: None,
            connected: true,
            app_version: None,
            rtt_ms: None,
            rttvar_ms: None,
        }
    }

    #[test]
    fn resolves_operate_devices_by_name_and_unique_prefix() {
        let status = Status {
            local_peer_id: hex(&[1; 16]),
            local_name: Some("local".to_owned()),
            peers: vec![peer_view(2, "desk"), peer_view(0xab, "tablet")],
            ..Status::default()
        };
        assert_eq!(
            resolve_operate_target(&status, "DESK").expect("case-insensitive name"),
            hex(&[2; 16])
        );
        assert_eq!(
            resolve_operate_target(&status, "AB").expect("uppercase prefix"),
            hex(&[0xab; 16])
        );
        assert_eq!(
            resolve_operate_target(&status, &hex(&[2; 16])).expect("full id"),
            hex(&[2; 16])
        );
        let err = resolve_operate_target(&status, "LOCAL").expect_err("local target");
        assert!(err.contains("cannot operate this device"));
        let err = resolve_operate_target(&status, "phone").expect_err("unknown device");
        assert!(err.contains("unknown"));
        assert!(err.contains("desk"));
        assert!(err.contains(short_id(&hex(&[2; 16]))));
        assert!(!err.contains(&hex(&[2; 16])));
    }

    #[test]
    fn rejects_ambiguous_operate_devices() {
        let status = Status {
            local_peer_id: hex(&[1; 16]),
            local_name: Some("local".to_owned()),
            peers: vec![
                peer_view(2, "desk"),
                peer_view(0xab, "desk"),
                peer_view(0xac, "watch"),
            ],
            ..Status::default()
        };
        let err = resolve_operate_target(&status, "desk").expect_err("duplicate names");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(short_id(&hex(&[2; 16]))));
        assert!(err.contains(short_id(&hex(&[0xab; 16]))));

        let err = resolve_operate_target(&status, "a").expect_err("ambiguous prefix");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(short_id(&hex(&[0xab; 16]))));
        assert!(err.contains(short_id(&hex(&[0xac; 16]))));
    }

    #[test]
    fn operate_request_dispatches_operate_and_release() {
        let status = Status {
            local_peer_id: hex(&[1; 16]),
            local_name: Some("local".to_owned()),
            peers: vec![peer_view(2, "desk")],
            ..Status::default()
        };
        assert_eq!(
            operate_request(Some(&status), Some("desk"), false).expect("operate"),
            Command::Operate {
                target: hex(&[2; 16]),
            }
        );
        assert_eq!(
            operate_request(None, None, true).expect("release"),
            Command::ReleaseTarget
        );
        assert!(operate_request(None, None, false).is_err());
        assert!(operate_request(Some(&status), Some("phone"), false).is_err());
    }

    #[test]
    fn connection_errors_explain_next_steps() {
        let path = Path::new("/tmp/limina-test-control.sock");
        for (kind, reason) in [
            (io::ErrorKind::NotFound, "socket not found"),
            (io::ErrorKind::ConnectionRefused, "connection refused"),
        ] {
            let message = control_connection_error(path, &io::Error::new(kind, "raw error"));
            assert!(message.contains(path.to_string_lossy().as_ref()));
            assert!(message.contains(reason));
            assert!(message.contains("Start the Limina service"));
            assert!(message.contains("limina setup"));
            assert!(message.contains("limina diag"));
        }
        let message = control_connection_error(
            path,
            &io::Error::new(io::ErrorKind::PermissionDenied, "raw error"),
        );
        for expected in [
            "/tmp/limina-test-control.sock",
            "permission denied",
            "Linux",
            "group",
            "service",
            "Windows",
            "portable",
            "limina diag",
        ] {
            assert!(
                message.to_lowercase().contains(&expected.to_lowercase()),
                "missing {expected:?} in:\n{message}"
            );
        }
        let message =
            control_connection_error(path, &io::Error::new(io::ErrorKind::TimedOut, "timed out"));
        assert!(message.contains(path.to_string_lossy().as_ref()));
        assert!(message.contains("limina diag"));
    }

    #[test]
    fn missing_control_socket_mentions_override_mechanisms() {
        let message = missing_control_socket_error();
        for expected in [
            "XDG_RUNTIME_DIR",
            "--control-socket",
            "LIMINA_CONTROL_SOCKET",
            "limina setup",
            "limina diag",
        ] {
            assert!(
                message.contains(expected),
                "missing {expected:?} in:\n{message}"
            );
        }
        let path =
            std::env::temp_dir().join(format!("limina-cli-missing-{}.sock", std::process::id()));
        let err = send(&path, &Command::Status).expect_err("missing socket");
        assert!(err.contains(path.to_string_lossy().as_ref()));
        assert!(err.contains("Start the Limina service"));
        assert!(err.contains("limina diag"));
    }

    #[test]
    fn confirmation_gate_covers_yes_terminal_nonterminal_and_refusal() {
        assert!(confirmation_gate(true, false, || Ok("unused".to_owned())).expect("yes bypasses"));
        let err = confirmation_gate(false, false, || {
            panic!("noninteractive refusal must not read an answer")
        })
        .expect_err("noninteractive refusal");
        assert!(err.contains("non-interactive"));
        assert!(err.contains("--yes"));
        assert!(confirmation_gate(false, true, || Ok("YES\n".to_owned())).expect("yes answer"));
        assert!(confirmation_gate(false, true, || Ok("y\n".to_owned())).expect("y answer"));
        assert!(!confirmation_gate(false, true, || Ok("n\n".to_owned())).expect("no answer"));
        assert!(!confirmation_gate(false, true, || Ok(String::new())).expect("eof answer"));
        assert!(confirmation_gate(false, true, || Err("read failed".to_owned())).is_err());
    }

    #[test]
    fn confirmation_prompt_names_target_and_consequence() {
        let prompt = confirmation_prompt(
            "Close",
            "network Home",
            "This dissolves the network for every device.",
        );
        assert!(prompt.contains("Close network Home?"));
        assert!(prompt.contains("dissolves the network for every device"));
        assert!(prompt.contains("[y/N]"));
        let message = noninteractive_confirmation_error(
            "Leave",
            "the active network",
            "This removes this device from the network.",
        );
        assert!(message.contains("Leave the active network"));
        assert!(message.contains("--yes (-y)"));
    }

    #[test]
    fn peer_id_hex_rejects_multibyte_utf8_without_panicking() {
        let mixed = "中文中文中文中文中文中文中文中文中文中文中";
        assert_eq!(parse_peer_id(mixed), None);
        assert_eq!(
            parse_peer_id("00112233445566778899aabbccddeeff"),
            Some(PeerId([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ]))
        );
    }
    #[test]
    fn send_target_rejects_offline_and_inactive_peers() {
        let mut status = Status {
            local_peer_id: "11".repeat(16),
            peers: vec![limina_ipc::PeerView {
                peer_id: "22".repeat(16),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: false,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        };
        let err = resolve_send_target(&status, "Desk").expect_err("offline peer");
        assert!(err.contains("offline"));
        status.peers[0].connected = true;
        status.topology = Some(limina_proto::TopologyAnnounce {
            revision: 1,
            author: limina_proto::PeerId([0x11; 16]),
            nodes: vec![limina_proto::TopologyNode {
                peer: limina_proto::PeerId([0x22; 16]),
                name: "Desk".to_owned(),
                x: 0,
                y: 0,
                presence: limina_proto::NodePresence::Away,
                hidden_outputs: Vec::new(),
            }],
            edges: Vec::new(),
            aligned: true,
            alignments: Vec::new(),
        });
        let err = resolve_send_target(&status, "Desk").expect_err("away peer");
        assert!(err.contains("away") || err.contains("unreachable"));
        status.topology = None;
        assert_eq!(
            resolve_send_target(&status, "Desk").expect("connected peer"),
            "22".repeat(16)
        );
    }
}
