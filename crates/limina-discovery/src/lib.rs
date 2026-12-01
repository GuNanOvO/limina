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

fn is_virtual_interface(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "lo"
        || name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("wg")
        || name.starts_with("tailscale")
        || name.starts_with("zt")
        || name.starts_with("cni")
        || name.starts_with("flannel")
        || name.starts_with("podman")
        || name.starts_with("lxc")
        || name == "meta"
}

/// Every IPv4 subnet broadcast address on a physical-looking interface.
fn broadcast_targets() -> Vec<SocketAddr> {
    let Ok(output) = Command::new("ip")
        .args(["-o", "-4", "addr", "show"])
        .output()
    else {
        return vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))];
    };
    if !output.status.success() {
        return vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))];
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut targets = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let _index = fields.next();
        let name = fields.next().unwrap_or_default().trim_end_matches(':');
        if is_virtual_interface(name) {
            continue;
        }
        let fields: Vec<&str> = fields.collect();
        for (index, field) in fields.iter().enumerate() {
            if *field == "brd" {
                if let Some(address) = fields.get(index + 1) {
                    if let Ok(ip) = address.parse::<Ipv4Addr>() {
                        targets.push(SocketAddr::from((ip, DISCOVERY_PORT)));
                    }
                }
                break;
            }
        }
    }
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        targets.push(SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT)));
    }
    targets
}

/// Broadcast a query and collect valid announcements for `timeout`.
pub async fn discover(
    timeout: Duration,
    target: Option<SocketAddr>,
) -> std::io::Result<Vec<Discovered>> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).await?;
    socket.set_broadcast(true)?;
    let targets = match target {
        Some(target) => vec![target],
        None => broadcast_targets(),
    };
    for target in targets {
        let _ = socket.send_to(QUERY, target).await;
    }
    let deadline = Instant::now() + timeout;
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
