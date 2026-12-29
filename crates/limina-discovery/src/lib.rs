//! Unauthenticated LAN discovery for pairing UX.
//! Discovery only lists candidates. It never grants trust or focus; pairing
//! still requires the one-time code and pinned Ed25519 proof.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_proto::PeerId;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize, Serializer};
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub mod firewall;
pub mod mdns;

pub const DISCOVERY_PORT: u16 = 29383;
/// Default pairing TCP port advertised in discovery announcements.
pub const DEFAULT_PAIR_PORT: u16 = 29382;
pub const QUERY: &[u8] = b"LIMINA-DISCOVERY-V2";
pub const PROTOCOL_VERSION: u16 = 2;

/// Comma-separated interface patterns added to broadcast discovery.
pub const ENV_INCLUDE: &str = "LIMINA_DISCOVERY_INCLUDE";
/// Comma-separated interface patterns removed from broadcast discovery.
pub const ENV_EXCLUDE: &str = "LIMINA_DISCOVERY_EXCLUDE";
/// Optional `IP:PORT` for directed discovery over overlays and tunnels.
pub const ENV_TARGET: &str = "LIMINA_DISCOVERY_TARGET";

const DEFAULT_EXCLUDES: &[&str] = &[
    "lo",
    "lo0",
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
    "vethernet*",
    "*wsl*",
    "*hyper-v*",
    "*vmware*",
    "*virtualbox*",
    "*bluetooth*",
    "*loopback*",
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Announcement {
    pub protocol: u16,
    pub peer_id: PeerId,
    pub name: String,
    pub port: u16,
    pub pair_port: u16,
    /// True only while this node is actively showing a one-time pairing code.
    pub pairing_active: bool,
    /// Random public token published only while a pairing code is displayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_session_id: Option<String>,
    /// Remaining lifetime of the displayed pairing code, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_expires_in_secs: Option<u64>,
    /// Active network id, when this node currently belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    /// Human-readable active network name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_name: Option<String>,
}

impl Serialize for Announcement {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let include_pairing_session = self.pairing_active && self.pairing_session_id.is_some();
        let field_count = 6
            + usize::from(include_pairing_session)
            + usize::from(self.pairing_expires_in_secs.is_some())
            + usize::from(self.network_id.is_some())
            + usize::from(self.network_name.is_some());
        let mut state = serializer.serialize_struct("Announcement", field_count)?;
        state.serialize_field("protocol", &self.protocol)?;
        state.serialize_field("peer_id", &self.peer_id)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("port", &self.port)?;
        state.serialize_field("pair_port", &self.pair_port)?;
        state.serialize_field("pairing_active", &self.pairing_active)?;
        if include_pairing_session {
            state.serialize_field("pairing_session_id", &self.pairing_session_id)?;
        }
        if let Some(expires) = &self.pairing_expires_in_secs {
            state.serialize_field("pairing_expires_in_secs", expires)?;
        }
        if let Some(network_id) = &self.network_id {
            state.serialize_field("network_id", network_id)?;
        }
        if let Some(network_name) = &self.network_name {
            state.serialize_field("network_name", network_name)?;
        }
        state.end()
    }
}

impl Announcement {
    pub fn new(peer_id: PeerId, name: impl Into<String>, port: u16) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            peer_id,
            name: name.into(),
            port,
            pair_port: DEFAULT_PAIR_PORT,
            pairing_active: false,
            pairing_session_id: None,
            pairing_expires_in_secs: None,
            network_id: None,
            network_name: None,
        }
    }

    /// Build a daemon announcement from identity and network metadata.
    pub fn node(peer_id: PeerId, name: impl Into<String>, port: u16) -> Self {
        Self::new(peer_id, name, port)
    }

    pub fn with_network(
        mut self,
        network_id: Option<impl Into<String>>,
        network_name: Option<impl Into<String>>,
    ) -> Self {
        self.network_id = network_id.map(Into::into);
        self.network_name = network_name.map(Into::into);
        self
    }

    pub fn with_pair_port(mut self, pair_port: u16) -> Self {
        self.pair_port = pair_port;
        self
    }

    pub(crate) fn valid(&self) -> bool {
        fn valid_optional(value: Option<&str>, max_len: usize) -> bool {
            value.is_none_or(|text| {
                !text.trim().is_empty()
                    && text.len() <= max_len
                    && !text.chars().any(char::is_control)
            })
        }
        let valid_pairing = if self.pairing_active {
            self.pair_port != 0
                && self.pairing_session_id.as_deref().is_none_or(|session| {
                    session.len() == 32 && session.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        } else {
            self.pairing_session_id.is_none()
        };
        self.protocol == PROTOCOL_VERSION
            && !self.name.is_empty()
            && self.name.len() <= 128
            && !self.name.chars().any(char::is_control)
            && self.port != 0
            && valid_optional(self.network_id.as_deref(), 64)
            && valid_optional(self.network_name.as_deref(), 128)
            && valid_pairing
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
        self.allows_any([interface])
    }

    /// Whether broadcast discovery should use an interface known by several
    /// names. Windows adapters expose a friendly name, a GUID, and a
    /// description; an alias can satisfy an include while a default-excluded
    /// name (for example `vEthernet (WSL)`) still keeps the adapter out.
    pub fn allows_any<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> bool {
        let names: Vec<String> = normalize_interface_names(names);
        let loopback = names.iter().any(|name| is_loopback_interface_name(name));
        self.allows_normalized(&names, loopback)
    }

    /// Whether discovery should use an interface with `names` and `address`.
    /// Loopback names and loopback addresses require an explicit interface
    /// include pattern other than a bare wildcard.
    pub fn allows_address<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
        address: IpAddr,
    ) -> bool {
        let names: Vec<String> = normalize_interface_names(names);
        let loopback =
            address.is_loopback() || names.iter().any(|name| is_loopback_interface_name(name));
        self.allows_normalized(&names, loopback)
    }

    fn allows_normalized(&self, names: &[String], loopback: bool) -> bool {
        if names.is_empty() {
            return false;
        }
        if names.iter().any(|name| {
            self.exclude
                .iter()
                .any(|pattern| pattern_matches(pattern, name))
        }) {
            return false;
        }
        if loopback {
            return names.iter().any(|name| {
                self.include
                    .iter()
                    .any(|pattern| !is_match_all(pattern) && pattern_matches(pattern, name))
            });
        }
        names.iter().any(|name| {
            self.include
                .iter()
                .any(|pattern| pattern_matches(pattern, name))
        }) || names.iter().all(|name| !is_default_excluded(name))
    }
}

fn normalize_interface_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    names
        .into_iter()
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect()
}

pub(crate) fn is_loopback_interface_name(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "lo" | "lo0")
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
    let name = name.to_ascii_lowercase();
    if !pattern.contains('*') {
        return name == pattern;
    }
    wildcard_match(pattern.as_bytes(), name.as_bytes())
}

fn wildcard_match(pattern: &[u8], name: &[u8]) -> bool {
    let mut pattern_index = 0usize;
    let mut name_index = 0usize;
    let mut star = None;
    let mut star_name = 0usize;
    while name_index < name.len() {
        if pattern_index < pattern.len() && pattern[pattern_index] == name[name_index] {
            pattern_index += 1;
            name_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star = Some(pattern_index);
            pattern_index += 1;
            star_name = name_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_name += 1;
            name_index = star_name;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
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
    /// Additional names the adapter answers to (for example the Windows GUID
    /// and description). Filters match any of them.
    pub aliases: Vec<String>,
    pub address: Ipv4Addr,
    pub prefix_len: u8,
    pub broadcast: Option<Ipv4Addr>,
}

impl InterfaceAddress {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name.as_str()).chain(self.aliases.iter().map(String::as_str))
    }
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
            aliases: Vec::new(),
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
        .filter(|interface| filter.allows_address(interface.names(), IpAddr::V4(interface.address)))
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

#[cfg(unix)]
mod unix_interfaces {
    use super::InterfaceAddress;
    use nix::ifaddrs::getifaddrs;

    pub(super) fn interface_addresses() -> Vec<InterfaceAddress> {
        let Ok(addresses) = getifaddrs() else {
            return Vec::new();
        };
        let mut interfaces = Vec::new();
        for interface in addresses {
            let Some(address) = interface
                .address
                .as_ref()
                .and_then(|address| address.as_sockaddr_in())
                .map(|address| address.ip())
            else {
                continue;
            };
            if address.is_unspecified() {
                continue;
            }
            let prefix_len = interface
                .netmask
                .as_ref()
                .and_then(|mask| mask.as_sockaddr_in())
                .map(|mask| u32::from(mask.ip()).leading_ones() as u8)
                .unwrap_or(32);
            let broadcast = interface
                .broadcast
                .as_ref()
                .and_then(|broadcast| broadcast.as_sockaddr_in())
                .map(|broadcast| broadcast.ip())
                .or_else(|| super::subnet_broadcast(address, prefix_len));
            interfaces.push(InterfaceAddress {
                name: interface.interface_name,
                aliases: Vec::new(),
                address,
                prefix_len,
                broadcast,
            });
        }
        interfaces
    }
}

#[cfg(all(not(target_os = "windows"), not(unix)))]
fn broadcast_targets(_filter: &InterfaceFilter) -> Vec<SocketAddr> {
    Vec::new()
}

#[cfg(unix)]
fn broadcast_targets(filter: &InterfaceFilter) -> Vec<SocketAddr> {
    let interfaces = unix_interfaces::interface_addresses();
    broadcast_targets_for(&interfaces, filter)
}

/// Enumerate active IPv4 interface addresses without spawning platform tools.
pub fn interface_addresses() -> Vec<InterfaceAddress> {
    #[cfg(unix)]
    {
        unix_interfaces::interface_addresses()
    }
    #[cfg(target_os = "windows")]
    {
        windows::interface_addresses(&windows::adapters())
    }
    #[cfg(all(not(target_os = "windows"), not(unix)))]
    {
        Vec::new()
    }
}

/// Windows has no `ip` command in PATH under Session 0, and `ip` from a WSL2 or
/// Docker install would report the wrong adapters. Enumerate Win32 adapters
/// directly instead.
#[cfg(target_os = "windows")]
fn broadcast_targets(filter: &InterfaceFilter) -> Vec<SocketAddr> {
    let interfaces = windows::interface_addresses(&windows::adapters());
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

/// How often a scan window repeats its discovery query.
pub const DISCOVERY_RETRY_INTERVAL: Duration = Duration::from_millis(750);
/// Maximum candidates returned by one discovery scan or merge.
pub const MAX_DISCOVERED_RESULTS: usize = 256;
/// Maximum candidates accepted from one source IP in a scan or merge.
pub const MAX_DISCOVERED_PER_SOURCE: usize = 32;
/// Number of unsolicited announcement datagrams sent in a pairing pulse.
pub const PAIRING_PULSE_COPIES: usize = 3;
const PAIRING_PULSE_GAP: Duration = Duration::from_millis(40);
const SCAN_RECEIVE_RATE_WINDOW: Duration = Duration::from_secs(1);
const MAX_SCAN_RECEIVES_GLOBAL: u32 = 128;
const MAX_SCAN_RECEIVES_PER_SOURCE: u32 = 16;
const MAX_SCAN_RECEIVE_SOURCES: usize = 256;

/// Bind the discovery responder with shared-bind semantics so multiple local
/// clients/processes do not conflict on the fixed LAN discovery port.
pub async fn bind(port: u16) -> std::io::Result<UdpSocket> {
    bind_udp(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).await
}

async fn bind_udp(address: SocketAddr) -> std::io::Result<UdpSocket> {
    #[cfg(target_os = "windows")]
    {
        windows::bind_udp(address)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        UdpSocket::from_std(socket.into())
    }
}

/// Whether a receive error is a transient ICMP artefact rather than a dead
/// socket. Windows surfaces an ICMP port-unreachable for an earlier datagram
/// as `WSAECONNRESET` (10054) on the next receive; that must never end a
/// long-lived listener.
pub(crate) fn is_transient_recv_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted
    )
}

/// Reply to discovery queries with a fixed announcement until the socket is
/// closed.
pub async fn serve(socket: UdpSocket, announcement: Announcement) -> std::io::Result<()> {
    serve_dynamic(socket, Arc::new(Mutex::new(announcement))).await
}

/// Reply to discovery queries using the latest announcement snapshot. The
/// node updates the shared announcement on network and device-name changes.
pub async fn serve_dynamic(
    socket: UdpSocket,
    announcement: Arc<Mutex<Announcement>>,
) -> std::io::Result<()> {
    let started = Instant::now();
    let mut limiter = mdns::ResponseLimiter::new();
    let mut buffer = [0u8; 256];
    loop {
        let (len, source) = match socket.recv_from(&mut buffer).await {
            Ok(received) => received,
            Err(err) if is_transient_recv_error(&err) => continue,
            Err(err) => return Err(err),
        };
        if &buffer[..len] != QUERY {
            continue;
        }
        if !limiter.allow(started.elapsed(), source.ip(), false) {
            continue;
        }
        let current = announcement
            .lock()
            .ok()
            .and_then(|announcement| announcement.valid().then(|| announcement.clone()));
        if let Some(current) = current
            && let Ok(payload) = serde_json::to_vec(&current)
        {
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
    if let Some(target) = target
        && !matches!(target, SocketAddr::V4(ref address) if address.port() != 0)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "discovery target must be IPv4 with a non-zero port",
        ));
    }
    Ok(target)
}

/// Whether a streaming discovery callback wants more results or wants to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryControl {
    Continue,
    Stop,
}

/// Run one discovery attempt with explicit options. Queries are repeated
/// every [`DISCOVERY_RETRY_INTERVAL`] while the timeout window is open so a
/// lost Wi-Fi broadcast does not leave the scan empty.
pub async fn discover_with(options: DiscoverOptions) -> std::io::Result<Vec<Discovered>> {
    discover_stream_with(options, |_| DiscoveryControl::Continue).await
}

/// Like [`discover_with`], but invokes `on_peer` as soon as each new peer is
/// accepted. Returning [`DiscoveryControl::Stop`] ends the scan early and
/// returns the peers collected so far.
pub async fn discover_stream_with(
    options: DiscoverOptions,
    mut on_peer: impl FnMut(&Discovered) -> DiscoveryControl,
) -> std::io::Result<Vec<Discovered>> {
    let target = validate_discovery_target(options.target.or_else(target_from_env))?;
    let socket = bind_udp(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    socket.set_broadcast(true)?;
    let targets = match target {
        Some(target) => vec![target],
        None => broadcast_targets(&options.filter),
    };
    for target in &targets {
        let _ = socket.send_to(QUERY, *target).await;
    }
    let started = Instant::now();
    let deadline = started + options.timeout;
    let mut next_query = Instant::now() + DISCOVERY_RETRY_INTERVAL;
    let mut peers = Vec::new();
    let mut index = DiscoveryIndex::default();
    let mut receive_limiter = ScanReceiveLimiter::new();
    let mut buffer = [0u8; 1024];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let next = next_query.min(deadline);
        let wait = next.saturating_duration_since(now);
        tokio::select! {
            received = socket.recv_from(&mut buffer) => {
                let (len, source) = match received {
                    Ok(received) => received,
                    Err(err) if is_transient_recv_error(&err) => continue,
                    Err(_) => break,
                };
                if !receive_limiter.allow(started.elapsed(), source.ip()) {
                    continue;
                }
                if let Ok(announcement) = serde_json::from_slice::<Announcement>(&buffer[..len])
                    && index.push(&mut peers, announcement, source)
                {
                    let control = peers
                        .last()
                        .map_or(DiscoveryControl::Continue, &mut on_peer);
                    if control == DiscoveryControl::Stop
                        || peers.len() >= MAX_DISCOVERED_RESULTS
                    {
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(wait) => {
                if Instant::now() >= deadline {
                    break;
                }
                for target in &targets {
                    let _ = socket.send_to(QUERY, *target).await;
                }
                next_query = Instant::now() + DISCOVERY_RETRY_INTERVAL;
            }
        }
    }
    Ok(peers)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DiscoveredKey {
    peer_id: PeerId,
    source_ip: IpAddr,
    pair_port: u16,
}

/// Set-backed discovery result accumulator enforcing total and per-source caps.
#[derive(Debug, Default)]
pub(crate) struct DiscoveryIndex {
    seen: HashSet<DiscoveredKey>,
    per_source: HashMap<IpAddr, usize>,
}

impl DiscoveryIndex {
    pub(crate) fn from_peers(peers: &[Discovered]) -> Self {
        let mut index = Self::default();
        for peer in peers {
            index.record_existing(peer);
        }
        index
    }

    fn record_existing(&mut self, peer: &Discovered) {
        let source_ip = peer.address.ip();
        self.seen.insert(DiscoveredKey {
            peer_id: peer.announcement.peer_id,
            source_ip,
            pair_port: peer.announcement.pair_port,
        });
        *self.per_source.entry(source_ip).or_default() += 1;
    }

    pub(crate) fn push(
        &mut self,
        peers: &mut Vec<Discovered>,
        announcement: Announcement,
        source: SocketAddr,
    ) -> bool {
        if !announcement.valid() || peers.len() >= MAX_DISCOVERED_RESULTS {
            return false;
        }
        let source_ip = source.ip();
        let key = DiscoveredKey {
            peer_id: announcement.peer_id,
            source_ip,
            pair_port: announcement.pair_port,
        };
        if self.seen.contains(&key) {
            return false;
        }
        if self.per_source.get(&source_ip).copied().unwrap_or(0) >= MAX_DISCOVERED_PER_SOURCE {
            return false;
        }
        self.seen.insert(key);
        *self.per_source.entry(source_ip).or_default() += 1;
        peers.push(Discovered {
            announcement,
            address: source,
        });
        true
    }
}

/// Scan-side receive budget applied before parsing untrusted datagrams.
#[derive(Debug)]
pub(crate) struct ScanReceiveLimiter {
    window_start: Duration,
    global: u32,
    sources: HashMap<IpAddr, u32>,
}

impl ScanReceiveLimiter {
    pub(crate) fn new() -> Self {
        Self {
            window_start: Duration::ZERO,
            global: 0,
            sources: HashMap::new(),
        }
    }

    pub(crate) fn allow(&mut self, now: Duration, source: IpAddr) -> bool {
        if now.saturating_sub(self.window_start) >= SCAN_RECEIVE_RATE_WINDOW {
            self.window_start = now;
            self.global = 0;
            self.sources.clear();
        }
        if self.global >= MAX_SCAN_RECEIVES_GLOBAL {
            return false;
        }
        if !self.sources.contains_key(&source) && self.sources.len() >= MAX_SCAN_RECEIVE_SOURCES {
            return false;
        }
        let count = self.sources.entry(source).or_default();
        if *count >= MAX_SCAN_RECEIVES_PER_SOURCE {
            return false;
        }
        self.global = self.global.saturating_add(1);
        *count = count.saturating_add(1);
        true
    }
}

/// Broadcast a short pulse of the current announcement when the local
/// pairing window opens or closes. This is best-effort; scanners still query
/// periodically and treat these unsolicited packets only as hints.
pub async fn pulse_announcement(announcement: &Announcement) -> std::io::Result<()> {
    if !announcement.valid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid announcement for pulse",
        ));
    }
    let socket = bind_udp(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    socket.set_broadcast(true)?;
    let mut targets = broadcast_targets(&InterfaceFilter::from_env());
    if let Some(target) = target_from_env()
        && target.is_ipv4()
        && target.port() != 0
        && !targets.contains(&target)
    {
        targets.push(target);
    }
    send_announcement_pulse_to(&socket, &targets, announcement).await
}

async fn send_announcement_pulse_to(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    announcement: &Announcement,
) -> std::io::Result<()> {
    if !announcement.valid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid announcement for pulse",
        ));
    }
    let payload = serde_json::to_vec(announcement)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    for copy in 0..PAIRING_PULSE_COPIES {
        for target in targets {
            let _ = socket.send_to(&payload, *target).await;
        }
        if copy + 1 < PAIRING_PULSE_COPIES {
            tokio::time::sleep(PAIRING_PULSE_GAP).await;
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod windows {
    use std::io;
    use std::mem::size_of;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::windows::io::AsRawSocket;
    use std::ptr;

    use tokio::net::UdpSocket;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_UNICAST_ADDRESS_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, SIO_UDP_CONNRESET, SOCKADDR_IN, WSAIoctl,
    };

    use super::{InterfaceAddress, subnet_broadcast};

    /// One IPv4 address of an up, non-loopback adapter.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Adapter {
        /// Friendly name first, then the GUID and description aliases.
        pub names: Vec<String>,
        pub address: Ipv4Addr,
        pub prefix_len: u8,
    }

    /// Adapter addresses for every up, non-loopback IPv4 interface.
    pub(super) fn adapters() -> Vec<Adapter> {
        let mut size: u32 = 15 * 1024;
        for _ in 0..8 {
            let mut storage = vec![0u64; (size as usize).div_ceil(size_of::<u64>())];
            // SAFETY: `storage` is writable and 8-byte aligned, and `size`
            // states its capacity in bytes; the API only writes the adapter
            // list and updates the required size.
            let result = unsafe {
                GetAdaptersAddresses(
                    u32::from(AF_INET),
                    GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                    ptr::null(),
                    storage.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            if result == ERROR_BUFFER_OVERFLOW {
                continue;
            }
            if result != NO_ERROR {
                return Vec::new();
            }
            // SAFETY: a successful call wrote a well-formed adapter list into
            // `storage`, which stays borrowed for the whole traversal.
            return unsafe { collect_adapters(storage.as_ptr().cast()) };
        }
        Vec::new()
    }

    pub(super) fn interface_addresses(adapters: &[Adapter]) -> Vec<InterfaceAddress> {
        adapters
            .iter()
            .map(|adapter| {
                let mut names = adapter.names.iter();
                InterfaceAddress {
                    name: names.next().cloned().unwrap_or_default(),
                    aliases: names.cloned().collect(),
                    address: adapter.address,
                    prefix_len: adapter.prefix_len,
                    broadcast: subnet_broadcast(adapter.address, adapter.prefix_len),
                }
            })
            .collect()
    }

    /// # Safety
    /// `first` must point at an adapter list produced by `GetAdaptersAddresses`
    /// that stays valid for the duration of the call.
    unsafe fn collect_adapters(mut first: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<Adapter> {
        let mut adapters = Vec::new();
        // SAFETY: the caller guarantees the pointer chain is valid.
        while let Some(adapter) = unsafe { first.as_ref() } {
            first = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let mut names = Vec::new();
            let friendly = wide_string(adapter.FriendlyName);
            if !friendly.is_empty() {
                names.push(friendly);
            }
            let guid = narrow_string(adapter.AdapterName);
            if !guid.is_empty() {
                names.push(guid);
            }
            let description = wide_string(adapter.Description);
            if !description.is_empty() {
                names.push(description);
            }
            let mut unicast = adapter.FirstUnicastAddress;
            // SAFETY: `FirstUnicastAddress` heads a valid list owned by the
            // adapter list while it is alive.
            while let Some(unicast_address) = unsafe { unicast.as_ref() } {
                unicast = unicast_address.Next;
                let Some((address, prefix_len)) = ipv4_unicast(unicast_address) else {
                    continue;
                };
                if address.is_loopback() || address.is_unspecified() {
                    continue;
                }
                adapters.push(Adapter {
                    names: names.clone(),
                    address,
                    prefix_len,
                });
            }
        }
        adapters
    }

    fn ipv4_unicast(address: &IP_ADAPTER_UNICAST_ADDRESS_LH) -> Option<(Ipv4Addr, u8)> {
        let sockaddr = address.Address.lpSockaddr;
        if sockaddr.is_null() || address.Address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 {
            return None;
        }
        // SAFETY: the length check above proves `sockaddr` covers a
        // `SOCKADDR_IN`; `read_unaligned` avoids assuming 4-byte alignment on
        // a `SOCKADDR` pointer.
        let sockaddr = unsafe { std::ptr::read_unaligned(sockaddr.cast::<SOCKADDR_IN>()) };
        if sockaddr.sin_family != AF_INET {
            return None;
        }
        // SAFETY: `S_addr` is the union member holding the same four bytes.
        let ip = Ipv4Addr::from(unsafe { sockaddr.sin_addr.S_un.S_addr }.to_ne_bytes());
        Some((ip, address.OnLinkPrefixLength))
    }

    fn wide_string(value: windows_sys::core::PWSTR) -> String {
        if value.is_null() {
            return String::new();
        }
        let mut len = 0;
        // SAFETY: adapter strings are null terminated, so the loop stops at
        // the terminator before reading past the allocation.
        while unsafe { *value.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the first `len` units of `value` are initialized and stay
        // alive while they are borrowed.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, len) })
    }

    fn narrow_string(value: windows_sys::core::PSTR) -> String {
        if value.is_null() {
            return String::new();
        }
        let mut len = 0;
        // SAFETY: adapter names are null terminated, so the loop stops at the
        // terminator before reading past the allocation.
        while unsafe { *value.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: the first `len` bytes of `value` are initialized and stay
        // alive while they are borrowed.
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(value, len) }).into_owned()
    }

    pub(super) fn bind_udp(address: SocketAddr) -> io::Result<UdpSocket> {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        let socket = UdpSocket::from_std(socket.into())?;
        disable_udp_connreset(&socket);
        Ok(socket)
    }

    /// Windows reports an ICMP port-unreachable for an earlier datagram as
    /// `WSAECONNRESET` on the next receive unless this ioctl turns that off.
    /// Best effort: the receive loops also tolerate the error.
    fn disable_udp_connreset(socket: &UdpSocket) {
        let disabled: u32 = 0;
        let mut returned: u32 = 0;
        // SAFETY: `socket` owns a live WinSock handle; the ioctl reads four
        // bytes from `disabled` and writes the unused count to `returned`.
        let _ = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as usize,
                SIO_UDP_CONNRESET,
                (&disabled as *const u32).cast(),
                size_of::<u32>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
                None,
            )
        };
    }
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
            aliases: Vec::new(),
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
        assert!(!InterfaceFilter::default().allows("lo0"));
        assert!(!filter(&["*"], &[]).allows("lo0"));
        assert!(filter(&["lo0"], &[]).allows("lo0"));
        assert!(filter(&["lo*"], &[]).allows("lo0"));
        assert!(
            !InterfaceFilter::default().allows_address(["lo0"], IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
        assert!(
            !InterfaceFilter::default().allows_address(["eth0"], IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
        assert!(
            !InterfaceFilter::default()
                .allows_address(["eth0"], "::1".parse().expect("v6 loopback"))
        );
        assert!(filter(&["eth0"], &[]).allows_address(["eth0"], IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let loopback = InterfaceAddress {
            name: "lo".to_owned(),
            aliases: Vec::new(),
            address: Ipv4Addr::LOCALHOST,
            prefix_len: 8,
            broadcast: Some(Ipv4Addr::new(127, 255, 255, 255)),
        };
        let explicit_other = filter(&[], &["eth*"]);
        assert!(explicit_other.is_explicit());
        assert!(broadcast_targets_for(std::slice::from_ref(&loopback), &explicit_other).is_empty());
        assert_eq!(
            broadcast_targets_for(&[loopback], &filter(&["lo"], &[])),
            vec![SocketAddr::from(([127, 255, 255, 255], DISCOVERY_PORT))]
        );
        let bsd_loopback = InterfaceAddress {
            name: "lo0".to_owned(),
            aliases: Vec::new(),
            address: Ipv4Addr::LOCALHOST,
            prefix_len: 8,
            broadcast: Some(Ipv4Addr::new(127, 255, 255, 255)),
        };
        assert_eq!(
            broadcast_targets_for(
                std::slice::from_ref(&bsd_loopback),
                &InterfaceFilter::default()
            ),
            vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))]
        );
        assert!(
            broadcast_targets_for(std::slice::from_ref(&bsd_loopback), &filter(&[], &["eth*"]))
                .is_empty()
        );
        assert_eq!(
            broadcast_targets_for(&[bsd_loopback], &filter(&["lo0"], &[])),
            vec![SocketAddr::from(([127, 255, 255, 255], DISCOVERY_PORT))]
        );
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
            validate_discovery_target(Some(SocketAddr::from(([192, 0, 2, 10], 29383))))
                .expect("ipv4 target"),
            Some(SocketAddr::from(([192, 0, 2, 10], 29383)))
        );
        assert_eq!(validate_discovery_target(None).expect("no target"), None);
        assert_eq!(
            validate_discovery_target(Some(SocketAddr::from(([192, 0, 2, 10], 0))))
                .expect_err("port zero")
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            validate_discovery_target(Some("[::1]:29383".parse().expect("ipv6")))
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

    #[test]
    fn wildcard_filters_exclude_windows_virtual_adapters_by_default() {
        let defaults = InterfaceFilter::default();
        for name in [
            "vEthernet (WSL)",
            "Hyper-V Virtual Ethernet Adapter",
            "VMware Network Adapter VMnet8",
            "VirtualBox Host-Only Ethernet Adapter",
            "Bluetooth Device (Personal Area Network)",
            "Loopback Pseudo-Interface 1",
            "vEthernet (Default Switch)",
        ] {
            assert!(
                !defaults.allows(name),
                "{name} should be excluded by default"
            );
        }
        assert!(filter(&["*wsl*"], &[]).allows("vEthernet (WSL)"));
        assert!(filter(&["*vmnet*"], &[]).allows("VMware Network Adapter VMnet8"));
        assert!(filter(&["eth0"], &["*WSL*"]).allows("eth0"));
    }

    #[test]
    fn streaming_discovery_can_stop_after_first_peer() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let socket = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind");
            let address = socket.local_addr().expect("addr");
            let announcement = Announcement::new(PeerId([8; 16]), "stream-peer", 29381);
            let task = tokio::spawn(serve(socket, announcement.clone()));
            let started = std::time::Instant::now();
            let mut seen = 0usize;
            let peers = discover_stream_with(
                DiscoverOptions {
                    timeout: Duration::from_secs(2),
                    target: Some(address),
                    filter: InterfaceFilter::default(),
                },
                |_peer| {
                    seen += 1;
                    DiscoveryControl::Stop
                },
            )
            .await
            .expect("stream discovery");
            assert_eq!(seen, 1);
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].announcement, announcement);
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "stream discovery waited for timeout: {:?}",
                started.elapsed()
            );
            task.abort();
        });
    }

    #[tokio::test]
    async fn discovers_responder_on_loopback() {
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = socket.local_addr().expect("addr");
        let announcement = Announcement::new(PeerId([7; 16]), "test-peer", 29381);
        let task = tokio::spawn(serve(socket, announcement.clone()));
        let peers = discover(Duration::from_secs(2), Some(address))
            .await
            .expect("discover");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].announcement, announcement);
        task.abort();
    }

    #[test]
    fn aliases_participate_in_interface_filtering() {
        let interfaces = vec![InterfaceAddress {
            name: "Ethernet".to_owned(),
            aliases: vec!["{2a3b4c5d-0000-0000-0000-000000000000}".to_owned()],
            address: Ipv4Addr::new(192, 0, 2, 20),
            prefix_len: 24,
            broadcast: Some(Ipv4Addr::new(192, 0, 2, 255)),
        }];
        let expected = vec![SocketAddr::from(([192, 0, 2, 255], DISCOVERY_PORT))];
        assert_eq!(
            broadcast_targets_for(&interfaces, &InterfaceFilter::default()),
            expected
        );
        assert_eq!(
            broadcast_targets_for(&interfaces, &filter(&["{2A3B*"], &[])),
            expected
        );
    }

    #[test]
    fn default_excluded_primary_name_wins_over_alias() {
        let interfaces = vec![InterfaceAddress {
            name: "vEthernet (WSL)".to_owned(),
            aliases: vec!["{11111111-1111-1111-1111-111111111111}".to_owned()],
            address: Ipv4Addr::new(192, 0, 2, 1),
            prefix_len: 24,
            broadcast: Some(Ipv4Addr::new(192, 0, 2, 255)),
        }];
        // The friendly name matches `veth*`, so the default filter skips the
        // adapter even though its GUID alias does not; only the global
        // fallback remains.
        assert_eq!(
            broadcast_targets_for(&interfaces, &InterfaceFilter::default()),
            vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))]
        );
        // Explicitly including the alias overrides the default exclusion.
        assert_eq!(
            broadcast_targets_for(&interfaces, &filter(&["{1111*"], &[])),
            vec![SocketAddr::from(([192, 0, 2, 255], DISCOVERY_PORT))]
        );
    }

    #[test]
    fn reset_and_interrupt_are_transient_receive_errors() {
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::Interrupted,
        ] {
            assert!(is_transient_recv_error(&std::io::Error::from(kind)));
        }
        for kind in [
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::BrokenPipe,
        ] {
            assert!(!is_transient_recv_error(&std::io::Error::from(kind)));
        }
    }

    #[test]
    fn network_metadata_round_trips_and_validates() {
        let announcement = Announcement::node(PeerId([8; 16]), "node", 29381)
            .with_pair_port(29382)
            .with_network(Some("network-id"), Some("Home Network"));
        let json = serde_json::to_string(&announcement).expect("serialize");
        let parsed: Announcement = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, announcement);
        assert_eq!(parsed.network_id.as_deref(), Some("network-id"));
        assert_eq!(parsed.network_name.as_deref(), Some("Home Network"));
        assert!(parsed.valid());

        for (id, name) in [
            (Some("".to_owned()), None),
            (Some("   ".to_owned()), None),
            (Some("x".repeat(65)), None),
            (Some("bad\u{1b}id".to_owned()), None),
            (None, Some("".to_owned())),
            (None, Some("x".repeat(129))),
            (None, Some("bad\u{1b}name".to_owned())),
        ] {
            let mut malformed = announcement.clone();
            malformed.network_id = id;
            malformed.network_name = name;
            assert!(!malformed.valid());
        }
    }

    #[tokio::test]
    async fn dynamic_responder_serves_updated_network_metadata() {
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind");
        let address = socket.local_addr().expect("addr");
        let shared = Arc::new(Mutex::new(
            Announcement::node(PeerId([9; 16]), "node", 29381)
                .with_network(Some("home-id"), Some("Home")),
        ));
        let task = tokio::spawn(serve_dynamic(socket, shared.clone()));
        let first = discover(Duration::from_millis(750), Some(address))
            .await
            .expect("first discover");
        assert_eq!(first[0].announcement.network_id.as_deref(), Some("home-id"));
        assert_eq!(first[0].announcement.network_name.as_deref(), Some("Home"));

        {
            let mut announcement = shared.lock().expect("announcement");
            announcement.name = "renamed".to_owned();
            announcement.network_id = Some("office-id".to_owned());
            announcement.network_name = Some("Office".to_owned());
        }
        let second = discover(Duration::from_millis(750), Some(address))
            .await
            .expect("second discover");
        assert_eq!(second[0].announcement.name, "renamed");
        assert_eq!(
            second[0].announcement.network_id.as_deref(),
            Some("office-id")
        );
        assert_eq!(
            second[0].announcement.network_name.as_deref(),
            Some("Office")
        );
        task.abort();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_adapter_aliases_select_broadcast_targets() {
        let adapters = [super::windows::Adapter {
            names: vec![
                "Ethernet".to_owned(),
                "{aabbccdd-0000-0000-0000-000000000000}".to_owned(),
            ],
            address: Ipv4Addr::new(192, 0, 2, 20),
            prefix_len: 24,
        }];
        let interfaces = super::windows::interface_addresses(&adapters);
        let expected = vec![SocketAddr::from(([192, 0, 2, 255], DISCOVERY_PORT))];
        assert_eq!(
            broadcast_targets_for(&interfaces, &InterfaceFilter::default()),
            expected
        );
        assert_eq!(
            broadcast_targets_for(&interfaces, &filter(&["{aabbccdd*"], &[])),
            expected
        );
        assert!(broadcast_targets_for(&interfaces, &filter(&[], &["ethernet"])).is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_adapter_enumeration_skips_loopback_addresses() {
        for adapter in super::windows::adapters() {
            assert!(!adapter.address.is_loopback());
            assert!(!adapter.address.is_unspecified());
            assert!(adapter.prefix_len <= 32);
            assert!(!adapter.names.is_empty());
        }
    }

    #[test]
    fn malicious_first_responder_does_not_mask_same_peer_from_other_source() {
        let peer = PeerId([0x55; 16]);
        let announcement = Announcement::node(peer, "node", 29381).with_pair_port(29382);
        let malicious: SocketAddr = "192.0.2.99:29381".parse().expect("malicious source");
        let real: SocketAddr = "192.0.2.10:29381".parse().expect("real source");
        let mut peers = Vec::new();
        let mut index = DiscoveryIndex::default();
        assert!(index.push(&mut peers, announcement.clone(), malicious));
        assert!(index.push(&mut peers, announcement.clone(), real));
        assert_eq!(
            peers.len(),
            2,
            "an early different source must not mask the real node"
        );
        assert!(peers.iter().any(|peer| peer.address == real));

        let duplicate: SocketAddr = "192.0.2.10:9000".parse().expect("duplicate source");
        assert!(!index.push(&mut peers, announcement.clone(), duplicate));
        assert_eq!(
            peers.len(),
            2,
            "same source ip and pair_port dedupe regardless of source port"
        );

        let mut other_port = announcement;
        other_port.pair_port = 29384;
        assert!(index.push(&mut peers, other_port, real));
        assert_eq!(peers.len(), 3, "pair_port is part of the dedupe key");
    }

    #[test]
    fn discovery_index_enforces_global_per_source_and_source_budget_caps() {
        let mut peers = Vec::new();
        let mut index = DiscoveryIndex::default();
        for number in 0..(MAX_DISCOVERED_RESULTS + 16) {
            let peer_byte = u8::try_from(number % 254).expect("peer byte");
            let announcement = Announcement::node(
                PeerId([
                    peer_byte, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 1, 2, 3, 4, 5, 6, 7, 8,
                ]),
                "peer",
                29381,
            );
            let ip = Ipv4Addr::from(
                0x0a00_0000u32.saturating_add(u32::try_from(number).expect("number")),
            );
            let source = SocketAddr::from((ip, DISCOVERY_PORT));
            let _ = index.push(&mut peers, announcement, source);
        }
        assert_eq!(peers.len(), MAX_DISCOVERED_RESULTS);
        assert!(!index.push(
            &mut peers,
            Announcement::node(PeerId([0xaa; 16]), "extra", 29381),
            "192.0.2.254:29383".parse().expect("source")
        ));

        let mut peers = Vec::new();
        let mut index = DiscoveryIndex::default();
        let source = "192.0.2.10:29383".parse().expect("source");
        for number in 0..(MAX_DISCOVERED_PER_SOURCE + 8) {
            let announcement = Announcement::node(PeerId([0x55; 16]), "node", 29381)
                .with_pair_port(29382 + u16::try_from(number).expect("offset"));
            let _ = index.push(&mut peers, announcement, source);
        }
        assert_eq!(peers.len(), MAX_DISCOVERED_PER_SOURCE);

        let mut limiter = ScanReceiveLimiter::new();
        let source = "192.0.2.10".parse().expect("source");
        for _ in 0..MAX_SCAN_RECEIVES_PER_SOURCE {
            assert!(limiter.allow(Duration::ZERO, source));
        }
        assert!(!limiter.allow(Duration::ZERO, source));
        assert!(limiter.allow(Duration::from_secs(1), source));
        for index in 0..(MAX_SCAN_RECEIVES_GLOBAL - 1) {
            let peer = IpAddr::V4(Ipv4Addr::from(0x0a01_0000u32.saturating_add(index)));
            assert!(limiter.allow(Duration::from_secs(1), peer));
        }
        assert!(!limiter.allow(Duration::from_secs(1), source));
    }

    #[test]
    fn pairing_announcement_fields_round_trip() {
        let mut announcement =
            Announcement::node(PeerId([0x56; 16]), "node", 29381).with_pair_port(29384);
        announcement.pairing_active = true;
        announcement.pairing_session_id = Some("0123456789abcdef0123456789abcdef".to_owned());
        announcement.pairing_expires_in_secs = Some(120);
        assert!(announcement.valid());

        let value = serde_json::to_value(&announcement).expect("serialize pairing announcement");
        assert_eq!(value["pairing_active"], true);
        assert_eq!(
            value["pairing_session_id"],
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(value["pairing_expires_in_secs"], 120);
        let parsed: Announcement = serde_json::from_value(value.clone()).expect("deserialize");
        assert_eq!(parsed, announcement);

        let mut missing_pair_port = value.clone();
        if let Some(object) = missing_pair_port.as_object_mut() {
            object.remove("pair_port");
        }
        assert!(serde_json::from_value::<Announcement>(missing_pair_port).is_err());
        let mut missing_pairing_active = value.clone();
        if let Some(object) = missing_pairing_active.as_object_mut() {
            object.remove("pairing_active");
        }
        assert!(serde_json::from_value::<Announcement>(missing_pairing_active).is_err());

        let mut bad = announcement.clone();
        bad.pairing_session_id = Some("0".repeat(31));
        assert!(!bad.valid());
        let mut bad = announcement.clone();
        bad.pair_port = 0;
        assert!(!bad.valid());
        let mut inactive_ephemeral = announcement.clone();
        inactive_ephemeral.pairing_active = false;
        inactive_ephemeral.pairing_session_id = None;
        inactive_ephemeral.pair_port = 0;
        assert!(inactive_ephemeral.valid());
        let mut inactive_with_stale_token = announcement.clone();
        inactive_with_stale_token.pairing_active = false;
        assert!(!inactive_with_stale_token.valid());
        let stale_value = serde_json::to_value(&inactive_with_stale_token)
            .expect("serialize inactive stale announcement");
        assert!(stale_value.get("pairing_session_id").is_none());
        assert_eq!(stale_value["pairing_active"], false);
        let mut active_without_token = announcement;
        active_without_token.pairing_session_id = None;
        assert!(active_without_token.valid());
    }

    #[tokio::test]
    async fn discovery_ignores_malformed_oversized_and_flooded_replies() {
        let responder = UdpSocket::bind(("127.0.0.1", 0))
            .await
            .expect("bind responder");
        let address = responder.local_addr().expect("responder address");
        let valid = Announcement::node(PeerId([0x61; 16]), "valid-peer", 29381);
        let server = tokio::spawn(async move {
            let mut buffer = [0u8; 64];
            let (_, sender) = responder.recv_from(&mut buffer).await.expect("query");
            let payload = serde_json::to_vec(&valid).expect("valid payload");
            responder.send_to(&payload, sender).await.expect("valid");
            responder
                .send_to(b"not-json", sender)
                .await
                .expect("malformed");
            let oversized = vec![b'{'; 2048];
            responder
                .send_to(&oversized, sender)
                .await
                .expect("oversized");
            for number in 0..40u8 {
                let announcement = Announcement::node(PeerId([number; 16]), "flood-peer", 29381);
                let payload = serde_json::to_vec(&announcement).expect("flood payload");
                let _ = responder.send_to(&payload, sender).await;
            }
        });
        let peers = discover_stream_with(
            DiscoverOptions {
                timeout: Duration::from_millis(500),
                target: Some(address),
                filter: InterfaceFilter::default(),
            },
            |_| DiscoveryControl::Continue,
        )
        .await
        .expect("flood discovery");
        server.await.expect("server task");
        assert!(
            peers.len() <= usize::try_from(MAX_SCAN_RECEIVES_PER_SOURCE).expect("source cap"),
            "scan accepted too many datagrams from one source: {}",
            peers.len()
        );
        assert!(
            peers
                .iter()
                .any(|peer| peer.announcement.name == "valid-peer"),
            "valid reply after malformed traffic was dropped"
        );
    }

    #[tokio::test]
    async fn discovery_retries_query_until_responder_replies() {
        let responder = UdpSocket::bind(("127.0.0.1", 0))
            .await
            .expect("bind responder");
        let address = responder.local_addr().expect("responder address");
        let announcement = Announcement::node(PeerId([0x57; 16]), "retry-peer", 29381);
        let server_announcement = announcement.clone();
        let server = tokio::spawn(async move {
            let mut buffer = [0u8; 64];
            let mut queries = 0usize;
            loop {
                let (len, sender) = responder.recv_from(&mut buffer).await.expect("query");
                if &buffer[..len] == QUERY {
                    queries += 1;
                    if queries >= 2 {
                        let payload = serde_json::to_vec(&server_announcement).expect("encode");
                        responder.send_to(&payload, sender).await.expect("reply");
                        return queries;
                    }
                }
            }
        });
        let peers = discover(Duration::from_secs(2), Some(address))
            .await
            .expect("discover");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].announcement, announcement);
        let queries = server.await.expect("server task");
        assert!(queries >= 2, "expected a retry query, observed {queries}");
    }

    #[tokio::test]
    async fn announcement_pulse_sends_short_burst() {
        let receiver = UdpSocket::bind(("127.0.0.1", 0))
            .await
            .expect("bind receiver");
        let target = receiver.local_addr().expect("receiver address");
        let sender = UdpSocket::bind(("127.0.0.1", 0))
            .await
            .expect("bind sender");
        let announcement = Announcement::node(PeerId([0x58; 16]), "pulse", 29381)
            .with_network(Some("home"), Some("Home"));
        send_announcement_pulse_to(&sender, &[target], &announcement)
            .await
            .expect("send pulse");
        let mut buffer = [0u8; 2048];
        for _ in 0..PAIRING_PULSE_COPIES {
            let (len, _) =
                tokio::time::timeout(Duration::from_secs(1), receiver.recv_from(&mut buffer))
                    .await
                    .expect("pulse timeout")
                    .expect("pulse receive");
            let received: Announcement =
                serde_json::from_slice(&buffer[..len]).expect("decode pulse");
            assert_eq!(received, announcement);
        }
    }

    #[tokio::test]
    async fn discovery_ports_and_shared_bind_are_stable() {
        assert_eq!(DISCOVERY_PORT, 29383);
        assert_eq!(DEFAULT_PAIR_PORT, 29382);
        let first = bind(0).await.expect("first shared bind");
        let address = first.local_addr().expect("first addr");
        let second = bind_udp(address)
            .await
            .expect("second shared bind on same port");
        assert_eq!(
            second.local_addr().expect("second addr").port(),
            address.port()
        );
    }
}
