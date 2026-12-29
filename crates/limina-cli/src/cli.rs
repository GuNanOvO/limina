use std::net::SocketAddr;
use std::path::PathBuf;

use std::sync::LazyLock;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use limina_proto::{ClipboardMode, PeerId, Side};

const HELP_GROUP_ORDER: [&str; 4] = [
    "STATUS & DIAGNOSTICS",
    "PAIRING & NETWORKS",
    "TOPOLOGY & SWITCHING",
    "SETTINGS",
];

const HELP_EXAMPLES: &str = "EXAMPLES
  limina status
  limina watch --json
  limina pair start --wait
  limina pair join 12345678
  limina topology move desk --x 1920 --y 0
  limina remote-unlock on
  limina remote-sas on
  limina visual-cues on
  limina capture off
  limina game-mode on
  limina peer pin desk 203.0.113.10:29381
  limina peer unpin desk
  limina send desk ./report.pdf";

const HELP_TEMPLATE: &str = "{about-with-newline}\n{usage-heading} {usage}\n\n{before-help}Options:\n{options}{after-help}\n";

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(
    name = "limina",
    version = env!("LIMINA_VERSION_DISPLAY"),
    about = "The threshold between machines",
    help_template = HELP_TEMPLATE,
    before_help = grouped_command_help(),
    after_help = HELP_EXAMPLES,
    mut_subcommands = clear_inherited_help_headings
)]
pub(crate) struct Cli {
    /// Path to the local control socket (overrides the default).
    #[arg(long, global = true)]
    pub(crate) control_socket: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: CommandLine,
}

thread_local! {
    static BUILDING_GROUPED_HELP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static GROUPED_HELP: LazyLock<String> = LazyLock::new(|| {
    BUILDING_GROUPED_HELP.with(|building| building.set(true));
    let mut command = Cli::command();
    BUILDING_GROUPED_HELP.with(|building| building.set(false));
    command.build();
    render_grouped_help(&command)
});

fn grouped_command_help() -> &'static str {
    if BUILDING_GROUPED_HELP.with(std::cell::Cell::get) {
        return "";
    }
    GROUPED_HELP.as_str()
}

fn clear_inherited_help_headings(subcommand: clap::Command) -> clap::Command {
    let Some(heading) = subcommand.get_next_help_heading().map(str::to_owned) else {
        return subcommand;
    };
    subcommand.mut_args(|arg| {
        if arg.get_help_heading() == Some(heading.as_str()) {
            arg.help_heading(None::<&'static str>)
        } else {
            arg
        }
    })
}

fn render_grouped_help(command: &clap::Command) -> String {
    let subcommands: Vec<&clap::Command> = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
        .collect();
    let name_width = subcommands
        .iter()
        .map(|subcommand| subcommand.get_name().len())
        .max()
        .unwrap_or(0);
    let mut headings: Vec<&str> = HELP_GROUP_ORDER.to_vec();
    for subcommand in &subcommands {
        let heading = subcommand.get_next_help_heading().unwrap_or("COMMANDS");
        if !headings.contains(&heading) {
            headings.push(heading);
        }
    }
    let mut sections = Vec::new();
    for heading in headings {
        let mut lines = Vec::new();
        for subcommand in &subcommands {
            let subcommand_heading = subcommand.get_next_help_heading().unwrap_or("COMMANDS");
            if subcommand_heading != heading {
                continue;
            }
            let name = subcommand.get_name();
            let about = subcommand
                .get_about()
                .or_else(|| subcommand.get_long_about())
                .map(ToString::to_string)
                .unwrap_or_default();
            if about.trim().is_empty() {
                lines.push(format!("  {name}"));
            } else {
                lines.push(format!(
                    "  {:<width$}  {}",
                    name,
                    about.trim(),
                    width = name_width
                ));
            }
        }
        if !lines.is_empty() {
            sections.push(format!("{heading}\n{}", lines.join("\n")));
        }
    }
    sections.join("\n\n")
}

#[derive(Debug, Subcommand)]
pub(crate) enum CommandLine {
    /// Print connection and input status.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Status {
        /// Print the status as pretty JSON instead of the human summary.
        #[arg(long, conflicts_with = "verbose")]
        json: bool,
        /// Include detailed role, field, and ID information.
        #[arg(long)]
        verbose: bool,
    },
    /// Stream status changes as structured newline-delimited JSON events.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Watch {
        /// Emit newline-delimited JSON events.
        #[arg(long)]
        json: bool,
        /// Emit complete status snapshots instead of incremental events.
        #[arg(long, requires = "json")]
        raw: bool,
        /// Reconnect with exponential backoff when the service restarts.
        #[arg(long)]
        reconnect: bool,
    },
    /// List this device's ID and known devices.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Peers {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Manage fixed connection addresses for paired devices.
    #[command(next_help_heading = "PAIRING & NETWORKS")]
    Peer {
        #[command(subcommand)]
        action: PeerCommand,
    },
    /// Show or edit the active network layout.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Topology {
        #[command(subcommand)]
        action: TopologyCommand,
    },
    /// Manage stored networks.
    #[command(next_help_heading = "PAIRING & NETWORKS")]
    Network {
        #[command(subcommand)]
        action: NetworkCommand,
    },
    /// Add or connect to another device.
    #[command(next_help_heading = "PAIRING & NETWORKS")]
    Pair {
        #[command(subcommand)]
        action: Option<PairCommand>,
    },
    /// Run the one-time system setup script.
    #[command(next_help_heading = "SETTINGS")]
    Setup,
    /// Remove local Limina configuration and identity after confirmation.
    #[command(next_help_heading = "SETTINGS")]
    Reset {
        /// Confirm clearing local state without prompting.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Keep identity.key while clearing stored state.
        #[arg(long)]
        keep_identity: bool,
        /// Configuration directory to clear (defaults to the user config directory;
        /// pass the service's --config-dir, such as /var/lib/limina, to clear service state).
        #[arg(long, value_name = "DIR")]
        config_dir: Option<PathBuf>,
    },
    /// Show which device has input, or take input on this device.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Focus {
        #[command(subcommand)]
        action: Option<FocusCommand>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show or set this device's name.
    #[command(next_help_heading = "SETTINGS")]
    Name {
        #[command(subcommand)]
        action: NameCommand,
    },
    /// Show or set input conflict policy.
    #[command(next_help_heading = "SETTINGS")]
    Conflict {
        #[command(subcommand)]
        action: ConflictCommand,
    },
    /// Show or set the emergency shortcut and trigger.
    #[command(next_help_heading = "SETTINGS")]
    Emergency {
        #[command(subcommand)]
        action: EmergencyCommand,
    },
    /// Show or set automatic focus recovery.
    #[command(next_help_heading = "SETTINGS")]
    Watchdog {
        #[command(subcommand)]
        action: WatchdogCommand,
    },
    /// Show or set motion tuning.
    #[command(next_help_heading = "SETTINGS")]
    Tuning {
        #[command(subcommand)]
        action: TuningCommand,
    },
    /// Reconnect to the network.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Reconnect {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Turn local capture on or off.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Capture {
        /// Turn capture on or off.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Enable or disable relative pointer mode for the active remote target.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    GameMode {
        /// Enable (`on`) or disable (`off`) relative pointer mode.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send input to another device, or release the current remote target.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Operate {
        /// Device name, full ID, or unique ID prefix.
        #[arg(
            value_name = "PEER",
            conflicts_with = "release",
            required_unless_present = "release"
        )]
        peer: Option<String>,
        /// Release the remote target instead of selecting a device.
        #[arg(long)]
        release: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Temporarily pause the active network without leaving it.
    #[command(hide = true)]
    Away {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resume the paused active network.
    #[command(hide = true)]
    ResumeNetwork {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Allow the device using input to type while this device is locked.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    RemoteUnlock {
        /// Accept (`on`) or refuse (`off`) input while locked.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Allow lock-screen and admin-window control on Windows.
    #[command(next_help_heading = "SETTINGS")]
    AdminWindows {
        /// Accept (`on`) or refuse (`off`) Windows system control.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Allow a remote Ctrl+Alt+Del chord to invoke Windows SendSAS.
    /// Requires `admin-windows on` and enterprise DisableCAD/SoftwareSASGeneration policy.
    #[command(next_help_heading = "SETTINGS")]
    RemoteSas {
        /// Accept (`on`) or refuse (`off`) remote SAS.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Enable passive edge flashes and cursor-entry visual cues.
    #[command(next_help_heading = "SETTINGS")]
    VisualCues {
        /// Enable (`on`) or disable (`off`) visual cues.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Manage shortcuts blocked from other devices.
    #[command(next_help_heading = "SETTINGS")]
    Block {
        #[command(subcommand)]
        action: BlockCommand,
    },
    /// Temporarily pause or resume edge-triggered switching on this device.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Suppress {
        /// Pause (`on`) or resume (`off`) edge switching. Transient only.
        #[arg(value_enum)]
        action: ToggleAction,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show or set the shortcut that toggles temporary edge switching pause.
    #[command(next_help_heading = "SETTINGS")]
    SuppressShortcut {
        #[command(subcommand)]
        action: SuppressShortcutCommand,
    },
    /// Send files or folders directly to another device.
    #[command(next_help_heading = "TOPOLOGY & SWITCHING")]
    Send {
        /// Device name, full ID, or unique ID prefix.
        peer: String,
        /// Files or folders to send.
        #[arg(value_name = "PATH", required = true)]
        paths: Vec<PathBuf>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or configure clipboard sharing, pending offers, and limits.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Clipboard {
        #[command(subcommand)]
        action: ClipboardCommand,
    },
    /// Print a redacted local diagnostics report.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Diag {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop capture and exit Limina cleanly.
    #[command(next_help_heading = "SETTINGS")]
    Shutdown {
        /// Confirm the shutdown without prompting.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Find Limina devices on the local network.
    #[command(next_help_heading = "STATUS & DIAGNOSTICS")]
    Discover {
        /// Discovery timeout in seconds.
        #[arg(long = "timeout-secs")]
        timeout_secs: Option<u64>,
        /// Include an interface pattern in addition to the defaults (repeatable).
        #[arg(long = "interface", value_name = "PATTERN")]
        interface: Vec<String>,
        /// Exclude an interface pattern from discovery (repeatable).
        #[arg(long = "exclude-interface", value_name = "PATTERN")]
        exclude_interface: Vec<String>,
        /// Send the query directly to IP:PORT instead of broadcasting.
        #[arg(long, value_name = "IP:PORT")]
        target: Option<SocketAddr>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ClipboardCommand {
    /// Accept the pending large clipboard file offer.
    Accept {
        /// Offer id as 32 hexadecimal characters; defaults to the latest offer.
        #[arg(long)]
        offer_id: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Decline the pending large clipboard file offer.
    Decline {
        /// Offer id as 32 hexadecimal characters; defaults to the latest offer.
        #[arg(long)]
        offer_id: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show clipboard sharing mode, file limits, and active offer state.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update clipboard sharing settings; omitted fields are unchanged.
    Set {
        /// Clipboard mode: `all`, `text-and-image`, or `off`.
        #[arg(long, value_enum)]
        mode: Option<ClipboardModeArg>,
        /// Automatically pull file offers up to this size in MiB (0–512).
        #[arg(long, value_name = "MIB")]
        auto_file_mib: Option<u32>,
        /// Maximum single transfer size in MiB (16–16384).
        #[arg(long, value_name = "MIB")]
        max_file_mib: Option<u32>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ClipboardModeArg {
    /// Share all clipboard content.
    All,
    /// Share text and images only.
    TextAndImage,
    /// Disable clipboard sharing.
    Off,
}

impl ClipboardModeArg {
    pub(crate) fn proto(self) -> ClipboardMode {
        match self {
            Self::All => ClipboardMode::All,
            Self::TextAndImage => ClipboardMode::TextAndImage,
            Self::Off => ClipboardMode::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ToggleAction {
    /// Turn the setting on.
    On,
    /// Turn the setting off.
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum PairIntentArg {
    /// Let pairing negotiate the network automatically.
    Auto,
    /// Join the active network on this or the other device.
    JoinActive,
    /// Create and join a new shared network.
    CreateNew,
}

fn parse_expected_peer_id(value: &str) -> Result<PeerId, String> {
    limina_proto::pairing_input::normalize_peer_id_input(value).ok_or_else(|| {
        "expected peer id must be 32 hexadecimal characters (spaces, '-' and ':' are ignored)"
            .to_owned()
    })
}

#[derive(Debug, Subcommand)]
pub(crate) enum FocusCommand {
    /// Take input on this device.
    Claim {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print input-control state.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum NameCommand {
    /// Print this device's name.
    Show {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set and persist this device's name.
    Set {
        /// New device name.
        name: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConflictCommand {
    /// Print input conflict policy.
    Get {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update input conflict policy; omitted fields are unchanged.
    Set {
        /// Conflict mode: `exclusive` or `blend`.
        #[arg(long, value_name = "exclusive|blend", value_parser = ["exclusive", "blend"])]
        mode: Option<String>,
        /// Cooldown in milliseconds (0–10000).
        #[arg(long)]
        cooldown_ms: Option<u64>,
        /// Let local pointer input take control in exclusive mode.
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        pointer_preempts: Option<bool>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum EmergencyCommand {
    /// Print emergency shortcut configuration.
    Get {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update emergency shortcut configuration; omitted fields are unchanged.
    Set {
        /// Emergency shortcut chord (for example `Ctrl+Alt+Shift+F12`).
        #[arg(long)]
        shortcut: Option<String>,
        /// Allow a single key or modifier as the emergency shortcut.
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        single_key: Option<bool>,
        /// Hold duration in milliseconds (0 or 250–5000).
        #[arg(long)]
        hold_ms: Option<u64>,
        /// Multi-tap window in milliseconds (0 or 100–1000).
        #[arg(long)]
        double_tap_ms: Option<u64>,
        /// Trigger mode: `press`, `hold`, or `multi_tap`.
        #[arg(
            long,
            value_name = "press|hold|multi_tap",
            value_parser = ["press", "hold", "multi_tap", "multi-tap"]
        )]
        trigger_mode: Option<String>,
        /// Number of taps for multi-tap mode (2–5).
        #[arg(long)]
        tap_count: Option<u32>,
        /// Allow the shortcut while this device is inactive or locked.
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        allow_inactive: Option<bool>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SuppressShortcutCommand {
    /// Print the temporary edge-suppress shortcut.
    Get {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set the temporary edge-suppress shortcut.
    Set {
        /// Shortcut chord (for example `Ctrl+Alt+Shift+Pause`).
        #[arg(long)]
        shortcut: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum WatchdogCommand {
    /// Print automatic focus recovery configuration.
    Get {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update automatic focus recovery; omitted fields are unchanged.
    Set {
        /// Enable automatic focus recovery.
        #[arg(
            long,
            value_name = "BOOL",
            num_args = 0..=1,
            default_missing_value = "true"
        )]
        enabled: Option<bool>,
        /// Recovery timeout in milliseconds (500–60000).
        #[arg(long)]
        timeout_ms: Option<u64>,
        /// Failure threshold before recovery (1–100).
        #[arg(long)]
        threshold: Option<u32>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TuningCommand {
    /// Print motion tuning values.
    Get {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Update motion tuning; omitted fields are unchanged.
    Set {
        /// Corner deadzone in pixels (0–128).
        #[arg(long, value_parser = clap::value_parser!(u16).range(0..=128))]
        corner_deadzone_px: Option<u16>,
        /// Edge dwell time in milliseconds (0–5000).
        #[arg(long, value_parser = clap::value_parser!(u64).range(0..=5000))]
        edge_dwell_ms: Option<u64>,
        /// Edge anti-mistouch push distance: 0, 60, or 120 px.
        #[arg(long, value_parser = parse_edge_push)]
        edge_push_px: Option<u16>,
        /// Pointer sensitivity multiplier (0.2–5.0).
        #[arg(long, value_parser = parse_pointer_scale)]
        pointer_scale: Option<f64>,
        /// Per-device pointer speed as PEER=SCALE (repeatable).
        #[arg(long = "peer-pointer-scale", value_parser = parse_peer_pointer_scale)]
        peer_pointer_scale: Vec<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

fn parse_edge_push(value: &str) -> Result<u16, String> {
    let px: u16 = value
        .parse()
        .map_err(|_| "edge push must be 0, 60, or 120".to_owned())?;
    if !limina_config::EDGE_PUSH_LEVELS.contains(&px) {
        return Err("edge push must be 0, 60, or 120".to_owned());
    }
    Ok(px)
}

fn parse_peer_pointer_scale(value: &str) -> Result<String, String> {
    let (peer, scale) = value
        .split_once('=')
        .ok_or_else(|| "peer pointer scale must be PEER=SCALE".to_owned())?;
    if peer.len() != 32 || !peer.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("peer pointer scale peer must be a peer id".to_owned());
    }
    let scale: f64 = scale
        .parse()
        .map_err(|_| "peer pointer scale must be a number".to_owned())?;
    if !scale.is_finite() || !(0.2..=5.0).contains(&scale) {
        return Err("peer pointer scale must be between 0.2 and 5.0".to_owned());
    }
    Ok(format!("{peer}={}", (scale * 1000.0).round() as u16))
}

fn parse_pointer_scale(value: &str) -> Result<f64, String> {
    let scale: f64 = value
        .parse()
        .map_err(|_| "pointer scale must be a number".to_owned())?;
    if !scale.is_finite() || !(0.2..=5.0).contains(&scale) {
        return Err("pointer scale must be between 0.2 and 5.0".to_owned());
    }
    Ok(scale)
}

#[derive(Debug, Subcommand)]
pub(crate) enum NetworkCommand {
    /// List stored networks, including closed networks.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a network. It becomes active only when none is active.
    Create {
        /// Display name. Limina generates one when omitted.
        #[arg(long)]
        name: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Make a stored network active.
    Activate {
        /// Network name, full ID, or unique ID prefix.
        id: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Leave a network and delete its local memberships.
    Leave {
        /// Network name, full ID, or unique ID prefix; defaults to the active network.
        id: Option<String>,
        /// Confirm leaving without prompting.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Dissolve a network for every device.
    Close {
        /// Network name, full ID, or unique ID prefix; defaults to the active network.
        id: Option<String>,
        /// Confirm closing the network without prompting.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Rename a stored network.
    Rename {
        /// Network name, full ID, or unique ID prefix.
        id: String,
        /// New display name.
        name: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Temporarily pause the active network without leaving it.
    Pause {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resume the paused active network.
    Resume {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PeerCommand {
    /// Pin a paired device to a fixed connection address.
    Pin {
        /// Device name, full ID, or unique ID prefix.
        peer: String,
        /// Connection address (host:port or [IPv6]:port).
        address: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Clear a paired device's fixed connection address.
    Unpin {
        /// Device name, full ID, or unique ID prefix.
        peer: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PairCommand {
    /// Generate a one-time code and wait for another device.
    Start {
        /// Pairing listener address. Defaults to Limina's configured listener.
        #[arg(long)]
        listen: Option<String>,
        /// Network intent: `auto`, `join-active`, or `create-new`.
        #[arg(long, value_enum)]
        intent: Option<PairIntentArg>,
        /// Active network id to invite into with `--intent join-active`.
        #[arg(long, value_name = "NETWORK_ID")]
        network_id: Option<String>,
        /// New shared network name with `--intent create-new`.
        #[arg(long, value_name = "NAME")]
        network_name: Option<String>,
        /// Wait for pairing success, failure, or timeout.
        #[arg(long)]
        wait: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Connect to another device with a pairing code.
    Join {
        /// Pairing address; omit it to find the device currently showing a code.
        #[arg(value_name = "ADDRESS", conflicts_with = "connect")]
        address: Option<String>,
        /// The 8-digit code shown by the other device. A lone 8-digit positional is treated as the code.
        #[arg(value_name = "CODE", conflicts_with_all = ["code", "code_stdin"])]
        join_code: Option<String>,
        /// Pairing address (loopback or LAN).
        #[arg(long)]
        connect: Option<String>,
        /// The 8-digit code shown by the other device.
        #[arg(long, conflicts_with = "code_stdin")]
        code: Option<String>,
        /// Read the pairing code from stdin without echoing it.
        #[arg(long)]
        code_stdin: bool,
        /// Name to store for the added device.
        #[arg(long)]
        name: Option<String>,
        /// Network intent: `auto`, `join-active`, or `create-new`.
        #[arg(long, value_enum)]
        intent: Option<PairIntentArg>,
        /// Active network id to join with `--intent join-active` (defaults to the discovered device's network).
        #[arg(long, value_name = "NETWORK_ID")]
        network_id: Option<String>,
        /// New shared network name with `--intent create-new`.
        #[arg(long, value_name = "NAME")]
        network_name: Option<String>,
        /// Require the paired device to have this 32-character hex peer id.
        #[arg(long, value_name = "HEX_ID", value_parser = parse_expected_peer_id)]
        expected_peer_id: Option<PeerId>,
        /// Require the pairing session to match this 32-character hex public token.
        #[arg(long, value_name = "TOKEN")]
        expected_session_id: Option<String>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a pending pairing or connecting operation.
    Cancel {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print current pairing state.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum BlockCommand {
    /// Block a key or chord from other devices on this device.
    Add {
        /// Key or chord to block (for example `Alt+Tab`).
        shortcut: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a blocked key or chord.
    Remove {
        /// Key or chord to stop blocking.
        shortcut: String,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print blocked shortcuts.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TopologyCommand {
    /// Print the active network layout and its devices.
    Show {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Move a device to canvas coordinates without changing its links.
    Move {
        /// Device name, full ID, or unique ID prefix.
        name_or_id: String,
        /// Shared canvas X coordinate in logical pixels.
        #[arg(long, allow_hyphen_values = true, value_name = "X")]
        x: i32,
        /// Shared canvas Y coordinate in logical pixels.
        #[arg(long, allow_hyphen_values = true, value_name = "Y")]
        y: i32,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Link a device on one side of this device.
    Link {
        /// Device name, full ID, or unique ID prefix.
        name_or_id: String,
        /// Side of this device to link.
        #[arg(long, value_enum)]
        side: SideArg,
        /// Local output ID whose layout edge is updated (defaults to 0 when any hint is given).
        #[arg(long)]
        from_output: Option<u16>,
        /// Output ID on the linked device (defaults to 0 when any hint is given).
        #[arg(long)]
        to_output: Option<u16>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove the reciprocal link between this device and another device.
    Unlink {
        /// Device name, full ID, or unique ID prefix.
        name_or_id: String,
        /// Side of this device to unlink; optional when only one link exists.
        #[arg(long, value_enum)]
        side: Option<SideArg>,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

impl CommandLine {
    pub(crate) fn json_requested(&self) -> bool {
        match self {
            Self::Status { json, .. }
            | Self::Watch { json, .. }
            | Self::Peers { json }
            | Self::Reconnect { json }
            | Self::Capture { json, .. }
            | Self::GameMode { json, .. }
            | Self::Away { json }
            | Self::ResumeNetwork { json }
            | Self::RemoteUnlock { json, .. }
            | Self::AdminWindows { json, .. }
            | Self::RemoteSas { json, .. }
            | Self::VisualCues { json, .. }
            | Self::Suppress { json, .. }
            | Self::Diag { json }
            | Self::Shutdown { json, .. }
            | Self::Discover { json, .. }
            | Self::Send { json, .. } => *json,
            Self::Clipboard { action } => match action {
                ClipboardCommand::Accept { json, .. }
                | ClipboardCommand::Decline { json, .. }
                | ClipboardCommand::Status { json }
                | ClipboardCommand::Set { json, .. } => *json,
            },
            Self::Topology { action } => match action {
                TopologyCommand::Show { json }
                | TopologyCommand::Link { json, .. }
                | TopologyCommand::Unlink { json, .. }
                | TopologyCommand::Move { json, .. } => *json,
            },
            Self::Peer { action } => match action {
                PeerCommand::Pin { json, .. } | PeerCommand::Unpin { json, .. } => *json,
            },
            Self::Network { action } => match action {
                NetworkCommand::List { json }
                | NetworkCommand::Create { json, .. }
                | NetworkCommand::Activate { json, .. }
                | NetworkCommand::Leave { json, .. }
                | NetworkCommand::Close { json, .. }
                | NetworkCommand::Rename { json, .. }
                | NetworkCommand::Pause { json }
                | NetworkCommand::Resume { json } => *json,
            },
            Self::Pair {
                action:
                    Some(PairCommand::Start { json, .. })
                    | Some(PairCommand::Join { json, .. })
                    | Some(PairCommand::Cancel { json })
                    | Some(PairCommand::Status { json }),
                ..
            } => *json,
            Self::Focus { action, json } => {
                *json
                    || match action {
                        Some(FocusCommand::Status { json })
                        | Some(FocusCommand::Claim { json }) => *json,
                        None => false,
                    }
            }
            Self::Operate { json, .. } => *json,
            Self::Name { action } => match action {
                NameCommand::Show { json } | NameCommand::Set { json, .. } => *json,
            },
            Self::Conflict { action } => match action {
                ConflictCommand::Get { json } | ConflictCommand::Set { json, .. } => *json,
            },
            Self::Emergency { action } => match action {
                EmergencyCommand::Get { json } | EmergencyCommand::Set { json, .. } => *json,
            },
            Self::SuppressShortcut { action } => match action {
                SuppressShortcutCommand::Get { json }
                | SuppressShortcutCommand::Set { json, .. } => *json,
            },
            Self::Watchdog { action } => match action {
                WatchdogCommand::Get { json } | WatchdogCommand::Set { json, .. } => *json,
            },
            Self::Tuning { action } => match action {
                TuningCommand::Get { json } | TuningCommand::Set { json, .. } => *json,
            },
            Self::Block { action } => match action {
                BlockCommand::List { json }
                | BlockCommand::Add { json, .. }
                | BlockCommand::Remove { json, .. } => *json,
            },
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SideArg {
    /// Left side.
    Left,
    /// Right side.
    Right,
    /// Top side.
    Top,
    /// Bottom side.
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::parse_cli;
    use clap::CommandFactory;

    #[test]
    fn parses_status_and_peers_commands() {
        assert!(matches!(
            parse_cli(&["limina", "peer", "pin", "desk", "203.0.113.10:29381"]),
            CommandLine::Peer {
                action: PeerCommand::Pin {
                    peer,
                    address,
                    json: false,
                }
            } if peer == "desk" && address == "203.0.113.10:29381"
        ));
        assert!(matches!(
            parse_cli(&["limina", "peer", "unpin", "desk", "--json"]),
            CommandLine::Peer {
                action: PeerCommand::Unpin { peer, json: true }
            } if peer == "desk"
        ));
        assert!(matches!(
            parse_cli(&["limina", "status"]),
            CommandLine::Status {
                json: false,
                verbose: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "status", "--json"]),
            CommandLine::Status {
                json: true,
                verbose: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "status", "--verbose"]),
            CommandLine::Status {
                json: false,
                verbose: true
            }
        ));
        assert!(Cli::try_parse_from(["limina", "status", "--json", "--verbose"]).is_err());
        assert!(matches!(
            parse_cli(&["limina", "peers"]),
            CommandLine::Peers { json: false }
        ));
        assert!(matches!(
            parse_cli(&["limina", "peers", "--json"]),
            CommandLine::Peers { json: true }
        ));
    }

    #[test]
    fn parses_simple_control_commands() {
        assert!(matches!(
            parse_cli(&["limina", "focus"]),
            CommandLine::Focus {
                action: None,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "reconnect"]),
            CommandLine::Reconnect { json: false }
        ));
        assert!(matches!(
            parse_cli(&["limina", "reconnect", "--json"]),
            CommandLine::Reconnect { json: true }
        ));
        assert!(Cli::try_parse_from(["limina", "suspend"]).is_err());
        assert!(Cli::try_parse_from(["limina", "resume"]).is_err());
        assert!(matches!(
            parse_cli(&["limina", "admin-windows", "on", "--json"]),
            CommandLine::AdminWindows {
                action: ToggleAction::On,
                json: true
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "admin-windows", "off"]),
            CommandLine::AdminWindows {
                action: ToggleAction::Off,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "remote-sas", "on", "--json"]),
            CommandLine::RemoteSas {
                action: ToggleAction::On,
                json: true
            }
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
            parse_cli(&["limina", "remote-unlock", "on", "--json"]),
            CommandLine::RemoteUnlock {
                action: ToggleAction::On,
                json: true
            }
        ));
        assert!(
            Cli::try_parse_from(["limina", "remote-unlock", "on", "--keep-after-unlock"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["limina", "remote-unlock", "on", "--grace-ms", "60000"]).is_err()
        );
        assert!(matches!(
            parse_cli(&["limina", "shutdown"]),
            CommandLine::Shutdown {
                yes: false,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "shutdown", "--yes"]),
            CommandLine::Shutdown {
                yes: true,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "shutdown", "--yes", "--json"]),
            CommandLine::Shutdown {
                yes: true,
                json: true
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "shutdown", "-y"]),
            CommandLine::Shutdown {
                yes: true,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "setup"]),
            CommandLine::Setup
        ));
        assert!(matches!(
            parse_cli(&["limina", "suppress", "on"]),
            CommandLine::Suppress {
                action: ToggleAction::On,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "suppress", "off", "--json"]),
            CommandLine::Suppress {
                action: ToggleAction::Off,
                json: true
            }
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
                action: BlockCommand::List { json: false }
            }
        ));
    }

    #[test]
    fn parses_tuning_get_set_and_rejects_out_of_range_values() {
        assert!(matches!(
            parse_cli(&["limina", "tuning", "get", "--json"]),
            CommandLine::Tuning {
                action: TuningCommand::Get { json: true }
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "tuning",
                "set",
                "--corner-deadzone-px",
                "24",
                "--edge-dwell-ms",
                "250",
                "--pointer-scale",
                "1.25",
                "--json"
            ]),
            CommandLine::Tuning {
                action: TuningCommand::Set {
                    corner_deadzone_px: Some(24),
                    edge_dwell_ms: Some(250),
                    edge_push_px: None,
                    pointer_scale: Some(scale),
                    peer_pointer_scale: _,
                    json: true,
                }
            } if (scale - 1.25).abs() < f64::EPSILON
        ));
        assert!(matches!(
            parse_cli(&["limina", "tuning", "set", "--edge-push-px", "120"]),
            CommandLine::Tuning {
                action: TuningCommand::Set {
                    edge_push_px: Some(120),
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from(["limina", "tuning", "set", "--edge-push-px", "61"]).is_err());
        assert!(matches!(
            parse_cli(&[
                "limina",
                "tuning",
                "set",
                "--corner-deadzone-px",
                "0",
                "--edge-dwell-ms",
                "0",
                "--pointer-scale",
                "0.2"
            ]),
            CommandLine::Tuning {
                action: TuningCommand::Set {
                    corner_deadzone_px: Some(0),
                    edge_dwell_ms: Some(0),
                    pointer_scale: Some(_),
                    ..
                }
            }
        ));
        for args in [
            vec!["limina", "tuning", "set", "--corner-deadzone-px", "129"],
            vec!["limina", "tuning", "set", "--edge-dwell-ms", "5001"],
            vec!["limina", "tuning", "set", "--pointer-scale", "0.19"],
            vec!["limina", "tuning", "set", "--pointer-scale", "5.01"],
            vec!["limina", "tuning", "set", "--pointer-scale", "NaN"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn parses_clipboard_commands_and_leaves_range_checks_to_daemon() {
        assert!(matches!(
            parse_cli(&["limina", "clipboard", "status", "--json"]),
            CommandLine::Clipboard {
                action: ClipboardCommand::Status { json: true }
            }
        ));
        assert!(matches!(
            parse_cli(&[
                "limina",
                "clipboard",
                "set",
                "--mode",
                "text-and-image",
                "--auto-file-mib",
                "512",
                "--max-file-mib",
                "1024",
                "--json"
            ]),
            CommandLine::Clipboard {
                action: ClipboardCommand::Set {
                    mode: Some(ClipboardModeArg::TextAndImage),
                    auto_file_mib: Some(512),
                    max_file_mib: Some(1024),
                    json: true,
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "clipboard", "set", "--mode", "off"]),
            CommandLine::Clipboard {
                action: ClipboardCommand::Set {
                    mode: Some(ClipboardModeArg::Off),
                    auto_file_mib: None,
                    max_file_mib: None,
                    json: false,
                }
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "clipboard", "set", "--auto-file-mib", "513"]),
            CommandLine::Clipboard {
                action: ClipboardCommand::Set {
                    auto_file_mib: Some(513),
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from(["limina", "clipboard", "set", "--mode", "bogus"]).is_err());
    }

    #[test]
    fn parses_operate_commands() {
        assert!(matches!(
            parse_cli(&["limina", "operate", "desk"]),
            CommandLine::Operate {
                peer,
                release: false,
                json: false
            } if peer.as_deref() == Some("desk")
        ));
        assert!(matches!(
            parse_cli(&["limina", "operate", "--release"]),
            CommandLine::Operate {
                peer: None,
                release: true,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "operate", "desk", "--json"]),
            CommandLine::Operate {
                peer,
                release: false,
                json: true
            } if peer.as_deref() == Some("desk")
        ));
        assert!(Cli::try_parse_from(["limina", "operate"]).is_err());
        assert!(Cli::try_parse_from(["limina", "operate", "desk", "--release"]).is_err());
    }

    #[test]
    fn parses_s08_headless_commands() {
        assert!(matches!(
            parse_cli(&["limina", "focus", "status", "--json"]),
            CommandLine::Focus {
                action: Some(FocusCommand::Status { json: true }),
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "focus", "claim"]),
            CommandLine::Focus {
                action: Some(FocusCommand::Claim { json: false }),
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "focus", "claim", "--json"]),
            CommandLine::Focus {
                action: Some(FocusCommand::Claim { json: true }),
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "focus", "--json"]),
            CommandLine::Focus {
                action: None,
                json: true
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
                    json: false,
                    ..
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
                "peer:29382"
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
            parse_cli(&["limina", "game-mode", "on"]),
            CommandLine::GameMode {
                action: ToggleAction::On,
                json: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "game-mode", "off", "--json"]),
            CommandLine::GameMode {
                action: ToggleAction::Off,
                json: true
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "away", "--json"]),
            CommandLine::Away { json: true }
        ));
    }

    #[test]
    fn topology_move_parses_coordinates_and_rejects_invalid_geometry() {
        let CommandLine::Topology {
            action:
                TopologyCommand::Move {
                    name_or_id,
                    x,
                    y,
                    json,
                },
        } = parse_cli(&[
            "limina", "topology", "move", "Desk", "--x", "1920", "--y", "-1080", "--json",
        ])
        else {
            panic!("topology move");
        };
        assert_eq!(name_or_id, "Desk");
        assert_eq!(x, 1920);
        assert_eq!(y, -1080);
        assert!(json);
        assert!(
            !parse_cli(&[
                "limina", "topology", "move", "desk", "--x", "-1", "--y", "-2"
            ])
            .json_requested()
        );
        for invalid in [
            vec!["limina", "topology", "move", "desk", "--x", "0"],
            vec!["limina", "topology", "move", "desk", "--y", "0"],
            vec![
                "limina", "topology", "move", "desk", "--x", "nope", "--y", "0",
            ],
            vec![
                "limina",
                "topology",
                "move",
                "desk",
                "--x",
                "2147483648",
                "--y",
                "0",
            ],
        ] {
            assert!(
                Cli::try_parse_from(invalid.iter().copied()).is_err(),
                "invalid geometry must fail CLI parsing: {invalid:?}"
            );
        }
    }

    #[test]
    fn remaining_json_flags_parse_and_are_detected() {
        let cases: &[&[&str]] = &[
            &["limina", "peers", "--json"],
            &["limina", "discover", "--json"],
            &["limina", "network", "list", "--json"],
            &["limina", "network", "create", "--json"],
            &["limina", "network", "activate", "home", "--json"],
            &["limina", "network", "leave", "--yes", "--json"],
            &["limina", "network", "close", "--yes", "--json"],
            &["limina", "network", "pause", "--json"],
            &["limina", "network", "resume", "--json"],
            &["limina", "topology", "show", "--json"],
            &[
                "limina", "topology", "link", "desk", "--side", "right", "--json",
            ],
            &[
                "limina", "topology", "unlink", "desk", "--side", "right", "--json",
            ],
            &[
                "limina", "topology", "move", "desk", "--x", "10", "--y", "20", "--json",
            ],
            &["limina", "reconnect", "--json"],
            &["limina", "block", "list", "--json"],
            &["limina", "block", "add", "Super+L", "--json"],
            &["limina", "block", "remove", "Super+L", "--json"],
            &["limina", "suppress", "on", "--json"],
            &["limina", "suppress", "off", "--json"],
            &["limina", "clipboard", "status", "--json"],
            &["limina", "clipboard", "set", "--mode", "all", "--json"],
            &["limina", "clipboard", "accept", "--json"],
            &["limina", "clipboard", "decline", "--json"],
            &["limina", "shutdown", "--yes", "--json"],
        ];
        for args in cases {
            let command = parse_cli(args);
            assert!(
                command.json_requested(),
                "json_requested() false for {args:?}"
            );
        }
        assert!(!parse_cli(&["limina", "peers"]).json_requested());
        assert!(!parse_cli(&["limina", "network", "list"]).json_requested());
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
    fn suppress_help_describes_transient_edge_switching_pause() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command.render_help().to_string();
        assert!(help.contains("Temporarily pause or resume edge-triggered switching"));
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
        assert!(Cli::try_parse_from(["limina", "suspend"]).is_err());
        assert!(Cli::try_parse_from(["limina", "resume"]).is_err());
    }

    #[test]
    fn rendered_help_groups_commands_and_hides_legacy_entries() {
        let mut command = Cli::command();
        let help = command.render_help().to_string();
        for heading in [
            "STATUS & DIAGNOSTICS",
            "PAIRING & NETWORKS",
            "TOPOLOGY & SWITCHING",
            "SETTINGS",
            "EXAMPLES",
        ] {
            assert!(help.contains(heading), "help missing heading {heading}");
        }
        assert!(help.contains("limina pair join 12345678"));
        assert!(help.contains("limina capture off"));
        assert!(!help.contains("privileged helper"));
        for hidden in [
            "edge",
            "layout",
            "away",
            "resume-network",
            "lease",
            "suspend",
            "resume",
        ] {
            assert!(
                !help.lines().any(|line| {
                    let trimmed = line.trim_start();
                    trimmed == hidden
                        || trimmed
                            .strip_prefix(hidden)
                            .is_some_and(|rest| rest.starts_with(' '))
                }),
                "rendered help exposes hidden command {hidden}:\n{help}"
            );
        }
        let pair = command
            .find_subcommand_mut("pair")
            .expect("pair subcommand");
        let pair_help = pair.render_help().to_string();
        assert!(!pair_help.contains("--connect"));
        assert!(!pair_help.contains("--code"));
        assert!(!pair_help.contains("--name"));

        assert!(Cli::try_parse_from(["limina", "edge", "left"]).is_err());
        assert!(Cli::try_parse_from(["limina", "layout"]).is_err());
        assert!(Cli::try_parse_from(["limina", "away"]).is_ok());
        assert!(Cli::try_parse_from(["limina", "resume-network"]).is_ok());
        assert!(Cli::try_parse_from(["limina", "lease", "status"]).is_err());
        assert!(
            Cli::try_parse_from([
                "limina",
                "pair",
                "connect",
                "--connect",
                "127.0.0.1:29382",
                "--code",
                "12345678"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "limina",
                "pair",
                "--connect",
                "127.0.0.1:29382",
                "--code",
                "12345678"
            ])
            .is_err()
        );
    }

    #[test]
    fn generated_help_groups_are_ordered_and_complete() {
        let mut command = Cli::command();
        let help = command.render_help().to_string();
        let sections: &[(&str, &[&str])] = &[
            (
                "STATUS & DIAGNOSTICS",
                &["status", "peers", "diag", "discover"],
            ),
            ("PAIRING & NETWORKS", &["pair", "network", "peer"]),
            (
                "TOPOLOGY & SWITCHING",
                &[
                    "topology",
                    "focus",
                    "operate",
                    "capture",
                    "reconnect",
                    "remote-unlock",
                    "suppress",
                ],
            ),
            (
                "SETTINGS",
                &[
                    "setup",
                    "name",
                    "conflict",
                    "emergency",
                    "watchdog",
                    "tuning",
                    "block",
                    "admin-windows",
                    "remote-sas",
                    "visual-cues",
                    "suppress-shortcut",
                    "shutdown",
                ],
            ),
        ];
        let positions: Vec<usize> = sections
            .iter()
            .map(|(heading, _)| {
                help.find(heading)
                    .unwrap_or_else(|| panic!("help missing heading {heading}:\n{help}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "help headings are out of order:\n{help}"
        );
        assert!(
            !help.contains("Commands:"),
            "help still renders the flat command catalog:\n{help}"
        );
        for (heading, commands) in sections {
            let start = help.find(heading).expect("heading position");
            let end = help[start + heading.len()..]
                .find("\n\n")
                .map(|offset| start + heading.len() + offset)
                .unwrap_or(help.len());
            let section = &help[start..end];
            for command in *commands {
                assert!(
                    section
                        .lines()
                        .any(|line| line.split_whitespace().next() == Some(*command)),
                    "help section {heading} missing command {command}:\n{section}"
                );
            }
        }
        assert!(!help.contains("lock | unlock"));
        assert!(!help.contains("limina lock"));

        let examples = help
            .split("EXAMPLES\n")
            .nth(1)
            .unwrap_or_else(|| panic!("help missing examples:\n{help}"));
        let mut example_count = 0;
        for line in examples.lines().map(str::trim) {
            if !line.starts_with("limina ") {
                continue;
            }
            example_count += 1;
            let args: Vec<&str> = line.split_whitespace().collect();
            assert!(
                Cli::try_parse_from(&args).is_ok(),
                "help example is not runnable: {line}"
            );
        }
        assert!(example_count > 0, "help has no runnable examples:\n{help}");
    }

    #[test]
    fn subcommand_help_keeps_argument_and_option_headings() {
        let mut root = Cli::command();
        for name in ["suppress", "pair", "topology"] {
            let subcommand = root
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("missing subcommand {name}"));
            let help = subcommand.render_help().to_string();
            assert!(
                !help.contains(" & "),
                "{name} help leaks its top-level group heading:\n{help}"
            );
            assert!(
                help.contains("Options:"),
                "{name} help lost its Options heading:\n{help}"
            );
        }
        let suppress = root.find_subcommand_mut("suppress").expect("suppress");
        let help = suppress.render_help().to_string();
        assert!(
            help.contains("Arguments:"),
            "suppress help lost its Arguments heading:\n{help}"
        );
    }

    #[test]
    fn every_visible_subcommand_and_argument_has_help() {
        fn assert_help(command: &mut clap::Command, path: &str) {
            let name = command.get_name().to_owned();
            let path = if path.is_empty() {
                name.clone()
            } else {
                format!("{path} {name}")
            };
            let about = command
                .get_about()
                .or_else(|| command.get_long_about())
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(!about.trim().is_empty(), "missing about for `{path}`");
            for arg in command.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                let id = arg.get_id().to_string();
                if id == "help" || id == "version" {
                    continue;
                }
                let help = arg
                    .get_help()
                    .or_else(|| arg.get_long_help())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                assert!(
                    !help.trim().is_empty(),
                    "missing help for `{path}` arg `{id}`"
                );
            }
            let subcommands: Vec<String> = command
                .get_subcommands()
                .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
                .map(|subcommand| subcommand.get_name().to_owned())
                .collect();
            for subcommand in subcommands {
                if let Some(child) = command.find_subcommand_mut(&subcommand) {
                    assert_help(child, &path);
                }
            }
        }

        let mut command = Cli::command();
        assert_help(&mut command, "");
    }
}
