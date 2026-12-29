use std::collections::HashSet;
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use limina_discovery::{DiscoverOptions, Discovered, InterfaceFilter};
use limina_ipc::{Command, PairingTarget, Reply};
use limina_proto::PeerId;
use limina_proto::pairing_input::{
    AddressNormalizeError, normalize_pairing_address, normalize_pairing_code,
};

use crate::cli::{PairCommand, PairIntentArg};
use crate::support::{
    fail, fail_for, fail_json, fail_json_value, fail_reply_for, fetch_status,
    fetch_status_detailed, hex, json_or_fail, send, send_reply, short_id,
};

pub(crate) async fn pair_command(socket: &Path, action: Option<PairCommand>) -> ExitCode {
    match action {
        Some(PairCommand::Status { json }) => pair_status(socket, json),
        Some(PairCommand::Start {
            listen,
            intent,
            network_id,
            network_name,
            wait,
            json,
        }) => {
            match resolve_pair_target(intent, network_id.as_deref(), network_name.as_deref(), None)
            {
                Ok(intent) => {
                    send_pair_start(socket, &Command::PairStart { listen, intent }, wait, json)
                }
                Err(err) => fail_for(json, err),
            }
        }
        Some(PairCommand::Join {
            address,
            join_code,
            connect,
            code,
            code_stdin,
            name,
            intent,
            network_id,
            network_name,
            expected_peer_id,
            expected_session_id,
            json,
        }) => {
            let (address, join_code) = normalize_join_positional(address, join_code);
            match resolve_pair_join_or_discover(address, join_code, connect, code, code_stdin, json)
                .await
            {
                Ok(resolved) => match build_pair_connect_request(
                    resolved.connect,
                    resolved.code,
                    name,
                    PairConnectOptions {
                        intent,
                        network_id,
                        network_name,
                        expected_peer_id,
                        expected_session_id,
                    },
                    resolved.candidate.as_ref(),
                ) {
                    Ok(command) => send_reply(socket, &command, json),
                    Err(err) => fail_for(json, err),
                },
                Err(err) => fail_for(json, err),
            }
        }
        Some(PairCommand::Cancel { json }) => send_reply(socket, &Command::PairCancel, json),
        None => fail(
            "pair requires a subcommand: use `limina pair start` to show a code, or `limina pair join <CODE>`",
        ),
    }
}

const PAIR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_PAIR_PORT: u16 = 29382;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PairingCandidate {
    peer_id: PeerId,
    pairing_session_id: Option<String>,
    network_id: Option<String>,
    name: String,
    address: SocketAddr,
}

#[derive(Debug, Clone, Default)]
struct PairConnectOptions {
    intent: Option<PairIntentArg>,
    network_id: Option<String>,
    network_name: Option<String>,
    expected_peer_id: Option<PeerId>,
    expected_session_id: Option<String>,
}

struct PairJoinTarget {
    connect: String,
    code: String,
    candidate: Option<PairingCandidate>,
}

fn resolve_pair_target(
    intent: Option<PairIntentArg>,
    network_id: Option<&str>,
    network_name: Option<&str>,
    candidate_network_id: Option<&str>,
) -> Result<PairingTarget, String> {
    let network_id = network_id.map(str::trim).filter(|id| !id.is_empty());
    let network_name = network_name.map(str::trim).filter(|name| !name.is_empty());
    match intent {
        None => {
            if network_id.is_some() || network_name.is_some() {
                return Err(
                    "--network-id and --network-name require an explicit --intent".to_owned(),
                );
            }
            Ok(candidate_network_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| PairingTarget::JoinActiveNetwork {
                    network_id: id.to_owned(),
                })
                .unwrap_or(PairingTarget::Auto))
        }
        Some(PairIntentArg::Auto) => {
            if network_id.is_some() || network_name.is_some() {
                return Err(
                    "--network-id and --network-name cannot be used with --intent auto".to_owned(),
                );
            }
            Ok(PairingTarget::Auto)
        }
        Some(PairIntentArg::JoinActive) => {
            if network_name.is_some() {
                return Err("--network-name is only valid with --intent create-new".to_owned());
            }
            let network_id = network_id
                .or_else(|| {
                    candidate_network_id
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                })
                .ok_or_else(|| {
                    "join-active intent requires --network-id or a discovered device on a network"
                        .to_owned()
                })?;
            Ok(PairingTarget::JoinActiveNetwork {
                network_id: network_id.to_owned(),
            })
        }
        Some(PairIntentArg::CreateNew) => {
            if network_id.is_some() {
                return Err("--network-id is only valid with --intent join-active".to_owned());
            }
            let name = network_name
                .ok_or_else(|| "create-new intent requires --network-name".to_owned())?;
            Ok(PairingTarget::CreateNewNetwork {
                name: name.to_owned(),
            })
        }
    }
}

fn build_pair_connect_request(
    connect: String,
    code: String,
    name: Option<String>,
    options: PairConnectOptions,
    candidate: Option<&PairingCandidate>,
) -> Result<Command, String> {
    let candidate_network_id = candidate.and_then(|candidate| candidate.network_id.as_deref());
    let intent = resolve_pair_target(
        options.intent,
        options.network_id.as_deref(),
        options.network_name.as_deref(),
        candidate_network_id,
    )?;
    let expected_peer_id = options
        .expected_peer_id
        .or_else(|| candidate.map(|candidate| candidate.peer_id));
    let expected_session_id = options
        .expected_session_id
        .or_else(|| candidate.and_then(|candidate| candidate.pairing_session_id.clone()));
    Ok(Command::PairConnect {
        connect,
        code,
        name,
        expected_peer_id,
        expected_session_id,
        intent,
    })
}

fn is_pair_code(value: &str) -> bool {
    !value.contains(':') && normalize_pairing_code(value).is_some()
}

fn normalize_join_positional(
    address: Option<String>,
    join_code: Option<String>,
) -> (Option<String>, Option<String>) {
    if join_code.is_none() && address.as_deref().is_some_and(is_pair_code) {
        (None, address)
    } else {
        (address, join_code)
    }
}

async fn resolve_pair_join_or_discover(
    address: Option<String>,
    join_code: Option<String>,
    connect: Option<String>,
    code: Option<String>,
    code_stdin: bool,
    json: bool,
) -> Result<PairJoinTarget, String> {
    if address.is_some() || connect.is_some() {
        let (connect, code) = resolve_pair_join(address, join_code, connect, code, code_stdin)?;
        return Ok(PairJoinTarget {
            connect,
            code,
            candidate: None,
        });
    }
    if join_code.is_some() && code.is_some() {
        return Err("provide exactly one pairing code source".to_owned());
    }
    let code = resolve_pair_code(join_code.or(code), code_stdin)?;
    let candidate = discover_pairing_candidate(json).await?;
    let connect = candidate.address.to_string();
    Ok(PairJoinTarget {
        connect,
        code,
        candidate: Some(candidate),
    })
}

fn pairing_candidate(peer: &Discovered) -> Option<PairingCandidate> {
    let announcement = &peer.announcement;
    if !announcement.pairing_active
        || announcement.pair_port == 0
        || announcement.pairing_expires_in_secs == Some(0)
    {
        return None;
    }
    let peer_id = announcement.peer_id;
    let peer_hex = hex(&peer_id.0);
    let name = announcement.name.trim();
    Some(PairingCandidate {
        peer_id,
        pairing_session_id: announcement.pairing_session_id.clone(),
        network_id: announcement
            .network_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        name: if name.is_empty() {
            short_id(&peer_hex).to_owned()
        } else {
            name.to_owned()
        },
        address: SocketAddr::new(peer.address.ip(), announcement.pair_port),
    })
}

fn pairing_candidates(peers: &[Discovered]) -> Vec<PairingCandidate> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for peer in peers {
        let Some(candidate) = pairing_candidate(peer) else {
            continue;
        };
        let peer_hex = hex(&candidate.peer_id.0);
        if seen.insert(peer_hex) {
            candidates.push(candidate);
        }
    }
    candidates
}

fn pairing_candidate_lines(candidates: &[PairingCandidate]) -> Vec<String> {
    candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| {
            let peer_hex = hex(&candidate.peer_id.0);
            format!(
                "{}. {}  pair {}  {}",
                index + 1,
                candidate.name,
                candidate.address,
                short_id(&peer_hex)
            )
        })
        .collect()
}

fn choose_pairing_candidate<'a>(
    candidates: &'a [PairingCandidate],
    selection: Option<&str>,
) -> Result<&'a PairingCandidate, String> {
    match candidates {
        [] => Err(
            "no device is showing a pairing code; run `limina pair start` on the other device or pass an address"
                .to_owned(),
        ),
        [candidate] if selection.is_none() => Ok(candidate),
        _ => {
            let selection = selection.ok_or_else(|| {
                format!(
                    "multiple devices are showing a pairing code; choose one:\n{}\nuse `limina pair join <ADDRESS> <CODE>` or select a device",
                    pairing_candidate_lines(candidates).join("\n")
                )
            })?;
            let index = selection
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|index| (1..=candidates.len()).contains(index))
                .ok_or_else(|| {
                    format!(
                        "choose a device number from 1 to {}",
                        candidates.len()
                    )
                })?;
            Ok(&candidates[index - 1])
        }
    }
}

async fn discover_pairing_candidate(json: bool) -> Result<PairingCandidate, String> {
    let peers = discover_pairing_peers().await?;
    let candidates = pairing_candidates(&peers);
    if candidates.len() > 1 && json {
        return Err(format!(
            "multiple devices are showing a pairing code; pass an address:\n{}",
            pairing_candidate_lines(&candidates).join("\n")
        ));
    }
    let selected = if candidates.len() > 1 {
        for line in pairing_candidate_lines(&candidates) {
            eprintln!("{line}");
        }
        print!("choose device [1-{}]: ", candidates.len());
        std::io::stdout()
            .flush()
            .map_err(|err| format!("cannot write pairing prompt: {err}"))?;
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|err| format!("cannot read pairing selection: {err}"))?;
        choose_pairing_candidate(&candidates, Some(&line))?
    } else {
        choose_pairing_candidate(&candidates, None)?
    };
    Ok(selected.clone())
}

async fn discover_pairing_peers() -> Result<Vec<Discovered>, String> {
    let filter = InterfaceFilter::from_env();
    let udp = limina_discovery::discover_stream_with(
        DiscoverOptions {
            timeout: PAIR_DISCOVERY_TIMEOUT,
            target: None,
            filter: filter.clone(),
        },
        |_peer| limina_discovery::DiscoveryControl::Continue,
    );
    let mdns = limina_discovery::mdns::discover(PAIR_DISCOVERY_TIMEOUT, &filter);
    let (udp_result, mdns_result) = tokio::join!(udp, mdns);
    merge_pair_discovery(
        udp_result.map_err(|err| err.to_string()),
        mdns_result.map_err(|err| err.to_string()),
    )
}

fn merge_pair_discovery(
    udp: Result<Vec<Discovered>, String>,
    mdns: Result<Vec<Discovered>, String>,
) -> Result<Vec<Discovered>, String> {
    match (udp, mdns) {
        (Ok(mut peers), Ok(mdns_peers)) => {
            let _ = limina_discovery::mdns::merge_discovered(&mut peers, mdns_peers);
            Ok(peers)
        }
        (Ok(peers), Err(_)) => Ok(peers),
        (Err(_), Ok(peers)) => Ok(peers),
        (Err(udp_err), Err(mdns_err)) => Err(format!(
            "pairing discovery failed (udp: {udp_err}; mdns: {mdns_err})"
        )),
    }
}

fn resolve_pair_join(
    address: Option<String>,
    join_code: Option<String>,
    connect: Option<String>,
    code: Option<String>,
    code_stdin: bool,
) -> Result<(String, String), String> {
    let address = match (address, connect) {
        (Some(address), None) | (None, Some(address)) => address,
        (Some(_), Some(_)) => {
            return Err("provide either a positional address or --connect, not both".to_owned());
        }
        (None, None) => return Err("pair join requires an address".to_owned()),
    };
    if join_code.is_some() && code.is_some() {
        return Err("provide exactly one pairing code source".to_owned());
    }
    let code = resolve_pair_code(join_code.or(code), code_stdin)?;
    let address = default_pair_address(&address)?;
    Ok((address, code))
}

fn default_pair_address(address: &str) -> Result<String, String> {
    normalize_pairing_address(address, DEFAULT_PAIR_PORT).map_err(|err| match err {
        AddressNormalizeError::Empty => "pairing address must not be empty".to_owned(),
        AddressNormalizeError::MissingHost => {
            format!("invalid pairing address {address:?}: missing host")
        }
        AddressNormalizeError::MissingClosingBracket => {
            format!("invalid pairing address {address:?}: missing ']'")
        }
        AddressNormalizeError::InvalidPort => format!(
            "invalid pairing address {address:?}: port must be a number between 1 and 65535"
        ),
        AddressNormalizeError::InvalidAddress => {
            format!("invalid pairing address {address:?}: invalid format")
        }
    })
}

fn resolve_pair_code(code: Option<String>, code_stdin: bool) -> Result<String, String> {
    let raw = match (code, code_stdin) {
        (Some(code), false) => code,
        (None, true) => {
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|err| format!("cannot read pairing code from stdin: {err}"))?;
            let code = line.trim();
            if code.is_empty() {
                return Err("stdin contained no pairing code".to_owned());
            }
            code.to_owned()
        }
        _ => return Err("provide exactly one of --code or --code-stdin".to_owned()),
    };
    normalize_pairing_code(&raw)
        .ok_or_else(|| "pairing code must contain exactly 8 digits".to_owned())
}

fn pair_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    if json {
        return json_or_fail(&serde_json::json!({
            "active": status.pairing_active,
            "pairing": status.pairing,
            "result": status.pairing_result,
            "error": status.pairing_error,
        }));
    }
    println!(
        "pairing: {}",
        if status.pairing_active {
            "active"
        } else {
            "idle"
        }
    );
    if let Some(pairing) = status.pairing.as_ref() {
        println!("code:    {}", pairing.code);
        println!("address: {}", pairing_address(&pairing.address));
        println!("single use: yes");
    }
    if let Some(result) = status.pairing_result.as_deref() {
        println!("result:  {result}");
    }
    if let Some(error) = status.pairing_error.as_deref() {
        println!("error:   {error}");
    }
    ExitCode::SUCCESS
}

fn send_pair_start(socket: &Path, command: &Command, wait: bool, json: bool) -> ExitCode {
    let reply = match send(socket, command) {
        Ok(reply) if reply.ok => reply,
        Ok(reply) => return fail_reply_for(&reply, json),
        Err(err) => return fail_for(json, err),
    };
    if json {
        if !wait {
            return match serde_json::to_string_pretty(&reply) {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(err) => fail_json(format!("json reply: {err}")),
            };
        }
        let start = match serde_json::to_value(&reply) {
            Ok(value) => value,
            Err(err) => return fail_json(format!("json reply: {err}")),
        };
        let pairing = reply
            .status
            .as_ref()
            .and_then(|status| status.pairing.clone());
        return wait_for_pairing_json(socket, &start, &pairing);
    }
    match pair_start_lines(&reply) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
        }
        Err(err) => return fail(err),
    }
    if wait {
        wait_for_pairing(socket)
    } else {
        ExitCode::SUCCESS
    }
}

fn pair_wait_success_value(
    start: &serde_json::Value,
    pairing: &Option<limina_ipc::PairingInfo>,
    result: &str,
    status: &limina_ipc::Status,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "start": start,
        "pairing": pairing,
        "result": result,
        "error": null,
        "status": status,
    })
}

fn pair_wait_failure_value(
    start: &serde_json::Value,
    pairing: &Option<limina_ipc::PairingInfo>,
    error: &str,
    status: Option<&limina_ipc::Status>,
) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "start": start,
        "pairing": pairing,
        "result": null,
        "error": error,
        "message": error,
        "status": status,
    })
}

fn wait_for_pairing_json(
    socket: &Path,
    start: &serde_json::Value,
    pairing: &Option<limina_ipc::PairingInfo>,
) -> ExitCode {
    let deadline = Instant::now() + Duration::from_secs(150);
    let mut last_status: Option<limina_ipc::Status> = None;
    loop {
        match send(socket, &Command::Status) {
            Ok(reply) if reply.ok => {
                let Some(status) = reply.status else {
                    return fail_json_value(&pair_wait_failure_value(
                        start,
                        pairing,
                        "daemon returned no status",
                        last_status.as_ref(),
                    ));
                };
                if !status.pairing_active {
                    if let Some(result) = status.pairing_result.as_deref() {
                        return json_or_fail(&pair_wait_success_value(
                            start, pairing, result, &status,
                        ));
                    }
                    if let Some(error) = status.pairing_error.as_deref() {
                        return fail_json_value(&pair_wait_failure_value(
                            start,
                            pairing,
                            error,
                            Some(&status),
                        ));
                    }
                    return fail_json_value(&pair_wait_failure_value(
                        start,
                        pairing,
                        "pairing ended without a result",
                        Some(&status),
                    ));
                }
                last_status = Some(status);
            }
            Ok(reply) => {
                let message = if reply.message.is_empty() {
                    "status request failed".to_owned()
                } else {
                    reply.message.clone()
                };
                let mut value =
                    pair_wait_failure_value(start, pairing, &message, last_status.as_ref());
                if let Some(object) = value.as_object_mut()
                    && let Ok(reply_value) = serde_json::to_value(&reply)
                {
                    object.insert("status_reply".to_owned(), reply_value);
                }
                return fail_json_value(&value);
            }
            Err(err) => {
                return fail_json_value(&pair_wait_failure_value(
                    start,
                    pairing,
                    &err,
                    last_status.as_ref(),
                ));
            }
        }
        if Instant::now() >= deadline {
            return fail_json_value(&pair_wait_failure_value(
                start,
                pairing,
                "timed out waiting for pairing result",
                last_status.as_ref(),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_pairing(socket: &Path) -> ExitCode {
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        match fetch_status(socket) {
            Ok(status) if !status.pairing_active => {
                if let Some(result) = status.pairing_result.as_deref() {
                    println!("result: {result}");
                    return ExitCode::SUCCESS;
                }
                if let Some(error) = status.pairing_error.as_deref() {
                    return fail(error);
                }
                return fail("pairing ended without a result");
            }
            Ok(_) => {}
            Err(err) => return fail(err),
        }
        if Instant::now() >= deadline {
            return fail("timed out waiting for pairing result");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn pair_start_lines(reply: &Reply) -> Result<Vec<String>, String> {
    let local_lan = reply
        .status
        .as_ref()
        .and_then(|status| status.pairing.as_ref())
        .and_then(|info| detect_local_lan_ip(&info.address));
    pair_start_lines_with_lan(reply, local_lan)
}

fn pair_start_lines_with_lan(
    reply: &Reply,
    local_lan: Option<IpAddr>,
) -> Result<Vec<String>, String> {
    let info = reply
        .status
        .as_ref()
        .and_then(|status| status.pairing.as_ref())
        .ok_or_else(|| "daemon returned no pairing details".to_owned())?;
    let mut lines = vec![
        format!("code:    {}", info.code),
        format!("address: {}", pairing_address(&info.address)),
    ];
    if let Some((local_address, join_command)) =
        pair_join_hint(&info.address, &info.code, local_lan)
    {
        lines.push(format!("local address: {local_address}"));
        lines.push(format!("join:    {join_command}"));
    }
    lines.push("single use: yes".to_owned());
    if let Some(network) = info.network_name.as_deref() {
        lines.push(format!("network: {network}"));
    } else if let Some(network) = info.network_id.as_deref() {
        lines.push(format!("network: {network}"));
    }
    if let Some(seconds) = info.expires_at_unix_ms.map(|expires| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        expires.saturating_sub(now) / 1000
    }) {
        lines.push(format!("expires: {seconds}s"));
    }
    if let Some(source) = info.source.as_deref() {
        lines.push(format!("source:  {source}"));
    }
    Ok(lines)
}

fn pair_join_hint(
    address: &str,
    code: &str,
    local_lan: Option<IpAddr>,
) -> Option<(String, String)> {
    let address: SocketAddr = address.parse().ok()?;
    let ip = if address.ip().is_unspecified() {
        let local = local_lan?;
        if local.is_ipv4() != address.is_ipv4() {
            return None;
        }
        local
    } else {
        address.ip()
    };
    let local_address = SocketAddr::new(ip, address.port()).to_string();
    Some((local_address, format!("limina pair join {code}")))
}

fn detect_local_lan_ip(address: &str) -> Option<IpAddr> {
    let listener: SocketAddr = address.parse().ok()?;
    if !listener.ip().is_unspecified() {
        return Some(listener.ip());
    }
    let ipv6 = listener.is_ipv6();
    local_interface_addresses(ipv6)
        .into_iter()
        .next()
        .or_else(|| route_local_ip(ipv6))
}

#[cfg(not(target_os = "windows"))]
fn local_interface_addresses(ipv6: bool) -> Vec<IpAddr> {
    let filter = limina_discovery::InterfaceFilter::from_env();
    if ipv6 {
        let output = match std::process::Command::new("ip")
            .args(["-o", "-6", "addr", "show"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return Vec::new(),
        };
        let text = String::from_utf8_lossy(&output.stdout);
        parse_ipv6_interface_addresses(&text, &filter)
    } else {
        limina_discovery::interface_addresses()
            .into_iter()
            .filter(|interface| {
                filter.allows_any(
                    std::iter::once(interface.name.as_str())
                        .chain(interface.aliases.iter().map(String::as_str)),
                )
            })
            .map(|interface| IpAddr::V4(interface.address))
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
            .collect()
    }
}

#[cfg(target_os = "windows")]
fn local_interface_addresses(_ipv6: bool) -> Vec<IpAddr> {
    Vec::new()
}

#[cfg(not(target_os = "windows"))]
fn parse_ipv6_interface_addresses(
    output: &str,
    filter: &limina_discovery::InterfaceFilter,
) -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let _index = fields.next();
        let Some(raw_name) = fields.next() else {
            continue;
        };
        let name = raw_name
            .trim_end_matches(':')
            .split('@')
            .next()
            .unwrap_or_default()
            .trim_end_matches('\\');
        if name.is_empty() || !filter.allows_any(std::iter::once(name)) {
            continue;
        }
        let fields: Vec<&str> = fields.collect();
        let Some(inet6) = fields.iter().position(|field| *field == "inet6") else {
            continue;
        };
        let Some(token) = fields.get(inet6 + 1) else {
            continue;
        };
        let Some((address, _prefix)) = token.split_once('/') else {
            continue;
        };
        let Ok(address) = address.parse::<std::net::Ipv6Addr>() else {
            continue;
        };
        if address.is_unspecified()
            || address.is_loopback()
            || (address.segments()[0] & 0xffc0) == 0xfe80
        {
            continue;
        }
        addresses.push(IpAddr::V6(address));
    }
    addresses
}

fn route_local_ip(ipv6: bool) -> Option<IpAddr> {
    if ipv6 {
        let socket = UdpSocket::bind("[::]:0").ok()?;
        socket.connect("[2001:4860:4860::8888]:53").ok()?;
        let ip = socket.local_addr().ok()?.ip();
        (!ip.is_unspecified() && !ip.is_loopback() && ip.is_ipv6()).then_some(ip)
    } else {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        let ip = socket.local_addr().ok()?.ip();
        (!ip.is_unspecified() && !ip.is_loopback() && ip.is_ipv4()).then_some(ip)
    }
}

fn pairing_address(address: &str) -> String {
    for prefix in ["0.0.0.0:", "[::]:"] {
        if let Some(port) = address.strip_prefix(prefix) {
            return format!("port {port} (enter this host's address)");
        }
    }
    address.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CommandLine};
    use crate::test_support::{parse_cli, peer};
    use clap::Parser;
    use limina_ipc::{PairingInfo, Status};

    #[test]
    fn parses_pair_commands() {
        assert!(matches!(
            parse_cli(&["limina", "pair", "start"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    listen: None,
                    wait: false,
                    json: false,
                    ..
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "start", "--listen", "127.0.0.1:0"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    listen: Some(listen),
                    wait: false,
                    json: false,
                    ..
                }),
                ..
            } if listen == "127.0.0.1:0"
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "cancel"]),
            CommandLine::Pair {
                action: Some(PairCommand::Cancel { json: false }),
                ..
            }
        ));
        assert!(resolve_pair_code(None, false).is_err());
        assert!(resolve_pair_code(Some("12345678".to_owned()), true).is_err());
        assert_eq!(
            resolve_pair_code(Some("12345678".to_owned()), false).expect("code"),
            "12345678"
        );
    }

    #[test]
    fn parses_join_positional_and_flag_forms() {
        let CommandLine::Pair {
            action:
                Some(PairCommand::Join {
                    address,
                    join_code,
                    connect: flag_connect,
                    code: flag_code,
                    code_stdin,
                    name: None,
                    json: false,
                    ..
                }),
            ..
        } = parse_cli(&["limina", "pair", "join", "192.0.2.20", "12345678"])
        else {
            panic!("pair join positional");
        };
        assert_eq!(address.as_deref(), Some("192.0.2.20"));
        assert_eq!(join_code.as_deref(), Some("12345678"));
        assert_eq!(flag_connect, None);
        assert_eq!(flag_code, None);
        assert!(!code_stdin);
        assert_eq!(
            resolve_pair_join(address, join_code, flag_connect, flag_code, code_stdin)
                .expect("positional join"),
            ("192.0.2.20:29382".to_owned(), "12345678".to_owned())
        );

        let CommandLine::Pair {
            action:
                Some(PairCommand::Join {
                    address,
                    join_code,
                    connect: flag_connect,
                    code: flag_code,
                    code_stdin,
                    name: Some(name),
                    json,
                    ..
                }),
            ..
        } = parse_cli(&[
            "limina",
            "pair",
            "join",
            "--connect",
            "192.0.2.20:9999",
            "--code",
            "87654321",
            "--name",
            "laptop",
            "--json",
        ])
        else {
            panic!("pair join flags");
        };
        assert_eq!(address, None);
        assert_eq!(join_code, None);
        assert_eq!(flag_connect.as_deref(), Some("192.0.2.20:9999"));
        assert_eq!(flag_code.as_deref(), Some("87654321"));
        assert_eq!(name, "laptop");
        assert!(json);
        assert_eq!(
            resolve_pair_join(address, join_code, flag_connect, flag_code, code_stdin)
                .expect("flag join"),
            ("192.0.2.20:9999".to_owned(), "87654321".to_owned())
        );

        assert_eq!(
            default_pair_address("192.0.2.20").expect("host default port"),
            "192.0.2.20:29382"
        );
        assert_eq!(
            default_pair_address("[::1]").expect("ipv6 default port"),
            "[::1]:29382"
        );
        assert_eq!(
            default_pair_address("[::1]:9999").expect("ipv6 explicit port"),
            "[::1]:9999"
        );
        assert!(default_pair_address("192.0.2.20:").is_err());
    }

    #[test]
    fn normalizes_forgiving_pairing_codes_and_addresses() {
        assert_eq!(
            resolve_pair_code(Some("1234 - - - 5678".to_owned()), false).expect("delimited code"),
            "12345678"
        );
        assert_eq!(
            resolve_pair_code(Some("１２３４　５６７８".to_owned()), false)
                .expect("fullwidth code"),
            "12345678"
        );
        assert_eq!(
            resolve_pair_code(Some("1234·5678".to_owned()), false).expect("dot code"),
            "12345678"
        );
        assert!(resolve_pair_code(Some("1234567".to_owned()), false).is_err());
        assert!(resolve_pair_code(Some("1234 567a".to_owned()), false).is_err());
        assert!(resolve_pair_code(Some("123456789".to_owned()), false).is_err());

        for (raw, expected) in [
            ("limina://192.0.2.20/", "192.0.2.20:29382"),
            ("HTTP://192.0.2.20:7420/", "192.0.2.20:7420"),
            ("192．0．2．20：7420", "192.0.2.20:7420"),
            ("2001:db8::1", "[2001:db8::1]:29382"),
            ("[::1]", "[::1]:29382"),
        ] {
            assert_eq!(
                default_pair_address(raw).expect("normalized address"),
                expected,
                "raw: {raw:?}"
            );
        }
        for raw in [
            "",
            "[::1",
            "192.0.2.20:",
            "192.0.2.20:0",
            "192.0.2.20:70000",
        ] {
            assert!(default_pair_address(raw).is_err(), "raw: {raw:?}");
        }

        assert!(is_pair_code("1234 5678"));
        assert!(is_pair_code("１２３４　５６７８"));
        assert!(!is_pair_code("1234-567"));
        assert!(!is_pair_code("192.0.2.20:29382"));
        assert!(!is_pair_code("limina://192.0.2.20:29382"));
        assert!(!is_pair_code("[::1]:29382"));
        assert!(!is_pair_code("1234:5678"));
        assert_eq!(
            normalize_join_positional(Some("1234:5678".to_owned()), None),
            (Some("1234:5678".to_owned()), None)
        );
        assert_eq!(
            normalize_join_positional(Some("1234 - - - 5678".to_owned()), None),
            (None, Some("1234 - - - 5678".to_owned()))
        );
        assert_eq!(
            normalize_join_positional(Some("１２３４　５６７８".to_owned()), None),
            (None, Some("１２３４　５６７８".to_owned()))
        );
        assert_eq!(
            normalize_join_positional(Some("limina://192.0.2.20:29382/".to_owned()), None),
            (Some("limina://192.0.2.20:29382/".to_owned()), None)
        );
        assert_eq!(
            normalize_join_positional(Some("[::1]:29382".to_owned()), None),
            (Some("[::1]:29382".to_owned()), None)
        );
    }

    #[test]
    fn top_level_pair_flags_are_rejected() {
        use clap::Parser;
        for args in [
            vec![
                "limina",
                "pair",
                "--connect",
                "192.0.2.20:29382",
                "--code",
                "12345678",
            ],
            vec!["limina", "pair", "--code", "87654321", "--name", "desk"],
        ] {
            assert!(
                Cli::try_parse_from(args).is_err(),
                "legacy top-level pair flags must be rejected"
            );
        }
    }

    #[test]
    fn pair_discovery_merges_udp_and_mdns_and_dedups() {
        let session_id = "fedcba9876543210fedcba9876543210";
        let mut announcement =
            limina_discovery::Announcement::node(peer(2), "desk", 29381).with_pair_port(29382);
        announcement.pairing_active = true;
        announcement.pairing_session_id = Some(session_id.to_owned());
        let udp = Discovered {
            announcement: announcement.clone(),
            address: "192.0.2.20:29383".parse().expect("udp source"),
        };
        let mdns_duplicate = Discovered {
            announcement: announcement.clone(),
            address: "192.0.2.20:5353".parse().expect("mdns source"),
        };
        let mut other = Discovered {
            announcement: limina_discovery::Announcement::node(peer(3), "tablet", 29381)
                .with_pair_port(29384),
            address: "192.0.2.21:5353".parse().expect("mdns other"),
        };
        other.announcement.pairing_active = true;
        other.announcement.pairing_expires_in_secs = Some(30);
        let peers = merge_pair_discovery(Ok(vec![udp]), Ok(vec![mdns_duplicate, other]))
            .expect("merged pairing peers");
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].address, "192.0.2.20:29383".parse().unwrap());
        assert_eq!(peers[1].address, "192.0.2.21:5353".parse().unwrap());
        let candidates = pairing_candidates(&peers);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].peer_id, peer(2));
        assert_eq!(
            candidates[0].pairing_session_id.as_deref(),
            Some(session_id)
        );
        assert_eq!(candidates[0].address, "192.0.2.20:29382".parse().unwrap());
        assert_eq!(candidates[1].peer_id, peer(3));
        assert_eq!(candidates[1].address, "192.0.2.21:29384".parse().unwrap());
    }

    #[test]
    fn pair_discovery_tolerates_one_source_failure_and_reports_both() {
        let peer = Discovered {
            announcement: limina_discovery::Announcement::node(peer(2), "desk", 29381)
                .with_pair_port(29382),
            address: "192.0.2.20:5353".parse().expect("mdns source"),
        };
        assert_eq!(
            merge_pair_discovery(Err("udp down".to_owned()), Ok(vec![peer.clone()]))
                .expect("mdns fallback"),
            vec![peer.clone()]
        );
        assert_eq!(
            merge_pair_discovery(Ok(vec![peer.clone()]), Err("mdns down".to_owned()))
                .expect("udp fallback"),
            vec![peer]
        );
        let error = merge_pair_discovery(Err("udp down".to_owned()), Err("mdns down".to_owned()))
            .expect_err("both failed");
        assert!(error.contains("pairing discovery failed"));
        assert!(error.contains("udp down"));
        assert!(error.contains("mdns down"));
    }

    #[test]
    fn pair_connect_preserves_discovered_identity_and_intent() {
        let network_id = "0123456789abcdef0123456789abcdef";
        let session_id = "fedcba9876543210fedcba9876543210";
        let mut announcement =
            limina_discovery::Announcement::node(peer(2), "desk", 29381).with_pair_port(29382);
        announcement.pairing_active = true;
        announcement.pairing_expires_in_secs = Some(30);
        announcement.pairing_session_id = Some(session_id.to_owned());
        announcement.network_id = Some(network_id.to_owned());
        announcement.network_name = Some("home".to_owned());
        let peers = vec![Discovered {
            announcement,
            address: "192.0.2.20:29383".parse().expect("address"),
        }];
        let candidates = pairing_candidates(&peers);
        let candidate = &candidates[0];
        assert_eq!(candidate.peer_id, peer(2));
        assert_eq!(candidate.pairing_session_id.as_deref(), Some(session_id));
        assert_eq!(candidate.network_id.as_deref(), Some(network_id));
        let command = build_pair_connect_request(
            candidate.address.to_string(),
            "12345678".to_owned(),
            None,
            PairConnectOptions::default(),
            Some(candidate),
        )
        .expect("pair connect request");
        assert_eq!(
            command,
            Command::PairConnect {
                connect: "192.0.2.20:29382".to_owned(),
                code: "12345678".to_owned(),
                name: None,
                expected_peer_id: Some(peer(2)),
                expected_session_id: Some(session_id.to_owned()),
                intent: PairingTarget::JoinActiveNetwork {
                    network_id: network_id.to_owned(),
                },
            }
        );
    }

    #[test]
    fn pair_connect_flags_override_and_validate_intent() {
        let network_id = "0123456789abcdef0123456789abcdef";
        let session_id = "fedcba9876543210fedcba9876543210";
        let mut announcement =
            limina_discovery::Announcement::node(peer(2), "desk", 29381).with_pair_port(29382);
        announcement.pairing_active = true;
        announcement.pairing_session_id = Some(session_id.to_owned());
        announcement.network_id = Some(network_id.to_owned());
        let peers = vec![Discovered {
            announcement,
            address: "192.0.2.20:29383".parse().expect("address"),
        }];
        let candidate = pairing_candidates(&peers).remove(0);

        let auto = build_pair_connect_request(
            candidate.address.to_string(),
            "12345678".to_owned(),
            Some("laptop".to_owned()),
            PairConnectOptions {
                intent: Some(PairIntentArg::Auto),
                ..PairConnectOptions::default()
            },
            Some(&candidate),
        )
        .expect("auto intent");
        assert_eq!(
            auto,
            Command::PairConnect {
                connect: "192.0.2.20:29382".to_owned(),
                code: "12345678".to_owned(),
                name: Some("laptop".to_owned()),
                expected_peer_id: Some(peer(2)),
                expected_session_id: Some(session_id.to_owned()),
                intent: PairingTarget::Auto,
            }
        );

        let explicit = build_pair_connect_request(
            "192.0.2.30:29382".to_owned(),
            "12345678".to_owned(),
            None,
            PairConnectOptions {
                intent: Some(PairIntentArg::JoinActive),
                network_id: Some(network_id.to_owned()),
                expected_peer_id: Some(peer(3)),
                expected_session_id: Some("explicit-session".to_owned()),
                ..PairConnectOptions::default()
            },
            None,
        )
        .expect("explicit expectations");
        assert_eq!(
            explicit,
            Command::PairConnect {
                connect: "192.0.2.30:29382".to_owned(),
                code: "12345678".to_owned(),
                name: None,
                expected_peer_id: Some(peer(3)),
                expected_session_id: Some("explicit-session".to_owned()),
                intent: PairingTarget::JoinActiveNetwork {
                    network_id: network_id.to_owned(),
                },
            }
        );

        let missing_network = build_pair_connect_request(
            "192.0.2.30:29382".to_owned(),
            "12345678".to_owned(),
            None,
            PairConnectOptions {
                intent: Some(PairIntentArg::JoinActive),
                ..PairConnectOptions::default()
            },
            None,
        )
        .expect_err("join-active needs a network id");
        assert!(missing_network.contains("--network-id"));

        let missing_name = build_pair_connect_request(
            "192.0.2.30:29382".to_owned(),
            "12345678".to_owned(),
            None,
            PairConnectOptions {
                intent: Some(PairIntentArg::CreateNew),
                ..PairConnectOptions::default()
            },
            None,
        )
        .expect_err("create-new needs a network name");
        assert!(missing_name.contains("--network-name"));

        let created = build_pair_connect_request(
            "192.0.2.30:29382".to_owned(),
            "12345678".to_owned(),
            None,
            PairConnectOptions {
                intent: Some(PairIntentArg::CreateNew),
                network_name: Some(" Studio ".to_owned()),
                ..PairConnectOptions::default()
            },
            None,
        )
        .expect("create-new intent");
        assert_eq!(
            created,
            Command::PairConnect {
                connect: "192.0.2.30:29382".to_owned(),
                code: "12345678".to_owned(),
                name: None,
                expected_peer_id: None,
                expected_session_id: None,
                intent: PairingTarget::CreateNewNetwork {
                    name: "Studio".to_owned(),
                },
            }
        );
    }

    #[test]
    fn joins_with_code_only_and_chooses_a_unique_pairing_device() {
        assert_eq!(
            normalize_join_positional(Some("12345678".to_owned()), None),
            (None, Some("12345678".to_owned()))
        );
        assert_eq!(
            normalize_join_positional(Some("192.0.2.20".to_owned()), None),
            (Some("192.0.2.20".to_owned()), None)
        );
        let mut first =
            limina_discovery::Announcement::node(peer(2), "desk", 29381).with_pair_port(29382);
        first.pairing_active = true;
        first.pairing_expires_in_secs = Some(30);
        let mut second =
            limina_discovery::Announcement::node(peer(3), "tablet", 29381).with_pair_port(29384);
        second.pairing_active = true;
        second.pairing_expires_in_secs = Some(30);
        let peers = vec![
            Discovered {
                announcement: first.clone(),
                address: "192.0.2.20:29383".parse().expect("address"),
            },
            Discovered {
                announcement: first,
                address: "198.51.100.20:29383".parse().expect("duplicate address"),
            },
            Discovered {
                announcement: second,
                address: "192.0.2.21:29383".parse().expect("address"),
            },
        ];
        let candidates = pairing_candidates(&peers);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].name, "desk");
        assert_eq!(candidates[0].address, "192.0.2.20:29382".parse().unwrap());
        assert_eq!(
            choose_pairing_candidate(&candidates[..1], None)
                .expect("unique")
                .address,
            "192.0.2.20:29382".parse().unwrap()
        );
        let err = choose_pairing_candidate(&candidates, None).expect_err("multiple");
        assert!(err.contains("desk"));
        assert!(err.contains("tablet"));
        assert_eq!(
            choose_pairing_candidate(&candidates, Some("2"))
                .expect("second")
                .address,
            "192.0.2.21:29384".parse().unwrap()
        );
        assert!(choose_pairing_candidate(&candidates, Some("3")).is_err());
        assert!(pairing_candidates(&[]).is_empty());
        assert!(
            choose_pairing_candidate(&[], None)
                .expect_err("missing code")
                .contains("pair start")
        );
    }

    #[test]
    fn pair_start_lines_include_code_and_address() {
        let reply = Reply::ok(
            "pairing code 12345678",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "127.0.0.1:29382".to_owned(),
                    network_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
                    network_name: Some("home".to_owned()),
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let lines = pair_start_lines(&reply).expect("pairing lines");
        assert!(lines.iter().any(|line| line.contains("12345678")));
        assert!(lines.iter().any(|line| line.contains("127.0.0.1:29382")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("limina pair join 12345678"))
        );
        assert!(lines.iter().any(|line| line.contains("home")));
        assert!(lines.iter().any(|line| line.contains("single use")));
        let reply = Reply::ok("pairing", Some(Status::default()));
        assert!(pair_start_lines(&reply).is_err());

        let wildcard = Reply::ok(
            "pairing",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "0.0.0.0:29382".to_owned(),
                    network_id: None,
                    network_name: Some("New network".to_owned()),
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let lines = pair_start_lines(&wildcard).expect("wildcard lines");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("enter this host's address"))
        );
        assert!(!lines.iter().any(|line| line.contains("0.0.0.0")));

        let lan = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 50));
        let lines = pair_start_lines_with_lan(&wildcard, Some(lan)).expect("wildcard LAN lines");
        assert!(
            lines
                .iter()
                .any(|line| line == "local address: 192.0.2.50:29382")
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("limina pair join 12345678"))
        );

        let without_lan = pair_start_lines_with_lan(&wildcard, None).expect("no LAN lines");
        assert!(
            !without_lan
                .iter()
                .any(|line| line.contains("limina pair join"))
        );

        let nondefault_port = Reply::ok(
            "pairing",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "192.0.2.50:9000".to_owned(),
                    network_id: None,
                    network_name: None,
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let lines = pair_start_lines_with_lan(&nondefault_port, None).expect("nondefault port");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("limina pair join 12345678"))
        );

        let ipv6_wildcard = Reply::ok(
            "pairing",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "[::]:29382".to_owned(),
                    network_id: None,
                    network_name: None,
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let mismatched = pair_start_lines_with_lan(&ipv6_wildcard, Some(lan))
            .expect("IPv4 LAN on IPv6 wildcard");
        assert!(
            !mismatched
                .iter()
                .any(|line| line.contains("limina pair join"))
        );
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
        let ipv6_lines =
            pair_start_lines_with_lan(&ipv6_wildcard, Some(ipv6)).expect("IPv6 wildcard LAN");
        assert!(
            ipv6_lines
                .iter()
                .any(|line| line == "local address: [2001:db8::1]:29382")
        );
        assert!(
            ipv6_lines
                .iter()
                .any(|line| line.contains("limina pair join 12345678"))
        );
    }

    #[test]
    fn pair_wait_json_values_combine_start_and_outcome() {
        let start = serde_json::json!({
            "ok": true,
            "message": "pairing code 12345678",
            "status": {
                "pairing_active": true,
                "pairing": { "code": "12345678", "address": "127.0.0.1:29382" }
            }
        });
        let pairing = Some(PairingInfo {
            code: "12345678".to_owned(),
            address: "127.0.0.1:29382".to_owned(),
            network_id: None,
            network_name: None,
            expires_at_unix_ms: None,
            source: None,
            single_use: true,
        });
        let status = Status {
            pairing_active: false,
            pairing_result: Some("Device added".to_owned()),
            ..Status::default()
        };
        let success = pair_wait_success_value(&start, &pairing, "Device added", &status);
        assert_eq!(success["ok"], true);
        assert_eq!(success["start"], start);
        assert_eq!(success["pairing"]["code"], "12345678");
        assert_eq!(success["result"], "Device added");
        assert!(success["error"].is_null());
        assert_eq!(success["status"]["pairing_result"], "Device added");

        let failure =
            pair_wait_failure_value(&start, &pairing, "pairing code expired", Some(&status));
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["start"], start);
        assert_eq!(failure["pairing"]["code"], "12345678");
        assert!(failure["result"].is_null());
        assert_eq!(failure["error"], "pairing code expired");
        assert_eq!(failure["message"], "pairing code expired");
        assert_eq!(failure["status"]["pairing_result"], "Device added");
    }

    #[test]
    fn parses_pair_intent_and_expectation_flags() {
        let network_id = "0123456789abcdef0123456789abcdef";
        let peer_hex = hex(&[0xab; 16]);
        let session_id = "fedcba9876543210fedcba9876543210";
        let CommandLine::Pair {
            action:
                Some(PairCommand::Join {
                    intent,
                    network_id: parsed_network_id,
                    expected_peer_id,
                    expected_session_id,
                    ..
                }),
            ..
        } = parse_cli(&[
            "limina",
            "pair",
            "join",
            "192.0.2.20",
            "12345678",
            "--intent",
            "join-active",
            "--network-id",
            network_id,
            "--expected-peer-id",
            &peer_hex,
            "--expected-session-id",
            session_id,
        ])
        else {
            panic!("pair join intent flags");
        };
        assert_eq!(intent, Some(PairIntentArg::JoinActive));
        assert_eq!(parsed_network_id.as_deref(), Some(network_id));
        assert_eq!(expected_peer_id, Some(peer(0xab)));
        assert_eq!(expected_session_id.as_deref(), Some(session_id));

        let CommandLine::Pair {
            action: Some(PairCommand::Join {
                expected_peer_id, ..
            }),
            ..
        } = parse_cli(&[
            "limina",
            "pair",
            "join",
            "192.0.2.20",
            "1234 5678",
            "--expected-peer-id",
            "ABAB-ABAB:ABAB ABAB-ABAB:ABAB ABAB-ABAB",
        ])
        else {
            panic!("normalized expected peer id");
        };
        assert_eq!(expected_peer_id, Some(peer(0xab)));

        let CommandLine::Pair {
            action:
                Some(PairCommand::Start {
                    intent,
                    network_id,
                    network_name,
                    ..
                }),
            ..
        } = parse_cli(&[
            "limina",
            "pair",
            "start",
            "--intent",
            "create-new",
            "--network-name",
            "Home",
        ])
        else {
            panic!("pair start intent flags");
        };
        assert_eq!(intent, Some(PairIntentArg::CreateNew));
        assert_eq!(network_id, None);
        assert_eq!(network_name.as_deref(), Some("Home"));

        assert!(
            Cli::try_parse_from([
                "limina",
                "pair",
                "join",
                "192.0.2.20",
                "12345678",
                "--intent",
                "bogus"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "limina",
                "pair",
                "join",
                "192.0.2.20",
                "12345678",
                "--expected-peer-id",
                "not-hex"
            ])
            .is_err()
        );
    }
}
