//! Events forwarded into the runtime event loop from control, pairing, mesh,
//! and the helper bridge.

use limina_ipc::{
    ClipboardPendingOfferView, ClipboardTransferView, DirectFileEvent, Reply, SettingsPatch,
};
use limina_proto::{
    ClipboardAnnounce, ClipboardRevoke, FileOfferSummary, InputEvent, OutputAnnounce, PeerId,
    SeamKey, Side, TopologyAnnounce,
};
use tokio::sync::{mpsc, oneshot};

use limina_node::session::LogindState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HelperEdgeCandidate {
    pub output: u16,
    pub side: Side,
    pub along: u16,
    pub position: i32,
}

#[cfg_attr(windows, allow(dead_code))]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Event {
    EdgePrepare,
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    /// Left/right/middle buttons currently held by a local pointer.
    LocalPointerButtons {
        buttons: u8,
    },
    /// One unthrottled post-edge relative displacement sample.
    LocalPointerDelta {
        dx: i32,
        dy: i32,
    },
    /// Whether the helper monitor can supply relative displacement for the
    /// push-through barrier.
    LocalPointerCapability {
        available: bool,
    },
    InputDevicesUnavailable,
    LogindState(LogindState),
    PrepareForSleep {
        sleeping: bool,
        ack: Option<std::sync::mpsc::SyncSender<()>>,
    },
    WarpStarted {
        generation: u32,
    },
    WarpCompleted {
        generation: u32,
    },
    Edge {
        output: u16,
        side: Side,
        along: u16,
        /// Raw output-relative coordinate along the edge, when provided.
        position: Option<i32>,
        reply: oneshot::Sender<Reply>,
    },
    /// Updated output-relative cursor coordinate while an edge push or dwell
    /// is still pending.
    EdgePosition {
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
    },
    /// Windows helper physical outer-edge report. No bridge reply is held.
    /// Candidates are ordered as reported by the helper.
    HelperEdge {
        candidates: Vec<HelperEdgeCandidate>,
    },
    /// A helper process finished its handshake. Block generations restart at
    /// 1, so the runtime drops the previous connection's high-water mark.
    HelperConnected,
    TouchpadPrefsReported {
        tap_to_click: bool,
        natural_scroll: bool,
    },
    /// The helper connection ended. The next connection starts generations
    /// at 1 and a residual integrity block is no longer authoritative.
    HelperDisconnected,
    HelperCaptureBlocked {
        reason: String,
        generation: u32,
    },
    HelperCaptureReady {
        generation: u32,
    },
    /// Latest helper observation of local physical input devices. `None`
    /// makes the state unknown; only `Some(false)` is confidently no-device.
    InputPresence {
        present: Option<bool>,
    },
    OutputsReported {
        revision: u64,
        outputs: Vec<OutputAnnounce>,
    },
    /// Latest helper descriptor/handle sample for diagnostics.
    HelperMetrics(limina_ipc::HelperMetrics),
    HelperSessionInfo {
        rdp_session_active: bool,
    },
    HelperInputConflict {
        active: bool,
    },
    /// Open a network-wide calibration session for all online outputs.
    CalibrationOpen {
        session: u64,
    },
    /// Edit the submitting node's own side range of one seam.
    CalibrationDraft {
        session: u64,
        seam: SeamKey,
        start: u16,
        end: u16,
        revision: u64,
    },
    /// Report local pointer movement on one output during calibration.
    CalibrationPointer {
        session: u64,
        output: u16,
        x_norm: u16,
        y_norm: u16,
    },
    /// Transient drag state for a live calibration draft.
    CalibrationGesture {
        session: u64,
        dragging: bool,
    },
    CalibrationAction {
        session: u64,
        action: String,
    },
    /// Local request to flash one output's outer edges.
    IdentifyScreen {
        target: Option<String>,
        output: u16,
        reply: oneshot::Sender<Reply>,
    },
    /// Explicit local control of the transient edge-switching pause state.
    SetEdgeSuppress {
        suppressed: bool,
        reply: oneshot::Sender<Reply>,
    },
    /// Explicit local control of transient relative/game pointer mode.
    SetGameMode {
        enabled: bool,
        reply: oneshot::Sender<Reply>,
    },
    PairDone,
    PeerPaired {
        peer: PeerId,
        network: String,
        inviter: bool,
    },
    NetworkPrepared {
        id: String,
    },
    NetworkCreate {
        name: Option<String>,
        reply: oneshot::Sender<Reply>,
    },
    NetworkActivate {
        id: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkLeave {
        network: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkClose {
        network: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkRename {
        id: String,
        name: String,
        reply: oneshot::Sender<Reply>,
    },
    NetworkRemoveMember {
        network_id: String,
        peer_id: String,
        reply: oneshot::Sender<Reply>,
    },
    SetDeviceName {
        name: String,
        reply: oneshot::Sender<Reply>,
    },
    SetPeerPinnedAddress {
        peer_id: String,
        address: Option<String>,
        reply: oneshot::Sender<Reply>,
    },
    Away {
        reply: oneshot::Sender<Reply>,
    },
    ResumeNetwork {
        reply: oneshot::Sender<Reply>,
    },
    SetTopology {
        topology: TopologyAnnounce,
        expected_network_id: String,
        expected_revision: u64,
        reply: oneshot::Sender<Reply>,
    },
    TakeFocus {
        reply: oneshot::Sender<Reply>,
    },
    Operate {
        target: String,
        reply: oneshot::Sender<Reply>,
    },
    ReleaseTarget {
        reply: oneshot::Sender<Reply>,
    },
    Reconnect {
        reply: oneshot::Sender<Reply>,
    },
    Capture {
        enabled: bool,
        reply: oneshot::Sender<Reply>,
    },
    PrepareQuit {
        reply: oneshot::Sender<Reply>,
    },
    Shutdown {
        reply: oneshot::Sender<Reply>,
    },
    UpdateSettings {
        patch: SettingsPatch,
        reply: oneshot::Sender<Reply>,
    },
    EdgeDwell {
        token: u64,
    },
    EdgeCancel,
    /// A remotely attributed target edge, re-checked after
    /// `EDGE_ATTRIBUTION_HOLD`. The original bridge reply is held until then.
    EdgeHandoffProbe {
        output: u16,
        side: Side,
        along: u16,
        position: Option<i32>,
        /// Inbound session the crossing belongs to; a new claim or release
        /// during the hold invalidates the probe instead of retargeting the
        /// wrong session.
        source: PeerId,
        epoch: u64,
        reply: oneshot::Sender<Reply>,
    },
    /// Health of the helper's local activity monitor. Remote target handoffs
    /// require a quiet local monitor, so its loss disables them.
    LocalMonitor {
        available: bool,
    },
    /// A published visual cue reached its display deadline.
    ExpireVisualCue {
        sequence: u64,
    },
    ClipboardLocalAnnounce {
        announce: ClipboardAnnounce,
        reply: oneshot::Sender<Reply>,
    },
    ClipboardLocalRevoke {
        revoke: ClipboardRevoke,
        reply: oneshot::Sender<Reply>,
    },
    ClipboardPendingOffer {
        pending: Option<ClipboardPendingOfferView>,
        reply: oneshot::Sender<Reply>,
    },
    ClipboardAcceptOffer {
        offer_id: Option<[u8; 16]>,
        reply: oneshot::Sender<Reply>,
    },
    ClipboardDeclineOffer {
        offer_id: Option<[u8; 16]>,
        reply: oneshot::Sender<Reply>,
    },
    ClipboardTransferProgress {
        progress: Option<ClipboardTransferView>,
        reply: oneshot::Sender<Reply>,
    },
    DirectFileOfferSubscribe {
        target_peer: String,
        offer_id: [u8; 16],
        file_summary: FileOfferSummary,
        events: mpsc::Sender<DirectFileEvent>,
        reply: oneshot::Sender<Reply>,
    },
    RespondDirectFileOffer {
        offer_id: [u8; 16],
        accepted: bool,
        reason: Option<String>,
        reply: oneshot::Sender<Reply>,
    },
}
