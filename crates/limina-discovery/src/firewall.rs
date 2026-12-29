//! Unprivileged, read-only detection of common Linux firewall configurations.

use std::fmt;

use crate::{DEFAULT_PAIR_PORT, DISCOVERY_PORT};

/// Default QUIC mesh listen port. Runtime fallback is reported separately.
pub const DEFAULT_MESH_PORT: u16 = 29381;

#[cfg(target_os = "linux")]
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(any(target_os = "linux", test))]
const FIREWALLD_CMD: &str = "firewall-cmd";
#[cfg(any(target_os = "linux", test))]
const SYSTEMCTL_CMD: &str = "systemctl";
#[cfg(any(target_os = "linux", test))]
const UFW_CONF_PATH: &str = "/etc/ufw/ufw.conf";

/// Transport protocol of an allow rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportProtocol {
    Tcp,
    Udp,
}

impl fmt::Display for TransportProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

/// One `port/protocol` firewall rule endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortSpec {
    pub port: u16,
    pub protocol: TransportProtocol,
}

impl PortSpec {
    pub const fn new(port: u16, protocol: TransportProtocol) -> Self {
        Self { port, protocol }
    }

    /// Parse a `port/protocol` token such as `29381/udp`.
    pub fn parse(token: &str) -> Option<Self> {
        let (port, protocol) = token.trim().split_once('/')?;
        let port = port.parse::<u16>().ok().filter(|port| *port != 0)?;
        let protocol = match protocol.trim().to_ascii_lowercase().as_str() {
            "tcp" => TransportProtocol::Tcp,
            "udp" => TransportProtocol::Udp,
            _ => return None,
        };
        Some(Self::new(port, protocol))
    }
}

impl fmt::Display for PortSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.port, self.protocol)
    }
}

/// Structured, redacted firewall probe outcome. Only static backend names and
/// `port/protocol` tokens are ever exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallStatus {
    Inactive,
    Allowed,
    MissingPorts(Vec<PortSpec>),
    ActiveUnverified { backend: String, hint_cmd: String },
    Unknown,
}

impl FirewallStatus {
    /// Stable machine-readable label.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Allowed => "allowed",
            Self::MissingPorts(_) => "missing_ports",
            Self::ActiveUnverified { .. } => "active_unverified",
            Self::Unknown => "unknown",
        }
    }

    pub fn backend(&self) -> Option<&str> {
        match self {
            Self::ActiveUnverified { backend, .. } => Some(backend),
            _ => None,
        }
    }

    pub fn hint_cmd(&self) -> Option<&str> {
        match self {
            Self::ActiveUnverified { hint_cmd, .. } => Some(hint_cmd),
            _ => None,
        }
    }

    pub fn missing_ports(&self) -> Option<&[PortSpec]> {
        match self {
            Self::MissingPorts(ports) => Some(ports),
            _ => None,
        }
    }
}

impl fmt::Display for FirewallStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inactive => f.write_str("inactive"),
            Self::Allowed => f.write_str("allowed"),
            Self::MissingPorts(ports) => {
                f.write_str("missing ports: ")?;
                for (index, port) in ports.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{port}")?;
                }
                Ok(())
            }
            Self::ActiveUnverified { backend, hint_cmd } => {
                write!(f, "active (unverified, {backend}); allow with: {hint_cmd}")
            }
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Copyable allow command for a firewall state that needs user action.
pub fn hint_command_for_status(status: &FirewallStatus) -> Option<String> {
    match status {
        FirewallStatus::ActiveUnverified { hint_cmd, .. } => Some(hint_cmd.clone()),
        FirewallStatus::MissingPorts(ports) => {
            #[cfg(any(target_os = "linux", test))]
            {
                let hint = firewalld_hint(ports);
                (!hint.is_empty()).then_some(hint)
            }
            #[cfg(not(any(target_os = "linux", test)))]
            {
                let _ = ports;
                None
            }
        }
        FirewallStatus::Inactive | FirewallStatus::Allowed | FirewallStatus::Unknown => None,
    }
}

/// Ports Limina needs open for the current mesh listen port.
pub fn required_ports(mesh_port: u16) -> Vec<PortSpec> {
    let mesh_port = if mesh_port == 0 {
        DEFAULT_MESH_PORT
    } else {
        mesh_port
    };
    let mut ports = Vec::with_capacity(3);
    for port in [
        PortSpec::new(mesh_port, TransportProtocol::Udp),
        PortSpec::new(DEFAULT_PAIR_PORT, TransportProtocol::Tcp),
        PortSpec::new(DISCOVERY_PORT, TransportProtocol::Udp),
    ] {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

/// Parse `ENABLED=yes|no` from `/etc/ufw/ufw.conf`.
pub fn parse_ufw_conf(content: &str) -> Option<bool> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("ENABLED") {
            continue;
        }
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_ascii_lowercase();
        return match value.as_str() {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        };
    }
    None
}

/// Parse `firewall-cmd --state` output.
pub fn parse_firewalld_state(output: &str) -> Option<bool> {
    match output.trim().to_ascii_lowercase().as_str() {
        "running" => Some(true),
        "not running" => Some(false),
        _ => None,
    }
}

/// Parse `firewall-cmd --list-ports` output into allowed port specs.
pub fn parse_firewalld_ports(output: &str) -> Vec<PortSpec> {
    output
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(PortSpec::parse)
        .collect()
}

/// Parse `systemctl is-active ufw` output.
pub fn parse_systemctl_active(output: &str) -> Option<bool> {
    match output.trim().to_ascii_lowercase().as_str() {
        "active" | "reloading" => Some(true),
        "inactive" | "failed" | "dead" | "unknown" => Some(false),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn ufw_hint(ports: &[PortSpec]) -> String {
    ports
        .iter()
        .map(|port| format!("sudo ufw allow {port}"))
        .collect::<Vec<_>>()
        .join(" && ")
}

#[cfg(any(target_os = "linux", test))]
fn firewalld_hint(ports: &[PortSpec]) -> String {
    let mut parts = ports
        .iter()
        .map(|port| format!("sudo firewall-cmd --permanent --add-port={port}"))
        .collect::<Vec<_>>();
    parts.push("sudo firewall-cmd --reload".to_owned());
    parts.join(" && ")
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandOutput {
    success: bool,
    stdout: String,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandError {
    Timeout,
    Unavailable,
}

/// Probe the local firewall without root privileges. On non-Linux targets the
/// result is always [`FirewallStatus::Unknown`].
pub fn probe(mesh_port: u16) -> FirewallStatus {
    #[cfg(target_os = "linux")]
    {
        probe_with(mesh_port, run_command, read_ufw_conf)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = mesh_port;
        FirewallStatus::Unknown
    }
}

#[cfg(target_os = "linux")]
fn read_ufw_conf(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[cfg(target_os = "linux")]
fn run_command(program: &str, args: &[&str]) -> Result<CommandOutput, CommandError> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CommandError::Unavailable)?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                if let Some(mut pipe) = child.stdout.take() {
                    pipe.read_to_end(&mut stdout)
                        .map_err(|_| CommandError::Unavailable)?;
                }
                return Ok(CommandOutput {
                    success: status.success(),
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CommandError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CommandError::Unavailable);
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn probe_with<R, C>(mesh_port: u16, mut run: R, mut read_conf: C) -> FirewallStatus
where
    R: FnMut(&str, &[&str]) -> Result<CommandOutput, CommandError>,
    C: FnMut(&str) -> Option<String>,
{
    let ports = required_ports(mesh_port);
    match run(FIREWALLD_CMD, &["--state"]) {
        Ok(output) if output.success && parse_firewalld_state(&output.stdout) == Some(true) => {
            return probe_firewalld(&ports, &mut run);
        }
        Ok(_) | Err(CommandError::Unavailable) => {}
        Err(CommandError::Timeout) => return FirewallStatus::Unknown,
    }
    probe_ufw(&ports, &mut run, &mut read_conf)
}

#[cfg(any(target_os = "linux", test))]
fn probe_firewalld<R>(ports: &[PortSpec], run: &mut R) -> FirewallStatus
where
    R: FnMut(&str, &[&str]) -> Result<CommandOutput, CommandError>,
{
    match run(FIREWALLD_CMD, &["--list-ports"]) {
        Ok(output) if output.success => {
            let allowed = parse_firewalld_ports(&output.stdout);
            let missing: Vec<PortSpec> = ports
                .iter()
                .copied()
                .filter(|port| !allowed.contains(port))
                .collect();
            if missing.is_empty() {
                FirewallStatus::Allowed
            } else {
                FirewallStatus::MissingPorts(missing)
            }
        }
        Ok(_) | Err(CommandError::Timeout | CommandError::Unavailable) => {
            FirewallStatus::ActiveUnverified {
                backend: "firewalld".to_owned(),
                hint_cmd: firewalld_hint(ports),
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn probe_ufw<R, C>(ports: &[PortSpec], run: &mut R, read_conf: &mut C) -> FirewallStatus
where
    R: FnMut(&str, &[&str]) -> Result<CommandOutput, CommandError>,
    C: FnMut(&str) -> Option<String>,
{
    let conf_enabled = read_conf(UFW_CONF_PATH).as_deref().and_then(parse_ufw_conf);
    let systemd_active = match run(SYSTEMCTL_CMD, &["is-active", "ufw"]) {
        Ok(output) => parse_systemctl_active(&output.stdout),
        Err(CommandError::Timeout | CommandError::Unavailable) => None,
    };
    if systemd_active == Some(true) || conf_enabled == Some(true) {
        return FirewallStatus::ActiveUnverified {
            backend: "ufw".to_owned(),
            hint_cmd: ufw_hint(ports),
        };
    }
    if systemd_active == Some(false) || conf_enabled == Some(false) {
        return FirewallStatus::Inactive;
    }
    FirewallStatus::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(success: bool, stdout: &str) -> Result<CommandOutput, CommandError> {
        Ok(CommandOutput {
            success,
            stdout: stdout.to_owned(),
        })
    }

    #[test]
    fn ufw_conf_enabled_value_is_parsed_strictly() {
        assert_eq!(parse_ufw_conf("ENABLED=yes\n"), Some(true));
        assert_eq!(parse_ufw_conf("# comment\nENABLED=no\n"), Some(false));
        assert_eq!(parse_ufw_conf("ENABLED = \"YES\"\n"), Some(true));
        assert_eq!(parse_ufw_conf("enabled='no'\n"), Some(false));
        assert_eq!(parse_ufw_conf("IPT_SYSCTL=/etc/ufw/sysctl.conf\n"), None);
        assert_eq!(parse_ufw_conf("ENABLED=maybe\n"), None);
        assert_eq!(parse_ufw_conf(""), None);
    }

    #[test]
    fn firewalld_state_and_ports_are_parsed() {
        assert_eq!(parse_firewalld_state("running\n"), Some(true));
        assert_eq!(parse_firewalld_state("not running\n"), Some(false));
        assert_eq!(parse_firewalld_state("unexpected\n"), None);

        let ports = parse_firewalld_ports("29381/udp 29382/tcp,29383/UDP 9/udp\n");
        assert_eq!(
            ports,
            vec![
                PortSpec::new(29381, TransportProtocol::Udp),
                PortSpec::new(29382, TransportProtocol::Tcp),
                PortSpec::new(29383, TransportProtocol::Udp),
                PortSpec::new(9, TransportProtocol::Udp),
            ]
        );
        assert!(parse_firewalld_ports("garbage/udp 0/tcp 1/icmp").is_empty());
        assert_eq!(parse_systemctl_active("active\n"), Some(true));
        assert_eq!(parse_systemctl_active("inactive\n"), Some(false));
        assert_eq!(parse_systemctl_active(""), None);
    }

    #[test]
    fn firewalld_reports_allowed_and_missing_ports() {
        let allowed = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => output(true, "running\n"),
                ("firewall-cmd", ["--list-ports"]) => {
                    output(true, "29381/udp 29382/tcp 29383/udp\n")
                }
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert_eq!(allowed, FirewallStatus::Allowed);

        let missing = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => output(true, "running\n"),
                ("firewall-cmd", ["--list-ports"]) => output(true, "29382/tcp\n"),
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert_eq!(
            missing,
            FirewallStatus::MissingPorts(vec![
                PortSpec::new(29381, TransportProtocol::Udp),
                PortSpec::new(29383, TransportProtocol::Udp),
            ])
        );
        assert_eq!(missing.to_string(), "missing ports: 29381/udp, 29383/udp");
    }

    #[test]
    fn firewalld_uses_actual_mesh_port_and_degrades_on_query_failure() {
        let custom = probe_with(
            40000,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => output(true, "running\n"),
                ("firewall-cmd", ["--list-ports"]) => output(true, "29381/udp\n"),
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert_eq!(
            custom,
            FirewallStatus::MissingPorts(vec![
                PortSpec::new(40000, TransportProtocol::Udp),
                PortSpec::new(29382, TransportProtocol::Tcp),
                PortSpec::new(29383, TransportProtocol::Udp),
            ])
        );

        for list_result in [
            output(false, "Authorization failed\n"),
            Err(CommandError::Timeout),
        ] {
            let status = probe_with(
                40000,
                |program, args| match (program, args) {
                    ("firewall-cmd", ["--state"]) => output(true, "running\n"),
                    ("firewall-cmd", ["--list-ports"]) => match &list_result {
                        Ok(value) => Ok(value.clone()),
                        Err(err) => Err(*err),
                    },
                    _ => Err(CommandError::Unavailable),
                },
                |_| None,
            );
            assert_eq!(status.label(), "active_unverified");
            assert_eq!(status.backend(), Some("firewalld"));
            let hint = status.hint_cmd().expect("firewalld hint");
            assert!(hint.contains("--add-port=40000/udp"));
            assert!(hint.contains("--add-port=29382/tcp"));
            assert!(hint.contains("--add-port=29383/udp"));
            assert!(hint.ends_with("firewall-cmd --reload"));
        }
    }

    #[test]
    fn firewalld_state_timeout_returns_unknown() {
        let status = probe_with(
            29381,
            |_program, _args| Err(CommandError::Timeout),
            |_| None,
        );
        assert_eq!(status, FirewallStatus::Unknown);
    }

    #[test]
    fn ufw_active_reports_unverified_with_copyable_hint() {
        let status = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => Err(CommandError::Unavailable),
                ("systemctl", ["is-active", "ufw"]) => output(true, "active\n"),
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert_eq!(
            status,
            FirewallStatus::ActiveUnverified {
                backend: "ufw".to_owned(),
                hint_cmd: "sudo ufw allow 29381/udp && sudo ufw allow 29382/tcp && sudo ufw allow 29383/udp"
                    .to_owned(),
            }
        );
        assert_eq!(
            status.to_string(),
            "active (unverified, ufw); allow with: sudo ufw allow 29381/udp && sudo ufw allow 29382/tcp && sudo ufw allow 29383/udp"
        );

        let custom = probe_with(
            40000,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => Err(CommandError::Unavailable),
                ("systemctl", ["is-active", "ufw"]) => output(true, "active\n"),
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert!(
            custom
                .hint_cmd()
                .expect("ufw hint")
                .starts_with("sudo ufw allow 40000/udp && sudo ufw allow 29382/tcp")
        );
    }

    #[test]
    fn ufw_conf_enables_unverified_when_systemctl_unavailable() {
        let status = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => Err(CommandError::Unavailable),
                ("systemctl", ["is-active", "ufw"]) => Err(CommandError::Timeout),
                _ => Err(CommandError::Unavailable),
            },
            |path| {
                assert_eq!(path, UFW_CONF_PATH);
                Some("ENABLED=yes\n".to_owned())
            },
        );
        assert_eq!(status.label(), "active_unverified");
        assert_eq!(status.backend(), Some("ufw"));
    }

    #[test]
    fn inactive_and_unknown_degrade_safely() {
        let inactive = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => output(false, "FirewallD is not running\n"),
                ("systemctl", ["is-active", "ufw"]) => output(false, "inactive\n"),
                _ => Err(CommandError::Unavailable),
            },
            |_| None,
        );
        assert_eq!(inactive, FirewallStatus::Inactive);

        let conf_disabled = probe_with(
            29381,
            |program, args| match (program, args) {
                ("firewall-cmd", ["--state"]) => Err(CommandError::Unavailable),
                _ => Err(CommandError::Unavailable),
            },
            |_| Some("ENABLED=no\n".to_owned()),
        );
        assert_eq!(conf_disabled, FirewallStatus::Inactive);

        let unknown = probe_with(
            29381,
            |_program, _args| Err(CommandError::Unavailable),
            |_| None,
        );
        assert_eq!(unknown, FirewallStatus::Unknown);
    }

    #[test]
    fn statuses_never_expose_paths_or_network_identifiers() {
        let statuses = [
            probe_with(
                29381,
                |program, args| match (program, args) {
                    ("firewall-cmd", ["--state"]) => Err(CommandError::Unavailable),
                    ("systemctl", ["is-active", "ufw"]) => output(true, "active\n"),
                    _ => Err(CommandError::Unavailable),
                },
                |_| Some("ENABLED=yes\n".to_owned()),
            ),
            probe_with(
                29381,
                |program, args| match (program, args) {
                    ("firewall-cmd", ["--state"]) => output(true, "running\n"),
                    ("firewall-cmd", ["--list-ports"]) => output(false, "permission denied\n"),
                    _ => Err(CommandError::Unavailable),
                },
                |_| None,
            ),
        ];
        for status in statuses {
            let text = format!("{status} {}", status.label());
            assert!(!text.contains("/etc/"));
            assert!(!text.contains("ufw.conf"));
            assert!(!text.contains("192.0.2"));
            assert!(!text.contains("localhost"));
            assert!(text.contains("29381/udp"));
            assert!(text.contains("29382/tcp"));
            assert!(text.contains("29383/udp"));
        }
    }
}
