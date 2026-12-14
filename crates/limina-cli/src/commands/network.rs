use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, Status};

use crate::cli::NetworkCommand;
use crate::support::{fail, fetch_status, send_and_print, send_reply, yes_no};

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
        NetworkCommand::Activate { id } => Command::NetworkActivate { id },
        NetworkCommand::Leave { id } => Command::NetworkLeave { network: id },
        NetworkCommand::Close { id } => Command::NetworkClose { network: id },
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
        return vec!["no networks".to_owned()];
    }
    let mut lines = Vec::with_capacity(status.networks.len() + 1);
    lines.push(format!(
        "{:<34} {:<16} {:<7} {:<7} MEMBERS",
        "ID", "NAME", "ACTIVE", "CLOSED"
    ));
    for network in &status.networks {
        lines.push(format!(
            "{:<34} {:<16} {:<7} {:<7} {}",
            network.id,
            network.name,
            yes_no(network.active),
            yes_no(network.closed),
            network.member_count()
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
                action: NetworkCommand::Leave { id }
            } if id == "beta"
        ));
        assert!(matches!(
            parse_cli(&["limina", "network", "close", "gamma"]),
            CommandLine::Network {
                action: NetworkCommand::Close { id }
            } if id == "gamma"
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
        assert!(lines[0].contains("MEMBERS"));
        assert!(lines[1].contains("home"));
        assert!(lines[1].contains("yes"));
        assert!(lines[1].contains("no"));
        assert!(lines[1].ends_with('1'));
    }
}
