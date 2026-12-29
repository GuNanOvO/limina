//! JSON-line control protocol and transport shared by the daemon, CLI, and bridge.

#![deny(unsafe_code)]

use limina_proto::{
    ActionHotkeyBinding, CLIPBOARD_AUTO_FILE_MIB_DEFAULT, CLIPBOARD_MAX_FILE_MIB_DEFAULT,
    ClipboardAnnounce, ClipboardMode, ClipboardRevoke, FileOfferSummary, LastPeerError,
    LayoutAnnounce, OutputAnnounce, PeerId, SeamKey, Side, TopologyAnnounce,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Version of the daemon/client control protocol. Clients send
/// [`Command::Hello`] before any operational command on every new connection.
pub const IPC_PROTOCOL_VERSION: u16 = 9;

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
    CLIPBOARD_WORKER_DUPLICATE_EXIT_CODE, HelperJob, SessionHelper, active_session_id,
    active_sessions, bind_current_user, bind_system_only, current_session_id, process_alive,
    process_is_elevated, process_is_local_system, resolve_default_control_socket,
    send_clipboard_shutdown, session_locked, spawn_privileged_session_helper, spawn_session_helper,
    terminate_process,
};
#[cfg(windows)]
pub use transport::{connect_privileged, connect_user, verify_authenticode};
pub use visual::{
    VISUAL_CUE_BLUE, VISUAL_CUE_GREEN, VISUAL_CUE_RED, VISUAL_EDGE_FLASH_MS, VISUAL_EDGE_THICKNESS,
    VISUAL_RING_MS, VISUAL_RING_RADIUS, VISUAL_RING_STROKE, VisualCue, VisualCueKind, VisualRect,
    cue_alpha, edge_flash_rect, edge_point, ring_radius,
};

/// Resolve the daemon control endpoint. `LIMINA_CONTROL_SOCKET` overrides
/// everything. On Unix the dedicated `limina` system daemon uses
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
    // Packages install vendor units under /usr/lib; source installs use /etc.
    std::path::Path::new("/run/limina/control.sock").exists()
        || std::path::Path::new("/usr/lib/systemd/system/limina-system.service").exists()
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

/// UI-facing progress for one active clipboard file transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardTransferView {
    pub transfer_id: [u8; 16],
    pub peer_id: PeerId,
    pub offer_id: [u8; 16],
    pub receiving: bool,
    pub percent: u8,
    pub cancellable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub completed: bool,
    /// Smoothed recent transfer rate in bytes per second, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_per_second: Option<u64>,
    /// Bounded top-level names of the files being transferred.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

/// Pending large-file/folder offer reported by the local clipboard worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPendingOfferView {
    pub offer_id: [u8; 16],
    pub peer_id: PeerId,
    pub peer_name: String,
    pub entries: u32,
    pub total_bytes: u64,
    pub skipped_symlinks: u32,
    /// Bounded top-level display names for identifying the offer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

/// A pending explicit file/folder offer awaiting local acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDirectOffer {
    pub offer_id: [u8; 16],
    pub peer_id: PeerId,
    pub peer_name: String,
    #[serde(default)]
    pub entries: u32,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub skipped_symlinks: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

/// A clipboard event streamed to a subscribed clipboard worker connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ClipboardEvent {
    /// Remote clipboard metadata announcement.
    RemoteAnnounce { announce: ClipboardAnnounce },
    /// Remote clipboard offer was revoked or the gate/policy closed.
    RemoteRevoke { revoke: ClipboardRevoke },
    /// Local serving proxy request for an inbound remote Lane 3/4 stream.
    BulkServeRequest {
        transfer_id: [u8; 16],
        peer_id: PeerId,
        offer_id: [u8; 16],
        lane: u8,
        meta_cbor: Vec<u8>,
        #[serde(default)]
        lz4_allowed: bool,
    },
    /// The daemon accepted a pending large-file offer for transfer.
    OfferAccepted { offer_id: [u8; 16] },
    /// The daemon declined a pending large-file offer.
    OfferDeclined { offer_id: [u8; 16] },
    /// The daemon cancelled one active clipboard transfer.
    TransferCancelled { transfer_id: [u8; 16] },
    /// Graceful stop notification for clipboard workers.
    Shutdown,
}

/// Events streamed to an explicit direct-file sender subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DirectFileEvent {
    Decision {
        offer_id: [u8; 16],
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    ServeStream {
        transfer_id: [u8; 16],
        offer_id: [u8; 16],
        lane: u8,
        meta_cbor: Vec<u8>,
        #[serde(default)]
        lz4_allowed: bool,
    },
    StreamFinished {
        transfer_id: [u8; 16],
        #[serde(default)]
        ok: bool,
    },
    TransferCancelled {
        transfer_id: [u8; 16],
    },
    Shutdown,
}

/// Events streamed to a local receiver subscription for explicit file offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DirectFileReceiveEvent {
    Offer { offer: PendingDirectOffer },
    Revoke { offer_id: [u8; 16] },
    DownloadGranted { offer: PendingDirectOffer },
    Shutdown,
}

/// Direction of an `OpenBulkStream` data connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BulkStreamRole {
    /// Pull a Lane 3/4 response from a remote peer.
    FetchFromPeer {
        peer_id: PeerId,
        offer_id: [u8; 16],
        lane: u8,
        meta_cbor: Vec<u8>,
    },
    /// Serve a local clipboard/file offer for an inbound remote Lane 3/4 stream.
    ServeOffer { offer_id: [u8; 16] },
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
#[allow(clippy::large_enum_variant)]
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
    /// Pin a paired device to a fixed connection address; `None` or an empty
    /// address clears the pin. Persisted in the local peer store.
    SetPeerPinnedAddress {
        peer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<String>,
    },
    /// Temporarily leave the active network without dropping membership.
    Away,
    /// Return from Away to the active network.
    ResumeNetwork,
    /// Replace the active network's topology with compare-and-swap guards.
    /// The daemon stamps the author.
    SetTopology {
        topology: TopologyAnnounce,
        expected_network_id: String,
        expected_revision: u64,
    },
    /// Current monitor topology reported by the compositor.
    ReportOutputs {
        outputs: Vec<OutputAnnounce>,
    },
    /// Desktop touchpad preferences read by the session bridge.
    ReportTouchpadPrefs {
        tap_to_click: bool,
        natural_scroll: bool,
    },
    /// Cursor is within the approach zone of an outer edge. The daemon may
    /// open local device handles, but must not grab or forward input yet.
    EdgePrepare,
    /// Cursor left the outer-edge zone before an edge dwell elapsed.
    EdgeCancel,
    /// Cursor hint from the KWin bridge. Coordinates are relative to the
    /// active output.
    Edge {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Updated cursor position along an edge whose push barrier or dwell is
    /// still pending. The daemon commits the crossing with this final
    /// coordinate instead of the first edge-contact coordinate.
    EdgePosition {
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
    /// Release every active lease and local capture without stopping the
    /// daemon. Used before an external service stop so a failed stop cannot
    /// leave an input grab behind.
    PrepareQuit,
    /// Stop helper capture and exit the daemon and helper cleanly.
    Shutdown,
    /// Stream authoritative status snapshots after the acknowledgement. The
    /// initial snapshot is carried in the acknowledgement's `status` field.
    StatusSubscribe,
    /// Stream remote clipboard events to the local clipboard worker. The
    /// connection becomes a subscription after the acknowledgement.
    ClipboardSubscribe,
    /// Local clipboard worker reports a fresh local offer announcement.
    ClipboardAnnounce {
        announce: ClipboardAnnounce,
    },
    /// Local clipboard worker withdraws its local announcement.
    ClipboardRevoke {
        revoke: ClipboardRevoke,
    },
    /// Local clipboard worker reports or clears a large-file pending offer.
    ClipboardPendingOffer {
        pending: Option<ClipboardPendingOfferView>,
    },
    /// Accept a possibly latest pending large-file offer.
    ClipboardAcceptOffer {
        offer_id: Option<[u8; 16]>,
    },
    /// Decline a possibly latest pending large-file offer.
    ClipboardDeclineOffer {
        offer_id: Option<[u8; 16]>,
    },
    /// Local clipboard worker reports active transfer progress.
    ClipboardTransferProgress {
        progress: Option<ClipboardTransferView>,
    },
    /// Register a sender subscription for an explicit direct file/folder
    /// offer. The connection becomes a sender event stream after the ack.
    DirectFileOfferSubscribe {
        target_peer: String,
        offer_id: [u8; 16],
        file_summary: FileOfferSummary,
    },
    /// Stream explicit direct-file offers and download grants to a local
    /// receiver worker independently of clipboard mode.
    DirectFileReceiveSubscribe,
    /// Accept or decline a pending explicit direct-file offer.
    RespondDirectFileOffer {
        offer_id: [u8; 16],
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Upgrade this control connection into a self-delimited binary stream
    /// after the daemon acknowledges the command.
    OpenBulkStream {
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    },
    /// Abort an in-flight bulk transfer and release its stream resources.
    CancelTransfer {
        transfer_id: [u8; 16],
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
    /// Open a network-wide calibration session for every online output.
    CalibrationOpen {
        session: u64,
    },
    /// Edit the submitting peer's own side of one seam. `start` and `end` are
    /// normalized 0..=1000 along the local edge. `revision` is the
    /// submitting peer's monotonic revision for its side of this seam.
    CalibrationDraft {
        session: u64,
        seam: SeamKey,
        start: u16,
        end: u16,
        revision: u64,
    },
    /// Report actual pointer movement on one local output while calibration
    /// is active. Coordinates are normalized 0..=1000.
    CalibrationPointer {
        session: u64,
        output: u16,
        x_norm: u16,
        y_norm: u16,
    },
    /// Temporarily suppress edge switching while a calibration handle is
    /// being dragged. This is transient and never persisted.
    CalibrationGesture {
        session: u64,
        dragging: bool,
    },
    /// Ask the session opener to save, reset, or cancel the shared draft.
    CalibrationAction {
        session: u64,
        action: String,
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
    /// Explicitly enter or leave transient relative/game pointer mode.
    SetGameMode {
        enabled: bool,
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
    /// Outward raw displacement before an edge crossing: 0 (off), 60
    /// (medium), or 120 (strong).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_push_px: Option<u16>,
    /// Pointer sensitivity in thousandths (1000 = 1.0x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_scale_milli: Option<u16>,
    /// Per-source pointer speed overrides keyed by source peer hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_pointer_scales: Option<std::collections::BTreeMap<String, u16>>,
    /// Per-target scroll speed overrides in thousandths (1000 = 1.0x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_scroll_scales: Option<std::collections::BTreeMap<String, u16>>,
    /// Per-target natural-scroll inversion keyed by target peer hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_natural_scroll: Option<std::collections::BTreeMap<String, bool>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_suppress_shortcut: Option<String>,
    /// Local physical action hotkey bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_hotkeys: Option<Vec<ActionHotkeyBinding>>,
    /// Allow the current focus owner to inject input into this target user's
    /// locked session. Local-only and off by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_unlock: Option<bool>,
    /// Allow the Windows service to launch its privileged helper. Local-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_admin_windows: Option<bool>,
    /// Enable passive visual edge/entry cues. Local-only and off by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_cues: Option<bool>,
    /// Shake the local pointer to locate it on the active screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shake_to_locate: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_mode: Option<ClipboardMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_auto_file_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_max_file_mib: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prevent_sleep_while_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_edge_while_modifier_held: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_third_party_injected_input: Option<bool>,
    /// Enable Linux touchpad capture translation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_linux_touchpad: Option<bool>,
}

impl Command {
    pub fn side(&self) -> Option<Side> {
        match self {
            Self::Edge { side, .. } | Self::EdgePosition { side, .. } => match side.as_str() {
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
            Self::Edge { output, .. } | Self::EdgePosition { output, .. } => *output,
            _ => 0,
        }
    }

    /// Raw output-relative coordinate along the reported edge, preserving the
    /// exact crossing position for aligned layouts.
    pub fn position(&self) -> Option<i32> {
        match self {
            Self::Edge {
                side,
                x,
                y,
                width,
                height,
                ..
            }
            | Self::EdgePosition {
                side,
                x,
                y,
                width,
                height,
                ..
            } => match side.as_str() {
                "left" | "right" if *height > 0 => Some(*y),
                "top" | "bottom" if *width > 0 => Some(*x),
                _ => None,
            },
            _ => None,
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
            }
            | Self::EdgePosition {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseView {
    pub target: String,
    pub source: String,
    pub epoch: u64,
    pub remaining_ms: u64,
    pub policy: String,
    /// `provisional` until the target acknowledges the claim, then `active`.
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectView {
    pub peer: String,
    pub epoch: u64,
    pub reason: String,
}

fn u32_is_zero(value: &u32) -> bool {
    *value == 0
}

/// Lightweight helper-process health sampled by the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_fds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_handles: Option<u32>,
    pub collected_at_ms: u64,
}

/// Short-lived passive hint shown after an explicit edge-suppress toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeSuppressNotice {
    pub sequence: u64,
    pub enabled: bool,
    /// Milliseconds remaining at the time this snapshot was produced.
    pub remaining_ms: u32,
    /// True when the toggle came from remote input on a target node.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote: bool,
}

/// Structured diagnostics for the most recent rejected membership snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSyncError {
    /// Stable rejection category such as `certificate`, `topology`, or `membership`.
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
    /// Human-readable rejection detail for diagnostics.
    pub detail: String,
    pub timestamp_ms: u64,
}

/// One seam draft in the authoritative calibration session table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationSeamDraftView {
    pub seam_key: SeamKey,
    /// Range on the canonical first endpoint's side, normalized 0..=1000.
    pub u0: u16,
    pub u1: u16,
    /// Range on the canonical second endpoint's side, normalized 0..=1000.
    pub v0: u16,
    pub v1: u16,
    /// Revision of the local agent's currently owned side when this status
    /// belongs to an endpoint; otherwise the highest side revision.
    #[serde(default)]
    pub seq: u64,
}

/// Network-wide calibration session and full active draft table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationSessionView {
    pub session_id: u64,
    pub opened_by: String,
    pub network: String,
    #[serde(default)]
    pub drafts: Vec<CalibrationSeamDraftView>,
    #[serde(default)]
    pub pointer: Option<CalibrationPointerView>,
}

/// Network-wide active pointer position, normalized per output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationPointerView {
    pub peer: String,
    pub output: u16,
    pub x_norm: u16,
    pub y_norm: u16,
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationErrorView {
    Conflict,
    InvalidRange,
    StaleRevision,
    TableFull,
    GeometryUnavailable,
    NotOwner,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub local_peer_id: String,
    pub mode: String,
    pub lock: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub epoch: u32,
    pub enabled: bool,
    pub connected: bool,
    /// Actual bound mesh QUIC UDP listen port (may differ from 29381 after
    /// fallback to 29384..=29390 or an ephemeral port).
    #[serde(default)]
    pub listen_port: u16,
    /// Default port that was unavailable when `listen_port` fell back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_fallback_from: Option<u16>,
    /// Effective clipboard mode after the hard-disable override.
    #[serde(default)]
    pub clipboard_mode: ClipboardMode,
    /// Derived convenience flag: effective mode is not Off.
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    /// Automatic file pull threshold in MiB (0 means confirm all files).
    #[serde(default = "default_clipboard_auto_file_mib")]
    pub clipboard_auto_file_mib: u32,
    /// Maximum single-transfer file size in MiB.
    #[serde(default = "default_clipboard_max_file_mib")]
    pub clipboard_max_file_mib: u32,
    /// Whether `--no-clipboard` hard-disabled clipboard sharing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clipboard_hard_disabled: bool,
    /// Pending large-file/folder offer awaiting local confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_pending_offer: Option<ClipboardPendingOfferView>,
    /// Active clipboard transfer progress, when one is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_transfer: Option<ClipboardTransferView>,
    /// Pending explicit file/folder offers awaiting local acceptance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_direct_offers: Vec<PendingDirectOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_revision: Option<u64>,
    /// Whether this daemon permits remote unlock.
    pub remote_unlock: bool,
    /// Whether the Windows service may launch its privileged helper.
    pub allow_admin_windows: bool,
    pub seat: String,
    /// Latest helper observation of local physical input devices.
    /// `None` means unknown; `Some(false)` is confidently no keyboard or pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_input_present: Option<bool>,
    /// Paired peers known to the daemon, with live connection state when available.
    pub peers: Vec<PeerView>,
    /// Most recent version, identity, network, or TLS handshake failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_peer_error: Option<LastPeerError>,
    /// Most recent rejected membership snapshot with sender and reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_sync_error: Option<NetworkSyncError>,
    /// Whether local passive visual cues are enabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub visual_cues: bool,
    /// Whether shaking the local pointer locates it on screen.
    #[serde(default = "default_true")]
    pub shake_to_locate: bool,
    /// Most recent passive visual cue for local overlay renderers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_cue: Option<VisualCue>,
    /// Authoritative network-wide seam calibration session, including all
    /// active draft ranges and the unique active pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_session: Option<CalibrationSessionView>,
    /// Last failed calibration save/commit, shown by the editor overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_error: Option<CalibrationErrorView>,
    /// Latest helper-process descriptors/handles sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_metrics: Option<HelperMetrics>,
    /// Source-to-target keyboard/button receipt latency percentiles,
    /// measured when the target receives InputApplied before helper apply;
    /// pointer-only Lane 0 delivery and helper injection latency are excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_latency_p50_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_latency_p99_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub input_latency_samples: u32,
    /// Latest session-level Ping/Pong SRTT and RTTVAR for the active peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_rttvar_ms: Option<u32>,
    /// Current adaptive outbound pointer pacing window in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_window_us: Option<u32>,
    /// Current adaptive outbound pointer packet rate in packets per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer_rate_pps: Option<u32>,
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
    pub networks: Vec<NetworkView>,
    /// Network-wide topology for the active network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<TopologyAnnounce>,
    /// Per-node monitor geometry, including peers, for the 2D layout canvas.
    pub peer_outputs: Vec<PeerOutputs>,
    pub pairing_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_result: Option<String>,
    pub blocked_shortcuts: Vec<String>,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    /// Outward raw displacement before an edge crossing: 0 (off), 60
    /// (medium), or 120 (strong).
    #[serde(default)]
    pub edge_push_px: u16,
    /// Pointer sensitivity in thousandths (1000 = 1.0x).
    pub pointer_scale_milli: u16,
    /// Per-source pointer speed overrides keyed by source peer hex.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_pointer_scales: std::collections::BTreeMap<String, u16>,
    /// Per-target scroll speed overrides in thousandths (1000 = 1.0x).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_scroll_scales: std::collections::BTreeMap<String, u16>,
    /// Per-target natural-scroll inversion keyed by target peer hex.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_natural_scroll: std::collections::BTreeMap<String, bool>,
    /// Whether edge-triggered switching is temporarily paused on this node.
    /// Pure memory state; never persisted and cleared on recovery/reconnect.
    #[serde(default, skip_serializing_if = "is_false")]
    pub edge_suppressed: bool,
    /// Configured shortcut that explicitly toggles edge-switch suppression.
    pub edge_suppress_shortcut: String,
    /// Short-lived notice for UI overlays after an explicit toggle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_suppress_notice: Option<EdgeSuppressNotice>,
    /// Local physical action hotkey bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_hotkeys: Vec<ActionHotkeyBinding>,
    /// Whether transient relative/game pointer mode is active.
    #[serde(default, skip_serializing_if = "is_false")]
    pub game_mode_active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pause_edge_while_modifier_held: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub inhibit_idle_active: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ignore_third_party_injected_input: bool,
    /// Whether Linux touchpad capture translation is enabled.
    #[serde(default = "default_true")]
    pub capture_linux_touchpad: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub rdp_session_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_conflict_warning: Option<String>,
    pub presence: String,
    pub capture: String,
    pub capture_effective: bool,
    pub session: String,
    /// Why capture is blocked at a Windows integrity boundary, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_block_reason: Option<String>,
    /// Lease this node holds on a remote target.
    pub outbound: Option<LeaseView>,
    /// Every active inbound lease, including multiple sources in blend mode.
    pub inbounds: Vec<LeaseView>,
    pub reject: Option<RejectView>,
    pub remote_lock_allowed: bool,
    pub conflict_cooldown_ms: u64,
    pub conflict_pointer_preempts: bool,
    pub conflict_mode: String,
    pub emergency_shortcut: String,
    pub emergency_single_key: bool,
    pub emergency_hold_ms: u64,
    pub emergency_double_tap_ms: u64,
    pub emergency_allow_inactive: bool,
    pub emergency_trigger_mode: String,
    pub emergency_tap_count: u32,
    pub watchdog_last_action: String,
    pub watchdog_enabled: bool,
    pub watchdog_timeout_ms: u64,
    pub watchdog_threshold: u32,
    /// User-visible local device name, when resolved.
    pub local_name: Option<String>,
    /// Peer display name confirmed by the signed pairing transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_peer_name: Option<String>,
    /// Peer TLS certificate fingerprint confirmed by pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_peer_fingerprint: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_clipboard_auto_file_mib() -> u32 {
    CLIPBOARD_AUTO_FILE_MIB_DEFAULT
}

fn default_clipboard_max_file_mib() -> u32 {
    CLIPBOARD_MAX_FILE_MIB_DEFAULT
}

impl Default for Status {
    fn default() -> Self {
        Self {
            local_peer_id: String::new(),
            mode: String::new(),
            lock: String::new(),
            peer: None,
            epoch: 0,
            enabled: false,
            connected: false,
            listen_port: 0,
            port_fallback_from: None,
            clipboard_mode: ClipboardMode::All,
            clipboard_enabled: true,
            clipboard_auto_file_mib: CLIPBOARD_AUTO_FILE_MIB_DEFAULT,
            clipboard_max_file_mib: CLIPBOARD_MAX_FILE_MIB_DEFAULT,
            clipboard_hard_disabled: false,
            clipboard_pending_offer: None,
            clipboard_transfer: None,
            pending_direct_offers: Vec::new(),
            layout_revision: None,
            remote_unlock: false,
            allow_admin_windows: false,
            seat: String::new(),
            local_input_present: None,
            peers: Vec::new(),
            last_peer_error: None,
            network_sync_error: None,
            visual_cues: false,
            shake_to_locate: true,
            visual_cue: None,
            calibration_session: None,
            calibration_error: None,
            helper_metrics: None,
            input_latency_p50_ms: None,
            input_latency_p99_ms: None,
            input_latency_samples: 0,
            mesh_rtt_ms: None,
            mesh_rttvar_ms: None,
            pointer_window_us: None,
            pointer_rate_pps: None,
            layout: None,
            layout_warning: None,
            active_network: None,
            networks: Vec::new(),
            topology: None,
            peer_outputs: Vec::new(),
            pairing_active: false,
            pairing: None,
            pairing_error: None,
            pairing_result: None,
            blocked_shortcuts: Vec::new(),
            corner_deadzone_px: 0,
            edge_dwell_ms: 0,
            edge_push_px: 0,
            pointer_scale_milli: 0,
            peer_pointer_scales: BTreeMap::new(),
            peer_scroll_scales: BTreeMap::new(),
            peer_natural_scroll: BTreeMap::new(),
            edge_suppressed: false,
            edge_suppress_shortcut: String::new(),
            edge_suppress_notice: None,
            action_hotkeys: Vec::new(),
            game_mode_active: false,
            pause_edge_while_modifier_held: false,
            inhibit_idle_active: false,
            ignore_third_party_injected_input: false,
            capture_linux_touchpad: true,
            rdp_session_active: false,
            input_conflict_warning: None,
            presence: String::new(),
            capture: String::new(),
            capture_effective: false,
            session: String::new(),
            capture_block_reason: None,
            outbound: None,
            inbounds: Vec::new(),
            reject: None,
            remote_lock_allowed: false,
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
            local_name: None,
            pairing_peer_name: None,
            pairing_peer_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerOutputs {
    pub peer_id: String,
    pub revision: u64,
    pub outputs: Vec<OutputAnnounce>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerView {
    pub peer_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_address: Option<String>,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rttvar_ms: Option<u32>,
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

/// Whether two application version strings differ in major or minor release.
pub fn significant_version_difference(local: &str, peer: &str) -> bool {
    fn parts(version: &str) -> Option<(u64, u64)> {
        let mut fields = version.trim().trim_start_matches(['v', 'V']).split('.');
        let major = fields.next()?.parse().ok()?;
        let minor = fields.next().unwrap_or("0").parse().ok()?;
        Some((major, minor))
    }
    match (parts(local), parts(peer)) {
        (Some(local), Some(peer)) => local != peer,
        _ => !peer.trim().is_empty() && peer.trim() != local.trim(),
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
    pub single_use: bool,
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
                hidden_outputs: Vec::new(),
            }],
            edges: vec![limina_proto::TopologyEdge {
                from: limina_proto::PeerId([1; 16]),
                side: Side::Right,
                to: limina_proto::PeerId([2; 16]),

                from_output: 0,
                to_output: 0,
            }],
            aligned: false,
            alignments: Vec::new(),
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
    fn old_ipc_version_is_rejected_after_prepare_quit() {
        let reply = version_mismatch_reply(Some(2));
        assert_eq!(reply.code, Some(ReplyCode::VersionMismatch));
        assert_eq!(
            reply.params.get("found_ipc_version").map(String::as_str),
            Some("2")
        );
        let expected = reply.params.get("expected_ipc_version").map(String::as_str);
        assert!(expected.is_some(), "expected version must be reported");
        assert_ne!(expected, Some("2"), "PrepareQuit must bump the protocol");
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

        let position = Command::EdgePosition {
            output: 3,
            side: "top".to_owned(),
            x: 250,
            y: 0,
            width: 1000,
            height: 1000,
        };
        assert_eq!(position.output(), 3);
        assert_eq!(position.side(), Some(Side::Top));
        assert_eq!(position.position(), Some(250));
        assert_eq!(position.along(), Some(250));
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
    fn reply_codes_round_trip() {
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
    }

    #[test]
    fn pairing_intent_models_round_trip_and_default_auto() {
        let auto: Command =
            serde_json::from_str(r#"{"cmd":"pair_start"}"#).expect("pair_start defaults to Auto");
        assert_eq!(
            auto,
            Command::PairStart {
                listen: None,
                intent: PairingTarget::Auto,
            }
        );
        let command = Command::PairConnect {
            connect: "peer.example:29382".to_owned(),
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
                listen: Some("0.0.0.0:29382".to_owned()),
                intent: PairingTarget::Auto,
            },
            Command::PairStart {
                listen: None,
                intent: PairingTarget::Auto,
            },
            Command::PairConnect {
                connect: "peer.example:29382".to_owned(),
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
            Command::ReportTouchpadPrefs {
                tap_to_click: true,
                natural_scroll: false,
            },
            Command::TakeFocus,
            Command::Reconnect,
            Command::Capture { enabled: false },
            Command::Capture { enabled: true },
            Command::PrepareQuit,
            Command::Shutdown,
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
        round_trip_json(
            &Command::SetPeerPinnedAddress {
                peer_id: target.clone(),
                address: Some("203.0.113.10:29381".to_owned()),
            },
            &format!(
                r#"{{"cmd":"set_peer_pinned_address","peer_id":"{target}","address":"203.0.113.10:29381"}}"#
            ),
        );
        round_trip_json(
            &Command::SetPeerPinnedAddress {
                peer_id: target.clone(),
                address: None,
            },
            &format!(r#"{{"cmd":"set_peer_pinned_address","peer_id":"{target}"}}"#),
        );
        assert_eq!(
            serde_json::from_str::<Command>(&format!(
                r#"{{"cmd":"set_peer_pinned_address","peer_id":"{target}","address":null}}"#
            ))
            .expect("clear pin with explicit null"),
            Command::SetPeerPinnedAddress {
                peer_id: target,
                address: None,
            }
        );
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
    fn significant_version_difference_compares_major_and_minor() {
        assert!(significant_version_difference("0.4.0", "0.5.0"));
        assert!(significant_version_difference("0.4.0", "v1.4.0"));
        assert!(!significant_version_difference("0.4.0", "0.4.9"));
        assert!(significant_version_difference("0.4.0", "custom"));
        assert!(!significant_version_difference("0.4.0", ""));
    }

    #[test]
    fn peer_view_json_matches_golden() {
        let peer = PeerView {
            peer_id: "01010101010101010101010101010101".to_owned(),
            name: "desk".to_owned(),
            address: Some("192.0.2.20:29381".to_owned()),
            pinned_address: Some("203.0.113.10:29381".to_owned()),
            connected: true,
            app_version: Some("0.4.0".to_owned()),
            rtt_ms: Some(12),
            rttvar_ms: Some(4),
        };
        round_trip_json(
            &peer,
            r#"{"peer_id":"01010101010101010101010101010101","name":"desk","address":"192.0.2.20:29381","pinned_address":"203.0.113.10:29381","connected":true,"app_version":"0.4.0","rtt_ms":12,"rttvar_ms":4}"#,
        );
        let legacy: PeerView = serde_json::from_str(
            r#"{"peer_id":"01010101010101010101010101010101","name":"desk","connected":false}"#,
        )
        .expect("legacy peer view");
        assert_eq!(legacy.app_version, None);
        assert_eq!(legacy.pinned_address, None);
        assert_eq!(legacy.rtt_ms, None);
        assert_eq!(legacy.rttvar_ms, None);
    }

    #[test]
    fn status_round_trips() {
        let reply = Reply::ok(
            "running",
            Some(Status {
                peer_pointer_scales: std::collections::BTreeMap::new(),
                peer_scroll_scales: std::collections::BTreeMap::from([("0a".repeat(16), 1250)]),
                peer_natural_scroll: std::collections::BTreeMap::from([("0a".repeat(16), true)]),
                local_peer_id: "01010101010101010101010101010101".to_owned(),
                mode: "Focus: self".to_owned(),
                lock: "Unlocked".to_owned(),
                peer: Some("01010101010101010101010101010101".to_owned()),
                epoch: 3,
                enabled: true,
                connected: true,
                listen_port: 29381,
                port_fallback_from: None,
                clipboard_mode: ClipboardMode::All,
                clipboard_enabled: true,
                clipboard_auto_file_mib: 128,
                clipboard_max_file_mib: 2048,
                clipboard_hard_disabled: false,
                clipboard_pending_offer: None,
                clipboard_transfer: None,
                pending_direct_offers: Vec::new(),
                calibration_session: None,
                calibration_error: None,
                layout_revision: Some(3),
                remote_unlock: true,
                allow_admin_windows: true,
                visual_cues: true,
                shake_to_locate: false,
                seat: "seat0".to_owned(),
                local_input_present: Some(false),
                peers: vec![PeerView {
                    peer_id: "01010101010101010101010101010101".to_owned(),
                    name: "desk".to_owned(),
                    address: Some("192.0.2.20:29381".to_owned()),
                    pinned_address: None,
                    connected: true,
                    app_version: Some("0.4.0".to_owned()),
                    rtt_ms: Some(12),
                    rttvar_ms: Some(4),
                }],
                last_peer_error: None,
                network_sync_error: None,
                visual_cue: None,
                helper_metrics: None,
                input_latency_p50_ms: None,
                input_latency_p99_ms: None,
                input_latency_samples: 0,
                mesh_rtt_ms: None,
                mesh_rttvar_ms: None,
                pointer_window_us: None,
                pointer_rate_pps: None,
                layout: None,
                layout_warning: None,
                active_network: Some("01010101010101010101010101010101".to_owned()),
                networks: Vec::new(),
                topology: None,
                peer_outputs: Vec::new(),
                pairing_active: true,
                pairing: Some(PairingInfo {
                    code: "12345678".to_owned(),
                    address: "127.0.0.1:29382".to_owned(),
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
                edge_push_px: 120,
                pointer_scale_milli: 1500,
                edge_suppress_shortcut: "Ctrl+Alt+Shift+F11".to_owned(),
                edge_suppressed: true,
                edge_suppress_notice: Some(EdgeSuppressNotice {
                    sequence: 4,
                    enabled: true,
                    remaining_ms: 1200,
                    remote: false,
                }),
                action_hotkeys: Vec::new(),
                game_mode_active: true,
                pause_edge_while_modifier_held: true,
                inhibit_idle_active: true,
                ignore_third_party_injected_input: true,
                capture_linux_touchpad: true,
                rdp_session_active: true,
                input_conflict_warning: Some("conflict detected".to_owned()),
                local_name: None,
                pairing_peer_name: None,
                pairing_peer_fingerprint: None,
                presence: "left".to_owned(),
                capture: "off".to_owned(),
                capture_effective: false,
                session: "unknown".to_owned(),
                capture_block_reason: None,
                outbound: None,
                inbounds: Vec::new(),
                reject: None,
                remote_lock_allowed: false,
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
    fn shake_to_locate_defaults_true_and_persists_false() {
        assert!(Status::default().shake_to_locate);
        let mut legacy = serde_json::to_value(Status::default()).expect("default status");
        legacy
            .as_object_mut()
            .expect("status object")
            .remove("shake_to_locate");
        let decoded: Status =
            serde_json::from_value(legacy).expect("decode legacy status without shake toggle");
        assert!(decoded.shake_to_locate);

        let off = Status {
            shake_to_locate: false,
            ..Status::default()
        };
        let json = serde_json::to_string(&off).expect("encode disabled shake");
        assert!(json.contains(r#""shake_to_locate":false"#), "{json}");
        let decoded: Status = serde_json::from_str(&json).expect("decode disabled shake");
        assert!(!decoded.shake_to_locate);

        let patch = SettingsPatch {
            shake_to_locate: Some(false),
            ..SettingsPatch::default()
        };
        let json = serde_json::to_string(&patch).expect("encode shake patch");
        assert_eq!(json, r#"{"shake_to_locate":false}"#);
        let decoded: SettingsPatch = serde_json::from_str(&json).expect("decode shake patch");
        assert_eq!(decoded.shake_to_locate, Some(false));
    }

    #[test]
    fn status_clipboard_fields_round_trip_and_defaults_enabled_all() {
        let defaults = Status::default();
        assert_eq!(defaults.clipboard_mode, ClipboardMode::All);
        assert!(defaults.clipboard_enabled);
        assert_eq!(defaults.clipboard_auto_file_mib, 128);
        assert_eq!(defaults.clipboard_max_file_mib, 2048);
        assert!(!defaults.clipboard_hard_disabled);
        let status = Status {
            clipboard_mode: ClipboardMode::Off,
            clipboard_enabled: false,
            clipboard_hard_disabled: true,
            clipboard_pending_offer: Some(ClipboardPendingOfferView {
                offer_id: [4; 16],
                peer_id: PeerId([5; 16]),
                peer_name: "desk".to_owned(),
                entries: 3,
                total_bytes: 4096,
                skipped_symlinks: 1,
                names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
            }),
            clipboard_transfer: Some(ClipboardTransferView {
                transfer_id: [6; 16],
                peer_id: PeerId([5; 16]),
                offer_id: [4; 16],
                receiving: true,
                percent: 42,
                cancellable: true,
                error: None,
                completed: false,
                bytes_per_second: Some(10 * 1024 * 1024),
                names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
            }),
            ..Status::default()
        };
        let json = serde_json::to_string(&status).expect("encode");
        assert!(json.contains(r#""clipboard_mode":"off""#), "{json}");
        assert!(json.contains(r#""clipboard_hard_disabled":true"#), "{json}");
        assert!(json.contains(r#""bytes_per_second":10485760"#), "{json}");
        let decoded: Status = serde_json::from_str(&json).expect("decode");
        assert_eq!(
            decoded.clipboard_pending_offer,
            status.clipboard_pending_offer
        );
        assert_eq!(decoded.clipboard_transfer, status.clipboard_transfer);
    }

    #[test]
    fn status_clipboard_views_accept_legacy_payloads_without_names() {
        let legacy = Status {
            clipboard_pending_offer: Some(ClipboardPendingOfferView {
                offer_id: [4; 16],
                peer_id: PeerId([5; 16]),
                peer_name: "desk".to_owned(),
                entries: 1,
                total_bytes: 10,
                skipped_symlinks: 0,
                names: Vec::new(),
            }),
            clipboard_transfer: Some(ClipboardTransferView {
                transfer_id: [6; 16],
                peer_id: PeerId([5; 16]),
                offer_id: [4; 16],
                receiving: true,
                percent: 1,
                cancellable: true,
                error: None,
                completed: false,
                bytes_per_second: None,
                names: Vec::new(),
            }),
            ..Status::default()
        };
        let json = serde_json::to_string(&legacy).expect("encode legacy");
        assert!(!json.contains("\"names\""));
        assert!(!json.contains("\"bytes_per_second\""));
        let status: Status = serde_json::from_str(&json).expect("legacy status");
        assert!(
            status
                .clipboard_pending_offer
                .expect("offer")
                .names
                .is_empty()
        );
        assert!(
            status
                .clipboard_transfer
                .expect("transfer")
                .names
                .is_empty()
        );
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
                Command::EdgePosition {
                    output: 1,
                    side: "right".to_owned(),
                    x: 1920,
                    y: 700,
                    width: 1920,
                    height: 1080,
                },
                concat!(
                    r#"{"cmd":"edge_position","output":1,"side":"right","x":1920,"y":700,"#,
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
                    connect: "peer.example:29382".to_owned(),
                    code: "12345678".to_owned(),
                    name: None,
                    expected_peer_id: None,
                    expected_session_id: None,
                    intent: PairingTarget::Auto,
                },
                r#"{"cmd":"pair_connect","connect":"peer.example:29382","code":"12345678"}"#,
            ),
            (
                Command::SetGameMode { enabled: true },
                r#"{"cmd":"set_game_mode","enabled":true}"#,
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
                Command::SetTopology {
                    topology: sample_topology(),
                    expected_network_id: "net-1".to_owned(),
                    expected_revision: 7,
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
            mode: "Focus: self".to_owned(),
            lock: "Unlocked".to_owned(),
            epoch: 3,
            enabled: true,
            connected: true,
            pointer_scale_milli: 1000,
            peer_pointer_scales: std::collections::BTreeMap::new(),
            ..Status::default()
        };
        round_trip_json(
            &Reply::ok("running", Some(status)),
            concat!(
                r#"{"ok":true,"message":"running","status":{"local_peer_id":"","#,
                r#""mode":"Focus: self","lock":"Unlocked","epoch":3,"enabled":true,"connected":true,"listen_port":0,"#,
                r#""clipboard_mode":"all","clipboard_enabled":true,"clipboard_auto_file_mib":128,"clipboard_max_file_mib":2048,"#,
                r#""remote_unlock":false,"allow_admin_windows":false,"seat":"","peers":[],"#,
                r#""shake_to_locate":true,"networks":[],"peer_outputs":[],"pairing_active":false,"#,
                r#""blocked_shortcuts":[],"corner_deadzone_px":0,"edge_dwell_ms":0,"edge_push_px":0,"#,
                r#""pointer_scale_milli":1000,"edge_suppress_shortcut":"","capture_linux_touchpad":true,"presence":"","#,
                r#""capture":"","capture_effective":false,"session":"","outbound":null,"#,
                r#""inbounds":[],"reject":null,"remote_lock_allowed":false,"#,
                r#""conflict_cooldown_ms":0,"conflict_pointer_preempts":false,"#,
                r#""conflict_mode":"","emergency_shortcut":"","emergency_single_key":false,"#,
                r#""emergency_hold_ms":0,"emergency_double_tap_ms":0,"#,
                r#""emergency_allow_inactive":false,"emergency_trigger_mode":"","#,
                r#""emergency_tap_count":0,"watchdog_last_action":"","watchdog_enabled":false,"#,
                r#""watchdog_timeout_ms":0,"watchdog_threshold":0,"local_name":null}}"#,
            ),
        );
    }

    #[test]
    fn settings_update_round_trips_with_partial_fields() {
        let command = Command::UpdateSettings {
            patch: SettingsPatch {
                peer_pointer_scales: None,
                peer_scroll_scales: None,
                peer_natural_scroll: None,
                blocked_shortcuts: Some(vec!["Super+L".to_owned()]),
                corner_deadzone_px: Some(24),
                edge_dwell_ms: Some(250),
                edge_push_px: Some(120),
                pointer_scale_milli: Some(1250),
                edge_suppress_shortcut: Some("Ctrl+Alt+Shift+F11".to_owned()),
                action_hotkeys: None,
                remote_unlock: Some(true),
                allow_admin_windows: Some(false),
                visual_cues: None,
                shake_to_locate: Some(false),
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
                clipboard_mode: None,
                clipboard_auto_file_mib: None,
                clipboard_max_file_mib: None,
                prevent_sleep_while_active: None,
                pause_edge_while_modifier_held: None,
                ignore_third_party_injected_input: None,
                capture_linux_touchpad: Some(false),
            },
        };
        round_trip_json(
            &command,
            r#"{"cmd":"update_settings","patch":{"blocked_shortcuts":["Super+L"],"corner_deadzone_px":24,"edge_dwell_ms":250,"edge_push_px":120,"pointer_scale_milli":1250,"edge_suppress_shortcut":"Ctrl+Alt+Shift+F11","remote_unlock":true,"allow_admin_windows":false,"shake_to_locate":false,"emergency_shortcut":"Ctrl+Alt+Shift+F12","emergency_single_key":false,"emergency_hold_ms":1200,"emergency_double_tap_ms":350,"watchdog_enabled":true,"watchdog_timeout_ms":3000,"watchdog_threshold":3,"conflict_cooldown_ms":1500,"conflict_pointer_preempts":false,"conflict_mode":"blend","capture_linux_touchpad":false}}"#,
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
    fn peer_scroll_fields_round_trip_and_accept_legacy_payloads() {
        let peer = "0a".repeat(16);
        let patch = SettingsPatch {
            peer_scroll_scales: Some(BTreeMap::from([(peer.clone(), 1250)])),
            peer_natural_scroll: Some(BTreeMap::from([(peer.clone(), true)])),
            ..SettingsPatch::default()
        };
        let json = serde_json::to_string(&patch).expect("encode scroll patch");
        assert!(
            json.contains(&format!(r#""peer_scroll_scales":{{"{peer}":1250}}"#)),
            "{json}"
        );
        assert!(
            json.contains(&format!(r#""peer_natural_scroll":{{"{peer}":true}}"#)),
            "{json}"
        );
        assert_eq!(
            serde_json::from_str::<SettingsPatch>(&json).expect("decode scroll patch"),
            patch
        );
        assert_eq!(
            serde_json::to_string(&SettingsPatch::default()).expect("encode empty patch"),
            "{}"
        );
        let legacy: SettingsPatch = serde_json::from_str("{}").expect("decode legacy empty patch");
        assert_eq!(legacy, SettingsPatch::default());

        let status = Status {
            peer_scroll_scales: BTreeMap::from([(peer.clone(), 750)]),
            peer_natural_scroll: BTreeMap::from([(peer.clone(), true)]),
            ..Status::default()
        };
        let json = serde_json::to_string(&status).expect("encode scroll status");
        assert!(
            json.contains(&format!(r#""peer_scroll_scales":{{"{peer}":750}}"#)),
            "{json}"
        );
        assert!(
            json.contains(&format!(r#""peer_natural_scroll":{{"{peer}":true}}"#)),
            "{json}"
        );
        let decoded: Status = serde_json::from_str(&json).expect("decode scroll status");
        assert_eq!(decoded.peer_scroll_scales, status.peer_scroll_scales);
        assert_eq!(decoded.peer_natural_scroll, status.peer_natural_scroll);

        let mut legacy_status = serde_json::to_value(Status::default()).expect("default status");
        let object = legacy_status.as_object_mut().expect("status object");
        object.remove("peer_scroll_scales");
        object.remove("peer_natural_scroll");
        let legacy_status: Status = serde_json::from_value(legacy_status)
            .expect("decode legacy status without scroll fields");
        assert!(legacy_status.peer_scroll_scales.is_empty());
        assert!(legacy_status.peer_natural_scroll.is_empty());
        let empty = serde_json::to_string(&Status::default()).expect("encode empty status");
        assert!(!empty.contains("peer_scroll_scales"), "{empty}");
        assert!(!empty.contains("peer_natural_scroll"), "{empty}");
    }

    #[test]
    fn action_hotkeys_and_game_mode_fields_round_trip() {
        let patch = SettingsPatch {
            action_hotkeys: Some(vec![limina_proto::ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleGameMode,
            }]),
            ..SettingsPatch::default()
        };
        let command = Command::UpdateSettings {
            patch: patch.clone(),
        };
        let json = serde_json::to_string(&command).expect("encode settings");
        assert!(
            json.contains(
                r#""action_hotkeys":[{"shortcut":"MouseBack","action":{"action":"toggle_game_mode"}}]"#
            ),
            "{json}"
        );
        let decoded: Command = serde_json::from_str(&json).expect("decode settings");
        assert_eq!(decoded, command);

        let status = Status {
            action_hotkeys: vec![limina_proto::ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::JumpPeer {
                    peer_id: "02".repeat(16),
                },
            }],
            game_mode_active: true,
            ..Status::default()
        };
        let json = serde_json::to_string(&status).expect("encode status");
        assert!(json.contains(r#""action":{"action":"jump_peer""#), "{json}");
        assert!(json.contains(r#""game_mode_active":true"#), "{json}");
        let decoded: Status = serde_json::from_str(&json).expect("decode status");
        assert_eq!(decoded.action_hotkeys, status.action_hotkeys);
        assert!(decoded.game_mode_active);
    }

    #[test]
    fn edge_cancel_round_trips() {
        round_trip_json(&Command::EdgeCancel, r#"{"cmd":"edge_cancel"}"#);
    }

    #[test]
    fn report_touchpad_prefs_round_trips_exact_json() {
        round_trip_json(
            &Command::ReportTouchpadPrefs {
                tap_to_click: true,
                natural_scroll: false,
            },
            r#"{"cmd":"report_touchpad_prefs","tap_to_click":true,"natural_scroll":false}"#,
        );
        let status = Status {
            capture_linux_touchpad: false,
            ..Status::default()
        };
        let json = serde_json::to_string(&status).expect("encode status");
        assert!(json.contains(r#""capture_linux_touchpad":false"#), "{json}");
        let decoded: Status = serde_json::from_str(&json).expect("decode status");
        assert!(!decoded.capture_linux_touchpad);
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
                state: "provisional".to_owned(),
            },
            concat!(
                r#"{"target":"02020202020202020202020202020202","#,
                r#""source":"01010101010101010101010101010101","epoch":7,"#,
                r#""remaining_ms":3800,"policy":"local_priority","state":"provisional"}"#,
            ),
        );
        assert!(
            serde_json::from_str::<LeaseView>(
                r#"{"target":"02020202020202020202020202020202","source":"01010101010101010101010101010101","epoch":7,"remaining_ms":3800,"policy":"local_priority"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn set_topology_guard_fields_are_required_and_round_trip() {
        let topology = sample_topology();
        let unguarded_json = serde_json::json!({"cmd": "set_topology", "topology": &topology});
        assert!(serde_json::from_value::<Command>(unguarded_json).is_err());
        let partial_json = serde_json::json!({
            "cmd": "set_topology",
            "topology": &topology,
            "expected_network_id": "net-1",
        });
        assert!(serde_json::from_value::<Command>(partial_json).is_err());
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
                expected_network_id: "net-1".to_owned(),
                expected_revision: 7,
            }
        );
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
            hidden_outputs: Vec::new(),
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
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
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

    #[test]
    fn ipc_v8_bulk_events_and_commands_round_trip() {
        assert_eq!(IPC_PROTOCOL_VERSION, 9);
        let peer = PeerId([3; 16]);
        let request = ClipboardEvent::BulkServeRequest {
            transfer_id: [1; 16],
            peer_id: peer,
            offer_id: [2; 16],
            lane: 4,
            meta_cbor: vec![0xaa, 0xbb],
            lz4_allowed: true,
        };
        let encoded = serde_json::to_value(&request).expect("encode bulk serve notice");
        assert_eq!(
            encoded.get("event").and_then(|v| v.as_str()),
            Some("bulk_serve_request")
        );
        let decoded: ClipboardEvent =
            serde_json::from_value(encoded).expect("decode bulk serve notice");
        assert_eq!(decoded, request);
        let shutdown = ClipboardEvent::Shutdown;
        assert_eq!(
            serde_json::to_value(&shutdown).expect("encode shutdown"),
            serde_json::json!({"event": "shutdown"})
        );
        let open_fetch = Command::OpenBulkStream {
            transfer_id: [4; 16],
            role: BulkStreamRole::FetchFromPeer {
                peer_id: peer,
                offer_id: [5; 16],
                lane: 3,
                meta_cbor: vec![1, 2, 3],
            },
            max_bytes: 4096,
        };
        let open_json = serde_json::to_value(&open_fetch).expect("encode open bulk");
        assert_eq!(
            open_json.get("cmd").and_then(|v| v.as_str()),
            Some("open_bulk_stream")
        );
        assert_eq!(
            serde_json::from_value::<Command>(open_json).expect("decode open bulk"),
            open_fetch
        );
        let serve = Command::OpenBulkStream {
            transfer_id: [6; 16],
            role: BulkStreamRole::ServeOffer { offer_id: [7; 16] },
            max_bytes: 1024,
        };
        let serve_json = serde_json::to_value(&serve).expect("encode serve bulk");
        assert_eq!(
            serde_json::from_value::<Command>(serve_json).expect("decode serve bulk"),
            serve
        );
        let cancel = Command::CancelTransfer {
            transfer_id: [8; 16],
        };
        assert_eq!(
            serde_json::to_value(&cancel)
                .expect("encode cancel")
                .get("cmd")
                .and_then(|v| v.as_str()),
            Some("cancel_transfer")
        );
        assert_eq!(
            serde_json::from_value::<Command>(
                serde_json::to_value(&cancel).expect("encode cancel")
            )
            .expect("decode cancel"),
            cancel
        );
    }

    #[test]
    fn ipc_v9_direct_file_events_commands_and_status_round_trip() {
        let peer = PeerId([3; 16]);
        let offer = PendingDirectOffer {
            offer_id: [1; 16],
            peer_id: peer,
            peer_name: "desk".to_owned(),
            entries: 2,
            total_bytes: 4096,
            skipped_symlinks: 1,
            names: vec!["first.bin".to_owned()],
        };
        let offer_json = serde_json::to_value(&offer).expect("encode pending direct offer");
        assert_eq!(
            offer_json["offer_id"],
            serde_json::to_value([1u8; 16]).expect("offer id JSON")
        );
        assert_eq!(
            offer_json["peer_id"],
            serde_json::to_value([3u8; 16]).expect("peer id JSON")
        );
        assert_eq!(offer_json["names"], serde_json::json!(["first.bin"]));
        assert_eq!(
            serde_json::from_value::<PendingDirectOffer>(offer_json.clone())
                .expect("decode pending offer"),
            offer
        );

        let sender_event = DirectFileEvent::ServeStream {
            transfer_id: [4; 16],
            offer_id: [1; 16],
            lane: 4,
            meta_cbor: vec![0xaa],
            lz4_allowed: true,
        };
        let sender_json = serde_json::to_value(&sender_event).expect("encode serve event");
        assert_eq!(sender_json["event"], "serve_stream");
        assert_eq!(
            serde_json::from_value::<DirectFileEvent>(sender_json.clone())
                .expect("decode serve event"),
            sender_event
        );
        let finished = DirectFileEvent::StreamFinished {
            transfer_id: [5; 16],
            ok: true,
        };
        let finished_json = serde_json::to_value(&finished).expect("encode finished event");
        assert_eq!(finished_json["event"], "stream_finished");
        assert_eq!(finished_json["ok"], true);
        assert_eq!(
            serde_json::from_value::<DirectFileEvent>(finished_json).expect("decode finished"),
            finished
        );
        let legacy_finished: DirectFileEvent = serde_json::from_value(serde_json::json!({
            "event": "stream_finished",
            "transfer_id": serde_json::to_value([5u8; 16]).expect("transfer id JSON"),
        }))
        .expect("decode legacy finished");
        assert_eq!(
            legacy_finished,
            DirectFileEvent::StreamFinished {
                transfer_id: [5; 16],
                ok: false,
            }
        );
        let decision = DirectFileEvent::Decision {
            offer_id: [1; 16],
            accepted: false,
            reason: Some("declined".to_owned()),
        };
        let decision_json = serde_json::to_value(&decision).expect("encode decision event");
        assert_eq!(decision_json["event"], "decision");
        assert_eq!(
            serde_json::from_value::<DirectFileEvent>(decision_json).expect("decode decision"),
            decision
        );
        assert_eq!(
            serde_json::to_value(DirectFileEvent::Shutdown).expect("shutdown"),
            serde_json::json!({"event": "shutdown"})
        );

        let receive_events = [
            DirectFileReceiveEvent::Offer {
                offer: offer.clone(),
            },
            DirectFileReceiveEvent::Revoke { offer_id: [1; 16] },
            DirectFileReceiveEvent::DownloadGranted {
                offer: offer.clone(),
            },
            DirectFileReceiveEvent::Shutdown,
        ];
        let expected_events = ["offer", "revoke", "download_granted", "shutdown"];
        for (event, expected) in receive_events.into_iter().zip(expected_events) {
            let value = serde_json::to_value(&event).expect("encode receive event");
            assert_eq!(value["event"], expected);
            assert_eq!(
                serde_json::from_value::<DirectFileReceiveEvent>(value)
                    .expect("decode receive event"),
                event
            );
        }

        let subscribe = Command::DirectFileOfferSubscribe {
            target_peer: "03030303030303030303030303030303".to_owned(),
            offer_id: [1; 16],
            file_summary: FileOfferSummary {
                entries: 2,
                total_bytes: 4096,
                skipped_symlinks: 1,
                preview_names: vec!["first.bin".to_owned()],
            },
        };
        let value = serde_json::to_value(&subscribe).expect("encode subscribe command");
        assert_eq!(value["cmd"], "direct_file_offer_subscribe");
        assert_eq!(
            value["file_summary"],
            serde_json::json!({
                "entries": 2,
                "total_bytes": 4096,
                "skipped_symlinks": 1,
                "preview_names": ["first.bin"]
            })
        );
        assert_eq!(
            serde_json::from_value::<Command>(value).expect("decode subscribe command"),
            subscribe
        );
        for (command, cmd) in [
            (
                Command::DirectFileReceiveSubscribe,
                "direct_file_receive_subscribe",
            ),
            (
                Command::RespondDirectFileOffer {
                    offer_id: [1; 16],
                    accepted: true,
                    reason: None,
                },
                "respond_direct_file_offer",
            ),
        ] {
            let value = serde_json::to_value(&command).expect("encode direct command");
            assert_eq!(value["cmd"], cmd);
            assert_eq!(
                serde_json::from_value::<Command>(value).expect("decode direct command"),
                command
            );
        }

        let status = Status {
            pending_direct_offers: vec![offer.clone()],
            ..Status::default()
        };
        let value = serde_json::to_value(&status).expect("encode direct status");
        assert_eq!(value["pending_direct_offers"][0], offer_json);
        assert_eq!(
            serde_json::from_value::<Status>(value)
                .expect("decode direct status")
                .pending_direct_offers,
            vec![offer]
        );
        let empty_value = serde_json::to_value(Status::default()).expect("encode empty status");
        assert!(empty_value.get("pending_direct_offers").is_none());
        assert!(
            serde_json::from_value::<Status>(empty_value)
                .expect("decode legacy status")
                .pending_direct_offers
                .is_empty()
        );
    }
}
