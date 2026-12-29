use std::path::Path;
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

#[cfg(not(windows))]
use limina_discovery::firewall;
use limina_discovery::firewall::FirewallStatus;
use limina_ipc::{Status, Support, capability_matrix};

use crate::support::{fail, fetch_status};

pub(crate) fn diag_command(socket: Option<&Path>, json: bool) -> ExitCode {
    #[cfg(windows)]
    {
        diag_command_windows(socket, json)
    }
    #[cfg(not(windows))]
    {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".to_owned());
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".to_owned());
        let backend = bridge_backend_label(&desktop, &session);
        let status = socket.and_then(|socket| fetch_status(socket).ok());
        let firewall = firewall::probe(status.as_ref().map_or(0, |status| status.listen_port));
        let agent_state = unit_state(&["--user", "is-active", "limina-agent.service"]);
        let bridge_state = unit_state(&["--user", "is-active", "limina-bridge.service"]);
        let node_state = unit_state(&["is-active", "limina-system.service"]);
        let units = DiagUnits {
            agent: &agent_state,
            bridge: &bridge_state,
            node: &node_state,
        };
        let report = diag_report(
            &desktop,
            &session,
            backend,
            status.as_ref(),
            &units,
            &firewall,
        );
        let exit = diag_exit_code(status.as_ref());
        if json {
            match serde_json::to_string_pretty(&report) {
                Ok(text) => {
                    println!("{text}");
                    exit
                }
                Err(err) => fail(format!("diagnostics JSON: {err}")),
            }
        } else {
            println!("Limina diagnostics");
            println!("version:            {}", env!("LIMINA_VERSION_DISPLAY"));
            println!("desktop:            {desktop}");
            println!("session:            {session}");
            println!("bridge backend:     {backend}");
            println!(
                "control socket:     {}",
                if status.is_some() {
                    "reachable"
                } else {
                    "unavailable"
                }
            );
            println!("limina-agent.service: {agent_state}");
            println!("limina-bridge.service: {bridge_state}");
            println!("limina-system.service: {node_state}");
            println!("firewall:           {firewall}");
            print_capabilities();
            print_daemon_status(status.as_ref());
            exit
        }
    }
}

#[cfg(windows)]
fn diag_command_windows(socket: Option<&Path>, json: bool) -> ExitCode {
    let status = socket.and_then(|socket| fetch_status(socket).ok());
    let service = windows_service_state();
    let helpers = windows_helper_state();
    let session = limina_ipc::current_session_id()
        .map(|session| session.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let control_pipe = windows_control_pipe_kind(socket);
    let firewall = FirewallStatus::Unknown;
    let report = diag_report_windows(
        status.as_ref(),
        control_pipe,
        &service,
        &helpers,
        &session,
        &firewall,
    );
    let exit = diag_exit_code(status.as_ref());
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                println!("{text}");
                exit
            }
            Err(err) => fail(format!("diagnostics JSON: {err}")),
        }
    } else {
        println!("Limina diagnostics (Windows)");
        println!("version:            {}", env!("LIMINA_VERSION_DISPLAY"));
        println!(
            "control pipe:       {}",
            if status.is_some() {
                format!("reachable ({control_pipe})")
            } else {
                "unavailable (service or portable)".to_owned()
            }
        );
        println!("LiminaNode service: {service}");
        println!("limina-helper:      {helpers}");
        println!("Windows session:    {session}");
        println!("service pipe:       {}", limina_ipc::WINDOWS_PIPE_PATH);
        println!("portable pipe:      {}", limina_ipc::WINDOWS_USER_PIPE_PATH);
        println!("firewall:           {firewall}");
        print_capabilities();
        print_daemon_status(status.as_ref());
        exit
    }
}

fn peer_error_label(error: &limina_proto::LastPeerError) -> String {
    use limina_proto::PeerErrorCode;
    let reason = match error.code {
        PeerErrorCode::VersionMismatch => {
            "protocol version mismatch; update both nodes to compatible versions"
        }
        PeerErrorCode::NetworkMismatch => {
            "network mismatch; both devices must be on the same active network"
        }
        PeerErrorCode::CertificateMismatch => {
            "TLS certificate mismatch; the peer certificate is not the pinned one"
        }
        PeerErrorCode::Unauthenticated => "peer is not authenticated; pair the devices again",
        PeerErrorCode::UnknownFrame => "peer sent an unknown or invalid mesh frame",
        PeerErrorCode::TlsHandshake => {
            "TLS handshake failed; check certificates and network reachability"
        }
        PeerErrorCode::Protocol => "mesh protocol handshake failed",
    };
    let peer = error.peer_version.as_deref().unwrap_or("unknown");
    format!(
        "{reason} (peer version: {peer}, local version: {}, at {} ms)",
        error.local_version, error.timestamp_ms
    )
}

fn network_sync_error_label(error: &limina_ipc::NetworkSyncError) -> String {
    let reason = match error.code.as_str() {
        "certificate" => "snapshot member certificate or identity was rejected",
        "topology" => "snapshot topology was rejected",
        "membership" => "snapshot membership was rejected",
        "sender" => "snapshot sender is not a trusted network member",
        "conflict" => "snapshot conflicted with concurrent local membership state",
        "validation" => "snapshot validation failed",
        "member" => "snapshot member list was invalid",
        _ => "snapshot was rejected",
    };
    let epoch = error
        .epoch
        .map(|epoch| epoch.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    format!("{reason} (epoch {epoch}, at {} ms)", error.timestamp_ms)
}

fn print_daemon_status(status: Option<&Status>) {
    if let Some(status) = status {
        println!("mode:               {}", diag_mode(status));
        println!("enabled:            {}", status.enabled);
        println!("features:           {}", diag_features(status).join(", "));
        println!("edge switching paused: {}", status.edge_suppressed);
        println!("edge pause shortcut: {}", status.edge_suppress_shortcut);
        println!("blocked shortcuts:  {}", status.blocked_shortcuts.len());
        println!(
            "pointer scale:      {:.3}",
            f64::from(status.pointer_scale_milli) / 1000.0
        );
        println!(
            "deadzone/dwell/push: {}px / {}ms / {}px",
            status.corner_deadzone_px, status.edge_dwell_ms, status.edge_push_px
        );
        println!("peers:              {}", status.peers.len());
        if status.listen_port != 0 {
            println!("mesh listen port:   {}", status.listen_port);
            if let Some(from) = status.port_fallback_from {
                println!("mesh port fallback: {from} -> {}", status.listen_port);
            }
        }
        if let Some(error) = status.last_peer_error.as_ref() {
            println!("last peer error:    {}", peer_error_label(error));
        }
        if let Some(error) = status.network_sync_error.as_ref() {
            println!("network sync error: {}", network_sync_error_label(error));
        }
        if let Some(helper) = status.helper_metrics.as_ref() {
            let descriptors = helper
                .open_fds
                .map(|value| format!("fds {value}"))
                .or_else(|| helper.open_handles.map(|value| format!("handles {value}")))
                .unwrap_or_else(|| "unavailable".to_owned());
            println!(
                "helper process:     {descriptors} (at {} ms)",
                helper.collected_at_ms
            );
        }
        if let (Some(srtt), Some(rttvar)) = (status.mesh_rtt_ms, status.mesh_rttvar_ms) {
            println!("mesh session rtt:   srtt {srtt} ms / rttvar {rttvar} ms");
        }
        if let Some(window_us) = status.pointer_window_us {
            println!(
                "pointer pacing:     {}",
                pointer_pacing_label(window_us, status.pointer_rate_pps)
            );
        }
        if let Some(p50) = status.input_latency_p50_ms {
            let p99 = status
                .input_latency_p99_ms
                .map_or_else(|| "none".to_owned(), |value| format!("{value} ms"));
            println!(
                "input receipt:      p50 {p50} ms / p99 {p99} ({} samples; source→target keyboard/button receipt before helper apply; Lane 0 pointer excluded)",
                status.input_latency_samples
            );
        }
        if let Some(topology) = status.topology.as_ref() {
            println!(
                "topology:           {} nodes, {} edges (details redacted)",
                topology.nodes.len(),
                topology.edges.len()
            );
        }
    }
}

#[cfg(any(windows, test))]
fn windows_control_pipe_kind(socket: Option<&Path>) -> &'static str {
    let Some(socket) = socket else {
        return "unavailable";
    };
    let name = socket.as_os_str().to_string_lossy();
    if name.eq_ignore_ascii_case(limina_ipc::WINDOWS_PIPE_PATH) {
        "service"
    } else if name.eq_ignore_ascii_case(limina_ipc::WINDOWS_USER_PIPE_PATH) {
        "portable"
    } else {
        "explicit"
    }
}

#[cfg(any(windows, test))]
fn parse_windows_service_state(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let line = line.trim();
        if !line.to_ascii_uppercase().starts_with("STATE") {
            return None;
        }
        line.split_whitespace().last().map(ToOwned::to_owned)
    })
}

#[cfg(any(windows, test))]
fn parse_windows_helper_count(output: &str) -> usize {
    output
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains("limina-helper.exe"))
        .count()
}

#[cfg(windows)]
fn windows_service_state() -> String {
    let output = ProcessCommand::new("sc.exe")
        .args(["query", "LiminaNode"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            parse_windows_service_state(&String::from_utf8_lossy(&output.stdout))
                .unwrap_or_else(|| "unknown".to_owned())
        }
        Ok(output) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if text.contains("1060") {
                "not installed".to_owned()
            } else {
                "unavailable".to_owned()
            }
        }
        Err(_) => "unavailable".to_owned(),
    }
}

#[cfg(windows)]
fn windows_helper_state() -> String {
    let output = ProcessCommand::new("tasklist.exe")
        .args(["/FI", "IMAGENAME eq limina-helper.exe", "/FO", "CSV", "/NH"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let count = parse_windows_helper_count(&String::from_utf8_lossy(&output.stdout));
            if count == 0 {
                "none".to_owned()
            } else {
                format!("{count} running")
            }
        }
        Err(_) => "unavailable".to_owned(),
    }
}

#[cfg(windows)]
fn diag_report_windows(
    status: Option<&Status>,
    control_pipe: &str,
    service_state: &str,
    helper_state: &str,
    session: &str,
    firewall: &FirewallStatus,
) -> serde_json::Value {
    serde_json::json!({
        "version": env!("LIMINA_VERSION_DISPLAY"),
        "desktop": "windows",
        "session": session,
        "control_socket": if status.is_some() { "reachable" } else { "unavailable" },
        "control_pipe": control_pipe,
        "windows": {
            "service_name": "LiminaNode",
            "service": service_state,
            "helpers": helper_state,
            "service_pipe": limina_ipc::WINDOWS_PIPE_PATH,
            "portable_pipe": limina_ipc::WINDOWS_USER_PIPE_PATH,
        },
        "firewall": firewall_json(firewall),
        "daemon": daemon_json(status),
        "capabilities": capability_json(),
        "redaction": "addresses, peer ids, names, pairing codes, keys, and paths are omitted",
    })
}

fn diag_exit_code(status: Option<&Status>) -> ExitCode {
    if status.is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn pointer_pacing_label(window_us: u32, rate_pps: Option<u32>) -> String {
    let window_ms = f64::from(window_us) / 1000.0;
    let rate = rate_pps.map_or_else(|| "unknown".to_owned(), |rate| format!("{rate} Hz"));
    format!("{window_ms:.1} ms / {rate}")
}

fn diag_features(status: &Status) -> Vec<&'static str> {
    let mut features = Vec::new();
    if !status.blocked_shortcuts.is_empty() {
        features.push("blocked-shortcuts");
    }
    if status.corner_deadzone_px > 0 {
        features.push("corner-deadzone");
    }
    if status.edge_dwell_ms > 0 {
        features.push("edge-dwell");
    }
    if status.edge_push_px > 0 {
        features.push("edge-push");
    }
    if status.pointer_scale_milli != 1000 {
        features.push("pointer-scale");
    }
    if status.edge_suppressed {
        features.push("edge-switch-suppressed");
    }
    features
}

fn diag_mode(status: &Status) -> &str {
    if status.mode == "Focus: self" {
        "Focus: self"
    } else {
        "Focus: remote (peer redacted)"
    }
}

fn capability_value(value: Support) -> &'static str {
    match value {
        Support::Available => "available",
        Support::Limited => "limited",
        Support::Unsupported => "unsupported",
        Support::Unverified => "unverified",
    }
}

pub(crate) fn capability_json() -> serde_json::Value {
    serde_json::Value::Array(
        capability_matrix()
            .iter()
            .map(|row| {
                serde_json::json!({
                    "platform": match row.platform {
                        limina_ipc::Platform::Linux => "linux",
                        limina_ipc::Platform::Windows => "windows",
                        limina_ipc::Platform::MacOs => "macos",
                    },
                    "ordinary_desktop": capability_value(row.ordinary_desktop),
                    "lock_screen": capability_value(row.lock_screen),
                    "uac_secure_desktop": capability_value(row.uac_secure_desktop),
                    "hardware_verified": row.hardware_verified,
                })
            })
            .collect(),
    )
}

pub(crate) fn capability_lines() -> Vec<String> {
    let mut lines = vec!["capabilities:".to_owned()];
    for row in capability_matrix() {
        let platform = match row.platform {
            limina_ipc::Platform::Linux => "Linux",
            limina_ipc::Platform::Windows => "Windows",
            limina_ipc::Platform::MacOs => "macOS",
        };
        lines.push(format!(
            "  {platform:<8} desktop={} lock-screen={} uac/secure-desktop={} hardware-verified={}",
            capability_value(row.ordinary_desktop),
            capability_value(row.lock_screen),
            capability_value(row.uac_secure_desktop),
            row.hardware_verified
        ));
    }
    lines.push(
        "  Windows ordinary desktop is available; lock-screen and UAC/secure-desktop input are limited to the installed service with admin-windows + remote-unlock opt-ins; same-user isolation is unsupported."
            .to_owned(),
    );
    lines
}

pub(crate) fn print_capabilities() {
    for line in capability_lines() {
        println!("{line}");
    }
}

fn daemon_json(status: Option<&Status>) -> Option<serde_json::Value> {
    status.map(|status| {
        serde_json::json!({
            "mode": diag_mode(status),
            "enabled": status.enabled,
            "connected": status.connected,
            "features": diag_features(status),
            "edge_switching_suppressed": status.edge_suppressed,
            "edge_suppress_shortcut": status.edge_suppress_shortcut,
            "blocked_shortcuts": status.blocked_shortcuts.len(),
            "corner_deadzone_px": status.corner_deadzone_px,
            "edge_dwell_ms": status.edge_dwell_ms,
            "edge_push_px": status.edge_push_px,
            "pointer_scale": f64::from(status.pointer_scale_milli) / 1000.0,
            "peers": status.peers.len(),
            "helper_metrics": status.helper_metrics,
            "input_latency": {
                "p50_ms": status.input_latency_p50_ms,
                "p99_ms": status.input_latency_p99_ms,
                "samples": status.input_latency_samples,
                "scope": "source_to_target_receipt_before_helper_apply",
                "pointer_included": false,
            },
            "mesh_rtt": {
                "srtt_ms": status.mesh_rtt_ms,
                "rttvar_ms": status.mesh_rttvar_ms,
            },
            "pointer_window_us": status.pointer_window_us,
            "pointer_rate_pps": status.pointer_rate_pps,
            "last_peer_error": status.last_peer_error.as_ref().map(|error| serde_json::json!({
                "code": error.code,
                "peer_version": error.peer_version,
                "local_version": error.local_version,
                "timestamp_ms": error.timestamp_ms,
                "summary": peer_error_label(error),
            })),
            "network_sync_error": status.network_sync_error.as_ref().map(|error| serde_json::json!({
                "code": error.code,
                "epoch": error.epoch,
                "timestamp_ms": error.timestamp_ms,
                "summary": network_sync_error_label(error),
            })),
            "topology_nodes": status.topology.as_ref().map_or(0, |topology| topology.nodes.len()),
            "topology_edges": status.topology.as_ref().map_or(0, |topology| topology.edges.len()),
        })
    })
}

fn firewall_json(status: &FirewallStatus) -> serde_json::Value {
    let mut report = serde_json::json!({
        "status": status.label(),
        "summary": status.to_string(),
    });
    if let Some(backend) = status.backend() {
        report["backend"] = serde_json::Value::String(backend.to_owned());
    }
    if let Some(hint_cmd) = status.hint_cmd() {
        report["hint_cmd"] = serde_json::Value::String(hint_cmd.to_owned());
    }
    if let Some(ports) = status.missing_ports() {
        report["missing_ports"] = serde_json::Value::Array(
            ports
                .iter()
                .map(|port| serde_json::Value::String(port.to_string()))
                .collect(),
        );
    }
    report
}

#[cfg(any(not(windows), test))]
struct DiagUnits<'a> {
    agent: &'a str,
    bridge: &'a str,
    node: &'a str,
}

#[cfg(any(not(windows), test))]
fn diag_report(
    desktop: &str,
    session: &str,
    backend: &str,
    status: Option<&Status>,
    units: &DiagUnits<'_>,
    firewall: &FirewallStatus,
) -> serde_json::Value {
    serde_json::json!({
        "version": env!("LIMINA_VERSION_DISPLAY"),
        "desktop": desktop,
        "session": session,
        "bridge_backend": backend,
        "control_socket": if status.is_some() { "reachable" } else { "unavailable" },
        "units": {
            "limina-agent": units.agent,
            "limina-bridge": units.bridge,
            "limina-system": units.node,
        },
        "firewall": firewall_json(firewall),
        "daemon": daemon_json(status),
        "capabilities": capability_json(),
        "redaction": "addresses, peer ids, names, pairing codes, keys, and paths are omitted",
    })
}

#[cfg(not(windows))]
fn unit_state(args: &[&str]) -> String {
    match ProcessCommand::new("systemctl")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let text = text.trim();
            if text.is_empty() {
                "unknown".to_owned()
            } else {
                text.lines().next().unwrap_or("unknown").to_owned()
            }
        }
        Err(_) => "unavailable".to_owned(),
    }
}

#[cfg(any(not(windows), test))]
fn bridge_backend_label(desktop: &str, session: &str) -> &'static str {
    if session.eq_ignore_ascii_case("x11") {
        return "x11";
    }
    let desktop = desktop.to_ascii_lowercase();
    if desktop
        .split(':')
        .any(|part| part.trim() == "kde" || part.trim() == "plasma")
    {
        "kwin"
    } else if desktop.split(':').any(|part| part.trim() == "gnome") {
        "gnome"
    } else if desktop.split(':').any(|part| {
        matches!(
            part.trim(),
            "hyprland" | "sway" | "wayfire" | "river" | "labwc" | "cosmic" | "niri" | "treeland"
        )
    }) {
        "layer-shell"
    } else {
        "none"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_omit_sensitive_identifiers_and_addresses() {
        let mut status = Status {
            mode: "Focus: 01234567".to_owned(),
            pairing_active: true,
            pairing: Some(limina_ipc::PairingInfo {
                code: "12345678".to_owned(),
                address: "192.0.2.44:29382".to_owned(),
                network_id: Some("secret-network".to_owned()),
                network_name: Some("Home".to_owned()),
                expires_at_unix_ms: None,
                source: None,
                single_use: true,
            }),
            peers: vec![limina_ipc::PeerView {
                peer_id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "secret-laptop".to_owned(),
                address: Some("198.51.100.7:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            last_peer_error: Some(limina_proto::LastPeerError {
                code: limina_proto::PeerErrorCode::NetworkMismatch,
                peer_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
                peer_version: Some("0.4.0".to_owned()),
                local_version: "0.4.0".to_owned(),
                timestamp_ms: 1,
            }),
            network_sync_error: Some(limina_ipc::NetworkSyncError {
                code: "membership".to_owned(),
                peer_id: Some("fedcba9876543210fedcba9876543210".to_owned()),
                epoch: Some(12),
                detail: "secret-laptop at 198.51.100.7 was rejected".to_owned(),
                timestamp_ms: 3,
            }),
            helper_metrics: Some(limina_ipc::HelperMetrics {
                open_fds: Some(17),
                open_handles: None,
                collected_at_ms: 2,
            }),
            input_latency_p50_ms: Some(12),
            input_latency_p99_ms: Some(48),
            input_latency_samples: 200,
            ..Status::default()
        };
        status.topology = Some(limina_proto::TopologyAnnounce {
            revision: 1,
            author: limina_proto::PeerId([1; 16]),
            nodes: vec![limina_proto::TopologyNode {
                peer: limina_proto::PeerId([1; 16]),
                name: "secret-laptop".to_owned(),
                x: 0,
                y: 0,

                presence: Default::default(),
                hidden_outputs: Vec::new(),
            }],
            edges: Vec::new(),
            aligned: false,
            alignments: Vec::new(),
        });
        let firewall = FirewallStatus::ActiveUnverified {
            backend: "ufw".to_owned(),
            hint_cmd:
                "sudo ufw allow 29381/udp && sudo ufw allow 29382/tcp && sudo ufw allow 29383/udp"
                    .to_owned(),
        };
        let units = DiagUnits {
            agent: "active",
            bridge: "active",
            node: "active",
        };
        let report = diag_report(
            "GNOME",
            "wayland",
            "gnome",
            Some(&status),
            &units,
            &firewall,
        );
        let text = serde_json::to_string(&report).expect("diag json");
        assert!(!text.contains("192.0.2.44"));
        assert!(!text.contains("198.51.100.7"));
        assert!(!text.contains("12345678"));
        assert!(!text.contains("secret-laptop"));
        assert!(!text.contains("0123456789abcdef"));
        assert!(!text.contains("fedcba9876543210"));
        assert!(!text.contains("secret-laptop at"));
        assert!(!text.contains("01234567"));
        assert!(
            text.contains("network mismatch"),
            "diag must explain the failure"
        );
        assert!(
            text.contains("snapshot membership was rejected"),
            "diag must summarize the network sync failure"
        );
        assert!(text.contains("0.4.0"));
        assert!(text.contains("redaction"));
        assert!(text.contains("\"firewall\""));
        assert!(text.contains("\"active_unverified\""));
        assert!(text.contains("29381/udp"));
        assert!(text.contains("29382/tcp"));
        assert!(text.contains("29383/udp"));
        assert!(!text.contains("/etc/"));
        assert!(!text.contains("ufw.conf"));
    }

    #[test]
    fn pointer_pacing_is_formatted_and_exposed_in_json() {
        assert_eq!(pointer_pacing_label(1000, Some(1000)), "1.0 ms / 1000 Hz");
        assert_eq!(pointer_pacing_label(1500, Some(666)), "1.5 ms / 666 Hz");
        let status = Status {
            pointer_window_us: Some(1000),
            pointer_rate_pps: Some(1000),
            ..Status::default()
        };
        let report = daemon_json(Some(&status)).expect("daemon json");
        assert_eq!(report["pointer_window_us"], 1000);
        assert_eq!(report["pointer_rate_pps"], 1000);
    }

    #[test]
    fn daemon_latency_json_names_receipt_scope_and_pointer_exclusion() {
        let status = Status {
            input_latency_p50_ms: Some(12),
            input_latency_p99_ms: Some(48),
            input_latency_samples: 200,
            ..Status::default()
        };
        let report = daemon_json(Some(&status)).expect("daemon json");
        let latency = &report["input_latency"];
        assert_eq!(
            latency["scope"],
            "source_to_target_receipt_before_helper_apply"
        );
        assert_eq!(latency["pointer_included"], false);
    }

    #[test]
    fn diagnostics_exit_non_zero_when_service_is_offline() {
        assert_eq!(diag_exit_code(Some(&Status::default())), ExitCode::SUCCESS);
        assert_ne!(diag_exit_code(None), ExitCode::SUCCESS);
        let socket =
            std::env::temp_dir().join(format!("limina-diag-offline-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let exit = diag_command(Some(&socket), true);
        assert_ne!(exit, ExitCode::SUCCESS);
    }

    #[test]
    fn bridge_backend_labels_cover_desktop_families() {
        assert_eq!(bridge_backend_label("KDE", "wayland"), "kwin");
        assert_eq!(bridge_backend_label("ubuntu:GNOME", "wayland"), "gnome");
        assert_eq!(bridge_backend_label("Hyprland", "wayland"), "layer-shell");
        assert_eq!(bridge_backend_label("GNOME", "x11"), "x11");
        assert_eq!(bridge_backend_label("MATE", "wayland"), "none");
    }

    #[test]
    fn windows_service_and_helper_output_parse_without_localized_assumptions() {
        let sc = "SERVICE_NAME: LiminaNode\r\n        TYPE               : 10  WIN32_OWN_PROCESS\r\n        STATE              : 4  RUNNING\r\n";
        assert_eq!(parse_windows_service_state(sc).as_deref(), Some("RUNNING"));
        let helpers = "\"limina-helper.exe\",\"101\",\"Console\",\"1\",\"10,000 K\"\r\n\"limina-helper.exe\",\"202\",\"Services\",\"0\",\"11,000 K\"\r\n";
        assert_eq!(parse_windows_helper_count(helpers), 2);
        assert_eq!(
            parse_windows_helper_count(
                "INFO: No tasks are running which match the specified criteria.\r\n"
            ),
            0
        );
    }

    #[test]
    fn windows_pipe_kind_identifies_service_portable_and_explicit_endpoints() {
        assert_eq!(
            windows_control_pipe_kind(Some(Path::new(limina_ipc::WINDOWS_PIPE_PATH))),
            "service"
        );
        assert_eq!(
            windows_control_pipe_kind(Some(Path::new(limina_ipc::WINDOWS_USER_PIPE_PATH))),
            "portable"
        );
        assert_eq!(
            windows_control_pipe_kind(Some(Path::new(r"\\.\pipe\limina-custom"))),
            "explicit"
        );
        assert_eq!(windows_control_pipe_kind(None), "unavailable");
    }

    #[cfg(windows)]
    #[test]
    fn windows_report_exposes_native_service_helper_and_pipe_diagnostics() {
        let report = diag_report_windows(
            None,
            "unavailable",
            "not installed",
            "none",
            "unknown",
            &FirewallStatus::Unknown,
        );
        let text = serde_json::to_string(&report).expect("diag json");
        assert!(text.contains("\"service\":\"not installed\""));
        assert!(text.contains("\"helpers\":\"none\""));
        assert!(text.contains("limina-control-user"));
        assert!(!text.contains("limina-agent.service"));
        assert!(!text.contains("systemctl"));
        assert!(text.contains("\"firewall\""));
        assert!(text.contains("\"unknown\""));
    }
}
