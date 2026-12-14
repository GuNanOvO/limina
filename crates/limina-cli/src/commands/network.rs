use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, Status};

use crate::cli::NetworkCommand;
use crate::support::{
    fail, fetch_status, noninteractive_confirmation_error, require_confirmation, resolve_network,
    resolve_network_target, send_and_print, send_reply, short_id, stdin_is_terminal, yes_no,
};

const LEAVE_CONSEQUENCE: &str =
    "This removes this device from the network and deletes its local membership.";
const CLOSE_CONSEQUENCE: &str = "This dissolves the network for every device and cannot be undone.";

fn confirmation_target(id: Option<&str>) -> String {
    id.map_or_else(
        || "the active network".to_owned(),
        |id| format!("network {id}"),
    )
}

fn network_target_label(status: &Status, network_id: &str) -> String {
    status
        .networks
        .iter()
        .find(|network| network.id.eq_ignore_ascii_case(network_id))
        .map(|network| {
            let name = network.name.trim();
            if name.is_empty() {
                format!("network {}", short_id(network_id))
            } else {
                format!("network {name} ({})", short_id(network_id))
            }
        })
        .unwrap_or_else(|| format!("network {}", short_id(network_id)))
}

pub(crate) fn network_command(socket: &Path, action: NetworkCommand) -> ExitCode {
    let command = match action {
        NetworkCommand::List => {
            return match fetch_status(socket) {
                Ok(status) => {
                    for line in network_lines(&status) {
                        println!("{line}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => fail(err),
            };
        }
        NetworkCommand::Create { name } => Command::NetworkCreate { name },
        NetworkCommand::Activate { id } => {
            let status = match fetch_status(socket) {
                Ok(status) => status,
                Err(err) => return fail(err),
            };
            match resolve_network(&status, &id) {
                Ok(id) => Command::NetworkActivate { id },
                Err(err) => return fail(err),
            }
        }
        NetworkCommand::Leave { id, yes } => {
            if !yes && !stdin_is_terminal() {
                return fail(noninteractive_confirmation_error(
                    "Leave",
                    &confirmation_target(id.as_deref()),
                    LEAVE_CONSEQUENCE,
                ));
            }
            let status = match fetch_status(socket) {
                Ok(status) => status,
                Err(err) => return fail(err),
            };
            let network = match resolve_network_target(&status, id.as_deref()) {
                Ok(network) => network,
                Err(err) => return fail(err),
            };
            if let Err(err) = require_confirmation(
                "Leave",
                &network_target_label(&status, &network),
                LEAVE_CONSEQUENCE,
                yes,
            ) {
                return fail(err);
            }
            Command::NetworkLeave { network }
        }
        NetworkCommand::Close { id, yes } => {
            if !yes && !stdin_is_terminal() {
                return fail(noninteractive_confirmation_error(
                    "Close",
                    &confirmation_target(id.as_deref()),
                    CLOSE_CONSEQUENCE,
                ));
            }
            let status = match fetch_status(socket) {
                Ok(status) => status,
                Err(err) => return fail(err),
            };
            let network = match resolve_network_target(&status, id.as_deref()) {
                Ok(network) => network,
                Err(err) => return fail(err),
            };
            if let Err(err) = require_confirmation(
                "Close",
                &network_target_label(&status, &network),
                CLOSE_CONSEQUENCE,
                yes,
            ) {
                return fail(err);
            }
            Command::NetworkClose { network }
        }
        NetworkCommand::Pause { json } => {
            return send_reply(socket, &Command::Away, json);
        }
        NetworkCommand::Resume { json } => {
            return send_reply(socket, &Command::ResumeNetwork, json);
        }
    };
    send_and_print(socket, &command)
}

fn network_lines(status: &Status) -> Vec<String> {
    if status.networks.is_empty() {
        return vec![
            "no networks".to_owned(),
            "next: create one with `limina network create`, or join another device with `limina pair join <host> <code>`".to_owned(),
        ];
    }
    let mut lines = Vec::with_capacity(status.networks.len() + 1);
    lines.push(format!(
        "{:<16} {:<7} {:<7} {:<8} SHORT ID",
        "NAME", "ACTIVE", "CLOSED", "MEMBERS"
    ));
    for network in &status.networks {
        lines.push(format!(
            "{:<16} {:<7} {:<7} {:<8} {}",
            network.name,
            yes_no(network.active),
            yes_no(network.closed),
            network.member_count(),
            short_id(&network.id)
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CommandLine;
    use crate::support::hex;
    use crate::test_support::{parse_cli, peer};
    use limina_ipc::{NetworkView, PeerView};

    #[test]
    fn parses_network_commands() {
        assert!(matches!(
            parse_cli(&["limina", "network", "list"]),
            CommandLine::Network {
                action: NetworkCommand::List
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "create"]),
            CommandLine::Network {
                action: NetworkCommand::Create { name: None }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "create", "--name", "home"]),
            CommandLine::Network {
                action: NetworkCommand::Create { name: Some(name) }
            } if name == "home"
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "activate", "alpha"]),
            CommandLine::Network {
                action: NetworkCommand::Activate { id }
            } if id == "alpha"
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "leave", "beta"]),
            CommandLine::Network {
                action: NetworkCommand::Leave { id, yes: false }
            } if id.as_deref() == Some("beta")
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "close", "gamma"]),
            CommandLine::Network {
                action: NetworkCommand::Close { id, yes: false }
            } if id.as_deref() == Some("gamma")
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "leave"]),
            CommandLine::Network {
                action: NetworkCommand::Leave {
                    id: None,
                    yes: false
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "close"]),
            CommandLine::Network {
                action: NetworkCommand::Close {
                    id: None,
                    yes: false
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "leave", "beta", "--yes"]),
            CommandLine::Network {
                action: NetworkCommand::Leave { id, yes: true }
            } if id.as_deref() == Some("beta")
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "close", "-y"]),
            CommandLine::Network {
                action: NetworkCommand::Close {
                    id: None,
                    yes: true
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "pause", "--json"]),
            CommandLine::Network {
                action: NetworkCommand::Pause { json: true }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "resume"]),
            CommandLine::Network {
                action: NetworkCommand::Resume { json: false }
            }
        ));
    }

    #[test]
    fn network_lines_report_state_and_member_count() {
        let status = Status {
            networks: vec![NetworkView {
                id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 2,
                members: vec![PeerView {
                    peer_id: hex(&peer(2).0),
                    name: "desk".to_owned(),
                    address: None,
                    connected: true,
                }],
                topology: None,
            }],
            ..Status::default()
        };
        let lines = network_lines(&status);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("NAME"));
        assert!(lines[0].contains("MEMBERS"));
        assert!(lines[0].ends_with("SHORT ID"));
        assert!(lines[1].starts_with("home"));
        assert!(lines[1].contains("yes"));
        assert!(lines[1].contains("no"));
        assert!(lines[1].ends_with("01234567"));
        assert!(!lines[1].contains("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn network_lines_empty_result_suggests_next_steps() {
        let lines = network_lines(&Status::default());
        assert_eq!(lines[0], "no networks");
        assert!(lines[1].contains("limina network create"));
        assert!(lines[1].contains("limina pair join"));
    }

    #[test]
    fn resolves_networks_by_name_prefix_and_active_default() {
        let status = Status {
            active_network: Some("aa000000000000000000000000000000".to_owned()),
            networks: vec![
                NetworkView {
                    id: "aa000000000000000000000000000000".to_owned(),
                    name: "Home".to_owned(),
                    active: true,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                },
                NetworkView {
                    id: "ab000000000000000000000000000000".to_owned(),
                    name: "Office".to_owned(),
                    active: false,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                },
                NetworkView {
                    id: "bb000000000000000000000000000000".to_owned(),
                    name: "Lab".to_owned(),
                    active: false,
                    closed: false,
                    membership_epoch: 1,
                    members: Vec::new(),
                    topology: None,
                },
            ],
            ..Status::default()
        };
        assert_eq!(
            resolve_network(&status, "HOME").expect("case-insensitive name"),
            "aa000000000000000000000000000000"
        );
        assert_eq!(
            resolve_network(&status, "AB000000000000000000000000000000").expect("full id"),
            "ab000000000000000000000000000000"
        );
        assert_eq!(
            resolve_network(&status, "BB").expect("unique id prefix"),
            "bb000000000000000000000000000000"
        );
        let err = resolve_network(&status, "a").expect_err("ambiguous prefix");
        assert!(err.contains("ambiguous"));
        assert!(err.contains("Home"));
        assert!(err.contains("Office"));
        let err = resolve_network(&status, "missing").expect_err("unknown network");
        assert!(err.contains("unknown"));
        assert!(err.contains("Lab"));
        assert_eq!(
            resolve_network_target(&status, None).expect("active default"),
            "aa000000000000000000000000000000"
        );
        let err = resolve_network_target(&Status::default(), None).expect_err("no active");
        assert!(err.contains("no active network"));
    }

    #[test]
    fn confirmation_targets_name_the_network_and_consequence() {
        let status = Status {
            networks: vec![NetworkView {
                id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "Home".to_owned(),
                active: true,
                closed: false,
                membership_epoch: 1,
                members: Vec::new(),
                topology: None,
            }],
            ..Status::default()
        };
        assert_eq!(confirmation_target(Some("Home")), "network Home");
        assert_eq!(confirmation_target(None), "the active network");
        assert_eq!(
            network_target_label(&status, "0123456789abcdef0123456789abcdef"),
            "network Home (01234567)"
        );
        let message = noninteractive_confirmation_error(
            "Close",
            &confirmation_target(None),
            CLOSE_CONSEQUENCE,
        );
        assert!(message.contains("Close the active network"));
        assert!(message.contains("dissolves the network for every device"));
        assert!(message.contains("--yes (-y)"));
    }
}
