use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode, Stdio};

use clap::{Parser, Subcommand, ValueEnum};
use limina_ipc::{Command, PeerOutputs, Reply, SettingsPatch, Status};
use limina_proto::{
    LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyEdge,
    TopologyNode,
};

const SETUP_SCRIPT: &str = "/usr/bin/limina-setup";
const DIRECT_ARGV: &[&str] = &[];
const SUDO_ARGV: &[&str] = &[SETUP_SCRIPT];

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
struct Cli {
    /// Daemon control socket. Defaults to /run/limina/control.sock, then $XDG_RUNTIME_DIR/limina/control.sock.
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
    /// Claim focus on this node and broadcast the new generation.
    Focus,
    /// Drop all mesh sessions and let the reconnect loop dial again.
    Reconnect,
    /// Turn local capture and forwarding on or off.
    Capture {
        #[arg(value_enum)]
        action: ToggleAction,
    },
    /// Deprecated alias for `capture off`.
    #[command(hide = true)]
    Suspend,
    /// Deprecated alias for `capture on`.
    #[command(hide = true)]
    Resume,
    /// Temporarily leave the active network without dropping membership.
    Away,
    /// Return from Away to the active network.
    ResumeNetwork,
    /// Allow the current focus owner to inject input while this machine is locked.
    RemoteUnlock {
        #[arg(value_enum)]
        action: ToggleAction,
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
}

#[derive(Debug, Subcommand)]
enum PairCommand {
    /// Generate a one-time code and wait for one controller.
    Start {
        /// Pairing listener address. Defaults to the daemon's configured listener.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Connect to a peer's pairing listener.
    Connect {
        /// Pairing address (loopback or LAN).
        #[arg(long)]
        connect: String,
        /// The 8-digit code shown by the other node.
        #[arg(long)]
        code: String,
        /// Name to store for this peer.
        #[arg(long)]
        name: Option<String>,
    },
    /// Cancel a pending pairing listener.
    Cancel,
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
        CommandLine::Focus => send_and_print(&socket, &Command::TakeFocus),
        CommandLine::Reconnect => send_and_print(&socket, &Command::Reconnect),
        CommandLine::Capture { action } => send_and_print(
            &socket,
            &Command::Capture {
                enabled: matches!(action, ToggleAction::On),
            },
        ),
        CommandLine::Suspend => {
            eprintln!("warning: `suspend` is deprecated; use `capture off`");
            send_and_print(&socket, &Command::Capture { enabled: false })
        }
        CommandLine::Resume => {
            eprintln!("warning: `resume` is deprecated; use `capture on`");
            send_and_print(&socket, &Command::Capture { enabled: true })
        }
        CommandLine::Away => send_and_print(&socket, &Command::Away),
        CommandLine::ResumeNetwork => send_and_print(&socket, &Command::ResumeNetwork),
        CommandLine::RemoteUnlock { action } => {
            update_remote_unlock(&socket, matches!(action, ToggleAction::On))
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

fn update_remote_unlock(socket: &Path, enabled: bool) -> ExitCode {
    send_and_print(
        socket,
        &Command::UpdateSettings {
            patch: SettingsPatch {
                remote_unlock: Some(enabled),
                ..SettingsPatch::default()
            },
        },
    )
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
    serde_json::to_string_pretty(status)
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
            network.members.len()
        ));
    }
    lines
}

fn pair_command(
    socket: &Path,
    action: Option<PairCommand>,
    connect: String,
    code: Option<String>,
    name: Option<String>,
) -> ExitCode {
    let command = match pair_request(action, connect, code, name) {
        Ok(command) => command,
        Err(err) => return fail(err),
    };
    if matches!(command, Command::PairStart { .. }) {
        send_pair_start(socket, &command)
    } else {
        send_and_print(socket, &command)
    }
}

fn pair_request(
    action: Option<PairCommand>,
    connect: String,
    code: Option<String>,
    name: Option<String>,
) -> Result<Command, String> {
    match action {
        Some(PairCommand::Start { listen }) => Ok(Command::PairStart { listen }),
        Some(PairCommand::Connect {
            connect,
            code,
            name,
        }) => Ok(Command::PairConnect {
            connect,
            code,
            name,
        }),
        Some(PairCommand::Cancel) => Ok(Command::PairCancel),
        None => {
            let code = code.ok_or_else(|| {
                "pair requires --code (or use `limina pair start|connect|cancel`)".to_owned()
            })?;
            Ok(Command::PairConnect {
                connect,
                code,
                name,
            })
        }
    }
}

fn send_pair_start(socket: &Path, command: &Command) -> ExitCode {
    match send(socket, command) {
        Ok(reply) if reply.ok => match pair_start_lines(&reply) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        },
        Ok(reply) => {
            print_reply(&reply);
            ExitCode::FAILURE
        }
        Err(err) => fail(err),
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
    let hinted = match hint {
        Some(hint) => {
            let Some(layout) = status.layout.as_ref() else {
                return fail("output hints require a local layout, but the daemon reported none");
            };
            match hinted_layout(layout, &status.peer_outputs, target, side, hint) {
                Ok(layout) => Some(layout),
                Err(err) => return fail(err),
            }
        }
        None => None,
    };
    let updated = match edit {
        TopologyEdit::Link => link_topology(topology, local, target, side),
        TopologyEdit::Unlink => unlink_topology(topology, local, target, side),
    };
    let topology = match updated {
        Ok(topology) => topology,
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

fn link_topology(
    topology: &TopologyAnnounce,
    local: PeerId,
    target: PeerId,
    side: Side,
) -> Result<TopologyAnnounce, String> {
    if local == target {
        return Err("cannot link a node to itself".to_owned());
    }
    if !topology.nodes.iter().any(|node| node.peer == local) {
        return Err(format!(
            "local peer {} is not in the active topology",
            hex(&local.0)
        ));
    }
    if !topology.nodes.iter().any(|node| node.peer == target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    let mut edges = topology.edges.clone();
    remove_edge_slot(&mut edges, local, side);
    remove_edge_slot(&mut edges, target, side.opposite());
    edges.retain(|edge| {
        !((edge.from == local && edge.to == target) || (edge.from == target && edge.to == local))
    });
    edges.push(TopologyEdge {
        from: local,
        side,
        to: target,
    });
    edges.push(TopologyEdge {
        from: target,
        side: side.opposite(),
        to: local,
    });
    edges.sort_by_key(|edge| (edge.from.0, edge.side as u8));
    let mut updated = topology.clone();
    updated.edges = edges;
    updated.author = local;
    Ok(updated)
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
    if !topology.nodes.iter().any(|node| node.peer == target) {
        return Err(format!(
            "peer {} is not in the active topology",
            hex(&target.0)
        ));
    }
    let Some(existing) = topology
        .edges
        .iter()
        .find(|edge| edge.from == local && edge.side == side)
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
    let mut edges = topology.edges.clone();
    remove_edge_slot(&mut edges, local, side);
    remove_edge_slot(&mut edges, target, side.opposite());
    edges.retain(|edge| {
        !((edge.from == local && edge.to == target) || (edge.from == target && edge.to == local))
    });
    edges.sort_by_key(|edge| (edge.from.0, edge.side as u8));
    let mut updated = topology.clone();
    updated.edges = edges;
    updated.author = local;
    Ok(updated)
}

fn remove_edge_slot(edges: &mut Vec<TopologyEdge>, from: PeerId, side: Side) {
    let Some(index) = edges
        .iter()
        .position(|edge| edge.from == from && edge.side == side)
    else {
        return;
    };
    let removed = edges.remove(index);
    edges.retain(|candidate| {
        !(candidate.from == removed.to && candidate.side == side.opposite() && candidate.to == from)
    });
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
            "{}  {:?}  {}  {}:{}  pair {}:{}",
            hex(&peer.announcement.peer_id.0),
            peer.announcement.role,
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
    let mut stream = UnixStream::connect(socket)?;
    let mut payload = serde_json::to_vec(command)?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err("daemon closed the control socket".into());
    }
    Ok(serde_json::from_str(line.trim())?)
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
    println!("role:      {}", status.role);
    println!("mode:      {}", status.mode);
    println!("lock:      {}", status.lock);
    println!("peer:      {}", status.peer.as_deref().unwrap_or("none"));
    println!("epoch:     {}", status.epoch);
    println!("enabled:   {}", status.enabled);
    println!("connected: {}", status.connected);
    if status.arm_required {
        println!("armed:     {}", status.armed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::{NetworkView, PairingInfo, PeerView};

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
                },
                TopologyNode {
                    peer: peer(2),
                    name: "desk".to_owned(),
                    x: 1920,
                    y: 0,
                },
                TopologyNode {
                    peer: peer(0xab),
                    name: "tablet".to_owned(),
                    x: 0,
                    y: 1080,
                },
                TopologyNode {
                    peer: peer(0xac),
                    name: "watch".to_owned(),
                    x: 0,
                    y: 2160,
                },
            ],
            edges: Vec::new(),
            aligned: true,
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
    }

    #[test]
    fn parses_pair_commands() {
        assert!(matches!(
            parse_cli(&["limina", "pair", "start"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start { listen: None }),
                ..
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "pair", "start", "--listen", "127.0.0.1:0"]),
            CommandLine::Pair {
                action: Some(PairCommand::Start { listen: Some(listen) }),
                ..
            } if listen == "127.0.0.1:0"
        ));
        let CommandLine::Pair {
            action:
                Some(PairCommand::Connect {
                    connect,
                    code,
                    name,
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
        assert_eq!(code, "12345678");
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
                action: Some(PairCommand::Cancel),
                ..
            }
        ));
    }

    #[test]
    fn parses_simple_control_commands() {
        assert!(matches!(
            parse_cli(&["limina", "focus"]),
            CommandLine::Focus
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
                action: ToggleAction::On
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "remote-unlock", "off"]),
            CommandLine::RemoteUnlock {
                action: ToggleAction::Off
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
        let request = pair_request(action, connect, code, name).expect("pair request");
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
            action,
            connect,
            code,
            name,
        } = command
        else {
            panic!("legacy pair defaults");
        };
        let request = pair_request(action, connect, code, name).expect("pair request");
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
        let request = pair_request(None, "127.0.0.1:7382".to_owned(), None, None);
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
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,
            },
            TopologyEdge {
                from: target,
                side: Side::Right,
                to: other2,
            },
            TopologyEdge {
                from: other2,
                side: Side::Left,
                to: target,
            },
            TopologyEdge {
                from: local,
                side: Side::Bottom,
                to: target,
            },
            TopologyEdge {
                from: target,
                side: Side::Top,
                to: local,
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
                },
                TopologyEdge {
                    from: target,
                    side: Side::Right,
                    to: local,
                },
            ]
        );
        assert_eq!(updated.author, local);
        assert_eq!(updated.revision, graph.revision);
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
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,
            },
        ];
        let updated = link_topology(&graph, local, target, Side::Right).expect("link");
        assert_eq!(updated.edges.len(), 4);
        for edge in [
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,
            },
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: target,
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,
            },
        ] {
            assert!(updated.edges.contains(&edge));
        }
    }

    #[test]
    fn link_rejects_self_edges_and_unknown_nodes() {
        let graph = topology_graph();
        assert!(link_topology(&graph, peer(1), peer(1), Side::Left).is_err());
        assert!(link_topology(&graph, peer(1), peer(3), Side::Left).is_err());
        assert!(link_topology(&graph, peer(3), peer(1), Side::Left).is_err());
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
            },
            TopologyEdge {
                from: target,
                side: Side::Left,
                to: local,
            },
            TopologyEdge {
                from: local,
                side: Side::Top,
                to: other,
            },
            TopologyEdge {
                from: other,
                side: Side::Bottom,
                to: local,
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
                },
                TopologyEdge {
                    from: other,
                    side: Side::Bottom,
                    to: local,
                },
            ]
        );
        assert_eq!(updated.author, local);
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
            },
            TopologyEdge {
                from: other,
                side: Side::Right,
                to: local,
            },
        ];
        let err = unlink_topology(&graph, local, target, Side::Left).expect_err("other link");
        assert!(err.contains("linked to"));
        assert!(err.contains("tablet"));
        assert!(err.contains("desk"));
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
        assert!(matches!(away.command, CommandLine::Away));
        let resume = Cli::try_parse_from(["limina", "resume-network"]).expect("resume-network");
        assert!(matches!(resume.command, CommandLine::ResumeNetwork));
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
                action: ToggleAction::On
            }
        ));
        let off = Cli::try_parse_from(["limina", "capture", "off"]).expect("capture off");
        assert!(matches!(
            off.command,
            CommandLine::Capture {
                action: ToggleAction::Off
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
}
