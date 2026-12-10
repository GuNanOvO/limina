//! Unauthenticated LAN discovery for pairing UX.
//! Discovery only lists candidates. It never grants trust or focus; pairing
//! still requires the one-time code and pinned Ed25519 proof.

#![forbid(unsafe_code)]

use std::net::{Ipv4Addr, SocketAddr};
use std::process::Command;
use std::time::Duration;

use limina_proto::{PeerId, Role};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub const DISCOVERY_PORT: u16 = 7384;
pub const QUERY: &[u8] = b"LIMINA-DISCOVERY-V1";

/// Comma-separated interface patterns added to broadcast discovery.
pub const ENV_INCLUDE: &str = "LIMINA_DISCOVERY_INCLUDE";
/// Comma-separated interface patterns removed from broadcast discovery.
pub const ENV_EXCLUDE: &str = "LIMINA_DISCOVERY_EXCLUDE";
/// Optional `IP:PORT` for directed discovery over overlays and tunnels.
pub const ENV_TARGET: &str = "LIMINA_DISCOVERY_TARGET";

const DEFAULT_EXCLUDES: &[&str] = &[
    "lo",
    "docker*",
    "br-*",
    "veth*",
    "virbr*",
    "cni*",
    "flannel*",
    "podman*",
    "lxc*",
    "meta",
    "tailscale*",
    "wg*",
    "tun*",
    "tap*",
    "zt*",
];

#[derive(Debug)]
pub enum DiscoveryError {
    Io(std::io::Error),
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for DiscoveryError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub announcement: Announcement,
    pub address: SocketAddr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    pub protocol: u16,
    pub peer_id: PeerId,
    pub role: Role,
    pub name: String,
    pub port: u16,
    #[serde(default = "default_pair_port")]
    pub pair_port: u16,
}

fn default_pair_port() -> u16 {
    7382
}

impl Announcement {
    pub fn new(peer_id: PeerId, role: Role, name: impl Into<String>, port: u16) -> Self {
        Self {
            protocol: 1,
            peer_id,
            role,
            name: name.into(),
            port,
            pair_port: default_pair_port(),
        }
    }

    pub fn with_pair_port(mut self, pair_port: u16) -> Self {
        self.pair_port = pair_port;
        self
    }

    fn valid(&self) -> bool {
        self.protocol == 1 && !self.name.is_empty() && self.name.len() <= 128 && self.port != 0
    }
}

/// Interface selection for broadcast discovery.
/// Patterns match names case-insensitively, either exactly or as a prefix when
/// they end in `*`. Explicit excludes win over includes. Includes lift the
/// default exclusions for container and overlay interfaces, but loopback stays
/// excluded unless an include pattern explicitly names it rather than matching
/// everything with a bare `*`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterfaceFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl InterfaceFilter {
    /// Read interface patterns from the environment.
    pub fn from_env() -> Self {
        Self {
            include: env_patterns(ENV_INCLUDE),
            exclude: env_patterns(ENV_EXCLUDE),
        }
    }

    /// Whether any explicit include or exclude was configured.
    pub fn is_explicit(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    /// Whether broadcast discovery should use `interface`.
    pub fn allows(&self, interface: &str) -> bool {
        let name = interface.trim().to_ascii_lowercase();
        if self
            .exclude
            .iter()
            .any(|pattern| pattern_matches(pattern, &name))
        {
            return false;
        }
        if name == "lo" {
            return self
                .include
                .iter()
                .any(|pattern| !is_match_all(pattern) && pattern_matches(pattern, &name));
        }
        self.include
            .iter()
            .any(|pattern| pattern_matches(pattern, &name))
            || !is_default_excluded(&name)
    }
}

fn env_patterns(key: &str) -> Vec<String> {
    std::env::var(key)
        .map(|value| parse_pattern_list(&value))
        .unwrap_or_default()
}

/// Parse a comma-separated interface pattern list.
pub fn parse_pattern_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn is_match_all(pattern: &str) -> bool {
    pattern.trim() == "*"
}

fn pattern_matches(pattern: &str, name: &str) -> bool {
    let pattern = pattern.trim().to_ascii_lowercase();
    if pattern.is_empty() {
        return false;
    }
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

fn is_default_excluded(name: &str) -> bool {
    DEFAULT_EXCLUDES
        .iter()
        .any(|pattern| pattern_matches(pattern, name))
}

/// One IPv4 address reported for a network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceAddress {
    pub name: String,
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub broadcast: Option<Ipv4Addr>,
}

/// Parse `ip -o -4 addr show` output into interface addresses.
/// Uses an explicit `brd` when present and otherwise derives the subnet
/// broadcast from the address and prefix. Point-to-point /31 and /32
/// addresses have no usable broadcast target.
pub fn parse_ip_addr_output(output: &str) -> Vec<InterfaceAddress> {
    let mut interfaces = Vec::new();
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
        if name.is_empty() {
            continue;
        }
        let fields: Vec<&str> = fields.collect();
        let Some(inet) = fields.iter().position(|field| *field == "inet") else {
            continue;
        };
        let Some((address, prefix_len)) = fields.get(inet + 1).and_then(|token| parse_inet(token))
        else {
            continue;
        };
        let explicit_broadcast = fields
            .iter()
            .position(|field| *field == "brd")
            .and_then(|index| fields.get(index + 1))
            .and_then(|token| token.parse::<Ipv4Addr>().ok());
        let broadcast = explicit_broadcast.or_else(|| subnet_broadcast(address, prefix_len));
        interfaces.push(InterfaceAddress {
            name: name.to_owned(),
            address,
            prefix_len,
            broadcast,
        });
    }
    interfaces
}

fn parse_inet(token: &str) -> Option<(Ipv4Addr, u8)> {
    let (address, prefix_len) = token.split_once('/')?;
    let address = address.parse::<Ipv4Addr>().ok()?;
    let prefix_len = prefix_len
        .parse::<u8>()
        .ok()
        .filter(|prefix| *prefix <= 32)?;
    Some((address, prefix_len))
}

fn subnet_broadcast(address: Ipv4Addr, prefix_len: u8) -> Option<Ipv4Addr> {
    if prefix_len > 30 {
        return None;
    }
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix_len))
    };
    Some(Ipv4Addr::from(u32::from(address) | !mask))
}

/// Choose broadcast targets for `filter` from parsed interfaces.
/// With no explicit filter, an empty result falls back to the limited global
/// broadcast address. An explicit filter never falls back, so a filter that
/// matches nothing cannot accidentally spray a global broadcast.
pub fn broadcast_targets_for(
    interfaces: &[InterfaceAddress],
    filter: &InterfaceFilter,
) -> Vec<SocketAddr> {
    let mut targets: Vec<SocketAddr> = interfaces
        .iter()
        .filter(|interface| filter.allows(&interface.name))
        .filter_map(|interface| interface.broadcast)
        .map(|broadcast| SocketAddr::from((broadcast, DISCOVERY_PORT)))
        .collect();
    targets.sort();
    targets.dedup();
    if targets.is_empty() && !filter.is_explicit() {
        targets.push(SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT)));
    }
    targets
}

fn broadcast_targets(filter: &InterfaceFilter) -> Vec<SocketAddr> {
    let interfaces = Command::new("ip")
        .args(["-o", "-4", "addr", "show"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| parse_ip_addr_output(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default();
    broadcast_targets_for(&interfaces, filter)
}

/// Read a directed discovery target from the environment.
pub fn target_from_env() -> Option<SocketAddr> {
    std::env::var(ENV_TARGET)
        .ok()
        .and_then(|value| value.trim().parse::<SocketAddr>().ok())
}

/// Options for one discovery attempt.
#[derive(Debug, Clone)]
pub struct DiscoverOptions {
    pub timeout: Duration,
    pub target: Option<SocketAddr>,
    pub filter: InterfaceFilter,
}

/// Bind the discovery responder. One daemon per host owns this port.
pub async fn bind(port: u16) -> std::io::Result<UdpSocket> {
    UdpSocket::bind(("0.0.0.0", port)).await
}

/// Reply to discovery queries until the socket is closed.
pub async fn serve(socket: UdpSocket, announcement: Announcement) -> std::io::Result<()> {
    let mut buffer = [0u8; 256];
    loop {
        let (len, source) = socket.recv_from(&mut buffer).await?;
        if &buffer[..len] != QUERY {
            continue;
        }
        if let Ok(payload) = serde_json::to_vec(&announcement) {
            let _ = socket.send_to(&payload, source).await;
        }
    }
}

/// Broadcast a query and collect valid announcements for `timeout`.
/// An explicit `target` wins; otherwise `LIMINA_DISCOVERY_TARGET` is used when
/// set. Broadcast discovery honors the interface filter environment.
pub async fn discover(
    timeout: Duration,
    target: Option<SocketAddr>,
) -> std::io::Result<Vec<Discovered>> {
    discover_with(DiscoverOptions {
        timeout,
        target,
        filter: InterfaceFilter::from_env(),
    })
    .await
}

/// Validate a directed target. The discovery socket is IPv4-only, and port 0
/// can never reach a responder; reject both instead of silently timing out.
fn validate_discovery_target(target: Option<SocketAddr>) -> std::io::Result<Option<SocketAddr>> {
    if let Some(target) = target {
        if !matches!(target, SocketAddr::V4(ref address) if address.port() != 0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "discovery target must be IPv4 with a non-zero port",
            ));
        }
    }
    Ok(target)
}

/// Run one discovery attempt with explicit options.
pub async fn discover_with(options: DiscoverOptions) -> std::io::Result<Vec<Discovered>> {
    let target = validate_discovery_target(options.target.or_else(target_from_env))?;
    let socket = UdpSocket::bind(("0.0.0.0", 0)).await?;
    socket.set_broadcast(true)?;
    let targets = match target {
        Some(target) => vec![target],
        None => broadcast_targets(&options.filter),
    };
    for target in targets {
        let _ = socket.send_to(QUERY, target).await;
    }
    let deadline = Instant::now() + options.timeout;
    let mut peers = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let received = tokio::time::timeout(remaining, socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, source))) = received else {
            break;
        };
        if let Ok(announcement) = serde_json::from_slice::<Announcement>(&buffer[..len]) {
            if announcement.valid()
                && !peers
                    .iter()
                    .any(|p: &Discovered| p.announcement.peer_id == announcement.peer_id)
            {
                peers.push(Discovered {
                    announcement,
                    address: source,
                });
            }
        }
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(include: &[&str], exclude: &[&str]) -> InterfaceFilter {
        InterfaceFilter {
            include: include
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
            exclude: exclude
                .iter()
                .map(|pattern| (*pattern).to_owned())
                .collect(),
        }
    }

    fn interface(name: &str, address: &str, prefix_len: u8) -> InterfaceAddress {
        let address: Ipv4Addr = address.parse().expect("address");
        InterfaceAddress {
            name: name.to_owned(),
            address,
            prefix_len,
            broadcast: subnet_broadcast(address, prefix_len),
        }
    }

    #[test]
    fn default_filter_keeps_lan_and_skips_virtual_interfaces() {
        let filter = InterfaceFilter::default();
        for name in ["eth0", "eth1", "wlan0", "br0", "metaverse"] {
            assert!(filter.allows(name), "{name} should be allowed");
        }
        for name in [
            "lo",
            "docker0",
            "DOCKER1",
            "veth0",
            "virbr0",
            "cni0",
            "meta",
            "tailscale0",
            "wg0",
            "tun0",
            "tap0",
        ] {
            assert!(!filter.allows(name), "{name} should be excluded");
        }
    }

    #[test]
    fn includes_override_default_virtual_exclusions() {
        for name in ["docker0", "tailscale0", "wg0", "tun0"] {
            assert!(
                filter(&[name], &[]).allows(name),
                "{name} should be included"
            );
        }
        assert!(filter(&["tail*"], &[]).allows("tailscale0"));
        assert!(filter(&["eth*"], &[]).allows("eth0"));
        assert!(filter(&["eth*"], &[]).allows("eth1"));
    }

    #[test]
    fn explicit_excludes_win_over_includes() {
        let filter = filter(&["eth*", "docker0"], &["ETH1", "docker*"]);
        assert!(filter.allows("eth0"));
        assert!(!filter.allows("eth1"));
        assert!(!filter.allows("docker0"));
    }

    #[test]
    fn loopback_requires_an_explicit_pattern() {
        assert!(!filter(&["*"], &[]).allows("lo"));
        assert!(filter(&["lo"], &[]).allows("lo"));
        assert!(filter(&["LO*"], &[]).allows("lo"));
    }

    #[test]
    fn pattern_lists_are_trimmed_lowercased_and_split() {
        assert_eq!(
            parse_pattern_list(" eth* , DOCKER*,, tailscale0 "),
            vec!["eth*", "docker*", "tailscale0"]
        );
    }

    #[test]
    fn parses_explicit_broadcast() {
        let output = r#"2: eth0    inet 192.0.2.20/24 brd 192.0.2.255 scope global dynamic noprefixroute eth0\       valid_lft 29792sec preferred_lft 29792sec"#;
        let interfaces = parse_ip_addr_output(output);
        assert_eq!(interfaces.len(), 1);
        assert_eq!(interfaces[0].name, "eth0");
        assert_eq!(interfaces[0].address, Ipv4Addr::new(192, 0, 2, 20));
        assert_eq!(interfaces[0].prefix_len, 24);
        assert_eq!(interfaces[0].broadcast, Some(Ipv4Addr::new(192, 0, 2, 255)));
    }

    #[test]
    fn computes_broadcast_when_brd_is_absent() {
        let output = r#"3: wg0    inet 192.0.2.10/24 scope global wg0\       valid_lft forever preferred_lft forever
4: tun0    inet 198.51.100.7/32 scope global tun0\       valid_lft forever preferred_lft forever
5: p2p0    inet 203.0.113.9/31 scope global p2p0\       valid_lft forever preferred_lft forever
6: veth0@if7    inet 198.51.100.1/30 brd 198.51.100.3 scope global veth0\       valid_lft forever preferred_lft forever"#;
        let interfaces = parse_ip_addr_output(output);
        assert_eq!(interfaces.len(), 4);
        assert_eq!(interfaces[0].broadcast, Some(Ipv4Addr::new(192, 0, 2, 255)));
        assert_eq!(interfaces[1].broadcast, None);
        assert_eq!(interfaces[1].prefix_len, 32);
        assert_eq!(interfaces[2].broadcast, None);
        assert_eq!(interfaces[2].prefix_len, 31);
        assert_eq!(interfaces[3].name, "veth0");
        assert_eq!(
            interfaces[3].broadcast,
            Some(Ipv4Addr::new(198, 51, 100, 3))
        );
    }

    #[test]
    fn selects_broadcast_targets_after_filtering() {
        let interfaces = vec![
            interface("eth0", "192.0.2.20", 24),
            interface("docker0", "198.51.100.1", 16),
            interface("wg0", "203.0.113.2", 24),
        ];
        assert_eq!(
            broadcast_targets_for(&interfaces, &InterfaceFilter::default()),
            vec![SocketAddr::from(([192, 0, 2, 255], DISCOVERY_PORT))]
        );
        let targets = broadcast_targets_for(&interfaces, &filter(&["wg0"], &[]));
        assert!(targets.contains(&SocketAddr::from(([192, 0, 2, 255], DISCOVERY_PORT))));
        assert!(targets.contains(&SocketAddr::from(([203, 0, 113, 255], DISCOVERY_PORT))));
        assert!(
            !targets
                .iter()
                .any(|target| target.ip() == Ipv4Addr::new(198, 51, 255, 255))
        );
    }

    #[test]
    fn empty_default_selection_falls_back_to_global_broadcast() {
        assert_eq!(
            broadcast_targets_for(&[], &InterfaceFilter::default()),
            vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))]
        );
    }

    #[test]
    fn discovery_target_rejects_ipv6_and_port_zero() {
        assert_eq!(
            validate_discovery_target(Some(SocketAddr::from(([192, 0, 2, 10], 7384))))
                .expect("ipv4 target"),
            Some(SocketAddr::from(([192, 0, 2, 10], 7384)))
        );
        assert_eq!(validate_discovery_target(None).expect("no target"), None);
        assert_eq!(
            validate_discovery_target(Some(SocketAddr::from(([192, 0, 2, 10], 0))))
                .expect_err("port zero")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            validate_discovery_target(Some("[::1]:7384".parse().expect("ipv6")))
                .expect_err("ipv6 target")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn empty_explicit_selection_has_no_global_fallback() {
        assert!(broadcast_targets_for(&[], &filter(&["wg*"], &[])).is_empty());
        assert!(broadcast_targets_for(&[], &filter(&[], &["eth0"])).is_empty());
        let interfaces = vec![interface("eth0", "192.0.2.20", 32)];
        assert!(broadcast_targets_for(&interfaces, &filter(&["wg*"], &[])).is_empty());
    }

    #[tokio::test]
    async fn discovers_responder_on_loopback() {
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = socket.local_addr().expect("addr");
        let announcement = Announcement::new(PeerId([7; 16]), Role::Controlled, "test-peer", 7381);
        let task = tokio::spawn(serve(socket, announcement.clone()));
        let peers = discover(Duration::from_secs(2), Some(address))
            .await
            .expect("discover");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].announcement, announcement);
        task.abort();
    }
}
