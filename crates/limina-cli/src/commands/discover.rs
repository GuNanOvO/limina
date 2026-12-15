use std::net::SocketAddr;

use crate::support::{hex, short_id};

/// Resolve the documented `--timeout-secs` flag over the hidden legacy
/// `--timeout` alias; both default to two seconds.
pub(crate) fn effective_timeout(timeout_secs: Option<u64>, timeout: Option<u64>) -> u64 {
    timeout_secs.or(timeout).unwrap_or(2)
}

pub(crate) async fn discover_peers(
    timeout: u64,
    interface: Vec<String>,
    exclude_interface: Vec<String>,
    target: Option<SocketAddr>,
    json: bool,
) -> Result<(), String> {
    let filter = if interface.is_empty() && exclude_interface.is_empty() {
        limina_discovery::InterfaceFilter::from_env()
    } else {
        limina_discovery::InterfaceFilter {
            include: interface,
            exclude: exclude_interface,
        }
    };
    let peers = limina_discovery::discover_with(limina_discovery::DiscoverOptions {
        timeout: std::time::Duration::from_secs(timeout),
        target,
        filter,
    })
    .await
    .map_err(|err| err.to_string())?;
    if json {
        let value = discover_json_value(&peers)?;
        let text =
            serde_json::to_string_pretty(&value).map_err(|err| format!("discovery JSON: {err}"))?;
        println!("{text}");
    } else {
        for line in discover_lines(&peers) {
            println!("{line}");
        }
    }
    Ok(())
}

fn discover_json_value(
    peers: &[limina_discovery::Discovered],
) -> Result<serde_json::Value, String> {
    let mut entries = Vec::with_capacity(peers.len());
    for peer in peers {
        entries.push(serde_json::json!({
            "announcement": serde_json::to_value(&peer.announcement)
                .map_err(|err| format!("discovery JSON: {err}"))?,
            "address": SocketAddr::new(peer.address.ip(), peer.announcement.port).to_string(),
            "pair_address": SocketAddr::new(peer.address.ip(), peer.announcement.pair_port)
                .to_string(),
            "source": peer.address.to_string(),
        }));
    }
    Ok(serde_json::json!({ "peers": entries }))
}

fn discover_lines(peers: &[limina_discovery::Discovered]) -> Vec<String> {
    if peers.is_empty() {
        return vec![
            "no Limina peers found".to_owned(),
            "next: make sure Limina is running on the other device and both devices are on the same LAN, or try `limina discover --timeout-secs 5` (use `--target IP:PORT` for an overlay or tunnel)".to_owned(),
        ];
    }
    peers.iter().map(discover_line).collect()
}

fn discover_line(peer: &limina_discovery::Discovered) -> String {
    let announcement = &peer.announcement;
    let peer_id = hex(&announcement.peer_id.0);
    let short_peer_id = short_id(&peer_id);
    let name = announcement.name.trim();
    let name = if name.is_empty() { short_peer_id } else { name };
    let network_name = announcement
        .network_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let network_id = announcement
        .network_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let network = match (network_name, network_id) {
        (Some(name), _) => format!("  network {name}"),
        (None, Some(id)) => format!("  network {}", short_id(id)),
        (None, None) => String::new(),
    };
    format!(
        "{name}  {}  pair {}{network}  {short_peer_id}",
        SocketAddr::new(peer.address.ip(), announcement.port),
        SocketAddr::new(peer.address.ip(), announcement.pair_port)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CommandLine;
    use crate::test_support::{parse_cli, peer};

    #[test]
    fn parses_discover_interface_and_target_flags() {
        let command = parse_cli(&[
            "limina",
            "discover",
            "--timeout-secs",
            "3",
            "--interface",
            "tailscale*",
            "--interface",
            "eth0",
            "--exclude-interface",
            "eth1",
            "--target",
            "192.0.2.10:7384",
        ]);
        assert!(matches!(
            command,
            CommandLine::Discover {
                timeout_secs: Some(3),
                timeout: None,
                interface,
                exclude_interface,
                target,
                json: false,
            } if interface == vec!["tailscale*".to_owned(), "eth0".to_owned()]
                && exclude_interface == vec!["eth1".to_owned()]
                && target == Some(SocketAddr::from(([192, 0, 2, 10], 7384)))
        ));
    }

    #[test]
    fn discover_timeout_secs_and_hidden_timeout_alias_precedence() {
        let legacy = parse_cli(&["limina", "discover", "--timeout", "7"]);
        assert!(matches!(
            legacy,
            CommandLine::Discover {
                timeout_secs: None,
                timeout: Some(7),
                ..
            }
        ));
        assert_eq!(effective_timeout(None, Some(7)), 7);
        assert_eq!(effective_timeout(Some(4), None), 4);
        assert_eq!(effective_timeout(Some(4), Some(7)), 4);
        assert_eq!(effective_timeout(None, None), 2);
        let both = parse_cli(&[
            "limina",
            "discover",
            "--timeout",
            "7",
            "--timeout-secs",
            "4",
        ]);
        assert!(matches!(
            both,
            CommandLine::Discover {
                timeout_secs: Some(4),
                timeout: Some(7),
                ..
            }
        ));
    }

    #[test]
    fn discover_lines_put_name_first_and_short_id_last() {
        let announcement = limina_discovery::Announcement::node(peer(2), "desk", 7381)
            .with_pair_port(7382)
            .with_network(Some("0123456789abcdef0123456789abcdef"), Some("Home"));
        let discovered = limina_discovery::Discovered {
            announcement,
            address: "192.0.2.20:7381".parse().expect("discovery address"),
        };
        let lines = discover_lines(&[discovered]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("desk"));
        assert!(lines[0].contains("192.0.2.20:7381"));
        assert!(lines[0].contains("pair 192.0.2.20:7382"));
        assert!(lines[0].contains("network Home"));
        let full_id = crate::support::hex(&peer(2).0);
        assert!(lines[0].ends_with(&crate::support::short_id(&full_id)));
        assert!(!lines[0].contains(&full_id));
    }

    #[test]
    fn discover_lines_empty_result_suggests_next_steps() {
        let lines = discover_lines(&[]);
        assert_eq!(lines[0], "no Limina peers found");
        assert!(lines[1].contains("make sure Limina is running"));
        assert!(lines[1].contains("limina discover"));
    }

    #[test]
    fn discover_json_value_serializes_peers_without_loss() {
        let announcement = limina_discovery::Announcement::node(peer(2), "desk", 7381)
            .with_pair_port(7382)
            .with_network(Some("0123456789abcdef0123456789abcdef"), Some("Home"));
        let discovered = limina_discovery::Discovered {
            announcement,
            address: "192.0.2.20:7384".parse().expect("discovery address"),
        };
        let value = discover_json_value(&[discovered]).expect("discover json");
        assert_eq!(value["peers"][0]["address"], "192.0.2.20:7381");
        assert_eq!(value["peers"][0]["pair_address"], "192.0.2.20:7382");
        assert_eq!(value["peers"][0]["source"], "192.0.2.20:7384");
        assert_eq!(value["peers"][0]["announcement"]["name"], "desk");
        assert_eq!(value["peers"][0]["announcement"]["pair_port"], 7382);
        assert_eq!(
            serde_json::to_string(&value)
                .expect("json text")
                .matches("\"peers\"")
                .count(),
            1
        );
        let empty = discover_json_value(&[]).expect("empty discover json");
        assert!(empty["peers"].as_array().is_some_and(Vec::is_empty));
    }
}
