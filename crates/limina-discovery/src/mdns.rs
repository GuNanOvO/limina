//! Minimal RFC 6762 / RFC 6763 multicast DNS advertisement and discovery for
//! `_limina._udp.local.`.
//!
//! Discovery results are untrusted candidate hints. They never grant trust or
//! bypass pairing authentication.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::future::poll_fn;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use limina_proto::{PeerId, parse_peer_id_hex};
use tokio::io::ReadBuf;
use tokio::net::UdpSocket;
use tokio::time::Instant;

#[cfg(unix)]
use crate::is_loopback_interface_name;
use crate::{
    Announcement, DEFAULT_PAIR_PORT, Discovered, DiscoveryIndex, InterfaceFilter,
    MAX_DISCOVERED_RESULTS, PROTOCOL_VERSION, QUERY, ScanReceiveLimiter,
};

/// Standard multicast DNS port.
pub const MDNS_PORT: u16 = 5353;
/// IPv4 multicast group for multicast DNS.
pub const MDNS_IPV4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
/// IPv6 multicast group for multicast DNS.
pub const MDNS_IPV6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
/// IPv4 multicast DNS socket address.
pub const MDNS_ADDR_V4: SocketAddr = SocketAddr::new(IpAddr::V4(MDNS_IPV4), MDNS_PORT);
/// IPv6 multicast DNS socket address without a scope id.
pub const MDNS_ADDR_V6: SocketAddr = SocketAddr::new(IpAddr::V6(MDNS_IPV6), MDNS_PORT);
/// Service type advertised on the LAN.
pub const SERVICE_TYPE: &str = "_limina._udp.local.";
/// Maximum accepted or emitted mDNS datagram, in bytes.
pub const MAX_PACKET_BYTES: usize = 1500;
/// Maximum service instances decoded from one response packet.
pub const MAX_INSTANCES_PER_PACKET: usize = 8;
/// Receive buffer size used to detect datagrams larger than the packet limit.
pub const MAX_RECV_BYTES: usize = MAX_PACKET_BYTES + 1;
/// Maximum queued delayed responses.
pub const MAX_PENDING_RESPONSES: usize = 8;
/// Hard upper bound on followed DNS compression pointer hops.
pub const MAX_COMPRESSION_HOPS: usize = 16;
/// Minimum randomized response delay.
pub const RESPONSE_JITTER_MIN_MS: u64 = 20;
/// Maximum randomized response delay.
pub const RESPONSE_JITTER_MAX_MS: u64 = 120;

const DNS_CLASS_IN: u16 = 1;
const DNS_CLASS_UNICAST_RESPONSE: u16 = 0x8000;
const DNS_FLAG_RESPONSE: u16 = 0x8000;
const DNS_FLAG_AUTHORITATIVE: u16 = 0x0400;
const MDNS_TTL_SECS: u32 = 120;
const MAX_NAME_LEN: usize = 255;
const MAX_LABEL_LEN: usize = 63;
const MAX_TXT_ENTRY: usize = 255;
const MAX_DEVICE_NAME_BYTES: usize = 128;
const MAX_QUESTIONS: usize = 32;
const MAX_RECORDS: usize = 128;
const QUERY_INTERVAL: Duration = Duration::from_millis(500);
const RESPONSE_RATE_WINDOW: Duration = Duration::from_secs(1);
const MAX_RESPONSES_GLOBAL: u32 = 32;
const MAX_LEGACY_GLOBAL: u32 = 4;
const MAX_RESPONSES_PER_SOURCE: u32 = 4;
const MAX_LEGACY_PER_SOURCE: u32 = 1;
const MAX_TRACKED_SOURCES: usize = 256;
const BROADCAST_SHUTDOWN_POLL: Duration = Duration::from_millis(250);

/// Structured codec or validation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdnsError {
    MalformedPacket,
    PacketTooLarge,
    InvalidName,
    UnsupportedLabel,
    CompressionLoop,
    InvalidRecord,
    TxtEntryTooLong,
    InvalidAnnouncement,
    NotAResponse,
}

impl fmt::Display for MdnsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MalformedPacket => "malformed mDNS packet",
            Self::PacketTooLarge => "mDNS packet exceeds 1500 bytes",
            Self::InvalidName => "invalid DNS name",
            Self::UnsupportedLabel => "unsupported DNS label type",
            Self::CompressionLoop => "DNS name compression pointer loop or depth limit",
            Self::InvalidRecord => "invalid DNS resource record",
            Self::TxtEntryTooLong => "TXT entry exceeds 255 bytes",
            Self::InvalidAnnouncement => "invalid mDNS announcement",
            Self::NotAResponse => "mDNS packet is not a response",
        })
    }
}

impl std::error::Error for MdnsError {}

/// DNS record or question type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordType {
    A,
    Ptr,
    Txt,
    Aaaa,
    Srv,
    Any,
    Other(u16),
}

impl RecordType {
    pub const fn from_code(code: u16) -> Self {
        match code {
            1 => Self::A,
            12 => Self::Ptr,
            16 => Self::Txt,
            28 => Self::Aaaa,
            33 => Self::Srv,
            255 => Self::Any,
            other => Self::Other(other),
        }
    }

    pub const fn code(self) -> u16 {
        match self {
            Self::A => 1,
            Self::Ptr => 12,
            Self::Txt => 16,
            Self::Aaaa => 28,
            Self::Srv => 33,
            Self::Any => 255,
            Self::Other(code) => code,
        }
    }
}

/// One DNS question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsQuestion {
    pub name: String,
    pub qtype: RecordType,
    pub qclass: u16,
}

/// Typed resource record payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordData {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Ptr(String),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Txt(Vec<String>),
    Other {
        rtype: u16,
        rdata: Vec<u8>,
    },
}

/// One DNS resource record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: String,
    pub class: u16,
    pub ttl: u32,
    pub data: RecordData,
}

/// DNS message with a single question and answer section.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DnsMessage {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<DnsQuestion>,
    pub answers: Vec<DnsRecord>,
    pub authorities: Vec<DnsRecord>,
    pub additionals: Vec<DnsRecord>,
}

/// One advertised `_limina._udp.local.` service instance decoded from a packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstance {
    pub instance_name: String,
    pub target: String,
    pub announcement: Announcement,
    pub addresses: Vec<IpAddr>,
    /// Short network hash from the TXT record. It is not a full network id.
    pub network_hash: Option<String>,
}

impl ServiceInstance {
    /// Convert to the untrusted discovery candidate shape used by the UDP
    /// broadcast discovery loop. The source address is preserved.
    pub fn into_discovered(self, source: SocketAddr) -> Discovered {
        Discovered {
            announcement: self.announcement,
            address: source,
        }
    }
}

/// Encode one DNS name without compression. The result includes the root label.
pub fn encode_name(name: &str) -> Result<Vec<u8>, MdnsError> {
    let labels = parse_labels(name)?;
    let mut output = Vec::new();
    for label in &labels {
        let len = u8::try_from(label.len()).map_err(|_| MdnsError::InvalidName)?;
        output.push(len);
        output.extend_from_slice(label.as_bytes());
    }
    output.push(0);
    Ok(output)
}

/// Decode one DNS name starting at `offset`.
///
/// Returns the canonical name with a trailing dot and the offset immediately
/// after the encoded name in the original byte stream. Follows at most
/// [`MAX_COMPRESSION_HOPS`] compression pointers; deeper chains and loops fail
/// with [`MdnsError::CompressionLoop`].
pub fn decode_name(packet: &[u8], offset: usize) -> Result<(String, usize), MdnsError> {
    let mut cursor = offset;
    let mut end = None;
    let mut hops = 0usize;
    let mut encoded_len = 1usize;
    let mut labels: Vec<&str> = Vec::new();
    loop {
        let byte = *packet.get(cursor).ok_or(MdnsError::InvalidName)?;
        match byte & 0xC0 {
            0x00 => {
                let len = usize::from(byte & 0x3F);
                cursor = cursor.checked_add(1).ok_or(MdnsError::InvalidName)?;
                if len == 0 {
                    end.get_or_insert(cursor);
                    break;
                }
                let label_end = cursor.checked_add(len).ok_or(MdnsError::InvalidName)?;
                let label_bytes = packet
                    .get(cursor..label_end)
                    .ok_or(MdnsError::InvalidName)?;
                let label = std::str::from_utf8(label_bytes).map_err(|_| MdnsError::InvalidName)?;
                if label.contains('.') || label.chars().any(char::is_control) {
                    return Err(MdnsError::InvalidName);
                }
                encoded_len = encoded_len
                    .checked_add(len + 1)
                    .ok_or(MdnsError::InvalidName)?;
                if encoded_len > MAX_NAME_LEN {
                    return Err(MdnsError::InvalidName);
                }
                labels.push(label);
                cursor = label_end;
            }
            0xC0 => {
                let second = *packet.get(cursor + 1).ok_or(MdnsError::InvalidName)?;
                let target = (usize::from(byte & 0x3F) << 8) | usize::from(second);
                end.get_or_insert(cursor + 2);
                hops += 1;
                if hops > MAX_COMPRESSION_HOPS {
                    return Err(MdnsError::CompressionLoop);
                }
                if target >= packet.len() {
                    return Err(MdnsError::InvalidName);
                }
                cursor = target;
            }
            _ => return Err(MdnsError::UnsupportedLabel),
        }
    }
    let end = end.ok_or(MdnsError::InvalidName)?;
    let name = if labels.is_empty() {
        ".".to_owned()
    } else {
        format!("{}.", labels.join("."))
    };
    Ok((name, end))
}

/// Encode a DNS message with RFC 1035 name compression.
pub fn encode_message(message: &DnsMessage) -> Result<Vec<u8>, MdnsError> {
    encode_message_with(message, true)
}

/// Encode a DNS message without name compression.
pub fn encode_message_uncompressed(message: &DnsMessage) -> Result<Vec<u8>, MdnsError> {
    encode_message_with(message, false)
}

/// Decode a DNS message, rejecting packets larger than [`MAX_PACKET_BYTES`],
/// malformed lengths, unsupported label types, and compression pointer abuse.
pub fn decode_message(packet: &[u8]) -> Result<DnsMessage, MdnsError> {
    if packet.len() > MAX_PACKET_BYTES {
        return Err(MdnsError::PacketTooLarge);
    }
    if packet.len() < 12 {
        return Err(MdnsError::MalformedPacket);
    }
    let mut offset = 0usize;
    let id = read_u16(packet, &mut offset)?;
    let flags = read_u16(packet, &mut offset)?;
    let question_count = usize::from(read_u16(packet, &mut offset)?);
    let answer_count = usize::from(read_u16(packet, &mut offset)?);
    let authority_count = usize::from(read_u16(packet, &mut offset)?);
    let additional_count = usize::from(read_u16(packet, &mut offset)?);
    if question_count > MAX_QUESTIONS
        || answer_count > MAX_RECORDS
        || authority_count > MAX_RECORDS
        || additional_count > MAX_RECORDS
        || answer_count + authority_count + additional_count > MAX_RECORDS
    {
        return Err(MdnsError::MalformedPacket);
    }
    let mut questions = Vec::with_capacity(question_count);
    for _ in 0..question_count {
        let (name, next) = decode_name(packet, offset)?;
        offset = next;
        let qtype = RecordType::from_code(read_u16(packet, &mut offset)?);
        let qclass = read_u16(packet, &mut offset)?;
        questions.push(DnsQuestion {
            name,
            qtype,
            qclass,
        });
    }
    let mut answers = Vec::with_capacity(answer_count);
    for _ in 0..answer_count {
        answers.push(decode_record(packet, &mut offset)?);
    }
    let mut authorities = Vec::with_capacity(authority_count);
    for _ in 0..authority_count {
        authorities.push(decode_record(packet, &mut offset)?);
    }
    let mut additionals = Vec::with_capacity(additional_count);
    for _ in 0..additional_count {
        additionals.push(decode_record(packet, &mut offset)?);
    }
    if offset != packet.len() {
        return Err(MdnsError::MalformedPacket);
    }
    Ok(DnsMessage {
        id,
        flags,
        questions,
        answers,
        authorities,
        additionals,
    })
}

/// Build a standard multicast DNS PTR query for `_limina._udp.local.`.
pub fn build_query() -> Result<Vec<u8>, MdnsError> {
    encode_message_uncompressed(&DnsMessage {
        id: 0,
        flags: 0,
        questions: vec![DnsQuestion {
            name: SERVICE_TYPE.to_owned(),
            qtype: RecordType::Ptr,
            qclass: DNS_CLASS_IN,
        }],
        answers: Vec::new(),
        authorities: Vec::new(),
        additionals: Vec::new(),
    })
}

/// Build an authoritative mDNS response advertising `announcement`.
///
/// `addresses` should contain local addresses selected by the active
/// [`InterfaceFilter`]. The encoded packet is always at most
/// [`MAX_PACKET_BYTES`]; optional address records are dropped from the end if
/// they do not fit, and TXT values are bounded before encoding.
pub fn build_advertisement(
    announcement: &Announcement,
    addresses: &[IpAddr],
) -> Result<Vec<u8>, MdnsError> {
    if announcement.protocol != PROTOCOL_VERSION || announcement.port == 0 {
        return Err(MdnsError::InvalidAnnouncement);
    }
    if announcement.pairing_active && announcement.pair_port == 0 {
        return Err(MdnsError::InvalidAnnouncement);
    }
    if !announcement.pairing_active && announcement.pairing_session_id.is_some() {
        return Err(MdnsError::InvalidAnnouncement);
    }
    let full_peer = encode_hex(&announcement.peer_id.0);
    let short_peer: String = full_peer.chars().take(8).collect();
    let instance = format!("{short_peer}.{SERVICE_TYPE}");
    let target = format!("{short_peer}.local.");
    let cleaned_name = sanitize_text(&announcement.name, MAX_DEVICE_NAME_BYTES);
    let name = if cleaned_name.is_empty() {
        short_peer.clone()
    } else {
        cleaned_name
    };
    let mut entries = vec![
        txt_entry("v", "1"),
        txt_entry("id", &full_peer),
        txt_entry("name", &name),
        txt_entry("pair_port", &announcement.pair_port.to_string()),
        txt_entry(
            "pairing",
            if announcement.pairing_active {
                "1"
            } else {
                "0"
            },
        ),
    ];
    if let Some(network_hash) = announcement
        .network_id
        .as_deref()
        .and_then(network_short_hash)
    {
        entries.push(txt_entry("net", &network_hash));
    }
    if announcement.pairing_active
        && let Some(session) = announcement
            .pairing_session_id
            .as_deref()
            .filter(|session| is_valid_psid(session))
    {
        entries.push(txt_entry("psid", session));
    }
    let mut records = vec![
        DnsRecord {
            name: SERVICE_TYPE.to_owned(),
            class: DNS_CLASS_IN,
            ttl: MDNS_TTL_SECS,
            data: RecordData::Ptr(instance.clone()),
        },
        DnsRecord {
            name: instance.clone(),
            class: DNS_CLASS_IN,
            ttl: MDNS_TTL_SECS,
            data: RecordData::Srv {
                priority: 0,
                weight: 0,
                port: announcement.port,
                target: target.clone(),
            },
        },
        DnsRecord {
            name: instance,
            class: DNS_CLASS_IN,
            ttl: MDNS_TTL_SECS,
            data: RecordData::Txt(entries),
        },
    ];
    let mut seen_addresses = Vec::new();
    for address in addresses {
        if address.is_unspecified()
            || address.is_multicast()
            || address.is_loopback()
            || seen_addresses.contains(address)
        {
            continue;
        }
        seen_addresses.push(*address);
        let data = match address {
            IpAddr::V4(address) => RecordData::A(*address),
            IpAddr::V6(address) => RecordData::Aaaa(*address),
        };
        records.push(DnsRecord {
            name: target.clone(),
            class: DNS_CLASS_IN,
            ttl: MDNS_TTL_SECS,
            data,
        });
    }
    loop {
        let message = DnsMessage {
            id: 0,
            flags: DNS_FLAG_RESPONSE | DNS_FLAG_AUTHORITATIVE,
            questions: Vec::new(),
            answers: records.clone(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        match encode_message(&message) {
            Ok(packet) => return Ok(packet),
            Err(MdnsError::PacketTooLarge)
                if records.last().is_some_and(|record| {
                    matches!(&record.data, RecordData::A(_) | RecordData::Aaaa(_))
                }) =>
            {
                let _ = records.pop();
            }
            Err(error) => return Err(error),
        }
    }
}

/// Whether `packet` carries a DNS header with the response (`QR`) flag set.
pub fn is_response_packet(packet: &[u8]) -> bool {
    if packet.len() < 12 || packet.len() > MAX_PACKET_BYTES {
        return false;
    }
    let mut offset = 2usize;
    read_u16(packet, &mut offset).is_ok_and(|flags| flags & DNS_FLAG_RESPONSE != 0)
}

/// Parse all `_limina._udp.local.` instances advertised by `packet`.
pub fn parse_instances(packet: &[u8]) -> Result<Vec<ServiceInstance>, MdnsError> {
    if packet.len() > MAX_PACKET_BYTES {
        return Err(MdnsError::PacketTooLarge);
    }
    if packet.len() < 12 {
        return Err(MdnsError::MalformedPacket);
    }
    if !is_response_packet(packet) {
        return Err(MdnsError::NotAResponse);
    }
    let message = decode_message(packet)?;
    let mut services: BTreeMap<String, ServiceTarget> = BTreeMap::new();
    let mut texts: BTreeMap<String, ParsedTxt> = BTreeMap::new();
    let mut hosts: BTreeMap<String, Vec<IpAddr>> = BTreeMap::new();
    let mut advertised = BTreeSet::new();
    for record in message.answers.iter().chain(message.additionals.iter()) {
        match &record.data {
            RecordData::Ptr(target) => {
                if same_name(&record.name, SERVICE_TYPE) {
                    advertised.insert(name_key(target));
                }
            }
            RecordData::Srv {
                priority: _,
                weight: _,
                port,
                target,
            } => {
                if *port != 0 {
                    services.insert(
                        name_key(&record.name),
                        ServiceTarget {
                            port: *port,
                            target: target.clone(),
                        },
                    );
                }
            }
            RecordData::Txt(entries) => {
                if let Some(parsed) = parse_txt_entries(entries) {
                    texts.insert(name_key(&record.name), parsed);
                }
            }
            RecordData::A(address) => {
                push_unique_ip(&mut hosts, &record.name, IpAddr::V4(*address));
            }
            RecordData::Aaaa(address) => {
                push_unique_ip(&mut hosts, &record.name, IpAddr::V6(*address));
            }
            RecordData::Other { rtype: _, rdata: _ } => {}
        }
    }
    let keys: BTreeSet<String> = services.keys().cloned().chain(advertised).collect();
    let mut instances = Vec::new();
    for key in keys {
        if instances.len() >= MAX_INSTANCES_PER_PACKET {
            break;
        }
        let Some(service) = services.get(&key) else {
            continue;
        };
        let Some(text) = texts.get(&key) else {
            continue;
        };
        let addresses = hosts
            .get(&name_key(&service.target))
            .cloned()
            .unwrap_or_default();
        let announcement = Announcement {
            protocol: PROTOCOL_VERSION,
            peer_id: text.peer_id,
            name: text.name.clone(),
            port: service.port,
            pair_port: text.pair_port,
            pairing_active: text.pairing_active,
            pairing_session_id: text.pairing_session_id.clone(),
            pairing_expires_in_secs: None,
            network_id: None,
            network_name: None,
        };
        if !announcement.valid() {
            continue;
        }
        instances.push(ServiceInstance {
            instance_name: format!("{key}."),
            target: service.target.clone(),
            announcement,
            addresses,
            network_hash: text.network_hash.clone(),
        });
    }
    Ok(instances)
}

/// Parse an mDNS packet into untrusted discovery candidates.
pub fn parse_candidates(packet: &[u8], source: SocketAddr) -> Result<Vec<Discovered>, MdnsError> {
    Ok(parse_instances(packet)?
        .into_iter()
        .map(|instance| instance.into_discovered(source))
        .collect())
}

/// Merge candidates into `peers` using the same `(peer_id, source ip,
/// pair_port)` deduplication as broadcast discovery. Returns the number added.
pub fn merge_discovered(
    peers: &mut Vec<Discovered>,
    incoming: impl IntoIterator<Item = Discovered>,
) -> usize {
    let before = peers.len();
    let mut index = DiscoveryIndex::from_peers(peers);
    for candidate in incoming {
        let _ = index.push(peers, candidate.announcement, candidate.address);
    }
    peers.len().saturating_sub(before)
}

/// Random response delay in `20..=120` milliseconds.
pub fn response_jitter() -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let span = RESPONSE_JITTER_MAX_MS - RESPONSE_JITTER_MIN_MS + 1;
    Duration::from_millis(RESPONSE_JITTER_MIN_MS + random % span)
}

/// Local non-loopback IPv4 addresses allowed by `filter`.
pub fn local_addresses(filter: &InterfaceFilter) -> Vec<IpAddr> {
    local_ip_addresses(&crate::interface_addresses(), filter)
}

fn local_ip_addresses(
    interfaces: &[crate::InterfaceAddress],
    filter: &InterfaceFilter,
) -> Vec<IpAddr> {
    let mut addresses: Vec<IpAddr> = interfaces
        .iter()
        .filter(|interface| {
            !interface.address.is_unspecified()
                && !interface.address.is_loopback()
                && filter.allows_address(interface.names(), IpAddr::V4(interface.address))
        })
        .map(|interface| IpAddr::V4(interface.address))
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}

/// Select the IPv4 interfaces allowed by `filter` for multicast DNS.
pub fn select_ipv4_interfaces(
    interfaces: &[crate::InterfaceAddress],
    filter: &InterfaceFilter,
) -> Vec<Ipv4Addr> {
    let mut selected: Vec<Ipv4Addr> = interfaces
        .iter()
        .filter(|interface| {
            !interface.address.is_unspecified()
                && !interface.address.is_loopback()
                && filter.allows_address(interface.names(), IpAddr::V4(interface.address))
        })
        .map(|interface| interface.address)
        .collect();
    selected.sort();
    selected.dedup();
    selected
}

#[derive(Debug)]
struct MdnsV4Interface {
    interface: Ipv4Addr,
    socket: UdpSocket,
}

/// One multicast DNS socket per selected IPv4 interface, each configured with
/// its own outgoing multicast interface and joined to `224.0.0.251:5353`.
#[derive(Debug)]
pub struct MdnsV4Sockets {
    interfaces: Vec<MdnsV4Interface>,
}

impl MdnsV4Sockets {
    pub fn interfaces(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        self.interfaces.iter().map(|entry| entry.interface)
    }

    pub fn is_empty(&self) -> bool {
        self.interfaces.is_empty()
    }

    pub async fn recv_from(
        &self,
        buffer: &mut [u8],
    ) -> std::io::Result<(usize, SocketAddr, Ipv4Addr)> {
        poll_fn(|cx| {
            for entry in &self.interfaces {
                let mut read = ReadBuf::new(buffer);
                match entry.socket.poll_recv_from(cx, &mut read) {
                    Poll::Ready(Ok(source)) => {
                        return Poll::Ready(Ok((read.filled().len(), source, entry.interface)));
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => {}
                }
            }
            Poll::Pending
        })
        .await
    }

    pub async fn send_multicast(&self, packet: &[u8]) -> std::io::Result<()> {
        if self.interfaces.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no mDNS interfaces selected",
            ));
        }
        let mut sent = 0usize;
        let mut last_error = None;
        for entry in &self.interfaces {
            match entry.socket.send_to(packet, MDNS_ADDR_V4).await {
                Ok(_) => sent += 1,
                Err(error) => last_error = Some(error),
            }
        }
        if sent > 0 {
            Ok(())
        } else if let Some(error) = last_error {
            Err(error)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no mDNS interfaces selected",
            ))
        }
    }

    pub async fn send_to(
        &self,
        interface: Ipv4Addr,
        packet: &[u8],
        target: SocketAddr,
    ) -> std::io::Result<()> {
        let Some(entry) = self
            .interfaces
            .iter()
            .find(|entry| entry.interface == interface)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "mDNS interface is not selected",
            ));
        };
        entry.socket.send_to(packet, target).await.map(|_| ())
    }
}

/// Bind one shared multicast DNS socket per IPv4 interface selected by `filter`.
/// Returns an error when no interfaces match; it never falls back to the
/// default multicast route because that route can be an excluded/VPN interface.
pub async fn bind_v4(filter: &InterfaceFilter) -> std::io::Result<MdnsV4Sockets> {
    bind_selected_v4(&select_ipv4_interfaces(
        &crate::interface_addresses(),
        filter,
    ))
}

fn bind_selected_v4(selected: &[Ipv4Addr]) -> std::io::Result<MdnsV4Sockets> {
    if selected.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no IPv4 interfaces matched the mDNS discovery filter",
        ));
    }
    let mut interfaces = Vec::with_capacity(selected.len());
    for address in selected {
        let socket = bind_interface_v4(*address).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("mDNS bind failed on {address}: {error}"),
            )
        })?;
        interfaces.push(MdnsV4Interface {
            interface: *address,
            socket,
        });
    }
    Ok(MdnsV4Sockets { interfaces })
}

fn bind_interface_v4(interface: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_if_v4(&interface)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, MDNS_PORT)).into())?;
    socket.join_multicast_v4(&MDNS_IPV4, &interface)?;
    UdpSocket::from_std(socket.into())
}

/// Bind the optional IPv6 multicast DNS socket with shared-bind semantics.
/// IPv6 support is bind/join-only; query and advertisement helpers stay IPv4.
pub async fn bind_v6(filter: &InterfaceFilter) -> std::io::Result<UdpSocket> {
    let socket = bind_shared(
        socket2::Domain::IPV6,
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, MDNS_PORT)),
        true,
    )
    .await?;
    let mut joined = 0usize;
    let mut last_error = None;
    #[cfg(unix)]
    {
        if let Ok(interfaces) = nix::net::if_::if_nameindex() {
            for interface in &interfaces {
                let name = interface.name().to_string_lossy();
                if is_loopback_interface_name(name.as_ref()) || !filter.allows(name.as_ref()) {
                    continue;
                }
                match socket.join_multicast_v6(&MDNS_IPV6, interface.index()) {
                    Ok(()) => joined += 1,
                    Err(error) => last_error = Some(error),
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = filter;
        match socket.join_multicast_v6(&MDNS_IPV6, 0) {
            Ok(()) => joined += 1,
            Err(error) => last_error = Some(error),
        }
    }
    if joined == 0 && !filter.is_explicit() {
        match socket.join_multicast_v6(&MDNS_IPV6, 0) {
            Ok(()) => joined += 1,
            Err(error) => last_error = Some(error),
        }
    }
    if joined == 0
        && let Some(error) = last_error
    {
        return Err(error);
    }
    Ok(socket)
}

async fn bind_shared(
    domain: socket2::Domain,
    address: SocketAddr,
    ipv6: bool,
) -> std::io::Result<UdpSocket> {
    let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    if ipv6 {
        socket.set_only_v6(true)?;
        socket.set_multicast_loop_v6(true)?;
    } else {
        socket.set_multicast_loop_v4(true)?;
    }
    socket.bind(&address.into())?;
    UdpSocket::from_std(socket.into())
}

/// Send one PTR query to every selected IPv4 interface's multicast group.
pub async fn send_query(sockets: &MdnsV4Sockets) -> std::io::Result<()> {
    let packet = build_query().map_err(invalid_data)?;
    sockets.send_multicast(&packet).await
}

/// Send one advertisement to every selected IPv4 interface's multicast group.
pub async fn send_advertisement(
    sockets: &MdnsV4Sockets,
    announcement: &Announcement,
    addresses: &[IpAddr],
) -> std::io::Result<()> {
    let packet = build_advertisement(announcement, addresses).map_err(invalid_data)?;
    sockets.send_multicast(&packet).await
}

/// Send one advertisement using addresses allowed by `filter`.
pub async fn announce(
    sockets: &MdnsV4Sockets,
    announcement: &Announcement,
    filter: &InterfaceFilter,
) -> std::io::Result<()> {
    let addresses = local_addresses(filter);
    send_advertisement(sockets, announcement, &addresses).await
}

/// Reply to matching multicast DNS queries using the latest announcement
/// snapshot, with randomized `20..=120ms` response jitter.
pub async fn serve_dynamic(
    sockets: MdnsV4Sockets,
    announcement: Arc<Mutex<Announcement>>,
    filter: InterfaceFilter,
) -> std::io::Result<()> {
    let started = Instant::now();
    let mut limiter = ResponseLimiter::new();
    let mut queue = ResponseQueue::new();
    let mut buffer = vec![0u8; MAX_RECV_BYTES];
    loop {
        let next_due = queue.next_due();
        tokio::select! {
            received = sockets.recv_from(&mut buffer) => {
                let (len, source, interface) = match received {
                    Ok(received) => received,
                    Err(error) if crate::is_transient_recv_error(&error) => continue,
                    Err(error) => return Err(error),
                };
                if len > MAX_PACKET_BYTES {
                    continue;
                }
                let Some(query) = decode_query(buffer.get(..len).unwrap_or(&[]), source) else {
                    continue;
                };
                let legacy = query.legacy;
                if !limiter.allow(started.elapsed(), source.ip(), legacy) {
                    continue;
                }
                let current = announcement
                    .lock()
                    .ok()
                    .and_then(|current| current.valid().then(|| current.clone()));
                let Some(current) = current else {
                    continue;
                };
                if !query_matches_service(&query.message, &current) {
                    continue;
                }
                let addresses = local_addresses(&filter);
                let Ok(packet) = build_advertisement(&current, &addresses) else {
                    continue;
                };
                let target = if legacy { source } else { MDNS_ADDR_V4 };
                let due = Instant::now() + response_jitter();
                let _ = queue.push(packet, target, interface, due);
            }
            _ = wait_until_due(next_due) => {
                let now = Instant::now();
                while let Some(pending) = queue.pop_due(now) {
                    let _ = sockets
                        .send_to(pending.interface, &pending.packet, pending.target)
                        .await;
                }
            }
        }
    }
}

/// Query each selected interface and collect untrusted candidates until
/// `timeout` elapses.
pub async fn discover(
    timeout: Duration,
    filter: &InterfaceFilter,
) -> std::io::Result<Vec<Discovered>> {
    let sockets = bind_v4(filter).await?;
    let query = build_query().map_err(invalid_data)?;
    sockets.send_multicast(&query).await?;
    let started = Instant::now();
    let deadline = started + timeout;
    let mut next_query = Instant::now() + QUERY_INTERVAL;
    let mut peers = Vec::new();
    let mut index = DiscoveryIndex::default();
    let mut receive_limiter = ScanReceiveLimiter::new();
    let mut buffer = vec![0u8; MAX_RECV_BYTES];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let next = next_query.min(deadline);
        let wait = next.saturating_duration_since(now);
        tokio::select! {
            received = sockets.recv_from(&mut buffer) => {
                let (len, source, _interface) = match received {
                    Ok(received) => received,
                    Err(error) if crate::is_transient_recv_error(&error) => continue,
                    Err(_) => break,
                };
                if len > MAX_PACKET_BYTES {
                    continue;
                }
                let packet = buffer.get(..len).unwrap_or(&[]);
                if !is_response_packet(packet)
                    || !receive_limiter.allow(started.elapsed(), source.ip())
                {
                    continue;
                }
                if let Ok(candidates) = parse_candidates(packet, source) {
                    for candidate in candidates {
                        if index.push(&mut peers, candidate.announcement, candidate.address)
                            && peers.len() >= MAX_DISCOVERED_RESULTS
                        {
                            return Ok(peers);
                        }
                    }
                }
            }
            _ = tokio::time::sleep(wait) => {
                if Instant::now() >= deadline {
                    break;
                }
                let _ = sockets.send_multicast(&query).await;
                next_query = Instant::now() + QUERY_INTERVAL;
            }
        }
    }
    Ok(peers)
}

#[derive(Debug, Default)]
struct SourceResponseBudget {
    total: u32,
    legacy: u32,
}

/// Per-source and global response-rate limiter with a stricter bucket for
/// legacy/unicast requests that can be abused as reflection traffic.
#[derive(Debug)]
pub struct ResponseLimiter {
    window_start: Duration,
    global: u32,
    legacy_global: u32,
    sources: HashMap<IpAddr, SourceResponseBudget>,
}

impl ResponseLimiter {
    pub fn new() -> Self {
        Self {
            window_start: Duration::ZERO,
            global: 0,
            legacy_global: 0,
            sources: HashMap::new(),
        }
    }

    pub fn allow(&mut self, now: Duration, source: IpAddr, legacy: bool) -> bool {
        if now.saturating_sub(self.window_start) >= RESPONSE_RATE_WINDOW {
            self.window_start = now;
            self.global = 0;
            self.legacy_global = 0;
            self.sources.clear();
        }
        if self.global >= MAX_RESPONSES_GLOBAL {
            return false;
        }
        if legacy && self.legacy_global >= MAX_LEGACY_GLOBAL {
            return false;
        }
        if !self.sources.contains_key(&source) && self.sources.len() >= MAX_TRACKED_SOURCES {
            return false;
        }
        let budget = self.sources.entry(source).or_default();
        if budget.total >= MAX_RESPONSES_PER_SOURCE
            || (legacy && budget.legacy >= MAX_LEGACY_PER_SOURCE)
        {
            return false;
        }
        self.global = self.global.saturating_add(1);
        budget.total = budget.total.saturating_add(1);
        if legacy {
            self.legacy_global = self.legacy_global.saturating_add(1);
            budget.legacy = budget.legacy.saturating_add(1);
        }
        true
    }
}

impl Default for ResponseLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingResponse {
    pub packet: Vec<u8>,
    pub target: SocketAddr,
    pub interface: Ipv4Addr,
    pub due: Instant,
}

/// Bounded delayed-response queue. Duplicate destinations on the same
/// interface are coalesced and overflow is dropped rather than blocking.
#[derive(Debug, Default)]
pub struct ResponseQueue {
    pending: VecDeque<PendingResponse>,
}

impl ResponseQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn push(
        &mut self,
        packet: Vec<u8>,
        target: SocketAddr,
        interface: Ipv4Addr,
        due: Instant,
    ) -> bool {
        if self.pending.len() >= MAX_PENDING_RESPONSES {
            return false;
        }
        if self
            .pending
            .iter()
            .any(|entry| entry.target == target && entry.interface == interface)
        {
            return false;
        }
        self.pending.push_back(PendingResponse {
            packet,
            target,
            interface,
            due,
        });
        true
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.pending.iter().map(|entry| entry.due).min()
    }

    pub fn pop_due(&mut self, now: Instant) -> Option<PendingResponse> {
        let index = self.pending.iter().position(|entry| entry.due <= now)?;
        self.pending.remove(index)
    }
}

/// Wait for an optional response deadline; `None` waits forever.
pub async fn wait_until_due(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

/// Shutdown-aware responder for the existing UDP `29383` broadcast discovery
/// protocol.
pub async fn serve_broadcast_dynamic(
    socket: UdpSocket,
    announcement: Arc<Mutex<Announcement>>,
    shutdown: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let started = Instant::now();
    let mut limiter = ResponseLimiter::new();
    let mut buffer = vec![0u8; MAX_RECV_BYTES];
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        tokio::select! {
            received = socket.recv_from(&mut buffer) => {
                let (len, source) = match received {
                    Ok(received) => received,
                    Err(error) if crate::is_transient_recv_error(&error) => continue,
                    Err(error) => return Err(error),
                };
                if len > MAX_PACKET_BYTES {
                    continue;
                }
                let packet = buffer.get(..len).unwrap_or(&[]);
                if packet != QUERY {
                    continue;
                }
                if !limiter.allow(started.elapsed(), source.ip(), false) {
                    continue;
                }
                let current = announcement
                    .lock()
                    .ok()
                    .and_then(|acknowledgement| acknowledgement.valid().then(|| acknowledgement.clone()));
                if let Some(current) = current
                    && let Ok(payload) = serde_json::to_vec(&current)
                {
                    let _ = socket.send_to(&payload, source).await;
                }
            }
            _ = tokio::time::sleep(BROADCAST_SHUTDOWN_POLL) => {}
        }
    }
}

fn invalid_data(error: MdnsError) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error)
}

fn supported_question_type(qtype: RecordType) -> bool {
    matches!(
        qtype,
        RecordType::A
            | RecordType::Ptr
            | RecordType::Txt
            | RecordType::Aaaa
            | RecordType::Srv
            | RecordType::Any
    )
}

struct DecodedQuery {
    message: DnsMessage,
    legacy: bool,
}

fn decode_query(packet: &[u8], source: SocketAddr) -> Option<DecodedQuery> {
    if packet.len() > MAX_PACKET_BYTES {
        return None;
    }
    let message = decode_message(packet).ok()?;
    if !is_query_message(&message) || !query_may_match_service(&message) {
        return None;
    }
    let legacy = query_requests_unicast(&message, source);
    Some(DecodedQuery { message, legacy })
}

/// Whether a decoded message is an mDNS query with at least one question.
pub fn is_query_message(message: &DnsMessage) -> bool {
    message.flags & DNS_FLAG_RESPONSE == 0 && !message.questions.is_empty()
}

/// Minimal prefilter for questions that could target a Limina service type,
/// instance, or host target before consulting an announcement snapshot.
pub fn query_may_match_service(message: &DnsMessage) -> bool {
    let service = name_key(SERVICE_TYPE);
    let service_suffix = format!(".{service}");
    message.questions.iter().any(|question| {
        if !supported_question_type(question.qtype) {
            return false;
        }
        let name = name_key(&question.name);
        name == service
            || name.ends_with(&service_suffix)
            || name.strip_suffix(".local").is_some_and(is_short_peer_label)
    })
}

fn is_short_peer_label(label: &str) -> bool {
    label.len() == 8 && label.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether a query asks for the service type, advertised instance, or host
/// target of `announcement`.
pub fn query_matches_service(message: &DnsMessage, announcement: &Announcement) -> bool {
    let full_peer = encode_hex(&announcement.peer_id.0);
    let short_peer: String = full_peer.chars().take(8).collect();
    let instance = format!("{short_peer}.{SERVICE_TYPE}");
    let target = format!("{short_peer}.local.");
    message.questions.iter().any(|question| {
        if !supported_question_type(question.qtype) {
            return false;
        }
        same_name(&question.name, SERVICE_TYPE)
            || same_name(&question.name, &instance)
            || same_name(&question.name, &target)
    })
}

/// Whether a query asks for a unicast reply (legacy resolver source port or the
/// QU bit on any question).
pub fn query_requests_unicast(message: &DnsMessage, source: SocketAddr) -> bool {
    source.port() != MDNS_PORT
        || message
            .questions
            .iter()
            .any(|question| question.qclass & DNS_CLASS_UNICAST_RESPONSE != 0)
}

fn parse_labels(name: &str) -> Result<Vec<&str>, MdnsError> {
    if name.is_empty() {
        return Err(MdnsError::InvalidName);
    }
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.is_empty() {
        return if name == "." {
            Ok(Vec::new())
        } else {
            Err(MdnsError::InvalidName)
        };
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') {
        return Err(MdnsError::InvalidName);
    }
    let mut labels = Vec::new();
    let mut encoded_len = 1usize;
    for label in trimmed.split('.') {
        let len = label.len();
        if len == 0 || len > MAX_LABEL_LEN {
            return Err(MdnsError::InvalidName);
        }
        if label
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '.')
        {
            return Err(MdnsError::InvalidName);
        }
        encoded_len = encoded_len
            .checked_add(len + 1)
            .ok_or(MdnsError::InvalidName)?;
        if encoded_len > MAX_NAME_LEN {
            return Err(MdnsError::InvalidName);
        }
        labels.push(label);
    }
    Ok(labels)
}

fn name_key(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn same_name(left: &str, right: &str) -> bool {
    left.trim_end_matches('.')
        .eq_ignore_ascii_case(right.trim_end_matches('.'))
}

fn encode_message_with(message: &DnsMessage, compress: bool) -> Result<Vec<u8>, MdnsError> {
    let question_count =
        u16::try_from(message.questions.len()).map_err(|_| MdnsError::InvalidRecord)?;
    let answer_count =
        u16::try_from(message.answers.len()).map_err(|_| MdnsError::InvalidRecord)?;
    let authority_count =
        u16::try_from(message.authorities.len()).map_err(|_| MdnsError::InvalidRecord)?;
    let additional_count =
        u16::try_from(message.additionals.len()).map_err(|_| MdnsError::InvalidRecord)?;
    let mut writer = Writer::new(compress);
    writer.push_u16(message.id)?;
    writer.push_u16(message.flags)?;
    writer.push_u16(question_count)?;
    writer.push_u16(answer_count)?;
    writer.push_u16(authority_count)?;
    writer.push_u16(additional_count)?;
    for question in &message.questions {
        writer.write_name(&question.name, true)?;
        writer.push_u16(question.qtype.code())?;
        writer.push_u16(question.qclass)?;
    }
    for record in &message.answers {
        writer.write_record(record)?;
    }
    for record in &message.authorities {
        writer.write_record(record)?;
    }
    for record in &message.additionals {
        writer.write_record(record)?;
    }
    if writer.buf.len() > MAX_PACKET_BYTES {
        return Err(MdnsError::PacketTooLarge);
    }
    Ok(writer.buf)
}

struct Writer {
    buf: Vec<u8>,
    names: HashMap<String, u16>,
    compress: bool,
}

impl Writer {
    fn new(compress: bool) -> Self {
        Self {
            buf: Vec::new(),
            names: HashMap::new(),
            compress,
        }
    }

    fn push_u8(&mut self, value: u8) -> Result<(), MdnsError> {
        self.buf.push(value);
        Ok(())
    }

    fn push_u16(&mut self, value: u16) -> Result<(), MdnsError> {
        self.buf.extend_from_slice(&value.to_be_bytes());
        Ok(())
    }

    fn push_u32(&mut self, value: u32) -> Result<(), MdnsError> {
        self.buf.extend_from_slice(&value.to_be_bytes());
        Ok(())
    }

    fn write_name(&mut self, name: &str, allow_pointer: bool) -> Result<(), MdnsError> {
        let labels = parse_labels(name)?;
        for (index, label) in labels.iter().enumerate() {
            let Some(remaining) = labels.get(index..) else {
                return Err(MdnsError::InvalidName);
            };
            let suffix = remaining.join(".").to_ascii_lowercase();
            if allow_pointer
                && self.compress
                && let Some(offset) = self.names.get(&suffix)
            {
                self.push_u16(0xC000 | *offset)?;
                return Ok(());
            }
            let offset = self.buf.len();
            if let Ok(pointer) = u16::try_from(offset)
                && pointer <= 0x3FFF
            {
                self.names.entry(suffix).or_insert(pointer);
            }
            let len = u8::try_from(label.len()).map_err(|_| MdnsError::InvalidName)?;
            self.push_u8(len)?;
            self.buf.extend_from_slice(label.as_bytes());
        }
        self.push_u8(0)
    }

    fn write_record(&mut self, record: &DnsRecord) -> Result<(), MdnsError> {
        self.write_name(&record.name, true)?;
        self.push_u16(record_type_code(&record.data))?;
        self.push_u16(record.class)?;
        self.push_u32(record.ttl)?;
        self.push_u16(0)?;
        let length_offset = self
            .buf
            .len()
            .checked_sub(2)
            .ok_or(MdnsError::InvalidRecord)?;
        match &record.data {
            RecordData::A(address) => self.buf.extend_from_slice(&address.octets()),
            RecordData::Aaaa(address) => self.buf.extend_from_slice(&address.octets()),
            RecordData::Ptr(target) => self.write_name(target, true)?,
            RecordData::Srv {
                priority,
                weight,
                port,
                target,
            } => {
                self.push_u16(*priority)?;
                self.push_u16(*weight)?;
                self.push_u16(*port)?;
                self.write_name(target, false)?;
            }
            RecordData::Txt(entries) => {
                for entry in entries {
                    let bytes = entry.as_bytes();
                    if bytes.len() > MAX_TXT_ENTRY {
                        return Err(MdnsError::TxtEntryTooLong);
                    }
                    let len = u8::try_from(bytes.len()).map_err(|_| MdnsError::TxtEntryTooLong)?;
                    self.push_u8(len)?;
                    self.buf.extend_from_slice(bytes);
                }
            }
            RecordData::Other { rtype: _, rdata } => self.buf.extend_from_slice(rdata),
        }
        let rdata_len = self
            .buf
            .len()
            .checked_sub(length_offset + 2)
            .ok_or(MdnsError::InvalidRecord)?;
        let rdata_len = u16::try_from(rdata_len).map_err(|_| MdnsError::PacketTooLarge)?;
        let slot = self
            .buf
            .get_mut(length_offset..length_offset + 2)
            .ok_or(MdnsError::InvalidRecord)?;
        slot.copy_from_slice(&rdata_len.to_be_bytes());
        Ok(())
    }
}

fn record_type_code(data: &RecordData) -> u16 {
    match data {
        RecordData::A(_) => 1,
        RecordData::Ptr(_) => 12,
        RecordData::Txt(_) => 16,
        RecordData::Aaaa(_) => 28,
        RecordData::Srv { .. } => 33,
        RecordData::Other { rtype, rdata: _ } => *rtype,
    }
}

fn read_u8(packet: &[u8], offset: &mut usize) -> Result<u8, MdnsError> {
    let value = *packet.get(*offset).ok_or(MdnsError::MalformedPacket)?;
    *offset = (*offset).checked_add(1).ok_or(MdnsError::MalformedPacket)?;
    Ok(value)
}

fn read_u16(packet: &[u8], offset: &mut usize) -> Result<u16, MdnsError> {
    let high = u16::from(read_u8(packet, offset)?);
    let low = u16::from(read_u8(packet, offset)?);
    Ok((high << 8) | low)
}

fn read_u32(packet: &[u8], offset: &mut usize) -> Result<u32, MdnsError> {
    let a = u32::from(read_u8(packet, offset)?);
    let b = u32::from(read_u8(packet, offset)?);
    let c = u32::from(read_u8(packet, offset)?);
    let d = u32::from(read_u8(packet, offset)?);
    Ok((a << 24) | (b << 16) | (c << 8) | d)
}

fn decode_record(packet: &[u8], offset: &mut usize) -> Result<DnsRecord, MdnsError> {
    let (name, next) = decode_name(packet, *offset)?;
    *offset = next;
    let rtype_code = read_u16(packet, offset)?;
    let class = read_u16(packet, offset)?;
    let ttl = read_u32(packet, offset)?;
    let rdlength = usize::from(read_u16(packet, offset)?);
    let rdata_start = *offset;
    let rdata_end = rdata_start
        .checked_add(rdlength)
        .ok_or(MdnsError::MalformedPacket)?;
    if rdata_end > packet.len() {
        return Err(MdnsError::MalformedPacket);
    }
    let data = match RecordType::from_code(rtype_code) {
        RecordType::A => {
            if rdlength != 4 {
                return Err(MdnsError::MalformedPacket);
            }
            let octets: [u8; 4] = packet
                .get(rdata_start..rdata_end)
                .ok_or(MdnsError::MalformedPacket)?
                .try_into()
                .map_err(|_| MdnsError::MalformedPacket)?;
            RecordData::A(Ipv4Addr::from(octets))
        }
        RecordType::Aaaa => {
            if rdlength != 16 {
                return Err(MdnsError::MalformedPacket);
            }
            let octets: [u8; 16] = packet
                .get(rdata_start..rdata_end)
                .ok_or(MdnsError::MalformedPacket)?
                .try_into()
                .map_err(|_| MdnsError::MalformedPacket)?;
            RecordData::Aaaa(Ipv6Addr::from(octets))
        }
        RecordType::Ptr => {
            let (target, end) = decode_name(packet, rdata_start)?;
            if end != rdata_end {
                return Err(MdnsError::InvalidRecord);
            }
            RecordData::Ptr(target)
        }
        RecordType::Txt => {
            let mut entries = Vec::new();
            let mut cursor = rdata_start;
            while cursor < rdata_end {
                let len = usize::from(read_u8(packet, &mut cursor)?);
                let entry_end = cursor.checked_add(len).ok_or(MdnsError::MalformedPacket)?;
                if entry_end > rdata_end {
                    return Err(MdnsError::InvalidRecord);
                }
                let entry = packet
                    .get(cursor..entry_end)
                    .ok_or(MdnsError::MalformedPacket)?;
                let text = std::str::from_utf8(entry).map_err(|_| MdnsError::MalformedPacket)?;
                entries.push(text.to_owned());
                cursor = entry_end;
            }
            RecordData::Txt(entries)
        }
        RecordType::Srv => {
            let mut cursor = rdata_start;
            if cursor.checked_add(6).ok_or(MdnsError::MalformedPacket)? > rdata_end {
                return Err(MdnsError::InvalidRecord);
            }
            let priority = read_u16(packet, &mut cursor)?;
            let weight = read_u16(packet, &mut cursor)?;
            let port = read_u16(packet, &mut cursor)?;
            let (target, end) = decode_name(packet, cursor)?;
            if end != rdata_end {
                return Err(MdnsError::InvalidRecord);
            }
            RecordData::Srv {
                priority,
                weight,
                port,
                target,
            }
        }
        RecordType::Any | RecordType::Other(_) => RecordData::Other {
            rtype: rtype_code,
            rdata: packet
                .get(rdata_start..rdata_end)
                .ok_or(MdnsError::MalformedPacket)?
                .to_vec(),
        },
    };
    *offset = rdata_end;
    Ok(DnsRecord {
        name,
        class,
        ttl,
        data,
    })
}

fn sanitize_text(value: &str, max_bytes: usize) -> String {
    let cleaned: String = value.chars().filter(|ch| !ch.is_control()).collect();
    truncate_utf8(cleaned.trim(), max_bytes).to_owned()
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.get(..end).unwrap_or("")
}

fn txt_entry(key: &str, value: &str) -> String {
    let max_value = MAX_TXT_ENTRY.saturating_sub(key.len().saturating_add(1));
    let value = truncate_utf8(value, max_value);
    format!("{key}={value}")
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn network_short_hash(network_id: &str) -> Option<String> {
    let cleaned: String = network_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(8)
        .collect();
    (!cleaned.is_empty()).then(|| cleaned.to_ascii_lowercase())
}

fn is_valid_psid(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_port(value: &str) -> Option<u16> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok()
}

fn push_unique_ip(hosts: &mut BTreeMap<String, Vec<IpAddr>>, host: &str, address: IpAddr) {
    let addresses = hosts.entry(name_key(host)).or_default();
    if !addresses.contains(&address) {
        addresses.push(address);
    }
}

struct ServiceTarget {
    port: u16,
    target: String,
}

#[derive(Clone)]
struct ParsedTxt {
    peer_id: PeerId,
    name: String,
    pair_port: u16,
    pairing_active: bool,
    pairing_session_id: Option<String>,
    network_hash: Option<String>,
}

fn parse_txt_entries(entries: &[String]) -> Option<ParsedTxt> {
    let mut version: Option<&str> = None;
    let mut peer_id: Option<PeerId> = None;
    let mut name: Option<String> = None;
    let mut pair_port: Option<u16> = None;
    let mut pairing: Option<bool> = None;
    let mut pairing_session_id: Option<String> = None;
    let mut network_hash: Option<String> = None;
    for entry in entries {
        let Some((key, value)) = entry.split_once('=') else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "v" => {
                if version.replace(value).is_some() {
                    return None;
                }
            }
            "id" => {
                if peer_id.is_some() {
                    return None;
                }
                peer_id = Some(parse_peer_id_hex(value)?);
            }
            "name" => {
                if name.is_some() {
                    return None;
                }
                let trimmed = value.trim();
                if trimmed.is_empty()
                    || trimmed.len() > MAX_DEVICE_NAME_BYTES
                    || trimmed.chars().any(char::is_control)
                {
                    return None;
                }
                name = Some(trimmed.to_owned());
            }
            "pair_port" => {
                if pair_port.is_some() {
                    return None;
                }
                pair_port = Some(parse_port(value)?);
            }
            "pairing" => {
                if pairing.is_some() {
                    return None;
                }
                pairing = Some(match value {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                });
            }
            "psid" => {
                if pairing_session_id.is_some() {
                    return None;
                }
                if !is_valid_psid(value) {
                    return None;
                }
                pairing_session_id = Some(value.to_owned());
            }
            "net" => {
                if network_hash.is_some() {
                    return None;
                }
                let trimmed = value.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 32
                    || !trimmed
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                {
                    return None;
                }
                network_hash = Some(trimmed.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    if version != Some("1") {
        return None;
    }
    let peer_id = peer_id?;
    let name = name?;
    let pairing_active = pairing.unwrap_or(false);
    let pair_port = pair_port.unwrap_or(DEFAULT_PAIR_PORT);
    if pairing_active && pair_port == 0 {
        return None;
    }
    let pairing_session_id = if pairing_active {
        pairing_session_id
    } else {
        None
    };
    Some(ParsedTxt {
        peer_id,
        name,
        pair_port,
        pairing_active,
        pairing_session_id,
        network_hash,
    })
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::indexing_slicing,
        reason = "unit tests inspect fixed fixture positions"
    )]

    use super::*;

    const PEER: PeerId = PeerId([0xab; 16]);
    const PEER_HEX: &str = "abababababababababababababababab";
    const SHORT_PEER: &str = "abababab";
    const NETWORK_ID: &str = "0123456789abcdef0123456789abcdef";

    fn docs_v4() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))
    }

    fn docs_v6() -> IpAddr {
        IpAddr::V6("2001:db8::10".parse().expect("documentation IPv6"))
    }

    fn active_announcement() -> Announcement {
        let mut announcement = Announcement::node(PEER, "Desk", 29381)
            .with_pair_port(29382)
            .with_network(Some(NETWORK_ID), Some("home"));
        announcement.pairing_active = true;
        announcement.pairing_session_id = Some("0123456789abcdef0123456789abcdef".to_owned());
        announcement
    }

    fn decode_advertisement(packet: &[u8]) -> DnsMessage {
        decode_message(packet).expect("advertisement decodes")
    }

    #[test]
    fn names_roundtrip_uncompressed_and_compressed() {
        let name = format!("{SHORT_PEER}.{SERVICE_TYPE}");
        let encoded = encode_name(&name).expect("encode");
        assert_eq!(decode_name(&encoded, 0).expect("decode").0, name);
        assert_eq!(decode_name(&encoded, 0).expect("decode").1, encoded.len());

        let message = DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![DnsQuestion {
                name: SERVICE_TYPE.to_owned(),
                qtype: RecordType::Ptr,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![DnsRecord {
                name: SERVICE_TYPE.to_owned(),
                class: DNS_CLASS_IN,
                ttl: 120,
                data: RecordData::Ptr(name.clone()),
            }],
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        let compressed = encode_message(&message).expect("compressed encode");
        let decoded = decode_message(&compressed).expect("compressed decode");
        assert_eq!(decoded.answers[0].name, SERVICE_TYPE);
        assert_eq!(decoded.answers[0].data, RecordData::Ptr(name.clone()));
        assert!(compressed.len() < encode_message_uncompressed(&message).expect("raw").len());

        assert_eq!(decode_name(b"\x00", 0).expect("root"), (".".to_owned(), 1));
        assert!(matches!(encode_name("a..b"), Err(MdnsError::InvalidName)));
        assert!(matches!(
            encode_name("bad label"),
            Err(MdnsError::InvalidName)
        ));
        let long_label = "a".repeat(64);
        assert!(matches!(
            encode_name(&long_label),
            Err(MdnsError::InvalidName)
        ));
    }

    #[test]
    fn compression_pointer_loops_and_depth_are_rejected() {
        let mut self_loop = Vec::new();
        self_loop.extend_from_slice(&[0u8; 12]);
        self_loop.extend_from_slice(&[0xC0, 0x0C]);
        assert_eq!(decode_name(&self_loop, 12), Err(MdnsError::CompressionLoop));

        let mut exactly_sixteen = vec![0u8; 12];
        for index in 0..MAX_COMPRESSION_HOPS {
            let target = 12 + 2 * (index + 1);
            exactly_sixteen.push(0xC0 | u8::try_from(target >> 8).expect("high byte"));
            exactly_sixteen.push(u8::try_from(target & 0xFF).expect("low byte"));
        }
        exactly_sixteen.push(0);
        assert_eq!(
            decode_name(&exactly_sixteen, 12)
                .expect("16 hops allowed")
                .0,
            "."
        );

        let mut seventeen = vec![0u8; 12];
        for index in 0..=MAX_COMPRESSION_HOPS {
            let target = 12 + 2 * (index + 1);
            seventeen.push(0xC0 | u8::try_from(target >> 8).expect("high byte"));
            seventeen.push(u8::try_from(target & 0xFF).expect("low byte"));
        }
        seventeen.push(0);
        assert_eq!(decode_name(&seventeen, 12), Err(MdnsError::CompressionLoop));

        let mut packet = Vec::new();
        packet.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        packet.extend_from_slice(&[0xC0, 0x0C, 0x00, 0x0C, 0x00, 0x01]);
        assert_eq!(decode_message(&packet), Err(MdnsError::CompressionLoop));
    }

    #[test]
    fn invalid_labels_are_rejected() {
        assert_eq!(
            decode_name(&[0x40, 0x00], 0),
            Err(MdnsError::UnsupportedLabel)
        );
        assert_eq!(
            decode_name(&[0xC0, 0x05, 0x00], 0),
            Err(MdnsError::InvalidName)
        );
    }

    #[test]
    fn advertisement_roundtrips_ptr_srv_txt_a_and_aaaa() {
        let announcement = active_announcement();
        let packet = build_advertisement(&announcement, &[docs_v4(), docs_v6()]).expect("build");
        assert!(packet.len() <= MAX_PACKET_BYTES);
        let message = decode_advertisement(&packet);
        let instance = format!("{SHORT_PEER}.{SERVICE_TYPE}");
        let target = format!("{SHORT_PEER}.local.");
        assert!(message.answers.iter().any(|record| {
            record.name == SERVICE_TYPE && record.data == RecordData::Ptr(instance.clone())
        }));
        assert!(message.answers.iter().any(|record| {
            record.name == instance
                && record.data
                    == RecordData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 29381,
                        target: target.clone(),
                    }
        }));
        let txt = message
            .answers
            .iter()
            .find_map(|record| match &record.data {
                RecordData::Txt(entries) if record.name == instance => Some(entries),
                RecordData::A(_)
                | RecordData::Aaaa(_)
                | RecordData::Ptr(_)
                | RecordData::Srv { .. }
                | RecordData::Txt(_)
                | RecordData::Other { .. } => None,
            })
            .expect("TXT record");
        assert!(txt.iter().any(|entry| entry == "v=1"));
        assert!(txt.iter().any(|entry| entry == &format!("id={PEER_HEX}")));
        assert!(txt.iter().any(|entry| entry == "name=Desk"));
        assert!(txt.iter().any(|entry| entry == "pair_port=29382"));
        assert!(txt.iter().any(|entry| entry == "pairing=1"));
        assert!(txt.iter().any(|entry| entry == "net=01234567"));
        assert!(
            txt.iter()
                .any(|entry| entry == "psid=0123456789abcdef0123456789abcdef")
        );
        assert!(message.answers.iter().any(|record| {
            record.name == target && record.data == RecordData::A(Ipv4Addr::new(192, 0, 2, 10))
        }));
        assert!(message.answers.iter().any(|record| {
            record.name == target
                && record.data == RecordData::Aaaa("2001:db8::10".parse().expect("v6"))
        }));

        let instances = parse_instances(&packet).expect("parse");
        assert_eq!(instances.len(), 1);
        let parsed = &instances[0];
        assert_eq!(parsed.announcement.peer_id, PEER);
        assert_eq!(parsed.announcement.name, "Desk");
        assert_eq!(parsed.announcement.port, 29381);
        assert_eq!(parsed.announcement.pair_port, 29382);
        assert!(parsed.announcement.pairing_active);
        assert_eq!(
            parsed.announcement.pairing_session_id.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(parsed.announcement.network_id, None);
        assert_eq!(parsed.announcement.network_name, None);
        assert_eq!(parsed.network_hash.as_deref(), Some("01234567"));
        assert_eq!(parsed.addresses, vec![docs_v4(), docs_v6()]);
        assert!(parsed.announcement.valid());
    }

    #[test]
    fn inactive_pairing_omits_psid_and_drops_malicious_psid() {
        let mut announcement = active_announcement();
        announcement.pairing_active = false;
        announcement.pairing_session_id = None;
        let packet = build_advertisement(&announcement, &[docs_v4()]).expect("build");
        let message = decode_advertisement(&packet);
        let txt_bodies: Vec<String> = message
            .answers
            .iter()
            .filter_map(|record| match &record.data {
                RecordData::Txt(entries) => Some(entries.join("\n")),
                RecordData::A(_)
                | RecordData::Aaaa(_)
                | RecordData::Ptr(_)
                | RecordData::Srv { .. }
                | RecordData::Other { .. } => None,
            })
            .collect();
        assert_eq!(txt_bodies.len(), 1);
        assert!(!txt_bodies[0].contains("psid="));
        assert!(txt_bodies[0].contains("pairing=0"));
        let parsed = parse_instances(&packet).expect("parse");
        assert_eq!(parsed[0].announcement.pairing_session_id, None);

        let mut message = message;
        for record in &mut message.answers {
            if let RecordData::Txt(entries) = &mut record.data {
                entries.push("psid=0123456789abcdef0123456789abcdef".to_owned());
            }
        }
        let forged = encode_message(&message).expect("encode forged");
        let parsed = parse_instances(&forged).expect("parse forged");
        assert_eq!(parsed[0].announcement.pairing_session_id, None);

        let mut stale = active_announcement();
        stale.pairing_active = false;
        assert_eq!(
            build_advertisement(&stale, &[docs_v4()]),
            Err(MdnsError::InvalidAnnouncement)
        );
    }

    #[test]
    fn oversized_txt_and_name_are_truncated_safely() {
        let mut announcement = active_announcement();
        announcement.name = format!("{}tail", "设备".repeat(1000));
        let addresses: Vec<IpAddr> = (0..80)
            .map(|index| IpAddr::V4(Ipv4Addr::new(192, 0, 2, index)))
            .collect();
        let packet = build_advertisement(&announcement, &addresses).expect("build");
        assert!(packet.len() <= MAX_PACKET_BYTES);

        let message = decode_advertisement(&packet);
        for record in &message.answers {
            if let RecordData::Txt(entries) = &record.data {
                for entry in entries {
                    assert!(entry.len() <= MAX_TXT_ENTRY);
                }
                let name_entry = entries
                    .iter()
                    .find(|entry| entry.starts_with("name="))
                    .expect("name entry");
                let value = name_entry.strip_prefix("name=").expect("name value");
                assert!(value.len() <= MAX_DEVICE_NAME_BYTES);
                assert!(value.is_char_boundary(value.len()));
            }
        }
        let parsed = parse_instances(&packet).expect("parse truncated");
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].announcement.name.len() <= MAX_DEVICE_NAME_BYTES);
        assert!(parsed[0].announcement.valid());

        let too_long = "x".repeat(MAX_TXT_ENTRY + 1);
        let message = DnsMessage {
            id: 0,
            flags: 0,
            questions: Vec::new(),
            answers: vec![DnsRecord {
                name: SERVICE_TYPE.to_owned(),
                class: DNS_CLASS_IN,
                ttl: 120,
                data: RecordData::Txt(vec![too_long]),
            }],
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        assert_eq!(encode_message(&message), Err(MdnsError::TxtEntryTooLong));
    }

    #[test]
    fn candidate_validation_rejects_malformed_txt_fields() {
        let base = active_announcement();
        let packet = build_advertisement(&base, &[docs_v4()]).expect("build");
        let message = decode_advertisement(&packet);
        let mutate = |change: &dyn Fn(&mut Vec<String>)| {
            let mut changed = message.clone();
            for record in &mut changed.answers {
                if let RecordData::Txt(entries) = &mut record.data {
                    change(entries);
                }
            }
            encode_message(&changed).expect("encode")
        };
        let candidates = |change: &dyn Fn(&mut Vec<String>)| {
            let forged = mutate(change);
            parse_instances(&forged).expect("parse")
        };
        assert!(
            candidates(&|entries| {
                entries.retain(|entry| !entry.starts_with("v="));
            })
            .is_empty()
        );
        assert!(
            candidates(&|entries| {
                entries.retain(|entry| !entry.starts_with("id="));
            })
            .is_empty()
        );
        assert!(
            candidates(&|entries| {
                entries.retain(|entry| !entry.starts_with("name="));
            })
            .is_empty()
        );
        assert!(
            candidates(&|entries| {
                for entry in entries {
                    if entry.starts_with("id=") {
                        *entry = "id=not-hex".to_owned();
                    }
                }
            })
            .is_empty()
        );
        assert!(
            candidates(&|entries| {
                for entry in entries {
                    if entry.starts_with("pairing=") {
                        *entry = "pairing=1".to_owned();
                    }
                    if entry.starts_with("pair_port=") {
                        *entry = "pair_port=0".to_owned();
                    }
                }
            })
            .is_empty()
        );
        assert!(
            candidates(&|entries| {
                for entry in entries {
                    if entry.starts_with("name=") {
                        *entry = "name=bad\u{7}name".to_owned();
                    }
                }
            })
            .is_empty()
        );
    }

    fn multi_instance_packet(count: usize) -> Vec<u8> {
        let mut answers = Vec::new();
        for index in 0..count {
            let byte = u8::try_from(index + 1).expect("instance byte");
            let peer = PeerId([byte; 16]);
            let full_peer = encode_hex(&peer.0);
            let short_peer: String = full_peer.chars().take(8).collect();
            let instance = format!("{short_peer}.{SERVICE_TYPE}");
            let target = format!("{short_peer}.local.");
            answers.push(DnsRecord {
                name: SERVICE_TYPE.to_owned(),
                class: DNS_CLASS_IN,
                ttl: MDNS_TTL_SECS,
                data: RecordData::Ptr(instance.clone()),
            });
            answers.push(DnsRecord {
                name: instance.clone(),
                class: DNS_CLASS_IN,
                ttl: MDNS_TTL_SECS,
                data: RecordData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 29381,
                    target,
                },
            });
            answers.push(DnsRecord {
                name: instance,
                class: DNS_CLASS_IN,
                ttl: MDNS_TTL_SECS,
                data: RecordData::Txt(vec![
                    "v=1".to_owned(),
                    format!("id={full_peer}"),
                    "name=x".to_owned(),
                ]),
            });
        }
        encode_message(&DnsMessage {
            id: 0,
            flags: DNS_FLAG_RESPONSE | DNS_FLAG_AUTHORITATIVE,
            questions: Vec::new(),
            answers,
            authorities: Vec::new(),
            additionals: Vec::new(),
        })
        .expect("multi-instance packet")
    }

    #[test]
    fn response_packets_require_qr_and_instance_cap_is_enforced() {
        let announcement = active_announcement();
        let packet = build_advertisement(&announcement, &[docs_v4()]).expect("build");
        let mut message = decode_advertisement(&packet);
        message.flags = 0;
        let not_response = encode_message(&message).expect("encode query-like packet");
        assert_eq!(parse_instances(&not_response), Err(MdnsError::NotAResponse));
        assert!(!is_response_packet(&not_response));

        assert_eq!(parse_instances(&[0; 11]), Err(MdnsError::MalformedPacket));
        let oversized = vec![0u8; MAX_PACKET_BYTES + 1];
        assert_eq!(parse_instances(&oversized), Err(MdnsError::PacketTooLarge));

        let packet = multi_instance_packet(MAX_INSTANCES_PER_PACKET + 2);
        assert!(packet.len() <= MAX_PACKET_BYTES);
        assert!(is_response_packet(&packet));
        let parsed = parse_instances(&packet).expect("parse multi-instance");
        assert_eq!(parsed.len(), MAX_INSTANCES_PER_PACKET);
    }

    #[test]
    fn merge_enforces_total_and_per_source_candidate_caps() {
        let mut peers = Vec::new();
        let candidates: Vec<Discovered> = (0..(MAX_DISCOVERED_RESULTS + 16))
            .map(|number| {
                let peer_byte = u8::try_from(number % 254).expect("peer byte");
                let announcement = Announcement::node(
                    PeerId([
                        peer_byte, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 1, 2, 3, 4, 5, 6, 7, 8,
                    ]),
                    "candidate",
                    29381,
                );
                let ip = Ipv4Addr::from(
                    0x0a00_0000u32.saturating_add(u32::try_from(number).expect("number")),
                );
                Discovered {
                    announcement,
                    address: SocketAddr::from((ip, MDNS_PORT)),
                }
            })
            .collect();
        assert_eq!(
            merge_discovered(&mut peers, candidates),
            MAX_DISCOVERED_RESULTS
        );
        assert_eq!(peers.len(), MAX_DISCOVERED_RESULTS);
        let extra = Discovered {
            announcement: Announcement::node(PeerId([0xee; 16]), "extra", 29381),
            address: SocketAddr::from(([192, 0, 2, 254], MDNS_PORT)),
        };
        assert_eq!(merge_discovered(&mut peers, [extra]), 0);

        let mut peers = Vec::new();
        let source = SocketAddr::from(([192, 0, 2, 10], MDNS_PORT));
        let candidates: Vec<Discovered> = (0..(crate::MAX_DISCOVERED_PER_SOURCE + 6))
            .map(|number| Discovered {
                announcement: Announcement::node(PeerId([0x55; 16]), "candidate", 29381)
                    .with_pair_port(29382 + u16::try_from(number).expect("pair port offset")),
                address: source,
            })
            .collect();
        assert_eq!(
            merge_discovered(&mut peers, candidates),
            crate::MAX_DISCOVERED_PER_SOURCE
        );
        assert_eq!(peers.len(), crate::MAX_DISCOVERED_PER_SOURCE);
    }

    #[test]
    fn loopback_addresses_are_excluded_from_mdns_selection_and_advertisements() {
        let interfaces = vec![
            test_interface("lo", [127, 0, 0, 1]),
            test_interface("lo0", [127, 0, 0, 2]),
            test_interface("eth0", [192, 0, 2, 10]),
        ];
        assert_eq!(
            select_ipv4_interfaces(&interfaces, &InterfaceFilter::default()),
            vec![Ipv4Addr::new(192, 0, 2, 10)]
        );
        assert_eq!(
            select_ipv4_interfaces(
                &interfaces,
                &InterfaceFilter {
                    include: vec!["lo*".to_owned(), "eth0".to_owned()],
                    exclude: Vec::new(),
                }
            ),
            vec![Ipv4Addr::new(192, 0, 2, 10)]
        );
        assert_eq!(
            local_ip_addresses(&interfaces, &InterfaceFilter::default()),
            vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))]
        );

        let announcement = active_announcement();
        let packet = build_advertisement(
            &announcement,
            &[
                docs_v4(),
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
        )
        .expect("build without loopback");
        let parsed = parse_instances(&packet).expect("parse");
        assert_eq!(parsed[0].addresses, vec![docs_v4()]);
    }

    #[test]
    fn dedup_merge_uses_peer_source_ip_and_pair_port() {
        let mut announcement = active_announcement();
        announcement.network_id = None;
        let packet = build_advertisement(&announcement, &[docs_v4()]).expect("build");
        let source = SocketAddr::from(([192, 0, 2, 10], MDNS_PORT));
        let mdns_candidates = parse_candidates(&packet, source).expect("candidates");
        assert_eq!(mdns_candidates.len(), 1);

        let broadcast_source = SocketAddr::from(([192, 0, 2, 10], 40000));
        let mut peers = vec![Discovered {
            announcement: announcement.clone(),
            address: broadcast_source,
        }];
        assert_eq!(merge_discovered(&mut peers, mdns_candidates.clone()), 0);
        assert_eq!(peers.len(), 1);

        let other_source = SocketAddr::from(([192, 0, 2, 11], MDNS_PORT));
        let other_candidates = parse_candidates(&packet, other_source).expect("candidates");
        assert_eq!(merge_discovered(&mut peers, other_candidates), 1);
        assert_eq!(peers.len(), 2);

        let mut other_pair_port = announcement.clone();
        other_pair_port.pair_port = 29384;
        let packet = build_advertisement(&other_pair_port, &[docs_v4()]).expect("build");
        let candidates = parse_candidates(&packet, source).expect("candidates");
        assert_eq!(merge_discovered(&mut peers, candidates), 1);
        assert_eq!(peers.len(), 3);
    }

    fn test_interface(name: &str, octets: [u8; 4]) -> crate::InterfaceAddress {
        crate::InterfaceAddress {
            name: name.to_owned(),
            aliases: Vec::new(),
            address: Ipv4Addr::from(octets),
            prefix_len: 24,
            broadcast: None,
        }
    }

    #[test]
    fn interface_selection_respects_filter_and_composes_multi_interface() {
        let interfaces = vec![
            test_interface("eth0", [192, 0, 2, 10]),
            test_interface("eth1", [198, 51, 100, 20]),
            test_interface("wg0", [203, 0, 113, 5]),
            test_interface("docker0", [192, 0, 2, 20]),
            test_interface("eth1", [198, 51, 100, 20]),
        ];
        assert_eq!(
            select_ipv4_interfaces(&interfaces, &InterfaceFilter::default()),
            vec![
                Ipv4Addr::new(192, 0, 2, 10),
                Ipv4Addr::new(198, 51, 100, 20)
            ]
        );
        let explicit_empty = InterfaceFilter {
            include: Vec::new(),
            exclude: vec!["eth*".to_owned()],
        };
        assert!(select_ipv4_interfaces(&interfaces, &explicit_empty).is_empty());
        let explicit_exclude = InterfaceFilter {
            include: Vec::new(),
            exclude: vec!["eth0".to_owned()],
        };
        assert_eq!(
            select_ipv4_interfaces(&interfaces, &explicit_exclude),
            vec![Ipv4Addr::new(198, 51, 100, 20)]
        );
        let explicit_include = InterfaceFilter {
            include: vec!["wg0".to_owned()],
            exclude: Vec::new(),
        };
        assert_eq!(
            select_ipv4_interfaces(&interfaces, &explicit_include),
            vec![
                Ipv4Addr::new(192, 0, 2, 10),
                Ipv4Addr::new(198, 51, 100, 20),
                Ipv4Addr::new(203, 0, 113, 5)
            ]
        );
        let error = bind_selected_v4(&[]).expect_err("empty selection must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn response_limiter_allows_retry_after_750ms_and_more_than_four_sources() {
        let mut limiter = ResponseLimiter::new();
        let first = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));
        assert!(limiter.allow(Duration::ZERO, first, false));
        for octet in 2..=5u8 {
            let peer = IpAddr::V4(Ipv4Addr::new(198, 51, 100, octet));
            assert!(limiter.allow(Duration::ZERO, peer, false));
        }
        assert!(limiter.allow(Duration::from_millis(750), first, false));
    }

    #[test]
    fn query_prefilter_requires_limina_short_peer_for_host_targets() {
        let printer = DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![DnsQuestion {
                name: "printer.local.".to_owned(),
                qtype: RecordType::A,
                qclass: DNS_CLASS_IN,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        assert!(!query_may_match_service(&printer));
        let limina_host = DnsMessage {
            questions: vec![DnsQuestion {
                name: format!("{SHORT_PEER}.local."),
                qtype: RecordType::A,
                qclass: DNS_CLASS_IN,
            }],
            ..printer
        };
        assert!(query_may_match_service(&limina_host));
    }

    #[test]
    fn response_limiter_bounds_legacy_and_global_amplification() {
        let source = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        let mut limiter = ResponseLimiter::new();
        assert!(limiter.allow(Duration::ZERO, source, true));
        assert!(!limiter.allow(Duration::ZERO, source, true));
        for _ in 0..3 {
            assert!(limiter.allow(Duration::ZERO, source, false));
        }
        assert!(!limiter.allow(Duration::ZERO, source, false));
        assert!(limiter.allow(Duration::from_secs(1), source, true));

        let mut legacy = ResponseLimiter::new();
        for octet in 1..=4u8 {
            let peer = IpAddr::V4(Ipv4Addr::new(198, 51, 100, octet));
            assert!(legacy.allow(Duration::ZERO, peer, true));
        }
        assert!(!legacy.allow(
            Duration::ZERO,
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 5)),
            true
        ));

        let mut global = ResponseLimiter::new();
        for octet in 1..=32u8 {
            let peer = IpAddr::V4(Ipv4Addr::new(203, 0, 113, octet));
            assert!(global.allow(Duration::ZERO, peer, false));
        }
        assert!(!global.allow(
            Duration::ZERO,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 33)),
            false
        ));
    }

    #[test]
    fn response_queue_is_bounded_deduplicated_and_deadline_ordered() {
        let now = Instant::now();
        let interface = Ipv4Addr::new(192, 0, 2, 10);
        let target = SocketAddr::from(([192, 0, 2, 20], MDNS_PORT));
        let mut queue = ResponseQueue::new();
        assert!(queue.push(vec![1], target, interface, now + Duration::from_millis(20)));
        assert!(!queue.push(vec![2], target, interface, now + Duration::from_millis(30)));
        for index in 0..(MAX_PENDING_RESPONSES - 1) {
            let octet = u8::try_from(index).expect("octet");
            let other = SocketAddr::from(([192, 0, 2, 30 + octet], MDNS_PORT));
            assert!(queue.push(vec![3], other, interface, now + Duration::from_millis(40)));
        }
        assert_eq!(queue.len(), MAX_PENDING_RESPONSES);
        assert!(!queue.push(
            vec![4],
            SocketAddr::from(([198, 51, 100, 1], MDNS_PORT)),
            interface,
            now
        ));
        assert_eq!(queue.next_due(), Some(now + Duration::from_millis(20)));
        assert!(queue.pop_due(now).is_none());
        let popped = queue
            .pop_due(now + Duration::from_millis(25))
            .expect("first due response");
        assert_eq!(popped.target, target);
        assert_eq!(popped.interface, interface);
    }

    #[test]
    fn query_matching_accepts_service_instance_and_target_only() {
        let announcement = active_announcement();
        for name in [
            SERVICE_TYPE.to_owned(),
            format!("{SHORT_PEER}.{SERVICE_TYPE}"),
            format!("{SHORT_PEER}.local."),
        ] {
            let query = DnsMessage {
                id: 0,
                flags: 0,
                questions: vec![DnsQuestion {
                    name,
                    qtype: RecordType::Ptr,
                    qclass: DNS_CLASS_IN,
                }],
                answers: Vec::new(),
                authorities: Vec::new(),
                additionals: Vec::new(),
            };
            assert!(query_matches_service(&query, &announcement));
        }
        let unrelated = DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![DnsQuestion {
                name: "_other._tcp.local.".to_owned(),
                qtype: RecordType::Ptr,
                qclass: DNS_CLASS_IN,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        assert!(!query_matches_service(&unrelated, &announcement));
    }

    #[tokio::test]
    async fn broadcast_responder_allows_retry_after_750ms() {
        let responder = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind responder");
        let responder_addr = responder.local_addr().expect("responder address");
        let shared = Arc::new(Mutex::new(active_announcement()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(serve_broadcast_dynamic(responder, shared, shutdown.clone()));
        let client = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind client");
        let mut buffer = [0u8; 1024];
        for attempt in 0..2 {
            client
                .send_to(QUERY, responder_addr)
                .await
                .expect("send query");
            let _ = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buffer))
                .await
                .expect("reply timeout")
                .expect("reply");
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(750)).await;
            }
        }
        shutdown.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown timeout")
            .expect("join responder")
            .expect("responder result");
    }

    #[tokio::test]
    async fn broadcast_responder_drops_over_limit_same_source_queries() {
        let responder = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind responder");
        let responder_addr = responder.local_addr().expect("responder address");
        let shared = Arc::new(Mutex::new(active_announcement()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(serve_broadcast_dynamic(responder, shared, shutdown.clone()));
        let client = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind client");
        let mut buffer = [0u8; 1024];
        for _ in 0..MAX_RESPONSES_PER_SOURCE {
            client
                .send_to(QUERY, responder_addr)
                .await
                .expect("query within budget");
            let _ = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buffer))
                .await
                .expect("reply timeout")
                .expect("reply");
        }
        client
            .send_to(QUERY, responder_addr)
            .await
            .expect("over-limit query");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), client.recv_from(&mut buffer))
                .await
                .is_err(),
            "over-limit query from the same source must be dropped"
        );
        shutdown.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown timeout")
            .expect("join responder")
            .expect("responder result");
    }

    #[tokio::test]
    async fn broadcast_responder_replies_and_honors_shutdown() {
        let responder = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind responder");
        let responder_addr = responder.local_addr().expect("responder address");
        let shared = Arc::new(Mutex::new(active_announcement()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(serve_broadcast_dynamic(responder, shared, shutdown.clone()));
        let client = UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind client");
        client
            .send_to(QUERY, responder_addr)
            .await
            .expect("send query");
        let mut buffer = [0u8; 1024];
        let (len, _) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buffer))
            .await
            .expect("reply timeout")
            .expect("receive reply");
        let announcement: Announcement =
            serde_json::from_slice(buffer.get(..len).expect("reply slice"))
                .expect("decode announcement");
        assert_eq!(announcement.peer_id, PEER);
        shutdown.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("shutdown timeout")
            .expect("join responder")
            .expect("responder result");
    }

    #[test]
    fn query_roundtrips_and_jitter_stays_in_range() {
        let query = build_query().expect("query");
        let message = decode_message(&query).expect("decode query");
        assert_eq!(message.questions.len(), 1);
        assert_eq!(message.questions[0].name, SERVICE_TYPE);
        assert_eq!(message.questions[0].qtype, RecordType::Ptr);
        assert_eq!(message.questions[0].qclass, DNS_CLASS_IN);
        assert_eq!(message.flags, 0);

        let jitter = response_jitter();
        assert!(jitter >= Duration::from_millis(RESPONSE_JITTER_MIN_MS));
        assert!(jitter <= Duration::from_millis(RESPONSE_JITTER_MAX_MS));
    }
}
