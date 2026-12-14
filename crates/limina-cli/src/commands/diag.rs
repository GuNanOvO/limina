use std::path::Path;
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

use limina_ipc::{Status, Support, capability_matrix};

use crate::support::{fail, fetch_status};

pub(crate) fn diag_command(socket: Option<&Path>, json: bool) -> ExitCode {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".to_owned());
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".to_owned());
    let backend = bridge_backend_label(&desktop, &session);
    let status = socket.and_then(|socket| fetch_status(socket).ok());
    let agent_state = unit_state(&["--user", "is-active", "limina-agent.service"]);
    let bridge_state = unit_state(&["--user", "is-active", "limina-bridge.service"]);
    let node_state = unit_state(&["is-active", "limina-system.service"]);
    let report = diag_report(
        &desktop,
        &session,
        backend,
        status.as_ref(),
        &agent_state,
        &bridge_state,
        &node_state,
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
        print_capabilities();
        if let Some(status) = status.as_ref() {
            println!("role:               {}", status.role);
            println!("mode:               {}", diag_mode(status));
            println!("enabled:            {}", status.enabled);
            println!("features:           {}", diag_features(status).join(", "));
            println!("edge handoff blocked: {}", status.focus_lock);
            println!("blocked shortcuts:  {}", status.blocked_shortcuts.len());
            println!(
                "pointer scale:      {:.3}",
                f64::from(status.pointer_scale_milli) / 1000.0
            );
            println!(
                "deadzone/dwell:     {}px / {}ms",
                status.corner_deadzone_px, status.edge_dwell_ms
            );
            println!("peers:              {}", status.peers.len());
            if let Some(topology) = status.topology.as_ref() {
                println!(
                    "topology:           {} nodes, {} edges (details redacted)",
                    topology.nodes.len(),
                    topology.edges.len()
                );
            }
        }
        exit
    }
}

fn diag_exit_code(status: Option<&Status>) -> ExitCode {
    if status.is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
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
    if status.pointer_scale_milli != 1000 {
        features.push("pointer-scale");
    }
    if status.focus_lock {
        features.push("edge-handoff-blocked");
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
        "  Windows normal desktop only; UAC, secure desktop, lock-screen input, and same-user isolation are unsupported."
            .to_owned(),
    );
    lines
}

pub(crate) fn print_capabilities() {
    for line in capability_lines() {
        println!("{line}");
    }
}

fn diag_report(
    desktop: &str,
    session: &str,
    backend: &str,
    status: Option<&Status>,
    agent_state: &str,
    bridge_state: &str,
    node_state: &str,
) -> serde_json::Value {
    let daemon = status.map(|status| {
        serde_json::json!({
            "role": status.role,
            "mode": diag_mode(status),
            "enabled": status.enabled,
            "connected": status.connected,
            "features": diag_features(status),
            "edge_handoff_blocked": status.focus_lock,
            "blocked_shortcuts": status.blocked_shortcuts.len(),
            "corner_deadzone_px": status.corner_deadzone_px,
            "edge_dwell_ms": status.edge_dwell_ms,
            "pointer_scale": f64::from(status.pointer_scale_milli) / 1000.0,
            "peers": status.peers.len(),
            "topology_nodes": status.topology.as_ref().map_or(0, |topology| topology.nodes.len()),
            "topology_edges": status.topology.as_ref().map_or(0, |topology| topology.edges.len()),
        })
    });
    serde_json::json!({
        "desktop": desktop,
        "session": session,
        "bridge_backend": backend,
        "control_socket": if status.is_some() { "reachable" } else { "unavailable" },
        "units": {
            "limina-agent": agent_state,
            "limina-bridge": bridge_state,
            "limina-system": node_state,
        },
        "daemon": daemon,
        "capabilities": capability_json(),
        "redaction": "addresses, peer ids, names, pairing codes, keys, and paths are omitted",
    })
}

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
            role: "node".to_owned(),
            mode: "Focus: 01234567".to_owned(),
            pairing_active: true,
            pairing: Some(limina_ipc::PairingInfo {
                code: "12345678".to_owned(),
                address: "192.0.2.44:7382".to_owned(),
                network_id: Some("secret-network".to_owned()),
                network_name: Some("Home".to_owned()),
                expires_at_unix_ms: None,
                source: None,
                single_use: true,
            }),
            peers: vec![limina_ipc::PeerView {
                peer_id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "secret-laptop".to_owned(),
                address: Some("198.51.100.7:7381".to_owned()),
                connected: true,
            }],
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
            }],
            edges: Vec::new(),
            aligned: false,
        });
        let report = diag_report(
            "GNOME",
            "wayland",
            "gnome",
            Some(&status),
            "active",
            "active",
            "active",
        );
        let text = serde_json::to_string(&report).expect("diag json");
        assert!(!text.contains("192.0.2.44"));
        assert!(!text.contains("198.51.100.7"));
        assert!(!text.contains("12345678"));
        assert!(!text.contains("secret-laptop"));
        assert!(!text.contains("0123456789abcdef"));
        assert!(!text.contains("01234567"));
        assert!(text.contains("redaction"));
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
}
