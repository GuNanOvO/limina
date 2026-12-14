use std::net::SocketAddr;

use crate::support::hex;

pub(crate) async fn discover_peers(
    timeout: u64,
    interface: Vec<String>,
    exclude_interface: Vec<String>,
    target: Option<SocketAddr>,
) -> Result<(), limina_discovery::DiscoveryError> {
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
    .map_err(limina_discovery::DiscoveryError::Io)?;
    if peers.is_empty() {
        println!("no Limina peers found");
        return Ok(());
    }
    for peer in peers {
        let network = match (
            peer.announcement.network_name.as_deref(),
            peer.announcement.network_id.as_deref(),
        ) {
            (Some(name), Some(id)) => format!("  network {name} ({id})"),
            (Some(name), None) => format!("  network {name}"),
            (None, Some(id)) => format!("  network {id}"),
            (None, None) => String::new(),
        };
        println!(
            "{}  {}  {}:{}  pair {}:{}{}",
            hex(&peer.announcement.peer_id.0),
            peer.announcement.name,
            peer.address.ip(),
            peer.announcement.port,
            peer.address.ip(),
            peer.announcement.pair_port,
            network
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CommandLine;
    use crate::test_support::parse_cli;

    #[test]
    fn parses_discover_interface_and_target_flags() {
        let command = parse_cli(&[
            "limina",
            "discover",
            "--timeout",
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
                timeout: 3,
                interface,
                exclude_interface,
                target,
            } if interface == vec!["tailscale*".to_owned(), "eth0".to_owned()]
                && exclude_interface == vec!["eth1".to_owned()]
                && target == Some(SocketAddr::from(([192, 0, 2, 10], 7384)))
        ));
    }
}
