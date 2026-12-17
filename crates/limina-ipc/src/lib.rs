//! JSON-line control protocol and transport shared by the daemon, CLI, and bridge.

#![deny(unsafe_code)]

use limina_proto::{
    ClipboardMessage, LastPeerError, LayoutAnnounce, OutputAnnounce, PeerId, Side, TopologyAnnounce,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Version of the daemon/client control protocol. Clients send
/// [`Command::Hello`] before any operational command on every new connection.
pub const IPC_PROTOCOL_VERSION: u16 = 2;

/// Human-readable message returned when an upgraded or stale client speaks a
/// different control protocol version.
pub const VERSION_MISMATCH_MESSAGE: &str =
    "program version mismatch: restart the interface or reinstall Limina";

/// Prefix of the named pipes served by the installed service's privileged
/// per-session helpers. Only LocalSystem may connect.
pub const WINDOWS_PRIVILEGED_HELPER_PIPE_PREFIX: &str = r"\\.\pipe\limina-privileged-helper-";

static PRIVILEGED_HELPER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether the in-process Windows service supervisor currently runs its
/// privileged helper mode. Always false for a portable daemon.
pub fn privileged_helper_enabled() -> bool {
    PRIVILEGED_HELPER_ENABLED.load(Ordering::Acquire)
}

/// Updated only by the Windows service supervisor after it has stopped any
/// previous helper generation.
pub fn set_privileged_helper_enabled(enabled: bool) {
    PRIVILEGED_HELPER_ENABLED.store(enabled, Ordering::Release);
}

mod capabilities;
mod transport;
mod visual;

pub use capabilities::{CAPABILITY_MATRIX, CapabilityRow, Platform, Support, capability_matrix};
pub use transport::{
    BlockingControlClient, BoundedLine, ControlClient, ControlConnection, ControlListener,
    ControlReadHalf, ControlWriteHalf, DEFAULT_BLOCKING_TIMEOUT, MAX_CONTROL_LINE_BYTES,
    PeerIdentity, WINDOWS_PIPE_PATH, WINDOWS_USER_PIPE_PATH, bind, connect,
    portable_helper_pipe_path, read_bounded_line, windows_control_pipe_path,
};
#[cfg(windows)]
pub use transport::{
    HelperJob, SessionHelper, active_session_id, active_sessions, bind_current_user,
    bind_system_only, current_session_id, process_alive, process_is_elevated,
    process_is_local_system, resolve_default_control_socket, session_locked,
    spawn_privileged_session_helper, spawn_session_helper, terminate_process,
};
#[cfg(windows)]
pub use transport::{connect_privileged, connect_user, verify_authenticode};
pub use visual::{
    VISUAL_EDGE_FLASH_MS, VISUAL_EDGE_THICKNESS, VISUAL_RING_MS, VISUAL_RING_RADIUS,
    VISUAL_RING_STROKE, VisualCue, VisualCueKind, VisualRect, cue_alpha, edge_flash_rect,
    edge_point, ring_radius,
};

/// Resolve the daemon control endpoint. `LIMINA_CONTROL_SOCKET` overrides
/// everything. On Unix a root-owned system daemon uses
/// `/run/limina/control.sock`; a per-user development daemon falls back to
/// `$XDG_RUNTIME_DIR/limina/control.sock`. On Windows the endpoint is the
/// `\\.\pipe\limina-control` service named pipe (see [`WINDOWS_PIPE_PATH`]);
/// a portable node serves `\\.\pipe\limina-control-user` instead (see
/// [`WINDOWS_USER_PIPE_PATH`]).
pub fn default_control_socket() -> Option<PathBuf> {
    default_control_socket_with(
        std::env::var_os("LIMINA_CONTROL_SOCKET"),
        std::env::var_os("XDG_RUNTIME_DIR"),
        system_control_socket_present(),
    )
}

#[cfg(unix)]
fn system_control_socket_present() -> bool {
    // The packaged system unit may not have created its socket yet (for
    // example the tray autostarts before the first-run setup). Prefer the
    // system path whenever the packaged unit is installed, otherwise a
    // graphical bootstrap would get stuck on the per-user development path.
    std::path::Path::new("/run/limina/control.sock").exists()
        || std::path::Path::new("/etc/systemd/system/limina-system.service").exists()
}

#[cfg(not(unix))]
fn system_control_socket_present() -> bool {
    false
}

#[cfg(unix)]
fn default_control_socket_with(
    override_path: Option<std::ffi::OsString>,
    runtime_dir: Option<std::ffi::OsString>,
    system_available: bool,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(PathBuf::from(path));
    }
    if system_available {
        return Some(PathBuf::from("/run/limina/control.sock"));
    }
    runtime_dir.map(|runtime| PathBuf::from(runtime).join("limina/control.sock"))
}

#[cfg(windows)]
fn default_control_socket_with(
    override_path: Option<std::ffi::OsString>,
    _runtime_dir: Option<std::ffi::OsString>,
    _system_available: bool,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(PathBuf::from(path));
    }
    Some(PathBuf::from(WINDOWS_PIPE_PATH))
}

/// A clipboard event streamed to a subscribed bridge connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardEvent {
    pub message: ClipboardMessage,
}

/// Network ownership intent carried explicitly by pairing control commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairingTarget {
    /// Wait for a peer's existing network or co-create a new one.
    #[default]
    Auto,
    /// Invite/join this active network.
    JoinActiveNetwork { network_id: String },
    /// Create and join a new shared network with this display name.
    CreateNewNetwork { name: String },
}

impl PairingTarget {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Commands accepted on the daemon's Unix control socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// First command on every control connection. `ipc_version` must equal
    /// [`IPC_PROTOCOL_VERSION`]; `app_version` is diagnostic only.
    Hello {
        ipc_version: u16,
        app_version: String,
    },
    Status,
    /// Create a new network. It becomes active only when none is active.
    NetworkCreate {
        name: Option<String>,
    },
    /// Make a stored network active. Capture stays off until `capture on`.
    NetworkActivate {
        id: String,
    },
    /// Leave a network and delete its local memberships. The id must still be
    /// the active network when the daemon processes the request.
    NetworkLeave {
        network: String,
    },
    /// Dissolve a network for every member (tombstoned).
    NetworkClose {
        network: String,
    },
    /// Rename a stored, non-closed network's local display label.
    NetworkRename {
        id: String,
        name: String,
    },
    /// Remove another member from an active network (equal-member authority).
    NetworkRemoveMember {
        network_id: String,
        peer_id: String,
    },
    /// Set the local device display name. Persisted locally.
    SetDeviceName {
        name: String,
    },
    /// Temporarily leave the active network without dropping membership.
    Away,
    /// Return from Away to the active network.
    ResumeNetwork,
    /// Probe a feature whose runtime behavior is not implemented yet.
    FeatureUnavailable {
        feature: String,
    },
    /// Replace the active network's topology. The daemon stamps the author.
    SetTopology {
        topology: TopologyAnnounce,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_network_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
    },
    /// Current monitor topology reported by the compositor.
    ReportOutputs {
        outputs: Vec<OutputAnnounce>,
    },
    /// Cursor is within the approach zone of an outer edge. The daemon may
    /// open local device handles, but must not grab or forward input yet.
    EdgePrepare,
    /// Cursor left the outer-edge zone before an edge dwell elapsed.
    EdgeCancel,
    /// Cursor hint from the KWin bridge. Coordinates are relative to the
    /// active output.
    Edge {
        #[serde(default)]
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Controlled side: generate a one-time code and wait for one controller.
    PairStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listen: Option<String>,
        #[serde(default, skip_serializing_if = "PairingTarget::is_auto")]
        intent: PairingTarget,
    },
    /// Replace the local N-machine layout graph.
    Layout {
        announce: LayoutAnnounce,
    },
    /// Controller side: connect to a peer's pairing listener and enter its code.
    PairConnect {
        connect: String,
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_peer_id: Option<PeerId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "PairingTarget::is_auto")]
        intent: PairingTarget,
    },
    /// Cancel a pending pairing listener.
    PairCancel,
    /// Claim focus on this node and broadcast the new generation.
    TakeFocus,
    /// Route input to a chosen connected peer using the normal outbound lease
    /// claim. The target is a 32-character hex peer id.
    Operate {
        target: String,
    },
    /// Return input to this node, clearing a manual or edge outbound target.
    ReleaseTarget,
    /// Drop all mesh sessions and let the reconnect loop dial again.
    Reconnect,
    /// Request or release local capture independently of network presence.
    Capture {
        enabled: bool,
    },
    /// Stop helper capture and exit the daemon and helper cleanly.
    Shutdown,
    /// Stream authoritative status snapshots after the acknowledgement. The
    /// initial snapshot is carried in the acknowledgement's `status` field.
    StatusSubscribe,
    /// Stream remote clipboard offers/chunks to the bridge. The connection
    /// becomes a subscription after the acknowledgement.
    ClipboardSubscribe,
    /// Send a locally captured clipboard offer/chunk to the daemon.
    ClipboardLocal {
        message: ClipboardMessage,
    },
    /// Replace receiver-local preferences atomically. Missing fields are
    /// preserved, so CLI and GUI edits cannot clobber each other.
    UpdateSettings {
        patch: SettingsPatch,
    },
    /// Return a bounded tail of the locally configured service log for
    /// authenticated local diagnostics.
    ReadNodeLog {
        max_lines: u16,
    },
    /// Ask passive local overlays to identify one output screen.
    IdentifyScreen {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default)]
        output: u16,
    },
    /// Explicitly pause or resume edge-triggered switching on this node.
    /// The state is transient and is never written to local settings.
    SetEdgeSuppress {
        suppressed: bool,
    },
}

/// Receiver-local preference changes. This is deliberately separate from
/// the network-wide topology and is never broadcast to peers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_shortcuts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corner_deadzone_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_dwell_ms: Option<u64>,
    /// Pointer sensitivity in thousandths (1000 = 1.0x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_scale_milli: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_suppress_shortcut: Option<String>,
    /// Allow the current focus owner to inject input into this target user's
    /// locked session. Local-only and off by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_unlock: Option<bool>,
    /// Bounded continuation after remote unlock, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_unlock_grace_ms: Option<u64>,
    /// Keep the authenticated remote-unlock source after unlock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_unlock_keep_after_unlock: Option<bool>,
    /// Allow the Windows service to launch its privileged helper. Local-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_admin_windows: Option<bool>,
    /// Enable passive visual edge/entry cues. Local-only and off by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_cues: Option<bool>,
    /// Let a remote Ctrl+Alt+Del chord invoke SendSAS. Local-only and gated by
    /// the enterprise SoftwareSASGeneration policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_sas: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_single_key: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_hold_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_double_tap_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_allow_inactive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_trigger_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_tap_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_cooldown_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_pointer_preempts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_mode: Option<String>,
}

impl Command {
    pub fn side(&self) -> Option<Side> {
        match self {
            Self::Edge { side, .. } => match side.as_str() {
                "left" => Some(Side::Left),
                "right" => Some(Side::Right),
                "top" => Some(Side::Top),
                "bottom" => Some(Side::Bottom),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn output(&self) -> u16 {
        match self {
            Self::Edge { output, .. } => *output,
            _ => 0,
        }
    }

    /// Normalize the along-edge position to 0..=1000.
    pub fn along(&self) -> Option<u16> {
        match self {
            Self::Edge {
                side,
                x,
                y,
                width,
                height,
                ..
            } => {
                let (position, extent) = match side.as_str() {
                    "left" | "right" => (*y, *height),
                    "top" | "bottom" => (*x, *width),
                    _ => return None,
                };
                if extent <= 0 {
                    return None;
                }
                let clamped = position.clamp(0, extent);
                Some(((clamped as i64 * 1000) / extent as i64) as u16)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyCode {
    CommandTooLarge,
    InvalidCommand,
    VersionMismatch,
    OutputsRejected,
    LayoutNotPersisted,
    LayoutRejected,
    DaemonStopped,
    InvalidEdgeHint,
    PairingInvalidAddress,
    PairingListenFailed,
    PairingAddressFailed,
    NetworkSetupFailed,
    PairingCodeFailed,
    PairingCodeInvalid,
    PairingConnectFailed,
    PairingConnectTimeout,
    PairingReservedNetwork,
    PeerStoreFailed,
    NetworkJoinFailed,
    PairingFailed,
    PairingHandshakeTimeout,
    PairingCooldown,
    PairingExpired,
    PairingCancelled,
    NotImplemented,
    CaptureSuspended,
    EntryEdgeSuppressed,
    FocusNotLocal,
    NoPeerOnEdge,
    EdgePeerDisconnected,
    NetworkNotActive,
    NoActiveNetwork,
    TopologyMembersMismatch,
    TopologyRejected,
    InvalidSettings,
    SettingsRejected,
    EdgeSuppressed,
    EdgeDeadzone,
    EdgeDwellCancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ReplyCode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
}

impl Reply {
    pub fn ok(message: impl Into<String>, status: Option<Status>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            code: None,
            params: BTreeMap::new(),
            status,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            code: None,
            params: BTreeMap::new(),
            status: None,
        }
    }

    pub fn coded(code: ReplyCode, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            code: Some(code),
            params: BTreeMap::new(),
            status: None,
        }
    }

    pub fn with_param(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }
}

/// Standard greeting command carrying this binary's IPC and app versions.
pub fn hello_command(app_version: &str) -> Command {
    Command::Hello {
        ipc_version: IPC_PROTOCOL_VERSION,
        app_version: app_version.to_owned(),
    }
}

/// Structured refusal for an old or upgraded peer whose control protocol
/// version does not match this daemon.
pub fn version_mismatch_reply(found: Option<u16>) -> Reply {
    let mut reply = Reply::coded(ReplyCode::VersionMismatch, VERSION_MISMATCH_MESSAGE)
        .with_param("expected_ipc_version", IPC_PROTOCOL_VERSION.to_string());
    if let Some(found) = found {
        reply = reply.with_param("found_ipc_version", found.to_string());
    }
    reply
}

/// Snapshot exposed by `limina status`.
fn is_false(value: &bool) -> bool {
    !*value
}

fn default_pointer_scale_milli() -> u16 {
    1000
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseView {
    pub target: String,
    pub source: String,
    pub epoch: u64,
    pub remaining_ms: u64,
    pub policy: String,
    /// `provisional` until the target acknowledges the claim, then `active`.
    /// Absent in payloads produced before the state was exposed.
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectView {
    pub peer: String,
    pub epoch: u32,
    pub reason: String,
}

fn u32_is_zero(value: &u32) -> bool {
    *value == 0
}

fn default_remote_unlock_grace_ms() -> u64 {
    60_000
}

/// Lightweight helper-process health sampled by the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_fds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_handles: Option<u32>,
    #[serde(default)]
    pub collected_at_ms: u64,
}

/// Short-lived passive hint shown after an explicit edge-suppress toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeSuppressNotice {
    pub sequence: u64,
    pub enabled: bool,
    /// Milliseconds remaining at the time this snapshot was produced.
    #[serde(default)]
    pub remaining_ms: u32,
    /// True when the toggle came from remote input on a target node.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote: bool,
}

fn default_edge_suppress_shortcut() -> String {
    "Ctrl+Alt+Shift+Pause".to_owned()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub role: String,
    #[serde(default)]
    pub local_peer_id: String,
    pub mode: String,
    pub lock: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub epoch: u32,
    pub enabled: bool,
    pub connected: bool,
    /// Whether clipboard sharing is enabled on the daemon. Off by default.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clipboard_enabled: bool,
    #[serde(default)]
    pub armed: bool,
    #[serde(default)]
    pub arm_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_revision: Option<u64>,
    /// Pairing/session address this daemon was started with, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_target: Option<String>,
    /// Whether the per-boot input gate is bypassed by `--allow-unenabled`.
    #[serde(default)]
    pub auto_enable: bool,
    /// Whether this daemon permits remote unlock.
    #[serde(default)]
    pub remote_unlock: bool,
    /// Whether the authenticated remote-unlock source continues after unlock.
    #[serde(default)]
    pub remote_unlock_keep_after_unlock: bool,
    /// Post-unlock continuation duration in milliseconds.
    #[serde(default = "default_remote_unlock_grace_ms")]
    pub remote_unlock_grace_ms: u64,
    /// Whether the Windows service may launch its privileged helper.
    #[serde(default)]
    pub allow_admin_windows: bool,
    /// Retained for older status readers; the symmetric node does not use it.
    #[serde(default)]
    pub require_arm: bool,
    #[serde(default)]
    pub seat: String,
    /// Latest helper observation of local physical input devices.
    /// `None` means unknown; `Some(false)` is confidently no keyboard or pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_input_present: Option<bool>,
    /// Paired peers known to the daemon, with live connection state when available.
    #[serde(default)]
    pub peers: Vec<PeerView>,
    /// Most recent version, identity, network, or TLS handshake failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_peer_error: Option<LastPeerError>,
    /// Whether local passive visual cues are enabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub visual_cues: bool,
    /// Most recent passive visual cue for local overlay renderers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_cue: Option<VisualCue>,
    /// Latest helper-process descriptors/handles sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_metrics: Option<HelperMetrics>,
    /// Source-to-target keyboard/button receipt latency percentiles,
    /// measured when the target receives InputApplied before helper apply;
    /// pointer-only/UDP delivery and helper injection latency are excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_latency_p50_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_latency_p99_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub input_latency_samples: u32,
    /// Current local edge graph, when one has been loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutAnnounce>,
    /// Visible warning when reported display geometry no longer matches the layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_warning: Option<String>,
    /// Active network id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_network: Option<String>,
    /// Every stored network, including closed tombstones.
    #[serde(default)]
    pub networks: Vec<NetworkView>,
    /// Network-wide topology for the active network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
    /// Per-node monitor geometry, including peers, for the 2D layout canvas.
    #[serde(default)]
    pub peer_outputs: Vec<PeerOutputs>,
    #[serde(default)]
    pub pairing_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_result: Option<String>,
    #[serde(default)]
    pub blocked_shortcuts: Vec<String>,
    #[serde(default)]
    pub corner_deadzone_px: u16,
    #[serde(default)]
    pub edge_dwell_ms: u64,
    /// Pointer sensitivity in thousandths (1000 = 1.0x).
    #[serde(default = "default_pointer_scale_milli")]
    pub pointer_scale_milli: u16,
    /// Whether edge-triggered switching is temporarily paused on this node.
    /// Pure memory state; never persisted and cleared on recovery/reconnect.
    #[serde(default, skip_serializing_if = "is_false")]
    pub edge_suppressed: bool,
    /// Configured shortcut that explicitly toggles edge-switch suppression.
    #[serde(default = "default_edge_suppress_shortcut")]
    pub edge_suppress_shortcut: String,
    /// Short-lived notice for UI overlays after an explicit toggle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_suppress_notice: Option<EdgeSuppressNotice>,
    #[serde(default)]
    pub presence: String,
    #[serde(default)]
    pub capture: String,
    #[serde(default)]
    pub capture_effective: bool,
    #[serde(default)]
    pub session: String,
    /// Why capture is blocked at a Windows integrity boundary, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_block_reason: Option<String>,
    /// Compatibility projection of the active lease; prefer `outbound`/`inbound`.
    #[serde(default)]
    pub lease: Option<LeaseView>,
    /// Lease this node holds on a remote target.
    #[serde(default)]
    pub outbound: Option<LeaseView>,
    /// Compatibility projection of the first active inbound lease.
    #[serde(default)]
    pub inbound: Option<LeaseView>,
    /// Every active inbound lease, including multiple sources in blend mode.
    #[serde(default)]
    pub inbounds: Vec<LeaseView>,
    #[serde(default)]
    pub reject: Option<RejectView>,
    #[serde(default)]
    pub remote_lock_allowed: bool,
    /// Compatibility view of the active lock-screen input grant.
    #[serde(default)]
    pub lock_grant: bool,
    #[serde(default)]
    pub unlock_grace: String,
    #[serde(default)]
    pub unlock_grace_expires_in_ms: Option<u64>,
    #[serde(default)]
    pub conflict_cooldown_ms: u64,
    #[serde(default)]
    pub conflict_pointer_preempts: bool,
    #[serde(default)]
    pub conflict_mode: String,
    #[serde(default)]
    pub emergency_shortcut: String,
    #[serde(default)]
    pub emergency_single_key: bool,
    #[serde(default)]
    pub emergency_hold_ms: u64,
    #[serde(default)]
    pub emergency_double_tap_ms: u64,
    #[serde(default)]
    pub emergency_allow_inactive: bool,
    #[serde(default)]
    pub emergency_trigger_mode: String,
    #[serde(default)]
    pub emergency_tap_count: u32,
    #[serde(default)]
    pub watchdog_last_action: String,
    #[serde(default)]
    pub watchdog_enabled: bool,
    #[serde(default)]
    pub watchdog_timeout_ms: u64,
    #[serde(default)]
    pub watchdog_threshold: u32,
    /// User-visible local device name, when resolved.
    #[serde(default)]
    pub local_name: Option<String>,
    /// Peer display name confirmed by the signed pairing transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_peer_name: Option<String>,
    /// Peer TLS certificate fingerprint confirmed by pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_peer_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerOutputs {
    pub peer_id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub outputs: Vec<OutputAnnounce>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerView {
    pub peer_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default)]
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkView {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub closed: bool,
    pub membership_epoch: u64,
    pub members: Vec<PeerView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
}

impl NetworkView {
    /// Topology nodes include the local member; peer records do not. Prefer
    /// the graph when it exists so the network list and the device list report
    /// the same membership count.
    pub fn member_count(&self) -> usize {
        self.topology
            .as_ref()
            .map_or(self.members.len(), |topology| topology.nodes.len())
    }
}

/// A pending pairing listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingInfo {
    pub code: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_name: Option<String>,
    /// Unix epoch milliseconds when this one-time code expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    /// Remote IP that connected to the listener, once accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The code is consumed by the first connection attempt.
    #[serde(default = "default_single_use")]
    pub single_use: bool,
}

fn default_single_use() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_layout() -> LayoutAnnounce {
        LayoutAnnounce {
            revision: 1,
            outputs: vec![OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges: vec![limina_proto::LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: limina_proto::PeerId([9; 16]),
                to_output: 0,
            }],
        }
    }

    fn sample_topology() -> TopologyAnnounce {
        TopologyAnnounce {
            revision: 1,
            author: limina_proto::PeerId([1; 16]),
            nodes: vec![limina_proto::TopologyNode {
                peer: limina_proto::PeerId([1; 16]),
                name: "desk".to_owned(),
                x: 0,
                y: 0,

                presence: Default::default(),
            }],
            edges: vec![limina_proto::TopologyEdge {
                from: limina_proto::PeerId([1; 16]),
                side: Side::Right,
                to: limina_proto::PeerId([2; 16]),

                from_output: 0,
                to_output: 0,
            }],
            aligned: false,
        }
    }

    fn round_trip_json<T>(value: &T, golden: &str)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let encoded = serde_json::to_string(value).expect("encode");
        assert_eq!(encoded, golden, "serialized JSON drifted");
        let decoded: T = serde_json::from_str(golden).expect("decode golden JSON");
        assert_eq!(&decoded, value, "golden JSON decoded to another value");
    }

    #[test]
    fn edge_command_round_trips_and_normalizes() {
        let command = Command::Edge {
            output: 0,
            side: "right".to_owned(),
            x: 1920,
            y: 540,
            width: 1920,
            height: 1080,
        };
        assert_eq!(command.side(), Some(Side::Right));
        assert_eq!(command.along(), Some(500));
        let json = serde_json::to_string(&command).expect("encode");
        let decoded: Command = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, command);
    }

    #[test]
    fn invalid_side_and_extent_are_rejected() {
        let command = Command::Edge {
            output: 0,
            side: "diagonal".to_owned(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        assert_eq!(command.side(), None);
        assert_eq!(command.along(), None);
    }

    #[test]
    fn reply_codes_round_trip_without_breaking_legacy_payloads() {
        let reply = Reply::coded(ReplyCode::NoActiveNetwork, "no active network")
            .with_param("network", "home");
        let json = serde_json::to_string(&reply).expect("encode");
        let decoded: Reply = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, reply);
        assert_eq!(decoded.code, Some(ReplyCode::NoActiveNetwork));
        assert_eq!(
            decoded.params.get("network").map(String::as_str),
            Some("home")
        );

        let legacy: Reply =
            serde_json::from_str(r#"{"ok":false,"message":"legacy","status":null}"#)
                .expect("legacy decode");
        assert_eq!(legacy.code, None);
        assert!(legacy.params.is_empty());
        assert_eq!(legacy.message, "legacy");
    }

    #[test]
    fn pairing_intent_models_round_trip_and_default_auto() {
        let auto: Command = serde_json::from_str(r#"{"cmd":"pair_start"}"#)
            .expect("legacy pair_start defaults to Auto");
        assert_eq!(
            auto,
            Command::PairStart {
                listen: None,
                intent: PairingTarget::Auto,
            }
        );
        let command = Command::PairConnect {
            connect: "peer.example:7382".to_owned(),
            code: "12345678".to_owned(),
            name: Some("laptop".to_owned()),
            expected_peer_id: Some(limina_proto::PeerId([3; 16])),
            expected_session_id: Some("session-1".to_owned()),
            intent: PairingTarget::JoinActiveNetwork {
                network_id: "network-1".to_owned(),
            },
        };
        let encoded = serde_json::to_string(&command).expect("encode pair connect");
        let decoded: Command = serde_json::from_str(&encoded).expect("decode pair connect");
        assert_eq!(decoded, command);
    }

    #[test]
    fn pairing_commands_round_trip() {
        for command in [
            Command::PairStart {
                listen: Some("0.0.0.0:7382".to_owned()),
                intent: PairingTarget::Auto,
            },
            Command::PairStart {
                listen: None,
                intent: PairingTarget::Auto,
            },
            Command::PairConnect {
                connect: "peer.example:7382".to_owned(),
                code: "12345678".to_owned(),
                name: Some("laptop".to_owned()),
                expected_peer_id: None,
                expected_session_id: None,
                intent: PairingTarget::Auto,
            },
            Command::PairCancel,
            Command::SetDeviceName {
                name: "Studio".to_owned(),
            },
            Command::FeatureUnavailable {
                feature: "watchdog".to_owned(),
            },
            Command::ReportOutputs {
                outputs: vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            },
            Command::TakeFocus,
            Command::Reconnect,
            Command::Capture { enabled: false },
            Command::Capture { enabled: true },
        ] {
            let json = serde_json::to_string(&command).expect("encode");
            let decoded: Command = serde_json::from_str(&json).expect("decode");
            assert_eq!(decoded, command);
        }
    }

    #[test]
    fn manual_target_commands_round_trip_and_keep_old_payloads() {
        let target = "00112233445566778899aabbccddeeff".to_owned();
        round_trip_json(
            &Command::Operate {
                target: target.clone(),
            },
            &format!(r#"{{"cmd":"operate","target":"{target}"}}"#),
        );
        round_trip_json(&Command::ReleaseTarget, r#"{"cmd":"release_target"}"#);

        // The new variants are additive: earlier payloads still decode.
        assert_eq!(
            serde_json::from_str::<Command>(r#"{"cmd":"take_focus"}"#).expect("take focus"),
            Command::TakeFocus
        );
        assert_eq!(
            serde_json::from_str::<Command>(r#"{"cmd":"capture","enabled":true}"#)
                .expect("capture"),
            Command::Capture { enabled: true }
        );
    }

    #[test]
    fn layout_command_round_trips() {
        let command = Command::Layout {
            announce: limina_proto::LayoutAnnounce {
                revision: 4,
                outputs: vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
                edges: vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: limina_proto::PeerId([3; 16]),
                    to_output: 0,
                }],
            },
        };
        let json = serde_json::to_string(&command).expect("encode");
        let decoded: Command = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, command);
    }

    #[test]
    fn status_round_trips() {
        let reply = Reply::ok(
            "running",
            Some(Status {
                role: "node".to_owned(),
                local_peer_id: "01010101010101010101010101010101".to_owned(),
                mode: "Focus: self".to_owned(),
                lock: "Unlocked".to_owned(),
                peer: Some("01010101010101010101010101010101".to_owned()),
                epoch: 3,
                enabled: true,
                connected: true,
                clipboard_enabled: false,
                armed: false,
                arm_required: true,
                layout_revision: Some(3),
                session_target: Some("192.0.2.20:7381".to_owned()),
                auto_enable: true,
                remote_unlock: true,
                remote_unlock_keep_after_unlock: true,
                remote_unlock_grace_ms: 60_000,
                allow_admin_windows: true,
                visual_cues: true,
                require_arm: true,
                seat: "seat0".to_owned(),
                local_input_present: Some(false),
                peers: vec![PeerView {
                    peer_id: "01010101010101010101010101010101".to_owned(),
                    name: "desk".to_owned(),
                    address: Some("192.0.2.20:7381".to_owned()),
                    connected: true,
                }],
                last_peer_error: None,
                visual_cue: None,
                helper_metrics: None,
                input_latency_p50_ms: None,
                input_latency_p99_ms: None,
                input_latency_samples: 0,
                layout: None,
                layout_warning: None,
                active_network: Some("01010101010101010101010101010101".to_owned()),
                networks: Vec::new(),
                topology: None,
                peer_outputs: Vec::new(),
                pairing_active: true,
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "127.0.0.1:7382".to_owned(),
                    network_id: None,
                    network_name: None,
                    expires_at_unix_ms: None,
                    source: None,
                    single_use: true,
                }),
                pairing_error: None,
                pairing_result: None,
                blocked_shortcuts: vec!["Power".to_owned()],
                corner_deadzone_px: 24,
                edge_dwell_ms: 250,
                pointer_scale_milli: 1500,
                edge_suppress_shortcut: "Ctrl+Alt+Shift+F11".to_owned(),
                edge_suppressed: true,
                edge_suppress_notice: Some(EdgeSuppressNotice {
                    sequence: 4,
                    enabled: true,
                    remaining_ms: 1200,
                    remote: false,
                }),
                local_name: None,
                pairing_peer_name: None,
                pairing_peer_fingerprint: None,
                presence: "left".to_owned(),
                capture: "off".to_owned(),
                capture_effective: false,
                session: "unknown".to_owned(),
                capture_block_reason: None,
                lease: None,
                outbound: None,
                inbound: None,
                inbounds: Vec::new(),
                reject: None,
                remote_lock_allowed: false,
                lock_grant: false,
                unlock_grace: "none".to_owned(),
                unlock_grace_expires_in_ms: None,
                conflict_cooldown_ms: 0,
                conflict_pointer_preempts: false,
                conflict_mode: String::new(),
                emergency_shortcut: String::new(),
                emergency_single_key: false,
                emergency_hold_ms: 0,
                emergency_double_tap_ms: 0,
                emergency_allow_inactive: false,
                emergency_trigger_mode: String::new(),
                emergency_tap_count: 0,
                watchdog_last_action: String::new(),
                watchdog_enabled: false,
                watchdog_timeout_ms: 0,
                watchdog_threshold: 0,
            }),
        );
        let json = serde_json::to_string(&reply).expect("encode");
        let decoded: Reply = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, reply);
    }

    #[test]
    fn status_clipboard_enabled_round_trips_and_defaults_off() {
        let status = Status {
            clipboard_enabled: true,
            ..Status::default()
        };
        let json = serde_json::to_string(&status).expect("encode");
        assert!(json.contains(r#""clipboard_enabled":true"#), "{json}");
        let decoded: Status = serde_json::from_str(&json).expect("decode");
        assert!(decoded.clipboard_enabled);
        let legacy: Status = serde_json::from_str(
            r#"{"role":"node","mode":"Focus","lock":"Unlocked","epoch":0,"enabled":false,"connected":false}"#,
        )
        .expect("legacy decode");
        assert!(!legacy.clipboard_enabled);
        assert!(!Status::default().clipboard_enabled);
    }

    #[test]
    fn layout_announce_json_matches_golden() {
        round_trip_json(
            &sample_layout(),
            concat!(
                r#"{"revision":1,"outputs":[{"id":0,"x":0,"y":0,"width":1920,"height":1080,"#,
                r#""scale_milli":1000,"seat":"seat0"}],"edges":[{"from_output":0,"side":"Right","#,
                r#""to_peer":[9,9,9,9,9,9,9,9,9,9,9,9,9,9,9,9],"to_output":0}]}"#,
            ),
        );
    }

    #[test]
    fn topology_announce_json_matches_golden() {
        round_trip_json(
            &sample_topology(),
            concat!(
                r#"{"revision":1,"author":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"#,
                r#""nodes":[{"peer":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"name":"desk","x":0,"y":0}],"#,
                r#""edges":[{"from":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"side":"Right","#,
                r#""to":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2]}],"aligned":false}"#,
            ),
        );
    }

    #[test]
    fn command_json_matches_golden() {
        let cases = [
            (Command::Status, r#"{"cmd":"status"}"#),
            (
                Command::Edge {
                    output: 1,
                    side: "right".to_owned(),
                    x: 1920,
                    y: 540,
                    width: 1920,
                    height: 1080,
                },
                concat!(
                    r#"{"cmd":"edge","output":1,"side":"right","x":1920,"y":540,"#,
                    r#""width":1920,"height":1080}"#,
                ),
            ),
            (
                Command::PairStart {
                    listen: None,
                    intent: PairingTarget::Auto,
                },
                r#"{"cmd":"pair_start"}"#,
            ),
            (
                Command::PairConnect {
                    connect: "peer.example:7382".to_owned(),
                    code: "12345678".to_owned(),
                    name: None,
                    expected_peer_id: None,
                    expected_session_id: None,
                    intent: PairingTarget::Auto,
                },
                r#"{"cmd":"pair_connect","connect":"peer.example:7382","code":"12345678"}"#,
            ),
            (
                Command::NetworkCreate { name: None },
                r#"{"cmd":"network_create","name":null}"#,
            ),
            (
                Command::NetworkRename {
                    id: "net-1".to_owned(),
                    name: "Home".to_owned(),
                },
                r#"{"cmd":"network_rename","id":"net-1","name":"Home"}"#,
            ),
            (
                Command::Layout {
                    announce: sample_layout(),
                },
                concat!(
                    r#"{"cmd":"layout","announce":{"revision":1,"outputs":[{"id":0,"x":0,"y":0,"#,
                    r#""width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"}],"#,
                    r#""edges":[{"from_output":0,"side":"Right","#,
                    r#""to_peer":[9,9,9,9,9,9,9,9,9,9,9,9,9,9,9,9],"to_output":0}]}}"#,
                ),
            ),
            (
                Command::SetTopology {
                    topology: sample_topology(),
                    expected_network_id: None,
                    expected_revision: None,
                },
                concat!(
                    r#"{"cmd":"set_topology","topology":{"revision":1,"#,
                    r#""author":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"#,
                    r#""nodes":[{"peer":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"name":"desk","x":0,"y":0}],"#,
                    r#""edges":[{"from":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"side":"Right","#,
                    r#""to":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2]}],"aligned":false}}"#,
                ),
            ),
            (
                Command::SetTopology {
                    topology: sample_topology(),
                    expected_network_id: Some("net-1".to_owned()),
                    expected_revision: Some(7),
                },
                concat!(
                    r#"{"cmd":"set_topology","topology":{"revision":1,"#,
                    r#""author":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"#,
                    r#""nodes":[{"peer":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"name":"desk","x":0,"y":0}],"#,
                    r#""edges":[{"from":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"side":"Right","#,
                    r#""to":[2,2,2,2,2,2,2,2,2,2,2,2,2,2,2,2]}],"aligned":false},"#,
                    r#""expected_network_id":"net-1","expected_revision":7}"#,
                ),
            ),
        ];
        for (command, golden) in cases {
            round_trip_json(&command, golden);
        }
    }

    #[test]
    fn reply_json_matches_golden() {
        round_trip_json(&Reply::ok("done", None), r#"{"ok":true,"message":"done"}"#);
        round_trip_json(
            &Reply::coded(ReplyCode::NoActiveNetwork, "no active network")
                .with_param("network", "home"),
            concat!(
                r#"{"ok":false,"message":"no active network","code":"no_active_network","#,
                r#""params":{"network":"home"}}"#,
            ),
        );

        let status = Status {
            role: "node".to_owned(),
            mode: "Focus: self".to_owned(),
            lock: "Unlocked".to_owned(),
            epoch: 3,
            enabled: true,
            connected: true,
            pointer_scale_milli: 1000,
            remote_unlock_grace_ms: 60_000,
            ..Status::default()
        };
        round_trip_json(
            &Reply::ok("running", Some(status)),
            concat!(
                r#"{"ok":true,"message":"running","status":{"role":"node","local_peer_id":"","#,
                r#""mode":"Focus: self","lock":"Unlocked","epoch":3,"enabled":true,"connected":true,"#,
                r#""armed":false,"arm_required":false,"auto_enable":false,"remote_unlock":false,"#,
                r#""remote_unlock_keep_after_unlock":false,"remote_unlock_grace_ms":60000,"allow_admin_windows":false,"#,
                r#""require_arm":false,"seat":"","peers":[],"networks":[],"peer_outputs":[],"#,
                r#""pairing_active":false,"blocked_shortcuts":[],"corner_deadzone_px":0,"#,
                r#""edge_dwell_ms":0,"pointer_scale_milli":1000,"edge_suppress_shortcut":"","#,
                r#""presence":"","capture":"","capture_effective":false,"session":"","lease":null,"#,
                r#""outbound":null,"inbound":null,"inbounds":[],"reject":null,"#,
                r#""remote_lock_allowed":false,"lock_grant":false,"unlock_grace":"","#,
                r#""unlock_grace_expires_in_ms":null,"#,
                r#""conflict_cooldown_ms":0,"conflict_pointer_preempts":false,"conflict_mode":"","#,
                r#""emergency_shortcut":"","emergency_single_key":false,"emergency_hold_ms":0,"#,
                r#""emergency_double_tap_ms":0,"emergency_allow_inactive":false,"#,
                r#""emergency_trigger_mode":"","emergency_tap_count":0,"#,
                r#""watchdog_last_action":"","watchdog_enabled":false,"#,
                r#""watchdog_timeout_ms":0,"watchdog_threshold":0,"local_name":null}}"#,
            ),
        );
    }

    #[test]
    fn settings_update_round_trips_with_partial_fields() {
        let command = Command::UpdateSettings {
            patch: SettingsPatch {
                blocked_shortcuts: Some(vec!["Super+L".to_owned()]),
                corner_deadzone_px: Some(24),
                edge_dwell_ms: Some(250),
                pointer_scale_milli: Some(1250),
                edge_suppress_shortcut: Some("Ctrl+Alt+Shift+F11".to_owned()),
                remote_unlock: Some(true),
                remote_unlock_grace_ms: Some(60_000),
                remote_unlock_keep_after_unlock: Some(true),
                allow_admin_windows: Some(false),
                visual_cues: None,
                remote_sas: None,
                emergency_shortcut: Some("Ctrl+Alt+Shift+F12".to_owned()),
                emergency_single_key: Some(false),
                emergency_hold_ms: Some(1200),
                emergency_double_tap_ms: Some(350),
                emergency_allow_inactive: None,
                emergency_trigger_mode: None,
                emergency_tap_count: None,
                watchdog_enabled: Some(true),
                watchdog_timeout_ms: Some(3000),
                watchdog_threshold: Some(3),
                conflict_cooldown_ms: Some(1500),
                conflict_pointer_preempts: Some(false),
                conflict_mode: Some("blend".to_owned()),
            },
        };
        round_trip_json(
            &command,
            r#"{"cmd":"update_settings","patch":{"blocked_shortcuts":["Super+L"],"corner_deadzone_px":24,"edge_dwell_ms":250,"pointer_scale_milli":1250,"edge_suppress_shortcut":"Ctrl+Alt+Shift+F11","remote_unlock":true,"remote_unlock_grace_ms":60000,"remote_unlock_keep_after_unlock":true,"allow_admin_windows":false,"emergency_shortcut":"Ctrl+Alt+Shift+F12","emergency_single_key":false,"emergency_hold_ms":1200,"emergency_double_tap_ms":350,"watchdog_enabled":true,"watchdog_timeout_ms":3000,"watchdog_threshold":3,"conflict_cooldown_ms":1500,"conflict_pointer_preempts":false,"conflict_mode":"blend"}}"#,
        );
        let minimal: Command = serde_json::from_str(r#"{"cmd":"update_settings","patch":{}}"#)
            .expect("empty settings patch");
        assert_eq!(
            minimal,
            Command::UpdateSettings {
                patch: SettingsPatch::default()
            }
        );
    }

    #[test]
    fn edge_cancel_round_trips() {
        round_trip_json(&Command::EdgeCancel, r#"{"cmd":"edge_cancel"}"#);
    }

    #[test]
    fn legacy_edge_command_defaults_output_channel() {
        let command: Command = serde_json::from_str(
            r#"{"cmd":"edge","side":"left","x":0,"y":25,"width":100,"height":100}"#,
        )
        .expect("legacy edge decode");
        assert_eq!(
            command,
            Command::Edge {
                output: 0,
                side: "left".to_owned(),
                x: 0,
                y: 25,
                width: 100,
                height: 100,
            }
        );
        assert_eq!(command.along(), Some(250));
    }

    #[test]
    fn legacy_pair_commands_default_optional_fields() {
        let start: Command =
            serde_json::from_str(r#"{"cmd":"pair_start"}"#).expect("legacy pair_start decode");
        assert_eq!(
            start,
            Command::PairStart {
                listen: None,
                intent: PairingTarget::Auto,
            }
        );

        let connect: Command = serde_json::from_str(
            r#"{"cmd":"pair_connect","connect":"peer.example:7382","code":"12345678"}"#,
        )
        .expect("legacy pair_connect decode");
        assert_eq!(
            connect,
            Command::PairConnect {
                connect: "peer.example:7382".to_owned(),
                code: "12345678".to_owned(),
                name: None,
                expected_peer_id: None,
                expected_session_id: None,
                intent: PairingTarget::Auto,
            }
        );

        let create: Command = serde_json::from_str(r#"{"cmd":"network_create"}"#)
            .expect("legacy network_create decode");
        assert_eq!(create, Command::NetworkCreate { name: None });
    }

    #[test]
    fn legacy_reply_payload_defaults_code_params_and_status() {
        let reply: Reply =
            serde_json::from_str(r#"{"ok":true,"message":"done"}"#).expect("legacy reply decode");
        assert_eq!(reply, Reply::ok("done", None));
        assert_eq!(reply.code, None);
        assert!(reply.params.is_empty());
        assert_eq!(reply.status, None);
    }

    #[test]
    fn lease_view_state_round_trips_with_exact_json() {
        round_trip_json(
            &LeaseView {
                target: "02020202020202020202020202020202".to_owned(),
                source: "01010101010101010101010101010101".to_owned(),
                epoch: 7,
                remaining_ms: 3_800,
                policy: "local_priority".to_owned(),
                state: Some("provisional".to_owned()),
            },
            concat!(
                r#"{"target":"02020202020202020202020202020202","#,
                r#""source":"01010101010101010101010101010101","epoch":7,"#,
                r#""remaining_ms":3800,"policy":"local_priority","state":"provisional"}"#,
            ),
        );
    }

    #[test]
    fn legacy_status_payload_defaults_newer_fields() {
        let reply: Reply = serde_json::from_str(
            r#"{"ok":true,"message":"running","status":{"role":"node","mode":"Focus: self","lock":"Unlocked","epoch":3,"enabled":true,"connected":true,"outbound":{"target":"02020202020202020202020202020202","source":"01010101010101010101010101010101","epoch":3,"remaining_ms":1500,"policy":"local_priority"}}}"#,
        )
        .expect("legacy status decode");
        let status = reply.status.expect("status present");
        assert_eq!(status.role, "node");
        assert_eq!(status.local_peer_id, "");
        assert_eq!(status.mode, "Focus: self");
        assert_eq!(status.lock, "Unlocked");
        assert_eq!(status.peer, None);
        assert_eq!(status.epoch, 3);
        assert!(status.enabled);
        assert!(status.connected);
        assert!(!status.armed);
        assert!(!status.arm_required);
        assert_eq!(status.layout_revision, None);
        assert_eq!(status.session_target, None);
        assert!(!status.auto_enable);
        assert!(!status.remote_unlock);
        assert!(!status.remote_unlock_keep_after_unlock);
        assert!(!status.require_arm);
        assert_eq!(status.seat, "");
        assert!(status.peers.is_empty());
        assert_eq!(status.layout, None);
        assert_eq!(status.active_network, None);
        assert!(status.networks.is_empty());
        assert_eq!(status.topology, None);
        assert!(status.peer_outputs.is_empty());
        assert!(!status.pairing_active);
        assert_eq!(status.pairing, None);
        assert_eq!(status.pairing_error, None);
        assert_eq!(status.pairing_result, None);
        assert_eq!(status.lease, None);
        let outbound = status.outbound.expect("legacy outbound lease");
        assert_eq!(outbound.epoch, 3);
        assert_eq!(outbound.state, None);
        assert_eq!(status.inbound, None);
        assert_eq!(status.reject, None);
    }

    #[test]
    fn legacy_peer_outputs_and_pairing_default_optional_fields() {
        let outputs: PeerOutputs =
            serde_json::from_str(r#"{"peer_id":"01010101010101010101010101010101"}"#)
                .expect("legacy peer outputs decode");
        assert_eq!(outputs.revision, 0);
        assert!(outputs.outputs.is_empty());

        let pairing: PairingInfo =
            serde_json::from_str(r#"{"code":"12345678","address":"127.0.0.1:7382"}"#)
                .expect("legacy pairing decode");
        assert_eq!(pairing.network_id, None);
        assert_eq!(pairing.network_name, None);
    }

    #[test]
    fn set_topology_guard_fields_are_optional_and_round_trip() {
        let topology = sample_topology();
        let legacy_json = serde_json::json!({"cmd": "set_topology", "topology": &topology});
        let legacy: Command =
            serde_json::from_value(legacy_json).expect("legacy set_topology decode");
        assert_eq!(
            legacy,
            Command::SetTopology {
                topology: topology.clone(),
                expected_network_id: None,
                expected_revision: None,
            }
        );
        let guarded_json = serde_json::json!({
            "cmd": "set_topology",
            "topology": &topology,
            "expected_network_id": "net-1",
            "expected_revision": 7,
        });
        let guarded: Command =
            serde_json::from_value(guarded_json).expect("guarded set_topology decode");
        assert_eq!(
            guarded,
            Command::SetTopology {
                topology,
                expected_network_id: Some("net-1".to_owned()),
                expected_revision: Some(7),
            }
        );
    }

    #[test]
    fn legacy_layout_and_topology_payloads_default_optional_fields() {
        let layout: LayoutAnnounce = serde_json::from_str(
            r#"{"revision":2,"outputs":[{"id":1,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"}],"edges":[]}"#,
        )
        .expect("legacy layout decode");
        assert_eq!(layout.outputs[0].x, 0);
        assert_eq!(layout.outputs[0].y, 0);

        let topology: TopologyAnnounce = serde_json::from_str(
            r#"{"revision":1,"author":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"nodes":[{"peer":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"name":"desk"}],"edges":[]}"#,
        )
        .expect("legacy topology decode");
        assert_eq!(topology.nodes[0].x, 0);
        assert_eq!(topology.nodes[0].y, 0);
        assert!(!topology.aligned);
    }

    #[test]
    fn network_view_member_count_prefers_topology_nodes() {
        let mut topology = sample_topology();
        topology.nodes.push(limina_proto::TopologyNode {
            peer: limina_proto::PeerId([2; 16]),
            name: "laptop".to_owned(),
            x: 1920,
            y: 0,
            presence: Default::default(),
        });
        let view = NetworkView {
            id: "network".to_owned(),
            name: "home".to_owned(),
            active: true,
            closed: false,
            membership_epoch: 1,
            members: vec![PeerView {
                peer_id: "02020202020202020202020202020202".to_owned(),
                name: "laptop".to_owned(),
                address: None,
                connected: true,
            }],
            topology: Some(topology),
        };
        assert_eq!(view.member_count(), 2);
    }

    #[test]
    fn default_control_socket_prefers_explicit_override() {
        let override_path = std::ffi::OsString::from("/tmp/limina-control.sock");
        let runtime = std::ffi::OsString::from("/run/user/1000");
        assert_eq!(
            default_control_socket_with(Some(override_path), Some(runtime), true),
            Some(PathBuf::from("/tmp/limina-control.sock"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_control_socket_uses_system_then_runtime_dir() {
        let runtime = std::ffi::OsString::from("/run/user/1000");
        assert_eq!(
            default_control_socket_with(None, Some(runtime.clone()), true),
            Some(PathBuf::from("/run/limina/control.sock"))
        );
        assert_eq!(
            default_control_socket_with(None, Some(runtime), false),
            Some(PathBuf::from("/run/user/1000/limina/control.sock"))
        );
        assert_eq!(default_control_socket_with(None, None, false), None);
    }

    #[cfg(windows)]
    #[test]
    fn default_control_socket_uses_named_pipe() {
        assert_eq!(
            default_control_socket_with(None, None, false),
            Some(PathBuf::from(crate::WINDOWS_PIPE_PATH))
        );
    }
}
