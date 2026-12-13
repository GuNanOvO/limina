use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode, Stdio};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use limina_ipc::{
    BlockingControlClient, Command, LeaseView, PeerOutputs, Reply, SettingsPatch, Status, Support,
    capability_matrix,
};
use limina_layout::{LayoutError, Topology};
use limina_proto::{
    LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyNode,
};

const SETUP_SCRIPT: &str = "/usr/bin/limina-setup";
const DIRECT_ARGV: &[&str] = &[];
const SUDO_ARGV: &[&str] = &[SETUP_SCRIPT];

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
struct Cli {
    #[arg(long, global = true)]
    control_socket: Option<PathBuf>,

    #[command(subcommand)]
    command: CommandLine,
}

#[derive(Debug, Subcommand)]
enum CommandLine {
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
enum ToggleAction {
    On,
    Off,
}

#[derive(Debug, Subcommand)]
enum FocusCommand {
    /// Claim focus locally.
    Claim,
    /// Print focus/generation state.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum LeaseCommand {
    /// Print the target input lease.
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum NameCommand {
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
enum ConflictCommand {
    /// Print conflict policy.
    Get {
        #[arg(long)]
        json: bool,
    },
    /// Update conflict policy; omitted fields are unchanged.
    Set {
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
enum EmergencyCommand {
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
enum WatchdogCommand {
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
enum NetworkCommand {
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
enum PairCommand {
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
enum BlockCommand {
    /// Block a single key or chord on this receiving machine.
    Add { shortcut: String },
    /// Remove a blocked key or chord.
    Remove { shortcut: String },
    /// Print blocked shortcuts.
    List,
}

#[derive(Debug, Subcommand)]
enum TopologyCommand {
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
enum SideArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl SideArg {
    fn proto(self) -> Side {
        match self {
            Self::Left => Side::Left,
            Self::Right => Side::Right,
            Self::Top => Side::Top,
            Self::Bottom => Side::Bottom,
        }
    }

    fn wire(self) -> Command {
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

#[derive(Debug, Clone, Copy)]
enum TopologyEdit {
    Link,
    Unlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayoutHint {
    from_output: u16,
    to_output: u16,
}

fn layout_hint(from_output: Option<u16>, to_output: Option<u16>) -> Option<LayoutHint> {
    if from_output.is_none() && to_output.is_none() {
        None
    } else {
        Some(LayoutHint {
            from_output: from_output.unwrap_or(0),
            to_output: to_output.unwrap_or(0),
        })
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        CommandLine::Setup => run_setup(),
        CommandLine::Discover {
            timeout,
            interface,
            exclude_interface,
            target,
        } => match discover_peers(timeout, interface, exclude_interface, target).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => fail(err),
        },
        CommandLine::Diag { json } => {
            let socket = cli
                .control_socket
                .or_else(limina_ipc::default_control_socket);
            diag_command(socket.as_deref(), json)
        }
        command => run_control(cli.control_socket, command),
    }
}

fn run_control(control_socket: Option<PathBuf>, command: CommandLine) -> ExitCode {
    if let CommandLine::Layout { revision, edge } = command {
        let command = match layout_command(revision, &edge) {
            Ok(command) => command,
            Err(err) => return fail(err),
        };
        return send_to_socket(control_socket, &command);
    }
    let socket = match resolve_socket(control_socket) {
        Ok(socket) => socket,
        Err(err) => return fail(err),
    };
    match command {
        CommandLine::Status { json } => status_command(&socket, json),
        CommandLine::Peers => peers_command(&socket),
        CommandLine::Topology { action } => topology_command(&socket, action),
        CommandLine::Network { action } => network_command(&socket, action),
        CommandLine::Pair {
            action,
            connect,
            code,
            name,
        } => pair_command(&socket, action, connect, code, name),
        CommandLine::Focus { action } => match action {
            Some(FocusCommand::Status { json }) => focus_status(&socket, json),
            Some(FocusCommand::Claim) | None => send_and_print(&socket, &Command::TakeFocus),
        },
        CommandLine::Lease {
            action: LeaseCommand::Status { json },
        } => lease_status(&socket, json),
        CommandLine::Name { action } => name_command(&socket, action),
        CommandLine::Conflict { action } => conflict_command(&socket, action),
        CommandLine::Emergency { action } => emergency_command(&socket, action),
        CommandLine::Watchdog { action } => watchdog_command(&socket, action),
        CommandLine::Reconnect => send_and_print(&socket, &Command::Reconnect),
        CommandLine::Capture { action, json } => send_reply(
            &socket,
            &Command::Capture {
                enabled: matches!(action, ToggleAction::On),
            },
            json,
        ),
        CommandLine::Suspend => {
            eprintln!("warning: `suspend` is deprecated; use `capture off`");
            send_and_print(&socket, &Command::Capture { enabled: false })
        }
        CommandLine::Resume => {
            eprintln!("warning: `resume` is deprecated; use `capture on`");
            send_and_print(&socket, &Command::Capture { enabled: true })
        }
        CommandLine::Away { json } => send_reply(&socket, &Command::Away, json),
        CommandLine::ResumeNetwork { json } => send_reply(&socket, &Command::ResumeNetwork, json),
        CommandLine::RemoteUnlock { action, json } => {
            update_remote_unlock(&socket, matches!(action, ToggleAction::On), json)
        }
        CommandLine::Block { action } => block_command(&socket, action),
        CommandLine::Lock => update_focus_lock(&socket, true),
        CommandLine::Unlock => update_focus_lock(&socket, false),
        CommandLine::Diag { json } => diag_command(Some(&socket), json),
        CommandLine::Shutdown => send_and_print(&socket, &Command::Shutdown),
        CommandLine::Edge { side, along } => edge_command(&socket, side, along),
        CommandLine::Layout { .. } | CommandLine::Discover { .. } | CommandLine::Setup => {
            unreachable!("commands without a control socket are handled before dispatch")
        }
    }
}

fn run_setup() -> ExitCode {
    let euid = match current_effective_uid() {
        Ok(euid) => euid,
        Err(err) => return fail(err),
    };
    if !Path::new(SETUP_SCRIPT).is_file() {
        return fail(format!(
            "{SETUP_SCRIPT} not found; install Limina or run packaging/install.sh"
        ));
    }
    if euid != 0 {
        if find_program("sudo").is_none() {
            return fail("sudo not found; run /usr/bin/limina-setup as root");
        }
        if !std::io::stdin().is_terminal() {
            return fail(
                "setup needs an interactive terminal for sudo; run `sudo /usr/bin/limina-setup`",
            );
        }
    }
    let (program, args) = setup_argv(euid);
    let mut command = ProcessCommand::new(program);
    command
        .args(args)
        .env_remove("SUDO_ASKPASS")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    match command.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => fail(format!("setup failed ({status})")),
        Err(err) => fail(format!("could not run {program}: {err}")),
    }
}

fn setup_argv(euid: u32) -> (&'static str, &'static [&'static str]) {
    if euid == 0 {
        (SETUP_SCRIPT, DIRECT_ARGV)
    } else {
        ("sudo", SUDO_ARGV)
    }
}

fn current_effective_uid() -> Result<u32, String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|err| format!("cannot determine effective uid: {err}"))?;
    effective_uid_from_proc_status(&status)
        .ok_or_else(|| "cannot determine effective uid from /proc/self/status".to_owned())
}

fn effective_uid_from_proc_status(text: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let fields = line.strip_prefix("Uid:")?;
        fields.split_whitespace().nth(1)?.parse().ok()
    })
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

fn resolve_socket(socket: Option<PathBuf>) -> Result<PathBuf, String> {
    socket
        .or_else(limina_ipc::default_control_socket)
        .ok_or_else(|| "no control socket configured".to_owned())
}

fn block_command(socket: &Path, action: BlockCommand) -> ExitCode {
    let mut status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
    };
    let shortcuts = &mut status.blocked_shortcuts;
    match action {
        BlockCommand::List => {
            if shortcuts.is_empty() {
                println!("No blocked shortcuts.");
            } else {
                for shortcut in shortcuts {
                    println!("{shortcut}");
                }
            }
            ExitCode::SUCCESS
        }
        BlockCommand::Add { shortcut } => {
            let shortcut = shortcut.trim();
            if shortcut.is_empty() {
                return fail("shortcut must not be empty");
            }
            if !shortcuts.iter().any(|existing| existing == shortcut) {
                shortcuts.push(shortcut.to_owned());
            }
            send_settings(socket, shortcuts.clone())
        }
        BlockCommand::Remove { shortcut } => {
            let shortcut = shortcut.trim();
            shortcuts.retain(|existing| existing != shortcut);
            send_settings(socket, shortcuts.clone())
        }
    }
}

fn send_settings(socket: &Path, shortcuts: Vec<String>) -> ExitCode {
    send_and_print(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                blocked_shortcuts: Some(shortcuts),
                ..SettingsPatch::default()
            },
        },
    )
}

fn update_focus_lock(socket: &Path, locked: bool) -> ExitCode {
    send_and_print(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                focus_lock: Some(locked),
                ..SettingsPatch::default()
            },
        },
    )
}

fn update_remote_unlock(socket: &Path, enabled: bool, json: bool) -> ExitCode {
    send_reply(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                remote_unlock: Some(enabled),
                ..SettingsPatch::default()
            },
        },
        json,
    )
}

fn json_or_fail(value: &serde_json::Value) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => fail(format!("json output: {err}")),
    }
}

fn focus_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
    };
    let focus = status.peer.as_deref().map_or("self", |_| "remote");
    if json {
        return json_or_fail(&serde_json::json!({
            "focus": focus,
            "peer": status.peer,
            "mode": status.mode,
            "epoch": status.epoch,
            "presence": status.presence,
            "session": status.session,
        }));
    }
    println!("focus:   {focus}");
    println!("peer:    {}", status.peer.as_deref().unwrap_or("none"));
    println!("mode:    {}", status.mode);
    println!("epoch:   {}", status.epoch);
    println!("presence:{}", status.presence);
    println!("session: {}", status.session);
    ExitCode::SUCCESS
}

fn lease_state_suffix(lease: &LeaseView) -> String {
    lease
        .state
        .as_deref()
        .map(|state| format!(", {state}"))
        .unwrap_or_default()
}

fn lease_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
    };
    if json {
        return json_or_fail(&serde_json::json!({
            "outbound": status.outbound,
            "inbound": status.inbound,
            "lease": status.lease,
            "reject": status.reject,
            "presence": status.presence,
            "capture": status.capture,
        }));
    }
    match status.outbound.as_ref() {
        Some(lease) => println!(
            "outbound: {} epoch {} ({} ms, {}{})",
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        ),
        None => println!("outbound: none"),
    }
    match status.inbound.as_ref() {
        Some(lease) => println!(
            "inbound:  {} epoch {} ({} ms, {}{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        ),
        None => println!("inbound:  none"),
    }
    match status.lease.as_ref() {
        Some(lease) => {
            println!("target:   {}", lease.target);
            println!("source:   {}", lease.source);
            println!("epoch:    {}", lease.epoch);
            if let Some(state) = lease.state.as_deref() {
                println!("state:    {state}");
            }
            println!("remaining:{} ms", lease.remaining_ms);
            println!("policy:   {}", lease.policy);
        }
        None => println!("lease: none"),
    }
    match status.reject.as_ref() {
        Some(reject) => println!(
            "last reject: {} epoch {} ({})",
            reject.peer, reject.epoch, reject.reason
        ),
        None => println!("last reject: none"),
    }
    println!("presence: {}", status.presence);
    println!("capture:  {}", status.capture);
    ExitCode::SUCCESS
}

fn name_command(socket: &Path, action: NameCommand) -> ExitCode {
    match action {
        NameCommand::Show { json } => match fetch_status(socket) {
            Ok(status) => {
                let name = status
                    .local_name
                    .unwrap_or_else(|| "Unnamed device".to_owned());
                if json {
                    json_or_fail(&serde_json::json!({ "name": name }))
                } else {
                    println!("{name}");
                    ExitCode::SUCCESS
                }
            }
            Err(err) => fail(err),
        },
        NameCommand::Set { name, json } => {
            let command = Command::SetDeviceName { name };
            send_reply(socket, &command, json)
        }
    }
}

fn conflict_command(socket: &Path, action: ConflictCommand) -> ExitCode {
    match action {
        ConflictCommand::Get { json } => match fetch_status(socket) {
            Ok(status) => {
                let value = serde_json::json!({
                    "cooldown_ms": status.conflict_cooldown_ms,
                    "pointer_preempts": status.conflict_pointer_preempts,
                });
                if json {
                    json_or_fail(&value)
                } else {
                    println!("cooldown_ms:       {}", status.conflict_cooldown_ms);
                    println!("pointer_preempts:  {}", status.conflict_pointer_preempts);
                    ExitCode::SUCCESS
                }
            }
            Err(err) => fail(err),
        },
        ConflictCommand::Set {
            cooldown_ms,
            pointer_preempts,
            json,
        } => {
            if cooldown_ms.is_none() && pointer_preempts.is_none() {
                return fail("conflict set requires --cooldown-ms or --pointer-preempts");
            }
            let command = Command::UpdateSettings {
                patch: SettingsPatch {
                    conflict_cooldown_ms: cooldown_ms,
                    conflict_pointer_preempts: pointer_preempts,
                    ..SettingsPatch::default()
                },
            };
            send_reply(socket, &command, json)
        }
    }
}

fn emergency_shortcut_label(status: &Status) -> &str {
    if !status.emergency_shortcut.is_empty() {
        &status.emergency_shortcut
    } else if status.emergency_single_key {
        "F12"
    } else {
        "Ctrl+Alt+Shift+F12"
    }
}

fn emergency_command(socket: &Path, action: EmergencyCommand) -> ExitCode {
    match action {
        EmergencyCommand::Get { json } => match fetch_status(socket) {
            Ok(status) => {
                let value = serde_json::json!({
                    "shortcut": status.emergency_shortcut,
                    "effective_shortcut": emergency_shortcut_label(&status),
                    "single_key": status.emergency_single_key,
                    "hold_ms": status.emergency_hold_ms,
                    "double_tap_ms": status.emergency_double_tap_ms,
                    "allow_inactive": status.emergency_allow_inactive,
                    "behavior": "active",
                });
                if json {
                    json_or_fail(&value)
                } else {
                    println!("shortcut:      {}", emergency_shortcut_label(&status));
                    println!("single_key:    {}", status.emergency_single_key);
                    println!("hold_ms:       {}", status.emergency_hold_ms);
                    println!("double_tap_ms: {}", status.emergency_double_tap_ms);
                    println!("allow_inactive: {}", status.emergency_allow_inactive);
                    println!("behavior:      active");
                    ExitCode::SUCCESS
                }
            }
            Err(err) => fail(err),
        },
        EmergencyCommand::Set {
            shortcut,
            single_key,
            hold_ms,
            double_tap_ms,
            allow_inactive,
            json,
        } => {
            if shortcut.is_none()
                && single_key.is_none()
                && hold_ms.is_none()
                && double_tap_ms.is_none()
                && allow_inactive.is_none()
            {
                return fail("emergency set requires at least one field");
            }
            send_reply(
                socket,
                &Command::UpdateSettings {
                    patch: SettingsPatch {
                        emergency_shortcut: shortcut,
                        emergency_single_key: single_key,
                        emergency_hold_ms: hold_ms,
                        emergency_double_tap_ms: double_tap_ms,
                        emergency_allow_inactive: allow_inactive,
                        ..SettingsPatch::default()
                    },
                },
                json,
            )
        }
    }
}

fn watchdog_command(socket: &Path, action: WatchdogCommand) -> ExitCode {
    match action {
        WatchdogCommand::Get { json } => match fetch_status(socket) {
            Ok(status) => {
                let value = serde_json::json!({
                    "enabled": status.watchdog_enabled,
                    "timeout_ms": status.watchdog_timeout_ms,
                    "threshold": status.watchdog_threshold,
                    "last_action": status.watchdog_last_action,
                    "behavior": "active",
                });
                if json {
                    json_or_fail(&value)
                } else {
                    println!("enabled:    {}", status.watchdog_enabled);
                    println!("timeout_ms: {}", status.watchdog_timeout_ms);
                    println!("threshold:  {}", status.watchdog_threshold);
                    println!("last_action: {}", status.watchdog_last_action);
                    println!("behavior:   active");
                    ExitCode::SUCCESS
                }
            }
            Err(err) => fail(err),
        },
        WatchdogCommand::Set {
            enabled,
            timeout_ms,
            threshold,
            json,
        } => {
            if enabled.is_none() && timeout_ms.is_none() && threshold.is_none() {
                return fail("watchdog set requires at least one field");
            }
            send_reply(
                socket,
                &Command::UpdateSettings {
                    patch: SettingsPatch {
                        watchdog_enabled: enabled,
                        watchdog_timeout_ms: timeout_ms,
                        watchdog_threshold: threshold,
                        ..SettingsPatch::default()
                    },
                },
                json,
            )
        }
    }
}

fn send_reply(socket: &Path, command: &Command, json: bool) -> ExitCode {
    match send(socket, command) {
        Ok(reply) => {
            if json {
                match serde_json::to_string_pretty(&reply) {
                    Ok(text) => println!("{text}"),
                    Err(err) => return fail(format!("json reply: {err}")),
                }
            } else {
                print_reply(&reply);
            }
            if reply.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => fail(err),
    }
}

fn diag_command(socket: Option<&Path>, json: bool) -> ExitCode {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".to_owned());
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".to_owned());
    let backend = bridge_backend_label(&desktop, &session);
    let status = socket.and_then(|socket| fetch_status(socket).ok());
    let agent_state = unit_state(&["--user", "is-active", "limina-agent.service"]);
    let bridge_state = unit_state(&["--user", "is-active", "limina-bridge.service"]);
    let node_state = unit_state(&["is-active", "limina-system.service"]);
    let report = diag_report(
        &desktop,
        &session,
        backend,
        status.as_ref(),
        &agent_state,
        &bridge_state,
        &node_state,
    );
    if json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail(format!("diagnostics JSON: {err}")),
        }
    } else {
        println!("Limina diagnostics");
        println!("desktop:            {desktop}");
        println!("session:            {session}");
        println!("bridge backend:     {backend}");
        println!(
            "control socket:     {}",
            if status.is_some() {
                "reachable"
            } else {
                "unavailable"
            }
        );
        println!("limina-agent.service: {agent_state}");
        println!("limina-bridge.service: {bridge_state}");
        println!("limina-system.service: {node_state}");
        print_capabilities();
        if let Some(status) = status.as_ref() {
            println!("role:               {}", status.role);
            println!("mode:               {}", diag_mode(status));
            println!("enabled:            {}", status.enabled);
            println!("features:           {}", diag_features(status).join(", "));
            println!("edge handoff blocked: {}", status.focus_lock);
            println!("blocked shortcuts:  {}", status.blocked_shortcuts.len());
            println!(
                "pointer scale:      {:.3}",
                f64::from(status.pointer_scale_milli) / 1000.0
            );
            println!(
                "deadzone/dwell:     {}px / {}ms",
                status.corner_deadzone_px, status.edge_dwell_ms
            );
            println!("peers:              {}", status.peers.len());
            if let Some(topology) = status.topology.as_ref() {
                println!(
                    "topology:           {} nodes, {} edges (details redacted)",
                    topology.nodes.len(),
                    topology.edges.len()
                );
            }
        }
        ExitCode::SUCCESS
    }
}

fn diag_features(status: &Status) -> Vec<&'static str> {
    let mut features = Vec::new();
    if !status.blocked_shortcuts.is_empty() {
        features.push("blocked-shortcuts");
    }
    if status.corner_deadzone_px > 0 {
        features.push("corner-deadzone");
    }
    if status.edge_dwell_ms > 0 {
        features.push("edge-dwell");
    }
    if status.pointer_scale_milli != 1000 {
        features.push("pointer-scale");
    }
    if status.focus_lock {
        features.push("edge-handoff-blocked");
    }
    features
}

fn diag_mode(status: &Status) -> &str {
    if status.mode == "Focus: self" {
        "Focus: self"
    } else {
        "Focus: remote (peer redacted)"
    }
}

fn capability_value(value: Support) -> &'static str {
    match value {
        Support::Available => "available",
        Support::Limited => "limited",
        Support::Unsupported => "unsupported",
        Support::Unverified => "unverified",
    }
}

fn capability_json() -> serde_json::Value {
    serde_json::Value::Array(
        capability_matrix()
            .iter()
            .map(|row| {
                serde_json::json!({
                    "platform": match row.platform {
                        limina_ipc::Platform::Linux => "linux",
                        limina_ipc::Platform::Windows => "windows",
                        limina_ipc::Platform::MacOs => "macos",
                    },
                    "ordinary_desktop": capability_value(row.ordinary_desktop),
                    "lock_screen": capability_value(row.lock_screen),
                    "uac_secure_desktop": capability_value(row.uac_secure_desktop),
                    "hardware_verified": row.hardware_verified,
                })
            })
            .collect(),
    )
}

fn print_capabilities() {
    println!("capabilities:");
    for row in capability_matrix() {
        let platform = match row.platform {
            limina_ipc::Platform::Linux => "Linux",
            limina_ipc::Platform::Windows => "Windows",
            limina_ipc::Platform::MacOs => "macOS",
        };
        println!(
            "  {platform:<8} desktop={} lock-screen={} uac/secure-desktop={} hardware-verified={}",
            capability_value(row.ordinary_desktop),
            capability_value(row.lock_screen),
            capability_value(row.uac_secure_desktop),
            row.hardware_verified
        );
    }
    println!(
        "  Windows normal desktop only; UAC, secure desktop, lock-screen input, and same-user isolation are unsupported."
    );
}

fn diag_report(
    desktop: &str,
    session: &str,
    backend: &str,
    status: Option<&Status>,
    agent_state: &str,
    bridge_state: &str,
    node_state: &str,
) -> serde_json::Value {
    let daemon = status.map(|status| {
        serde_json::json!({
            "role": status.role,
            "mode": diag_mode(status),
            "enabled": status.enabled,
            "connected": status.connected,
            "features": diag_features(status),
            "edge_handoff_blocked": status.focus_lock,
            "blocked_shortcuts": status.blocked_shortcuts.len(),
            "corner_deadzone_px": status.corner_deadzone_px,
            "edge_dwell_ms": status.edge_dwell_ms,
            "pointer_scale": f64::from(status.pointer_scale_milli) / 1000.0,
            "peers": status.peers.len(),
            "topology_nodes": status.topology.as_ref().map_or(0, |topology| topology.nodes.len()),
            "topology_edges": status.topology.as_ref().map_or(0, |topology| topology.edges.len()),
        })
    });
    serde_json::json!({
        "desktop": desktop,
        "session": session,
        "bridge_backend": backend,
        "control_socket": if status.is_some() { "reachable" } else { "unavailable" },
        "units": {
            "limina-agent": agent_state,
            "limina-bridge": bridge_state,
            "limina-system": node_state,
        },
        "daemon": daemon,
        "capabilities": capability_json(),
        "redaction": "addresses, peer ids, names, pairing codes, keys, and paths are omitted",
    })
}

fn unit_state(args: &[&str]) -> String {
    match ProcessCommand::new("systemctl")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let text = text.trim();
            if text.is_empty() {
                "unknown".to_owned()
            } else {
                text.lines().next().unwrap_or("unknown").to_owned()
            }
        }
        Err(_) => "unavailable".to_owned(),
    }
}

fn bridge_backend_label(desktop: &str, session: &str) -> &'static str {
    if session.eq_ignore_ascii_case("x11") {
        return "x11";
    }
    let desktop = desktop.to_ascii_lowercase();
    if desktop
        .split(':')
        .any(|part| part.trim() == "kde" || part.trim() == "plasma")
    {
        "kwin"
    } else if desktop.split(':').any(|part| part.trim() == "gnome") {
        "gnome"
    } else if desktop.split(':').any(|part| {
        matches!(
            part.trim(),
            "hyprland" | "sway" | "wayfire" | "river" | "labwc" | "cosmic" | "niri" | "treeland"
        )
    }) {
        "layer-shell"
    } else {
        "none"
    }
}

fn send_to_socket(control_socket: Option<PathBuf>, command: &Command) -> ExitCode {
    match resolve_socket(control_socket) {
        Ok(socket) => send_and_print(&socket, command),
        Err(err) => fail(err),
    }
}

fn send_and_print(socket: &Path, command: &Command) -> ExitCode {
    match send(socket, command) {
        Ok(reply) => {
            print_reply(&reply);
            if reply.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => fail(err),
    }
}

fn status_command(socket: &Path, json: bool) -> ExitCode {
    let reply = match send(socket, &Command::Status) {
        Ok(reply) => reply,
        Err(err) => return fail(err),
    };
    if !reply.ok {
        return fail(reply.message);
    }
    if json {
        let Some(status) = reply.status.as_ref() else {
            return fail("daemon returned no status");
        };
        return match status_json(status) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => fail(format!("status JSON: {err}")),
        };
    }
    print_reply(&reply);
    ExitCode::SUCCESS
}

fn status_json(status: &Status) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(status)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("capabilities".to_owned(), capability_json());
    }
    serde_json::to_string_pretty(&value)
}

fn peers_command(socket: &Path) -> ExitCode {
    match fetch_status(socket) {
        Ok(status) => {
            for line in peer_lines(&status) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => fail(err),
    }
}

fn peer_lines(status: &Status) -> Vec<String> {
    let mut lines = Vec::with_capacity(status.peers.len() + 2);
    lines.push(format!(
        "{:<16} {:<10} {:<34} {:<24} CONNECTED",
        "NAME", "SHORT ID", "PEER ID", "ADDRESS"
    ));
    lines.push(format!(
        "{:<16} {:<10} {:<34} {:<24} yes",
        "local",
        short_id(&status.local_peer_id),
        status.local_peer_id,
        "-"
    ));
    for peer in &status.peers {
        lines.push(format!(
            "{:<16} {:<10} {:<34} {:<24} {}",
            peer.name,
            short_id(&peer.peer_id),
            peer.peer_id,
            peer.address.as_deref().unwrap_or("-"),
            yes_no(peer.connected)
        ));
    }
    lines
}

fn network_command(socket: &Path, action: NetworkCommand) -> ExitCode {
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

fn legacy_pair_command(
    connect: String,
    code: Option<String>,
    name: Option<String>,
) -> Result<Command, String> {
    let Some(code) = code else {
        return Err("pair requires --code or --code-stdin (or use `limina pair join`)".to_owned());
    };
    Ok(Command::PairConnect {
        connect,
        code,
        name,
    })
}

fn pair_command(
    socket: &Path,
    action: Option<PairCommand>,
    connect: String,
    code: Option<String>,
    name: Option<String>,
) -> ExitCode {
    match action {
        Some(PairCommand::Status { json }) => pair_status(socket, json),
        Some(PairCommand::Start { listen, wait, json }) => {
            send_pair_start(socket, &Command::PairStart { listen }, wait, json)
        }
        Some(PairCommand::Connect {
            connect,
            code,
            code_stdin,
            name,
            json,
        })
        | Some(PairCommand::Join {
            connect,
            code,
            code_stdin,
            name,
            json,
        }) => match resolve_pair_code(code, code_stdin) {
            Ok(code) => send_reply(
                socket,
                &Command::PairConnect {
                    connect,
                    code,
                    name,
                },
                json,
            ),
            Err(err) => fail(err),
        },
        Some(PairCommand::Cancel { json }) => send_reply(socket, &Command::PairCancel, json),
        None => match legacy_pair_command(connect, code, name) {
            Ok(command) => send_and_print(socket, &command),
            Err(err) => fail(err),
        },
    }
}

fn resolve_pair_code(code: Option<String>, code_stdin: bool) -> Result<String, String> {
    match (code, code_stdin) {
        (Some(code), false) => Ok(code),
        (None, true) => {
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|err| format!("cannot read pairing code from stdin: {err}"))?;
            let code = line.trim();
            if code.is_empty() {
                return Err("stdin contained no pairing code".to_owned());
            }
            Ok(code.to_owned())
        }
        _ => Err("provide exactly one of --code or --code-stdin".to_owned()),
    }
}

fn pair_status(socket: &Path, json: bool) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
    };
    if json {
        return json_or_fail(&serde_json::json!({
            "active": status.pairing_active,
            "pairing": status.pairing,
            "result": status.pairing_result,
            "error": status.pairing_error,
        }));
    }
    println!(
        "pairing: {}",
        if status.pairing_active {
            "active"
        } else {
            "idle"
        }
    );
    if let Some(pairing) = status.pairing.as_ref() {
        println!("code:    {}", pairing.code);
        println!("address: {}", pairing_address(&pairing.address));
        println!("single use: yes");
    }
    if let Some(result) = status.pairing_result.as_deref() {
        println!("result:  {result}");
    }
    if let Some(error) = status.pairing_error.as_deref() {
        println!("error:   {error}");
    }
    ExitCode::SUCCESS
}

fn send_pair_start(socket: &Path, command: &Command, wait: bool, json: bool) -> ExitCode {
    match send(socket, command) {
        Ok(reply) if reply.ok => {
            if json {
                match serde_json::to_string_pretty(&reply) {
                    Ok(text) => println!("{text}"),
                    Err(err) => return fail(format!("json reply: {err}")),
                }
            } else {
                match pair_start_lines(&reply) {
                    Ok(lines) => {
                        for line in lines {
                            println!("{line}");
                        }
                    }
                    Err(err) => return fail(err),
                }
            }
            if wait {
                wait_for_pairing(socket, json)
            } else {
                ExitCode::SUCCESS
            }
        }
        Ok(reply) => {
            if json {
                let _ = serde_json::to_string_pretty(&reply).map(|text| println!("{text}"));
            } else {
                print_reply(&reply);
            }
            ExitCode::FAILURE
        }
        Err(err) => fail(err),
    }
}

fn wait_for_pairing(socket: &Path, json: bool) -> ExitCode {
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        match fetch_status(socket) {
            Ok(status) if !status.pairing_active => {
                let result = status.pairing_result.clone();
                let error = status.pairing_error.clone();
                if let Some(result) = result.as_deref() {
                    if json {
                        let _ = serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "result": result,
                        }))
                        .map(|text| println!("{text}"));
                    } else {
                        println!("result: {result}");
                    }
                    return ExitCode::SUCCESS;
                }
                if let Some(error) = error.as_deref() {
                    return fail(error);
                }
                return fail("pairing ended without a result");
            }
            Ok(_) => {}
            Err(err) => return fail(err),
        }
        if Instant::now() >= deadline {
            return fail("timed out waiting for pairing result");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn pair_start_lines(reply: &Reply) -> Result<Vec<String>, String> {
    let info = reply
        .status
        .as_ref()
        .and_then(|status| status.pairing.as_ref())
        .ok_or_else(|| "daemon returned no pairing details".to_owned())?;
    let mut lines = vec![
        format!("code:    {}", info.code),
        format!("address: {}", pairing_address(&info.address)),
        "single use: yes".to_owned(),
    ];
    if let Some(network) = info.network_name.as_deref() {
        lines.push(format!("network: {network}"));
    } else if let Some(network) = info.network_id.as_deref() {
        lines.push(format!("network: {network}"));
    }
    if let Some(seconds) = info.expires_at_unix_ms.map(|expires| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        expires.saturating_sub(now) / 1000
    }) {
        lines.push(format!("expires: {seconds}s"));
    }
    if let Some(source) = info.source.as_deref() {
        lines.push(format!("source:  {source}"));
    }
    Ok(lines)
}

fn pairing_address(address: &str) -> String {
    for prefix in ["0.0.0.0:", "[::]:"] {
        if let Some(port) = address.strip_prefix(prefix) {
            return format!("port {port} (enter this host's address)");
        }
    }
    address.to_owned()
}

fn topology_command(socket: &Path, action: TopologyCommand) -> ExitCode {
    match action {
        TopologyCommand::Show => match fetch_status(socket) {
            Ok(status) => match print_topology(&status) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => fail(err),
            },
            Err(err) => fail(err),
        },
        TopologyCommand::Link {
            name_or_id,
            side,
            from_output,
            to_output,
        } => edit_topology(
            socket,
            &name_or_id,
            side.proto(),
            TopologyEdit::Link,
            layout_hint(from_output, to_output),
        ),
        TopologyCommand::Unlink { name_or_id, side } => edit_topology(
            socket,
            &name_or_id,
            side.proto(),
            TopologyEdit::Unlink,
            None,
        ),
    }
}

fn print_topology(status: &Status) -> Result<(), String> {
    let network = status
        .active_network
        .as_deref()
        .ok_or_else(|| "no active network".to_owned())?;
    let name = status
        .networks
        .iter()
        .find(|view| view.id == network)
        .map(|view| view.name.as_str());
    match name {
        Some(name) if !name.is_empty() => println!("network: {network} ({name})"),
        _ => println!("network: {network}"),
    }
    let topology = status
        .topology
        .as_ref()
        .ok_or_else(|| "active network has no topology".to_owned())?;
    println!("revision: {}", topology.revision);
    if topology.nodes.is_empty() {
        println!("nodes: none");
    } else {
        println!("nodes:");
        for node in &topology.nodes {
            println!(
                "  {:<16} {}  ({}, {})",
                node.name,
                hex(&node.peer.0),
                node.x,
                node.y
            );
        }
    }
    if topology.edges.is_empty() {
        println!("edges: none");
    } else {
        println!("edges:");
        for edge in &topology.edges {
            println!(
                "  {} {:<6} -> {}",
                short_node_label(topology, edge.from),
                edge.side.as_str(),
                short_node_label(topology, edge.to)
            );
        }
    }
    Ok(())
}

fn edit_topology(
    socket: &Path,
    name_or_id: &str,
    side: Side,
    edit: TopologyEdit,
    hint: Option<LayoutHint>,
) -> ExitCode {
    let status = match fetch_status(socket) {
        Ok(status) => status,
        Err(err) => return fail(err),
    };
    if status.active_network.is_none() {
        return fail("no active network");
    }
    let local = match parse_peer_id(&status.local_peer_id) {
        Some(peer) => peer,
        None => {
            return fail(format!(
                "daemon reported an invalid local peer id: {:?}",
                status.local_peer_id
            ));
        }
    };
    let Some(topology) = status.topology.as_ref() else {
        return fail("active network has no topology");
    };
    let target = match resolve_node(topology, name_or_id) {
        Ok(node) => node.peer,
        Err(err) => return fail(err),
    };
    if target == local {
        return fail("cannot edit a link from the local node to itself");
    }
    // Validate and build the projected local layout before changing the
    // network topology, so a bad output hint cannot leave a half-applied edit.
    let (topology, hinted) = match plan_topology_edit(&status, local, target, side, edit, hint) {
        Ok(plan) => plan,
        Err(err) => return fail(err),
    };
    let command = Command::SetTopology { topology };
    let Some(layout) = hinted else {
        return send_and_print(socket, &command);
    };
    match send(socket, &command) {
        Ok(reply) if reply.ok => {
            print_reply(&reply);
            send_layout(socket, layout)
        }
        Ok(reply) => {
            print_reply(&reply);
            ExitCode::FAILURE
        }
        Err(err) => fail(format!("set topology failed: {err}")),
    }
}

fn plan_topology_edit(
    status: &Status,
    local: PeerId,
    target: PeerId,
    side: Side,
    edit: TopologyEdit,
    hint: Option<LayoutHint>,
) -> Result<(TopologyAnnounce, Option<LayoutAnnounce>), String> {
    let topology = status
        .topology
        .as_ref()
        .ok_or_else(|| "active network has no topology".to_owned())?;
    let hinted = match hint {
        Some(hint) => {
            let Some(layout) = status.layout.as_ref() else {
                return Err(
                    "output hints require a local layout, but the daemon reported none".to_owned(),
                );
            };
            Some(hinted_layout(
                layout,
                &status.peer_outputs,
                target,
                side,
                hint,
            )?)
        }
        None => None,
    };
    let updated = match edit {
        TopologyEdit::Link => {
            let (from_output, to_output) = hint
                .map(|hint| (hint.from_output, hint.to_output))
                .unwrap_or((0, 0));
            link_topology_outputs(topology, local, target, side, from_output, to_output)?
        }
        TopologyEdit::Unlink => unlink_topology(topology, local, target, side)?,
    };
    Ok((updated, hinted))
}

fn send_layout(socket: &Path, announce: LayoutAnnounce) -> ExitCode {
    match send(socket, &Command::Layout { announce }) {
        Ok(reply) if reply.ok => {
            print_reply(&reply);
            ExitCode::SUCCESS
        }
        Ok(reply) => {
            eprintln!(
                "limina: topology updated, but layout update failed: {}",
                reply.message
            );
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("limina: topology updated, but layout update failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn hinted_layout(
    layout: &LayoutAnnounce,
    peer_outputs: &[PeerOutputs],
    target: PeerId,
    side: Side,
    hint: LayoutHint,
) -> Result<LayoutAnnounce, String> {
    if !layout
        .outputs
        .iter()
        .any(|output| output.id == hint.from_output)
    {
        return Err(format!(
            "local output {} is not reported by the daemon; available: {}",
            hint.from_output,
            output_id_list(&layout.outputs)
        ));
    }
    let target_id = hex(&target.0);
    let Some(peer) = peer_outputs.iter().find(|view| view.peer_id == target_id) else {
        return Err(format!(
            "no output geometry reported for peer {target_id}; peers with geometry: {}",
            peer_id_list(peer_outputs)
        ));
    };
    if !peer
        .outputs
        .iter()
        .any(|output| output.id == hint.to_output)
    {
        return Err(format!(
            "peer {target_id} has no output {}; available: {}",
            hint.to_output,
            output_id_list(&peer.outputs)
        ));
    }
    let mut edges: Vec<LayoutEdge> = layout
        .edges
        .iter()
        .filter(|edge| !(edge.from_output == hint.from_output && edge.side == side))
        .cloned()
        .collect();
    edges.push(LayoutEdge {
        from_output: hint.from_output,
        side,
        to_peer: target,
        to_output: hint.to_output,
    });
    Ok(LayoutAnnounce {
        revision: layout.revision,
        outputs: layout.outputs.clone(),
        edges,
    })
}

fn output_id_list(outputs: &[OutputAnnounce]) -> String {
    if outputs.is_empty() {
        return "none".to_owned();
    }
    outputs
        .iter()
        .map(|output| output.id.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn peer_id_list(peer_outputs: &[PeerOutputs]) -> String {
    if peer_outputs.is_empty() {
        return "none".to_owned();
    }
    peer_outputs
        .iter()
        .map(|view| view.peer_id.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_node<'a>(
    topology: &'a TopologyAnnounce,
    needle: &str,
) -> Result<&'a TopologyNode, String> {
    let named: Vec<&TopologyNode> = topology
        .nodes
        .iter()
        .filter(|node| node.name == needle)
        .collect();
    match named.len() {
        1 => return Ok(named[0]),
        count if count > 1 => {
            return Err(format!(
                "ambiguous peer name {needle:?}; candidates: {}",
                candidate_list(named)
            ));
        }
        _ => {}
    }
    let prefix = needle.to_ascii_lowercase();
    if !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let matched: Vec<&TopologyNode> = topology
            .nodes
            .iter()
            .filter(|node| hex(&node.peer.0).starts_with(&prefix))
            .collect();
        match matched.len() {
            1 => return Ok(matched[0]),
            count if count > 1 => {
                return Err(format!(
                    "ambiguous peer id prefix {needle:?}; candidates: {}",
                    candidate_list(matched)
                ));
            }
            _ => {}
        }
    }
    Err(format!(
        "unknown peer {needle:?}; candidates: {}",
        candidate_list(&topology.nodes)
    ))
}

fn candidate_list<'a>(nodes: impl IntoIterator<Item = &'a TopologyNode>) -> String {
    let candidates: Vec<String> = nodes
        .into_iter()
        .map(|node| format!("{} ({})", node.name, hex(&node.peer.0)))
        .collect();
    if candidates.is_empty() {
        "none".to_owned()
    } else {
        candidates.join(", ")
    }
}

fn invalid_topology(err: LayoutError) -> String {
    format!("invalid topology: {}", layout_error_text(&err))
}

fn layout_error_text(err: &LayoutError) -> String {
    match err {
        LayoutError::StaleRevision => "the topology revision is stale".to_owned(),
        LayoutError::DuplicateOutput(id) => format!("output {id} is listed more than once"),
        LayoutError::UnknownOutput(id) => format!("output {id} is not reported by the daemon"),
        LayoutError::DuplicateEdge { from_output, side } => format!(
            "output {from_output} has more than one link on the {} side",
            side.as_str()
        ),
        LayoutError::RevisionOverflow => "the layout revision overflowed".to_owned(),
        LayoutError::TooManyNodes => "the topology has an invalid node count".to_owned(),
        LayoutError::EmptyNodeName => "the topology has a node with an empty name".to_owned(),
        LayoutError::NodeNameTooLong => "the topology has a node name that is too long".to_owned(),
        LayoutError::DuplicateNode(peer) => {
            format!("the topology lists peer {} more than once", hex(&peer.0))
        }
        LayoutError::UnknownNode(peer) => {
            format!("peer {} is not in the active topology", hex(&peer.0))
        }
        LayoutError::SelfEdge(peer) => {
            format!("the topology links peer {} to itself", hex(&peer.0))
        }
        LayoutError::DuplicateSide(peer, side) => format!(
            "peer {} has more than one link on the {} side",
            hex(&peer.0),
            side.as_str()
        ),
        LayoutError::MissingReciprocal(peer, side) => format!(
            "peer {} has no reciprocal link on the {} side",
            hex(&peer.0),
            side.as_str()
        ),
        LayoutError::DuplicateNeighbour(from, to) => format!(
            "the topology links peer {} to {} more than once",
            hex(&from.0),
            hex(&to.0)
        ),
        LayoutError::TopologyRevisionOverflow => {
            "the topology revision is at its maximum".to_owned()
        }
    }
}

#[cfg(test)]
fn link_topology(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
) -> Result<TopologyAnnounce, String> {
    link_topology_outputs(topology, local, target, side, 0, 0)
}

fn link_topology_outputs(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
    from_output: u16,
    to_output: u16,
) -> Result<TopologyAnnounce, String> {
    if local == target {
        return Err("cannot link a node to itself".to_owned());
    }
    let mut graph = Topology::from_announcement(topology.clone()).map_err(invalid_topology)?;
    if !graph.contains(local) {
        return Err(format!(
            "local peer {} is not in the active topology",
            hex(&local.0)
        ));
    }
    if !graph.contains(target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    graph
        .set_edge_outputs(local, local, from_output, side, target, to_output)
        .map_err(|err| layout_error_text(&err))
}

fn unlink_topology(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
) -> Result<TopologyAnnounce, String> {
    if local == target {
        return Err("cannot unlink a node from itself".to_owned());
    }
    let mut graph = Topology::from_announcement(topology.clone()).map_err(invalid_topology)?;
    if !graph.contains(target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    let Some(existing) = graph
        .edges()
        .iter()
        .find(|edge| edge.from == local && edge.side == side && edge.to == target)
        .or_else(|| {
            graph
                .edges()
                .iter()
                .find(|edge| edge.from == local && edge.side == side)
        })
        .copied()
    else {
        return Err(format!(
            "no link configured on the {} side for {}",
            side.as_str(),
            node_label(topology, target)
        ));
    };
    if existing.to != target {
        return Err(format!(
            "the {} side is linked to {}, not {}",
            side.as_str(),
            node_label(topology, existing.to),
            node_label(topology, target)
        ));
    }
    let Some(updated) = graph
        .clear_edge_output(local, local, existing.from_output, side)
        .map_err(|err| layout_error_text(&err))?
    else {
        return Err(format!(
            "no link configured on the {} side for {}",
            side.as_str(),
            node_label(topology, target)
        ));
    };
    Ok(updated)
}

fn node_label(topology: &TopologyAnnounce, peer: PeerId) -> String {
    topology
        .nodes
        .iter()
        .find(|node| node.peer == peer)
        .map(|node| format!("{} ({})", node.name, hex(&peer.0)))
        .unwrap_or_else(|| hex(&peer.0))
}

fn short_node_label(topology: &TopologyAnnounce, peer: PeerId) -> String {
    match topology.nodes.iter().find(|node| node.peer == peer) {
        Some(node) => format!("{} [{}]", node.name, short_peer(peer)),
        None => short_peer(peer),
    }
}

fn short_peer(peer: PeerId) -> String {
    let mut id = hex(&peer.0);
    id.truncate(8);
    id
}

fn edge_command(socket: &Path, side: SideArg, along: u16) -> ExitCode {
    let mut command = side.wire();
    if let Command::Edge { x, y, .. } = &mut command {
        match side {
            SideArg::Left | SideArg::Right => *y = along.min(1000) as i32,
            SideArg::Top | SideArg::Bottom => *x = along.min(1000) as i32,
        }
    }
    send_and_print(socket, &command)
}

fn fetch_status(socket: &Path) -> Result<Status, String> {
    let reply = send(socket, &Command::Status).map_err(|err| err.to_string())?;
    if !reply.ok {
        return Err(reply.message);
    }
    reply
        .status
        .ok_or_else(|| "daemon returned no status".to_owned())
}

fn layout_command(revision: u64, raw_edges: &[String]) -> Result<Command, String> {
    let mut edges = Vec::with_capacity(raw_edges.len());
    for raw in raw_edges {
        let mut fields = raw.split(':');
        let from = fields
            .next()
            .ok_or("layout edge missing from-output")?
            .parse::<u16>()
            .map_err(|_| "invalid from-output")?;
        let side = match fields.next().ok_or("layout edge missing side")? {
            "left" | "Left" => Side::Left,
            "right" | "Right" => Side::Right,
            "top" | "Top" => Side::Top,
            "bottom" | "Bottom" => Side::Bottom,
            other => return Err(format!("invalid side: {other}")),
        };
        let peer_hex = fields.next().ok_or("layout edge missing peer")?;
        if peer_hex.len() != 32 {
            return Err("peer id must be 32 hex characters".to_owned());
        }
        let peer = parse_peer_id(peer_hex).ok_or("invalid peer id")?;
        let to = fields
            .next()
            .ok_or("layout edge missing to-output")?
            .parse::<u16>()
            .map_err(|_| "invalid to-output")?;
        if fields.next().is_some() {
            return Err("too many layout edge fields".to_owned());
        }
        edges.push(LayoutEdge {
            from_output: from,
            side,
            to_peer: peer,
            to_output: to,
        });
    }
    Ok(Command::Layout {
        announce: LayoutAnnounce {
            revision,
            outputs: vec![OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges,
        },
    })
}

async fn discover_peers(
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
        println!(
            "{}  {}  {}:{}  pair {}:{}",
            hex(&peer.announcement.peer_id.0),
            peer.announcement.name,
            peer.address.ip(),
            peer.announcement.port,
            peer.address.ip(),
            peer.announcement.pair_port
        );
    }
    Ok(())
}

fn parse_peer_id(text: &str) -> Option<PeerId> {
    if !text.is_ascii() || text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn send(socket: &Path, command: &Command) -> Result<Reply, Box<dyn std::error::Error>> {
    let mut client = BlockingControlClient::connect(socket)?;
    let response = client.request(&serde_json::to_string(command)?)?;
    Ok(serde_json::from_str(response.trim())?)
}

fn fail(message: impl std::fmt::Display) -> ExitCode {
    eprintln!("limina: {message}");
    ExitCode::FAILURE
}

fn print_reply(reply: &Reply) {
    println!("{}", reply.message);
    if let Some(status) = &reply.status {
        print_status(status);
    }
}

fn print_status(status: &Status) {
    println!("role:        {}", status.role);
    println!(
        "device:      {}",
        status.local_name.as_deref().unwrap_or("Unnamed device")
    );
    println!("mode:        {}", status.mode);
    println!("presence:    {}", status.presence);
    println!(
        "capture:     {} (effective {})",
        status.capture, status.capture_effective
    );
    println!("session:     {}", status.session);
    println!("lock:        {}", status.lock);
    println!("peer:        {}", status.peer.as_deref().unwrap_or("none"));
    println!("epoch:       {}", status.epoch);
    println!("enabled:     {}", status.enabled);
    println!("connected:   {}", status.connected);
    println!(
        "remote unlock: {} (grant: {})",
        status.remote_unlock, status.remote_lock_allowed
    );
    match status.outbound.as_ref() {
        Some(lease) => println!(
            "outbound:    {} epoch {} ({} ms{})",
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        ),
        None => println!("outbound:    none"),
    }
    match status.inbound.as_ref() {
        Some(lease) => println!(
            "inbound:     {} epoch {} ({} ms{})",
            lease.source,
            lease.epoch,
            lease.remaining_ms,
            lease_state_suffix(lease)
        ),
        None => println!("inbound:     none"),
    }
    if let Some(lease) = status.lease.as_ref() {
        println!(
            "lease:       {} -> {} epoch {} ({} ms, {}{})",
            lease.source,
            lease.target,
            lease.epoch,
            lease.remaining_ms,
            lease.policy,
            lease_state_suffix(lease)
        );
    } else {
        println!("lease:       none");
    }
    if let Some(reject) = status.reject.as_ref() {
        println!(
            "last reject: {} epoch {} ({})",
            reject.peer, reject.epoch, reject.reason
        );
    }
    println!(
        "conflict:    cooldown {} ms, pointer preempts {}",
        status.conflict_cooldown_ms, status.conflict_pointer_preempts
    );
    println!(
        "emergency:   {} (single key {}, hold {} ms, double tap {} ms, inactive allowed {})",
        emergency_shortcut_label(status),
        status.emergency_single_key,
        status.emergency_hold_ms,
        status.emergency_double_tap_ms,
        status.emergency_allow_inactive
    );
    println!(
        "watchdog:    enabled {}, timeout {} ms, threshold {}, last action {:?})",
        status.watchdog_enabled,
        status.watchdog_timeout_ms,
        status.watchdog_threshold,
        status.watchdog_last_action
    );
    if status.arm_required {
        println!("armed:       {}", status.armed);
    }
    print_capabilities();
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::{NetworkView, PairingInfo, PeerView};
    use limina_proto::TopologyEdge;

    fn parse_cli(args: &[&str]) -> CommandLine {
        Cli::try_parse_from(args).expect("cli parses").command
    }

    fn peer(byte: u8) -> PeerId {
        PeerId([byte; 16])
    }

    fn output(id: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn layout_hint_fixture() -> (LayoutAnnounce, Vec<PeerOutputs>) {
        let layout = LayoutAnnounce {
            revision: 4,
            outputs: vec![output(0), output(1)],
            edges: vec![
                LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: peer(2),
                    to_output: 0,
                },
                LayoutEdge {
                    from_output: 1,
                    side: Side::Left,
                    to_peer: peer(0xab),
                    to_output: 0,
                },
            ],
        };
        let peer_outputs = vec![PeerOutputs {
            peer_id: hex(&peer(2).0),
            revision: 3,
            outputs: vec![output(0), output(1)],
        }];
        (layout, peer_outputs)
    }

    fn topology_graph() -> TopologyAnnounce {
        TopologyAnnounce {
            revision: 9,
            author: peer(1),
            nodes: vec![
                TopologyNode {
                    peer: peer(1),
                    name: "local".to_owned(),
                    x: 0,
                    y: 0,

                    presence: Default::default(),
                },
                TopologyNode {
                    peer: peer(2),
                    name: "desk".to_owned(),
                    x: 1920,
                    y: 0,

                    presence: Default::default(),
                },
                TopologyNode {
                    peer: peer(0xab),
                    name: "tablet".to_owned(),
                    x: 0,
                    y: 1080,

                    presence: Default::default(),
                },
                TopologyNode {
                    peer: peer(0xac),
                    name: "watch".to_owned(),
                    x: 0,
                    y: 2160,

                    presence: Default::default(),
                },
            ],
            edges: Vec::new(),
            aligned: true,
        }
    }

    fn topology_edge(
        from: PeerId,
        side: Side,
        to: PeerId,
        from_output: u16,
        to_output: u16,
    ) -> TopologyEdge {
        TopologyEdge {
            from,
            side,
            to,
            from_output,
            to_output,
        }
    }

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
    fn parses_pair_commands() {
        assert!(matches!(
            parse_cli(&["limina", "pair", "start"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    listen: None,
                    wait: false,
                    json: false
                }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "start", "--listen", "127.0.0.1:0"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start {
                    listen: Some(listen),
                    wait: false,
                    json: false
                }),
                ..
            } if listen == "127.0.0.1:0"
        ));
        let CommandLine::Pair {
            action:
                Some(PairCommand::Connect {
                    connect,
                    code,
                    code_stdin,
                    name,
                    json: false,
                }),
            ..
        } = parse_cli(&[
            "limina",
            "pair",
            "connect",
            "--connect",
            "192.0.2.20:7382",
            "--code",
            "12345678",
            "--name",
            "laptop",
        ])
        else {
            panic!("pair connect");
        };
        assert_eq!(connect, "192.0.2.20:7382");
        assert_eq!(code.as_deref(), Some("12345678"));
        assert!(!code_stdin);
        assert_eq!(name.as_deref(), Some("laptop"));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "pair",
                "connect",
                "--connect",
                "192.0.2.20:7382",
                "--code",
                "12345678",
            ]),
            CommandLine::Pair {
                action: Some(PairCommand::Connect { name: None, .. }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "cancel"]),
            CommandLine::Pair {
                action: Some(PairCommand::Cancel { json: false }),
                ..
            }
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
    fn parses_topology_commands_and_sides() {
        assert!(matches!(
            parse_cli(&["limina", "topology", "show"]),
            CommandLine::Topology {
                action: TopologyCommand::Show
            }
        ));
        let CommandLine::Topology {
            action:
                TopologyCommand::Link {
                    name_or_id,
                    side,
                    from_output,
                    to_output,
                },
        } = parse_cli(&[
            "limina",
            "topology",
            "link",
            "desk",
            "--side",
            "right",
            "--from-output",
            "0",
            "--to-output",
            "1",
        ])
        else {
            panic!("topology link");
        };
        assert_eq!(name_or_id, "desk");
        assert_eq!(side, SideArg::Right);
        assert_eq!(from_output, Some(0));
        assert_eq!(to_output, Some(1));
        assert!(matches!(
            parse_cli(&["limina", "topology", "link", "desk", "--side", "left"]),
            CommandLine::Topology {
                action: TopologyCommand::Link {
                    from_output: None,
                    to_output: None,
                    ..
                }
            }
        ));
        let CommandLine::Topology {
            action: TopologyCommand::Unlink { name_or_id, side },
        } = parse_cli(&["limina", "topology", "unlink", "desk", "--side", "bottom"])
        else {
            panic!("topology unlink");
        };
        assert_eq!(name_or_id, "desk");
        assert_eq!(side, SideArg::Bottom);
        for (text, expected) in [
            ("left", SideArg::Left),
            ("right", SideArg::Right),
            ("top", SideArg::Top),
            ("bottom", SideArg::Bottom),
        ] {
            let command = parse_cli(&["limina", "topology", "link", "desk", "--side", text]);
            let CommandLine::Topology {
                action: TopologyCommand::Link { side, .. },
            } = command
            else {
                panic!("topology link side");
            };
            assert_eq!(side, expected);
        }
    }

    #[test]
    fn layout_hint_defaults_missing_outputs_to_zero() {
        assert_eq!(layout_hint(None, None), None);
        assert_eq!(
            layout_hint(Some(2), None),
            Some(LayoutHint {
                from_output: 2,
                to_output: 0,
            })
        );
        assert_eq!(
            layout_hint(None, Some(3)),
            Some(LayoutHint {
                from_output: 0,
                to_output: 3,
            })
        );
        assert_eq!(
            layout_hint(Some(2), Some(3)),
            Some(LayoutHint {
                from_output: 2,
                to_output: 3,
            })
        );
    }

    #[test]
    fn hinted_layout_replaces_the_local_edge_and_preserves_the_rest() {
        let (layout, peer_outputs) = layout_hint_fixture();
        let updated = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 1,
            },
        )
        .expect("hinted layout");
        assert_eq!(updated.revision, layout.revision);
        assert_eq!(updated.outputs, layout.outputs);
        assert_eq!(
            updated.edges,
            vec![
                LayoutEdge {
                    from_output: 1,
                    side: Side::Left,
                    to_peer: peer(0xab),
                    to_output: 0,
                },
                LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: peer(2),
                    to_output: 1,
                },
            ]
        );
    }

    #[test]
    fn hinted_layout_validates_local_and_remote_outputs() {
        let (layout, peer_outputs) = layout_hint_fixture();
        let err = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 9,
                to_output: 0,
            },
        )
        .expect_err("missing local output");
        assert!(err.contains("local output 9"));
        assert!(err.contains("0, 1"));

        let err = hinted_layout(
            &layout,
            &[],
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 0,
            },
        )
        .expect_err("missing peer geometry");
        assert!(err.contains("no output geometry"));
        assert!(err.contains(&hex(&peer(2).0)));

        let err = hinted_layout(
            &layout,
            &peer_outputs,
            peer(2),
            Side::Right,
            LayoutHint {
                from_output: 0,
                to_output: 9,
            },
        )
        .expect_err("missing remote output");
        assert!(err.contains("has no output 9"));
        assert!(err.contains("0, 1"));
    }

    #[test]
    fn unknown_output_hints_are_rejected_before_topology_edits() {
        let (layout, peer_outputs) = layout_hint_fixture();
        // A half-edge would fail canonical topology validation, so an
        // "invalid topology" error would prove the edit was attempted before
        // the output hint gate.
        let mut malformed = topology_graph();
        malformed.edges = vec![topology_edge(peer(1), Side::Right, peer(2), 0, 0)];
        let status = Status {
            topology: Some(malformed),
            layout: Some(layout),
            peer_outputs,
            ..Status::default()
        };
        let err = plan_topology_edit(
            &status,
            peer(1),
            peer(2),
            Side::Right,
            TopologyEdit::Link,
            Some(LayoutHint {
                from_output: 9,
                to_output: 0,
            }),
        )
        .expect_err("unknown local output");
        assert!(err.contains("local output 9"));
        assert!(!err.contains("invalid topology"));

        let err = plan_topology_edit(
            &status,
            peer(1),
            peer(2),
            Side::Right,
            TopologyEdit::Link,
            Some(LayoutHint {
                from_output: 0,
                to_output: 9,
            }),
        )
        .expect_err("unknown remote output");
        assert!(err.contains("has no output 9"));
        assert!(!err.contains("invalid topology"));
    }

    #[test]
    fn parses_legacy_pair_flags() {
        let command = parse_cli(&[
            "limina",
            "pair",
            "--connect",
            "192.0.2.20:7382",
            "--code",
            "12345678",
        ]);
        let CommandLine::Pair {
            action,
            connect,
            code,
            name,
        } = command
        else {
            panic!("legacy pair");
        };
        assert!(action.is_none());
        assert_eq!(connect, "192.0.2.20:7382");
        assert_eq!(code.as_deref(), Some("12345678"));
        assert_eq!(name, None);
        let request = legacy_pair_command(connect, code, name).expect("pair request");
        assert_eq!(
            request,
            Command::PairConnect {
                connect: "192.0.2.20:7382".to_owned(),
                code: "12345678".to_owned(),
                name: None,
            }
        );

        let command = parse_cli(&["limina", "pair", "--code", "87654321", "--name", "desk"]);
        let CommandLine::Pair {
            action: _,
            connect,
            code,
            name,
        } = command
        else {
            panic!("legacy pair defaults");
        };
        let request = legacy_pair_command(connect, code, name).expect("pair request");
        assert_eq!(
            request,
            Command::PairConnect {
                connect: "127.0.0.1:7382".to_owned(),
                code: "87654321".to_owned(),
                name: Some("desk".to_owned()),
            }
        );
    }

    #[test]
    fn legacy_pair_requires_a_code() {
        let request = legacy_pair_command("127.0.0.1:7382".to_owned(), None, None);
        assert!(request.is_err());
    }

    #[test]
    fn parses_legacy_layout_command() {
        let peer_hex = hex(&peer(2).0);
        let edge = format!("0:right:{peer_hex}:1");
        let command = parse_cli(&["limina", "layout", "--revision", "4", "--edge", &edge]);
        let CommandLine::Layout {
            revision,
            edge: edges,
        } = command
        else {
            panic!("legacy layout");
        };
        assert_eq!(revision, 4);
        let command = layout_command(revision, &edges).expect("layout command");
        let Command::Layout { announce } = command else {
            panic!("layout command variant");
        };
        assert_eq!(announce.revision, 4);
        assert_eq!(
            announce.edges,
            vec![LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: peer(2),
                to_output: 1,
            }]
        );
    }

    #[test]
    fn resolves_exact_names_full_ids_and_short_prefixes() {
        let graph = topology_graph();
        assert_eq!(resolve_node(&graph, "desk").expect("name").peer, peer(2));
        assert_eq!(
            resolve_node(&graph, &hex(&peer(0xab).0))
                .expect("full id")
                .peer,
            peer(0xab)
        );
        assert_eq!(
            resolve_node(&graph, "ab").expect("short prefix").peer,
            peer(0xab)
        );
        let upper = hex(&peer(0xab).0)[..4].to_ascii_uppercase();
        assert_eq!(
            resolve_node(&graph, &upper).expect("uppercase prefix").peer,
            peer(0xab)
        );
    }

    #[test]
    fn rejects_ambiguous_names_with_candidates() {
        let mut graph = topology_graph();
        graph.nodes[3].name = "desk".to_owned();
        let err = resolve_node(&graph, "desk").expect_err("ambiguous name");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(&hex(&peer(2).0)));
        assert!(err.contains(&hex(&peer(0xac).0)));
    }

    #[test]
    fn rejects_ambiguous_short_ids_with_candidates() {
        let graph = topology_graph();
        let err = resolve_node(&graph, "a").expect_err("ambiguous prefix");
        assert!(err.contains("ambiguous"));
        assert!(err.contains(&hex(&peer(0xab).0)));
        assert!(err.contains(&hex(&peer(0xac).0)));
    }

    #[test]
    fn rejects_unknown_peers_and_lists_candidates() {
        let graph = topology_graph();
        let err = resolve_node(&graph, "phone").expect_err("unknown name");
        assert!(err.contains("unknown"));
        assert!(err.contains("desk"));
        assert!(err.contains(&hex(&peer(2).0)));
        let err = resolve_node(&graph, "ffff").expect_err("unknown prefix");
        assert!(err.contains("unknown"));
        assert!(err.contains("tablet"));
    }

    #[test]
    fn link_replaces_conflicting_and_duplicate_edges() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let other2 = peer(0xac);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Left,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Right,
                to: other2,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other2,
                side: Side::Left,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Bottom,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Top,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = link_topology(&graph, local, target, Side::Left).expect("link");
        assert_eq!(
            updated.edges,
            vec![
                TopologyEdge {
                    from: local,
                    side: Side::Left,
                    to: target,

                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: target,
                    side: Side::Right,
                    to: local,

                    from_output: 0,
                    to_output: 0,
                },
            ]
        );
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
        assert_eq!(updated.nodes, graph.nodes);
        assert!(updated.aligned);
    }

    #[test]
    fn link_preserves_unrelated_edges() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = link_topology(&graph, local, target, Side::Right).expect("link");
        assert_eq!(updated.edges.len(), 4);
        for edge in [
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ] {
            assert!(updated.edges.contains(&edge));
        }
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn link_rejects_self_edges_and_unknown_nodes() {
        let graph = topology_graph();
        assert!(link_topology(&graph, peer(1), peer(1), Side::Left).is_err());
        assert!(link_topology(&graph, peer(1), peer(3), Side::Left).is_err());
        assert!(link_topology(&graph, peer(3), peer(1), Side::Left).is_err());
    }

    #[test]
    fn link_and_unlink_reject_malformed_topologies() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let base = topology_graph();

        let mut half_edge = base.clone();
        half_edge.edges = vec![topology_edge(local, Side::Right, target, 0, 0)];
        let err = link_topology_outputs(&half_edge, local, target, Side::Left, 0, 0)
            .expect_err("half-edge");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("reciprocal"));
        assert!(unlink_topology(&half_edge, local, target, Side::Left).is_err());

        let mut duplicate_side = base.clone();
        duplicate_side.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
            topology_edge(local, Side::Right, other, 0, 0),
            topology_edge(other, Side::Left, local, 0, 0),
        ];
        let err = link_topology_outputs(&duplicate_side, local, target, Side::Left, 0, 0)
            .expect_err("duplicate side");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than one link"));
        assert!(err.contains("right"));

        let mut self_edge = base.clone();
        self_edge.edges = vec![topology_edge(local, Side::Right, local, 0, 0)];
        let err = link_topology_outputs(&self_edge, local, target, Side::Left, 0, 0)
            .expect_err("self edge");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("to itself"));

        let mut duplicate_neighbour = base.clone();
        duplicate_neighbour.edges = vec![
            topology_edge(local, Side::Right, target, 0, 0),
            topology_edge(target, Side::Left, local, 0, 0),
            topology_edge(local, Side::Top, target, 0, 0),
            topology_edge(target, Side::Bottom, local, 0, 0),
        ];
        let err = link_topology_outputs(&duplicate_neighbour, local, target, Side::Left, 0, 0)
            .expect_err("duplicate neighbour");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than once"));
        assert!(err.contains(&hex(&local.0)));
        assert!(err.contains(&hex(&target.0)));

        let mut duplicate_output_side = base.clone();
        duplicate_output_side.edges = vec![
            topology_edge(local, Side::Right, target, 2, 7),
            topology_edge(target, Side::Left, local, 7, 2),
            topology_edge(local, Side::Right, other, 2, 0),
            topology_edge(other, Side::Left, local, 0, 2),
        ];
        let err = link_topology_outputs(&duplicate_output_side, local, target, Side::Left, 0, 0)
            .expect_err("duplicate side at output 2");
        assert!(err.contains("invalid topology"));
        assert!(err.contains("more than one link"));
        assert!(err.contains("right"));
    }

    #[test]
    fn unlink_removes_only_the_reciprocal_pair() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: target,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let updated = unlink_topology(&graph, local, target, Side::Right).expect("unlink");
        assert_eq!(
            updated.edges,
            vec![
                TopologyEdge {
                    from: local,
                    side: Side::Top,
                    to: other,

                    from_output: 0,
                    to_output: 0,
                },
                TopologyEdge {
                    from: other,
                    side: Side::Bottom,
                    to: local,

                    from_output: 0,
                    to_output: 0,
                },
            ]
        );
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn unlink_rejects_missing_or_mismatched_links() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let graph = topology_graph();
        let err = unlink_topology(&graph, local, target, Side::Left).expect_err("missing link");
        assert!(err.contains("no link"));
        assert!(err.contains("desk"));
        let mut graph = topology_graph();
        graph.edges = vec![
            TopologyEdge {
                from: local,
                side: Side::Left,
                to: other,

                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,

                from_output: 0,
                to_output: 0,
            },
        ];
        let err = unlink_topology(&graph, local, target, Side::Left).expect_err("other link");
        assert!(err.contains("linked to"));
        assert!(err.contains("tablet"));
        assert!(err.contains("desk"));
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
                "--allow-inactive"
            ]),
            CommandLine::Emergency {
                action: EmergencyCommand::Set {
                    shortcut: Some(shortcut),
                    hold_ms: Some(900),
                    double_tap_ms: Some(300),
                    allow_inactive: Some(true),
                    ..
                }
            } if shortcut == "Ctrl+Alt+Shift+F12"
        ));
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
        assert!(resolve_pair_code(None, false).is_err());
        assert!(resolve_pair_code(Some("12345678".to_owned()), true).is_err());
        assert_eq!(
            resolve_pair_code(Some("12345678".to_owned()), false).expect("code"),
            "12345678"
        );
    }

    #[test]
    fn status_json_is_the_status_object() {
        let local_id = hex(&peer(1).0);
        let status = Status {
            role: "node".to_owned(),
            local_peer_id: local_id.clone(),
            mode: "Focus: self".to_owned(),
            ..Status::default()
        };
        let text = status_json(&status).expect("status json");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json value");
        assert_eq!(
            value.get("role").and_then(|value| value.as_str()),
            Some("node")
        );
        assert_eq!(
            value.get("local_peer_id").and_then(|value| value.as_str()),
            Some(local_id.as_str())
        );
        assert!(value.get("ok").is_none());
        assert!(value.get("message").is_none());
        assert!(value.get("status").is_none());
        for field in [
            "presence",
            "capture",
            "capture_effective",
            "session",
            "lease",
            "outbound",
            "inbound",
            "reject",
            "remote_lock_allowed",
            "lock_grant",
            "unlock_grace",
            "unlock_grace_expires_in_ms",
            "conflict_cooldown_ms",
            "conflict_pointer_preempts",
            "emergency_shortcut",
            "emergency_single_key",
            "emergency_hold_ms",
            "emergency_double_tap_ms",
            "emergency_allow_inactive",
            "watchdog_enabled",
            "watchdog_last_action",
            "watchdog_timeout_ms",
            "watchdog_threshold",
            "local_name",
        ] {
            assert!(value.get(field).is_some(), "missing {field}");
        }
        let decoded: Status = serde_json::from_value(value).expect("status decode");
        assert_eq!(decoded, status);
    }

    #[test]
    fn peer_lines_include_local_and_remote_details() {
        let local_id = hex(&peer(1).0);
        let remote_id = hex(&peer(2).0);
        let status = Status {
            local_peer_id: local_id.clone(),
            peers: vec![PeerView {
                peer_id: remote_id.clone(),
                name: "desk".to_owned(),
                address: Some("192.0.2.20:7381".to_owned()),
                connected: true,
            }],
            ..Status::default()
        };
        let lines = peer_lines(&status);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("local"));
        assert!(lines[1].contains(&local_id));
        assert!(lines[2].contains("desk"));
        assert!(lines[2].contains(&remote_id));
        assert!(lines[2].contains("192.0.2.20:7381"));
        assert!(lines[2].contains("yes"));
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

    #[test]
    fn pair_start_lines_include_code_and_address() {
        let reply = Reply::ok(
            "pairing code 12345678",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "127.0.0.1:7382".to_owned(),
                    network_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
                    network_name: Some("home".to_owned()),
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let lines = pair_start_lines(&reply).expect("pairing lines");
        assert!(lines.iter().any(|line| line.contains("12345678")));
        assert!(lines.iter().any(|line| line.contains("127.0.0.1:7382")));
        assert!(lines.iter().any(|line| line.contains("home")));
        assert!(lines.iter().any(|line| line.contains("single use")));
        let reply = Reply::ok("pairing", Some(Status::default()));
        assert!(pair_start_lines(&reply).is_err());

        let wildcard = Reply::ok(
            "pairing",
            Some(Status {
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "0.0.0.0:7382".to_owned(),
                    network_id: None,
                    network_name: Some("New network".to_owned()),
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                ..Status::default()
            }),
        );
        let lines = pair_start_lines(&wildcard).expect("wildcard lines");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("enter this host's address"))
        );
        assert!(!lines.iter().any(|line| line.contains("0.0.0.0")));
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

    #[test]
    fn setup_command_selection_depends_on_euid() {
        let (program, args) = setup_argv(0);
        assert_eq!(program, SETUP_SCRIPT);
        assert!(args.is_empty());
        let (program, args) = setup_argv(1000);
        assert_eq!(program, "sudo");
        assert_eq!(args, &[SETUP_SCRIPT]);
    }

    #[test]
    fn effective_uid_is_read_from_proc_status() {
        let sample = "Name:\tlimina\nUid:\t1000\t1001\t1001\t1001\n";
        assert_eq!(effective_uid_from_proc_status(sample), Some(1001));
        assert_eq!(effective_uid_from_proc_status("Uid:\n"), None);
        assert_eq!(effective_uid_from_proc_status("Name: limina\n"), None);
    }

    #[test]
    fn diagnostics_omit_sensitive_identifiers_and_addresses() {
        let mut status = Status {
            role: "node".to_owned(),
            mode: "Focus: 01234567".to_owned(),
            pairing_active: true,
            pairing: Some(limina_ipc::PairingInfo {
                code: "12345678".to_owned(),
                address: "192.0.2.44:7382".to_owned(),
                network_id: Some("secret-network".to_owned()),
                network_name: Some("Home".to_owned()),
                expires_at_unix_ms: None,
                source: None,
                single_use: true,
            }),
            peers: vec![limina_ipc::PeerView {
                peer_id: "0123456789abcdef0123456789abcdef".to_owned(),
                name: "secret-laptop".to_owned(),
                address: Some("198.51.100.7:7381".to_owned()),
                connected: true,
            }],
            ..Status::default()
        };
        status.topology = Some(limina_proto::TopologyAnnounce {
            revision: 1,
            author: limina_proto::PeerId([1; 16]),
            nodes: vec![limina_proto::TopologyNode {
                peer: limina_proto::PeerId([1; 16]),
                name: "secret-laptop".to_owned(),
                x: 0,
                y: 0,

                presence: Default::default(),
            }],
            edges: Vec::new(),
            aligned: false,
        });
        let report = diag_report(
            "GNOME",
            "wayland",
            "gnome",
            Some(&status),
            "active",
            "active",
            "active",
        );
        let text = serde_json::to_string(&report).expect("diag json");
        assert!(!text.contains("192.0.2.44"));
        assert!(!text.contains("198.51.100.7"));
        assert!(!text.contains("12345678"));
        assert!(!text.contains("secret-laptop"));
        assert!(!text.contains("0123456789abcdef"));
        assert!(!text.contains("01234567"));
        assert!(text.contains("redaction"));
    }

    #[test]
    fn bridge_backend_labels_cover_desktop_families() {
        assert_eq!(bridge_backend_label("KDE", "wayland"), "kwin");
        assert_eq!(bridge_backend_label("ubuntu:GNOME", "wayland"), "gnome");
        assert_eq!(bridge_backend_label("Hyprland", "wayland"), "layer-shell");
        assert_eq!(bridge_backend_label("GNOME", "x11"), "x11");
        assert_eq!(bridge_backend_label("MATE", "wayland"), "none");
    }
    #[test]
    fn link_uses_requested_outputs_on_both_reciprocal_edges() {
        let graph = topology_graph();
        let local = peer(1);
        let target = peer(2);
        let updated =
            link_topology_outputs(&graph, local, target, Side::Right, 3, 7).expect("link");
        let forward = updated
            .edges
            .iter()
            .find(|edge| edge.from == local && edge.to == target)
            .expect("forward");
        assert_eq!(forward.from_output, 3);
        assert_eq!(forward.to_output, 7);
        let back = updated
            .edges
            .iter()
            .find(|edge| edge.from == target && edge.to == local)
            .expect("back");
        assert_eq!(back.from_output, 7);
        assert_eq!(back.to_output, 3);
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision + 1);
    }

    #[test]
    fn link_and_unlink_preserve_non_primary_output_slots() {
        let local = peer(1);
        let target = peer(2);
        let other = peer(0xab);
        let mut graph = topology_graph();
        graph.edges = vec![
            topology_edge(local, Side::Top, other, 5, 9),
            topology_edge(other, Side::Bottom, local, 9, 5),
        ];
        let linked = link_topology_outputs(&graph, local, target, Side::Right, 3, 7).expect("link");
        let forward = linked
            .edges
            .iter()
            .find(|edge| edge.from == local && edge.to == target)
            .expect("forward");
        assert_eq!(forward.from_output, 3);
        assert_eq!(forward.to_output, 7);
        let back = linked
            .edges
            .iter()
            .find(|edge| edge.from == target && edge.to == local)
            .expect("back");
        assert_eq!(back.from_output, 7);
        assert_eq!(back.to_output, 3);
        assert!(
            linked
                .edges
                .contains(&topology_edge(local, Side::Top, other, 5, 9))
        );
        assert!(
            linked
                .edges
                .contains(&topology_edge(other, Side::Bottom, local, 9, 5))
        );

        let unlinked = unlink_topology(&linked, local, target, Side::Right).expect("unlink");
        assert_eq!(
            unlinked.edges,
            vec![
                topology_edge(local, Side::Top, other, 5, 9),
                topology_edge(other, Side::Bottom, local, 9, 5),
            ]
        );
        assert_eq!(unlinked.author, local);
        assert_eq!(unlinked.revision, linked.revision + 1);
    }
}
