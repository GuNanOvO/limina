use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use limina_ipc::Command;
use limina_proto::Side;

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
pub(crate) struct Cli {
    #[arg(long, global = true)]
    pub(crate) control_socket: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: CommandLine,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CommandLine {
    /// Print connection and focus status.
    Status {
        /// Print the Status object as pretty JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// List the local peer id and paired peers.
    Peers,
    /// Show or edit the active network topology.
    Topology {
        #[command(subcommand)]
        action: TopologyCommand,
    },
    /// Manage stored networks.
    Network {
        #[command(subcommand)]
        action: NetworkCommand,
    },
    /// Pair with another node.
    Pair {
        #[command(subcommand)]
        action: Option<PairCommand>,
        /// Legacy controller address (loopback or LAN).
        #[arg(long, default_value = "127.0.0.1:7382")]
        connect: String,
        /// Legacy 8-digit code shown by the other node.
        #[arg(long)]
        code: Option<String>,
        /// Optional local alias; the signed remote device name is used otherwise.
        #[arg(long)]
        name: Option<String>,
    },
    /// Run the one-time system setup script.
    Setup,
    /// Show focus state, or claim focus with no subcommand.
    Focus {
        #[command(subcommand)]
        action: Option<FocusCommand>,
    },
    /// Show the target input lease.
    Lease {
        #[command(subcommand)]
        action: LeaseCommand,
    },
    /// Show or set the local device name.
    Name {
        #[command(subcommand)]
        action: NameCommand,
    },
    /// Show or set multi-keyboard conflict policy.
    Conflict {
        #[command(subcommand)]
        action: ConflictCommand,
    },
    Emergency {
        #[command(subcommand)]
        action: EmergencyCommand,
    },
    Watchdog {
        #[command(subcommand)]
        action: WatchdogCommand,
    },
    /// Drop all mesh sessions and let the reconnect loop dial again.
    Reconnect,
    /// Turn local capture and forwarding on or off.
    Capture {
        #[arg(value_enum)]
        action: ToggleAction,
        #[arg(long)]
        json: bool,
    },
    /// Deprecated alias for `capture off`.
    #[command(hide = true)]
    Suspend,
    /// Deprecated alias for `capture on`.
    #[command(hide = true)]
    Resume,
    /// Temporarily leave the active network without dropping membership.
    Away {
        #[arg(long)]
        json: bool,
    },
    /// Return from Away to the active network.
    ResumeNetwork {
        #[arg(long)]
        json: bool,
    },
    /// Allow the current focus owner to inject input while this machine is locked.
    RemoteUnlock {
        #[arg(value_enum)]
        action: ToggleAction,
        #[arg(long)]
        json: bool,
    },
    /// Manage receiver-local blocked shortcuts.
    Block {
        #[command(subcommand)]
        action: BlockCommand,
    },
    /// Block this machine from edge handoff until `limina unlock`.
    Lock,
    /// Allow edge handoff again.
    Unlock,
    /// Print a redacted local diagnostics report.
    Diag {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop helper capture and exit the daemon and helper cleanly.
    Shutdown,
    /// Report a synthetic outer-edge hint (normally sent by KWin).
    Edge {
        #[arg(value_enum)]
        side: SideArg,
        /// Position along the edge, 0..=1000.
        #[arg(default_value = "500")]
        along: u16,
    },
    /// Replace the N-machine layout graph.
    Layout {
        #[arg(long, default_value_t = 1)]
        revision: u64,
        /// Edge as FROM:SIDE:PEER_HEX:TO, repeatable.
        #[arg(long = "edge", value_name = "FROM:SIDE:PEER:TO")]
        edge: Vec<String>,
    },
    /// Discover Limina peers on the local LAN.
    Discover {
        #[arg(long, default_value_t = 2)]
        timeout: u64,
        /// Include an interface pattern in addition to the defaults (repeatable).
        #[arg(long = "interface", value_name = "PATTERN")]
        interface: Vec<String>,
        /// Exclude an interface pattern from discovery (repeatable).
        #[arg(long = "exclude-interface", value_name = "PATTERN")]
        exclude_interface: Vec<String>,
        /// Send the query directly to IP:PORT instead of broadcasting.
        #[arg(long, value_name = "IP:PORT")]
        target: Option<SocketAddr>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ToggleAction {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
pub(crate) enum FocusCommand {
    /// Claim focus locally.
    Claim,
    /// Print focus/generation state.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum LeaseCommand {
    /// Print the target input lease.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum NameCommand {
    /// Print the local device name.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Set and persist the local device name.
    Set {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConflictCommand {
    /// Print conflict policy.
    Get {
        #[arg(long)]
        json: bool,
    },
    /// Update conflict policy; omitted fields are unchanged.
    Set {
        #[arg(long, value_name = "exclusive|blend", value_parser = ["exclusive", "blend"])]
        mode: Option<String>,
        #[arg(long)]
        cooldown_ms: Option<u64>,
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        pointer_preempts: Option<bool>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum EmergencyCommand {
    /// Print emergency-focus configuration.
    Get {
        #[arg(long)]
        json: bool,
    },
    Set {
        #[arg(long)]
        shortcut: Option<String>,
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        single_key: Option<bool>,
        #[arg(long)]
        hold_ms: Option<u64>,
        #[arg(long)]
        double_tap_ms: Option<u64>,
        #[arg(
            long,
            value_name = "press|hold|multi_tap",
            value_parser = ["press", "hold", "multi_tap", "multi-tap"]
        )]
        trigger_mode: Option<String>,
        #[arg(long)]
        tap_count: Option<u32>,
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        allow_inactive: Option<bool>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum WatchdogCommand {
    /// Print watchdog configuration.
    Get {
        #[arg(long)]
        json: bool,
    },
    Set {
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        enabled: Option<bool>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        threshold: Option<u32>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum NetworkCommand {
    /// List stored networks, including closed tombstones.
    List,
    /// Create a network. It becomes active only when none is active.
    Create {
        /// Display name. The daemon generates one when omitted.
        #[arg(long)]
        name: Option<String>,
    },
    /// Make a stored network active.
    Activate { id: String },
    /// Leave a network and delete its local memberships.
    Leave { id: String },
    /// Dissolve a network for every member.
    Close { id: String },
    /// Temporarily leave the active network (same semantics as `away`).
    Pause {
        #[arg(long)]
        json: bool,
    },
    /// Return from network pause (same semantics as `resume-network`).
    Resume {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PairCommand {
    /// Generate a one-time code and wait for one controller.
    Start {
        /// Pairing listener address. Defaults to the daemon's configured listener.
        #[arg(long)]
        listen: Option<String>,
        /// Wait for pairing success, failure, or timeout.
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        json: bool,
    },
    /// Connect to a peer's pairing listener.
    Connect {
        /// Pairing address (loopback or LAN).
        #[arg(long)]
        connect: String,
        /// The 8-digit code shown by the other node.
        #[arg(long, conflicts_with = "code_stdin")]
        code: Option<String>,
        /// Read the pairing code from stdin without echoing it.
        #[arg(long)]
        code_stdin: bool,
        /// Name to store for this peer.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Alias for connect.
    Join {
        #[arg(long)]
        connect: String,
        #[arg(long, conflicts_with = "code_stdin")]
        code: Option<String>,
        #[arg(long)]
        code_stdin: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a pending pairing or connecting operation.
    Cancel {
        #[arg(long)]
        json: bool,
    },
    /// Print current pairing state.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum BlockCommand {
    /// Block a single key or chord on this receiving machine.
    Add { shortcut: String },
    /// Remove a blocked key or chord.
    Remove { shortcut: String },
    /// Print blocked shortcuts.
    List,
}

#[derive(Debug, Subcommand)]
pub(crate) enum TopologyCommand {
    /// Print the active network and its topology nodes/edges.
    Show,
    /// Link a peer on one side of the local node.
    Link {
        /// Peer name, full id, or unique id prefix.
        name_or_id: String,
        #[arg(long, value_enum)]
        side: SideArg,
        /// Local output id whose layout edge is updated (defaults to 0 when any hint is given).
        #[arg(long)]
        from_output: Option<u16>,
        /// Remote output id on the linked peer (defaults to 0 when any hint is given).
        #[arg(long)]
        to_output: Option<u16>,
    },
    /// Remove the reciprocal link between the local node and a peer.
    Unlink {
        /// Peer name, full id, or unique id prefix.
        name_or_id: String,
        #[arg(long, value_enum)]
        side: SideArg,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SideArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl SideArg {
    pub(crate) fn proto(self) -> Side {
        match self {
            Self::Left => Side::Left,
            Self::Right => Side::Right,
            Self::Top => Side::Top,
            Self::Bottom => Side::Bottom,
        }
    }

    pub(crate) fn wire(self) -> Command {
        Command::Edge {
            output: 0,
            side: self.proto().as_str().to_owned(),
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::parse_cli;

    #[test]
    fn parses_status_and_peers_commands() {
        assert!(matches!(
            parse_cli(&["limina", "status"]),
            CommandLine::Status { json: false }
        ));
        assert!(matches!(
            parse_cli(&["limina", "status", "--json"]),
            CommandLine::Status { json: true }
        ));
        assert!(matches!(
            parse_cli(&["limina", "peers"]),
            CommandLine::Peers
        ));
    }

    #[test]
    fn parses_simple_control_commands() {
        assert!(matches!(
            parse_cli(&["limina", "focus"]),
            CommandLine::Focus { action: None }
        ));
        assert!(matches!(
            parse_cli(&["limina", "reconnect"]),
            CommandLine::Reconnect
        ));
        assert!(matches!(
            parse_cli(&["limina", "suspend"]),
            CommandLine::Suspend
        ));
        assert!(matches!(
            parse_cli(&["limina", "resume"]),
            CommandLine::Resume
        ));
        assert!(matches!(
            parse_cli(&["limina", "remote-unlock", "on"]),
            CommandLine::RemoteUnlock {
                action: ToggleAction::On,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "remote-unlock", "off"]),
            CommandLine::RemoteUnlock {
                action: ToggleAction::Off,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "shutdown"]),
            CommandLine::Shutdown
        ));
        assert!(matches!(
            parse_cli(&["limina", "setup"]),
            CommandLine::Setup
        ));
        assert!(matches!(parse_cli(&["limina", "lock"]), CommandLine::Lock));
        assert!(matches!(
            parse_cli(&["limina", "unlock"]),
            CommandLine::Unlock
        ));
        assert!(matches!(
            parse_cli(&["limina", "diag", "--json"]),
            CommandLine::Diag { json: true }
        ));
        assert!(matches!(
            parse_cli(&["limina", "block", "add", "Super+L"]),
            CommandLine::Block {
                action: BlockCommand::Add { .. }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "block", "list"]),
            CommandLine::Block {
                action: BlockCommand::List
            }
        ));
    }

    #[test]
    fn parses_s08_headless_commands() {
        assert!(matches!(
            parse_cli(&["limina", "focus", "status", "--json"]),
            CommandLine::Focus {
                action: Some(FocusCommand::Status { json: true })
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "focus", "claim"]),
            CommandLine::Focus {
                action: Some(FocusCommand::Claim)
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "lease", "status"]),
            CommandLine::Lease {
                action: LeaseCommand::Status { json: false }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "name", "show", "--json"]),
            CommandLine::Name {
                action: NameCommand::Show { json: true }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "name", "set", "Studio", "--json"]),
            CommandLine::Name {
                action: NameCommand::Set { name, json: true }
            } if name == "Studio"
        ));
        assert!(matches!(
            parse_cli(&["limina", "conflict", "set", "--cooldown-ms", "2500"]),
            CommandLine::Conflict {
                action: ConflictCommand::Set {
                    mode: None,
                    cooldown_ms: Some(2500),
                    pointer_preempts: None,
                    json: false
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "conflict", "set", "--pointer-preempts", "false"]),
            CommandLine::Conflict {
                action: ConflictCommand::Set {
                    pointer_preempts: Some(false),
                    ..
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "conflict", "set", "--mode", "blend"]),
            CommandLine::Conflict {
                action: ConflictCommand::Set {
                    mode: Some(mode),
                    cooldown_ms: None,
                    pointer_preempts: None,
                    json: false
                }
            } if mode == "blend"
        ));
        assert!(matches!(
            parse_cli(&["limina", "conflict", "set", "--mode", "exclusive"]),
            CommandLine::Conflict {
                action: ConflictCommand::Set {
                    mode: Some(mode),
                    ..
                }
            } if mode == "exclusive"
        ));
        assert!(Cli::try_parse_from(["limina", "conflict", "set", "--mode", "invalid"]).is_err());
        assert!(matches!(
            parse_cli(&["limina", "emergency", "get", "--json"]),
            CommandLine::Emergency {
                action: EmergencyCommand::Get { json: true }
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "emergency",
                "set",
                "--shortcut",
                "Ctrl+Alt+Shift+F12",
                "--hold-ms",
                "900",
                "--double-tap-ms",
                "300",
                "--trigger-mode",
                "multi_tap",
                "--tap-count",
                "3",
                "--allow-inactive"
            ]),
            CommandLine::Emergency {
                action: EmergencyCommand::Set {
                    shortcut: Some(shortcut),
                    hold_ms: Some(900),
                    double_tap_ms: Some(300),
                    trigger_mode: Some(mode),
                    tap_count: Some(3),
                    allow_inactive: Some(true),
                    ..
                }
            } if shortcut == "Ctrl+Alt+Shift+F12" && mode == "multi_tap"
        ));
        assert!(
            Cli::try_parse_from([
                "limina",
                "emergency",
                "set",
                "--trigger-mode",
                "multi-tap",
                "--tap-count",
                "2"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["limina", "emergency", "set", "--trigger-mode", "invalid"])
                .is_err()
        );
        assert!(matches!(
            parse_cli(&[
                "limina",
                "watchdog",
                "set",
                "--enabled",
                "true",
                "--timeout-ms",
                "2500",
                "--threshold",
                "4"
            ]),
            CommandLine::Watchdog {
                action: WatchdogCommand::Set {
                    enabled: Some(true),
                    timeout_ms: Some(2500),
                    threshold: Some(4),
                    json: false
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "watchdog", "set"]),
            CommandLine::Watchdog {
                action: WatchdogCommand::Set {
                    enabled: None,
                    timeout_ms: None,
                    threshold: None,
                    json: false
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
            parse_cli(&["limina", "pair", "start", "--wait"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    listen: None,
                    wait: true,
                    json: false
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "pair",
                "join",
                "--code-stdin",
                "--connect",
                "peer:7382"
            ]),
            CommandLine::Pair {
                action: Some(PairCommand::Join {
                    code_stdin: true,
                    ..
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "status", "--json"]),
            CommandLine::Pair {
                action: Some(PairCommand::Status { json: true }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "start", "--wait", "--json"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    wait: true,
                    json: true,
                    ..
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "pair",
                "connect",
                "--connect",
                "peer:7382",
                "--json"
            ]),
            CommandLine::Pair {
                action: Some(PairCommand::Connect { json: true, .. }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "cancel", "--json"]),
            CommandLine::Pair {
                action: Some(PairCommand::Cancel { json: true }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "capture", "on", "--json"]),
            CommandLine::Capture {
                action: ToggleAction::On,
                json: true
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "away", "--json"]),
            CommandLine::Away { json: true }
        ));
    }

    #[test]
    fn away_and_resume_network_parse() {
        let away = Cli::try_parse_from(["limina", "away"]).expect("away");
        assert!(matches!(away.command, CommandLine::Away { json: false }));
        let resume = Cli::try_parse_from(["limina", "resume-network"]).expect("resume-network");
        assert!(matches!(
            resume.command,
            CommandLine::ResumeNetwork { json: false }
        ));
    }

    #[test]
    fn focus_lock_help_mentions_edge_handoff_not_strong_lock() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command.render_help().to_string();
        assert!(help.contains("Block this machine from edge handoff"));
        assert!(help.contains("Allow edge handoff again"));
        assert!(!help.contains("Lock focus to this machine"));
    }

    #[test]
    fn capture_on_off_and_legacy_aliases_parse() {
        let on = Cli::try_parse_from(["limina", "capture", "on"]).expect("capture on");
        assert!(matches!(
            on.command,
            CommandLine::Capture {
                action: ToggleAction::On,
                json: false
            }
        ));
        let off = Cli::try_parse_from(["limina", "capture", "off"]).expect("capture off");
        assert!(matches!(
            off.command,
            CommandLine::Capture {
                action: ToggleAction::Off,
                json: false
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["limina", "suspend"])
                .expect("legacy suspend")
                .command,
            CommandLine::Suspend
        ));
        assert!(matches!(
            Cli::try_parse_from(["limina", "resume"])
                .expect("legacy resume")
                .command,
            CommandLine::Resume
        ));
    }
}
