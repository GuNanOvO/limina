use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use limina_config::{Identity, LocalSettings, NetworkStore, Paths, PeerRecord, PeerStore};
use limina_input::pointer::PointerScaler;
use limina_input::shortcuts::{Shortcut, ShortcutFilter, parse_shortcut};
use limina_ipc::{
    LeaseView, NetworkView, PeerOutputs, PeerView, RejectView, Reply, ReplyCode, SettingsPatch,
    Status,
};
use limina_layout::Layout;
use limina_mesh::{MemberInfo, MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_node::focus::{
    FocusState, IncomingFocus, adopt_focus_claim, focus_claim, focus_message, focus_message_with,
    next_generation, set_focus, takeover_generation,
};
use limina_node::hex;
use limina_node::input_state::{
    CaptureIntent, InputOrigin, LeasePolicy, NetworkPresence, PlatformSession, RejectReason,
    TargetLeaseState, UnlockContinuity,
};
use limina_node::network::NetworkState;
use limina_proto::Role;
use limina_proto::{
    ClipboardDedupe, ClipboardMessage, InputBatch, InputEvent, LayoutAnnounce, NodePresence,
    OutputAnnounce, PeerId, Side, TopologyAnnounce, clipboard_offer_is_sensitive,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::cli::Args;
use crate::control::serve_control;
use crate::helper_bridge::{
    HelperCommand, HelperHandle, helper_loop, inbound_input_allowed, output_rect, send_helper,
    set_local_capture, workspace_geometry,
};
use crate::pairing::PairingService;
use limina_node::emergency::{EmergencyConfig, EmergencyOutcome, EmergencyRouter};
use limina_node::watchdog::FocusWatchdog;

pub(crate) const CONTROL_CHANNEL: usize = 64;
pub(crate) const SESSION_PORT: u16 = 7381;
const LEASE_TTL_MS: u64 = 300_000;
const LEASE_ACK_TIMEOUT: Duration = Duration::from_millis(450);

/// Lock/session state resolved from systemd-logind. `None` means the value
/// could not be determined; unknown state is fail-closed until a confirmed
/// unlocked target-user session is observed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LogindState {
    pub(crate) locked: Option<bool>,
    pub(crate) active: Option<bool>,
    pub(crate) active_uid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogindPolicy {
    Allow,
    Locked,
    Inactive,
    Unknown,
    UserMismatch { uid: u32 },
}

/// A locked session or a different active user must stop capture immediately.
/// An unknown state preserves the existing capture behavior.
pub(crate) fn logind_policy(state: &LogindState, target_uid: u32) -> LogindPolicy {
    if state.locked == Some(true) {
        return LogindPolicy::Locked;
    }
    if state.active == Some(false) {
        return LogindPolicy::Inactive;
    }
    if let Some(uid) = state.active_uid {
        if uid != target_uid {
            return LogindPolicy::UserMismatch { uid };
        }
    }
    if state.locked.is_none() || state.active.is_none() || state.active_uid.is_none() {
        return LogindPolicy::Unknown;
    }
    LogindPolicy::Allow
}

/// Remote input is allowed while the target user's session is locked only
/// when the local setting is enabled and logind confirms that exact state.
pub(crate) fn remote_lock_input_allowed(
    state: &LogindState,
    target_uid: u32,
    remote_unlock: bool,
) -> bool {
    remote_unlock
        && state.locked == Some(true)
        && state.active == Some(true)
        && state.active_uid == Some(target_uid)
}

fn focus_owner_can_handoff(focus: PeerId, local: PeerId, source: PeerId) -> bool {
    focus == local || focus == source
}

fn remote_unlock_gate_closed(previous: bool, next: bool) -> bool {
    previous && !next
}

pub(crate) fn lock_status_label(locked: Option<bool>) -> &'static str {
    match locked {
        Some(true) => "Locked",
        Some(false) => "Unlocked",
        None => "Unknown",
    }
}

/// Only a confirmed unlocked session for the target user clears a lockdown.
/// An unknown state must not silently re-enable Resume after a lock.
pub(crate) fn logind_confirms_unlock(state: &LogindState, target_uid: u32) -> bool {
    state.locked == Some(false)
        && state.active == Some(true)
        && state.active_uid == Some(target_uid)
}

/// A wake may restore capture only if it was enabled before sleep and the
/// latest logind snapshot still allows input for the target user. A missing
/// snapshot, an active lockdown, or any policy other than `Allow` keeps
/// capture suspended.
fn sleep_wake_restores(
    restore_session: bool,
    logind_lockdown: bool,
    last_logind: Option<&LogindState>,
    target_uid: u32,
) -> bool {
    restore_session
        && !logind_lockdown
        && last_logind.is_some_and(|state| logind_policy(state, target_uid) == LogindPolicy::Allow)
}

/// Latches a PrepareForSleep cycle so repeated `true` notifications cannot
/// overwrite the capture state saved by the first one. A `false` without a
/// preceding `true` is ignored.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SleepLatch {
    sleeping: bool,
    restore_session: bool,
    restore_capture: bool,
    restore_intent: Option<CaptureIntent>,
}

impl SleepLatch {
    /// Enter sleep. A duplicate `true` (for example after a lost wake
    /// signal) still requires a release, but drops the stale restore state so
    /// a later wake cannot re-enable capture from an earlier cycle.
    #[cfg(test)]
    fn enter(&mut self, session_enabled: bool, local_capture: bool) -> bool {
        let intent = if local_capture {
            CaptureIntent::On
        } else {
            CaptureIntent::Off
        };
        self.enter_with_intent(session_enabled, local_capture, intent)
    }

    fn enter_with_intent(
        &mut self,
        session_enabled: bool,
        local_capture: bool,
        capture_intent: CaptureIntent,
    ) -> bool {
        if self.sleeping {
            self.restore_session = false;
            self.restore_capture = false;
            self.restore_intent = None;
            return false;
        }
        self.sleeping = true;
        self.restore_session = session_enabled;
        self.restore_capture = local_capture;
        self.restore_intent = Some(capture_intent);
        true
    }

    /// Clear the latch. Returns the state saved by the first `enter`.
    #[cfg(test)]
    fn leave(&mut self) -> Option<(bool, bool)> {
        self.leave_with_intent()
            .map(|(session_enabled, local_capture, _)| (session_enabled, local_capture))
    }

    fn leave_with_intent(&mut self) -> Option<(bool, bool, CaptureIntent)> {
        if !self.sleeping {
            return None;
        }
        self.sleeping = false;
        Some((
            self.restore_session,
            self.restore_capture,
            self.restore_intent.unwrap_or(CaptureIntent::Off),
        ))
    }

    /// Drop a latch that can no longer receive its wake signal. Explicit
    /// Resume/Suspend starts a new cycle, so stale restore state must not
    /// survive a missed PrepareForSleep(false).
    fn forget(&mut self) {
        *self = Self::default();
    }
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) enum Event {
    EdgePrepare,
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    InputDevicesUnavailable,
    LogindState(LogindState),
    PrepareForSleep(bool),
    ClipboardLocal {
        message: ClipboardMessage,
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
        reply: oneshot::Sender<Reply>,
    },
    OutputsReported {
        revision: u64,
        outputs: Vec<OutputAnnounce>,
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
    SetDeviceName {
        name: String,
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
        reply: oneshot::Sender<Reply>,
    },
    TakeFocus {
        reply: oneshot::Sender<Reply>,
    },
    Reconnect {
        reply: oneshot::Sender<Reply>,
    },
    Capture {
        enabled: bool,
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
}

pub(crate) fn peer_views(store: &PeerStore, connected: &HashSet<PeerId>) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| PeerView {
            peer_id: hex(&record.peer_id.0),
            name: record.name.clone(),
            address: record.address.clone(),
            connected: connected.contains(&record.peer_id),
        })
        .collect()
}

pub(crate) fn peer_view(record: &PeerRecord, connected: &HashSet<PeerId>) -> PeerView {
    PeerView {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        connected: connected.contains(&record.peer_id),
    }
}

pub(crate) fn network_views(
    networks: &NetworkStore,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
    active: Option<&str>,
) -> Vec<NetworkView> {
    let store = store.lock().expect("peer store mutex");
    networks
        .iter()
        .map(|network| NetworkView {
            id: network.id.clone(),
            name: network.name.clone(),
            active: active == Some(network.id.as_str()),
            closed: network.closed,
            membership_epoch: network.membership_epoch,
            members: store
                .iter_network(&network.id)
                .map(|record| peer_view(record, connected))
                .collect(),
            topology: network.topology.clone(),
        })
        .collect()
}

pub(crate) fn refresh_network_status(
    status: &Arc<Mutex<Status>>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    connected: &HashSet<PeerId>,
) {
    let state = networks.lock().expect("network state mutex");
    let active = state.active().map(ToOwned::to_owned);
    let topology = state.topology().map(|topology| topology.announcement());
    let views = network_views(state.store(), store, connected, active.as_deref());
    let active_peers = active
        .as_deref()
        .map(|id| {
            store
                .lock()
                .expect("peer store mutex")
                .iter_network(id)
                .map(|record| peer_view(record, connected))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut status) = status.lock() {
        status.active_network = active;
        status.networks = views;
        status.topology = topology;
        status.peers = active_peers;
        status.connected = !connected.is_empty();
    }
}

pub(crate) fn refresh_peer_views(status: &Arc<Mutex<Status>>, store: &PeerStore) {
    if let Ok(mut status) = status.lock() {
        let previous = status.peers.clone();
        status.peers = store
            .iter()
            .map(|record| PeerView {
                peer_id: hex(&record.peer_id.0),
                name: record.name.clone(),
                address: record.address.clone(),
                connected: previous
                    .iter()
                    .find(|view| view.peer_id == hex(&record.peer_id.0))
                    .is_some_and(|view| view.connected),
            })
            .collect();
    }
}

pub(crate) fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for index in (0..text.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&text[index..index + 2], 16).ok()?);
    }
    Some(bytes)
}

pub(crate) fn member_info(record: &PeerRecord) -> MemberInfo {
    MemberInfo {
        peer_id: hex(&record.peer_id.0),
        name: record.name.clone(),
        address: record.address.clone(),
        cert: record.cert.as_deref().map(hex),
        session_port: record
            .address
            .as_deref()
            .and_then(|address| address.rsplit_once(':').map(|(_, port)| port))
            .and_then(|port| port.parse().ok())
            .unwrap_or(SESSION_PORT),
    }
}

pub(crate) fn member_record(info: &MemberInfo, network: &str) -> Option<PeerRecord> {
    let peer_id = parse_peer(&info.peer_id)?;
    let cert = info.cert.as_deref().and_then(hex_decode)?;
    let record = PeerRecord::new_with_cert(peer_id, info.name.clone(), None, Some(cert)).ok()?;
    let record = match info.address.as_ref() {
        Some(address) => record.with_address(address.clone()).ok()?,
        None => record,
    };
    record.with_network(network).ok()
}

pub(crate) fn build_snapshot(
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
    local: PeerId,
    local_name: &str,
    cert: &[u8],
) -> Option<MeshMessage> {
    let state = networks.lock().expect("network state mutex");
    let network = state.active()?.to_owned();
    let topology = state.topology().map(|topology| topology.announcement());
    let epoch = state
        .store()
        .get(&network)
        .map(|record| record.membership_epoch)
        .unwrap_or(1);
    let mut members = Vec::new();
    members.push(MemberInfo {
        peer_id: hex(&local.0),
        name: local_name.to_owned(),
        address: None,
        cert: Some(hex(cert)),
        session_port: SESSION_PORT,
    });
    for record in store
        .lock()
        .expect("peer store mutex")
        .iter_network(&network)
    {
        if record.peer_id != local {
            members.push(member_info(record));
        }
    }
    tracing::info!(%network, members=members.len(), "network snapshot built");
    Some(MeshMessage::NetworkSnapshot {
        network,
        epoch,
        members,
        topology,
    })
}

pub(crate) fn valid_outputs(outputs: &[OutputAnnounce]) -> bool {
    outputs.len() <= 16
        && outputs.iter().all(|output| {
            output.width > 0
                && output.height > 0
                && output.width <= 32_000
                && output.height <= 32_000
        })
        && {
            let mut ids: Vec<u16> = outputs.iter().map(|output| output.id).collect();
            ids.sort_unstable();
            ids.dedup();
            ids.len() == outputs.len()
        }
}

pub(crate) fn publish_peer_outputs(
    status: &Arc<Mutex<Status>>,
    peer_outputs: &HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
) {
    let mut views: Vec<PeerOutputs> = peer_outputs
        .iter()
        .map(|(peer, (revision, outputs))| PeerOutputs {
            peer_id: hex(&peer.0),
            revision: *revision,
            outputs: outputs.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.peer_id.cmp(&b.peer_id));
    if let Ok(mut status) = status.lock() {
        status.peer_outputs = views;
    }
}

pub(crate) fn local_outputs(layout: &Arc<Mutex<Layout>>) -> (u64, Vec<OutputAnnounce>) {
    let graph = layout.lock().expect("layout mutex");
    (graph.revision(), graph.outputs().to_vec())
}

pub(crate) fn sync_layout_from_topology(
    networks: &Arc<Mutex<NetworkState>>,
    layout: &Arc<Mutex<Layout>>,
    layout_path: &Path,
    status: &Arc<Mutex<Status>>,
    local: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    let outputs = if graph.outputs().is_empty() {
        vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }]
    } else {
        graph.outputs().to_vec()
    };
    let announcement = {
        let state = networks.lock().expect("network state mutex");
        state
            .topology()
            .map(|topology| topology.local_layout_with_outputs(local, &outputs))
    };
    let Some(announcement) = announcement else {
        return;
    };
    if graph.set(outputs, announcement.edges).is_ok() {
        let announcement = graph.announcement();
        if let Err(err) = persist_layout(layout_path, &announcement) {
            tracing::warn!(%err, "layout projection not persisted");
        }
        if let Ok(mut status) = status.lock() {
            status.layout_revision = Some(announcement.revision);
            status.layout = Some(announcement);
        }
    }
}

pub(crate) fn load_layout(path: &std::path::Path) -> Layout {
    let mut layout = Layout::new();
    let Ok(text) = fs::read_to_string(path) else {
        return layout;
    };
    if let Ok(announce) = serde_json::from_str::<LayoutAnnounce>(&text) {
        if let Err(err) = layout.apply(announce) {
            tracing::warn!(?err, "persisted layout rejected");
        }
    }
    layout
}

pub(crate) fn persist_layout(path: &std::path::Path, announce: &LayoutAnnounce) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(announce).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, data)?;
    fs::rename(temporary, path)
}

#[cfg(unix)]
pub(crate) fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

pub(crate) fn parse_peer(text: &str) -> Option<PeerId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

// `#![forbid(unsafe_code)]` is deliberate for the daemon; fetch the uid through
// a safe helper instead of introducing raw libc calls.
#[cfg(unix)]
pub(crate) fn libc_getuid() -> u32 {
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|fields| fields.split_whitespace().next())
                .and_then(|uid| uid.parse().ok())
        });
    uid.unwrap_or(0)
}

#[cfg(windows)]
pub(crate) fn libc_getuid() -> u32 {
    0
}

#[cfg(unix)]
const LOGIND_BUS: &str = "org.freedesktop.login1";
#[cfg(unix)]
const LOGIND_MANAGER_PATH: &str = "/org/freedesktop/login1";
#[cfg(unix)]
const LOGIND_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
#[cfg(unix)]
const LOGIND_SEAT_IFACE: &str = "org.freedesktop.login1.Seat";
#[cfg(unix)]
const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";
#[cfg(unix)]
const LOGIND_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const LOGIND_REFRESH: Duration = Duration::from_secs(15);
#[cfg(unix)]
const LOGIND_RETRY_MIN: Duration = Duration::from_secs(1);
#[cfg(unix)]
const LOGIND_RETRY_MAX: Duration = Duration::from_secs(30);

#[cfg(unix)]
enum MonitorStop {
    ChannelClosed,
    Unavailable(String),
}

/// Watch systemd-logind in a dedicated task so D-Bus latency never stalls the
/// focus/input loop. The task owns its connection and emits coarse snapshots;
/// the runtime decides whether a snapshot means fail closed.
#[cfg(unix)]
pub(crate) async fn logind_monitor(seat: String, events: mpsc::Sender<Event>) {
    let mut last = None;
    let mut backoff = LOGIND_RETRY_MIN;
    loop {
        let started = Instant::now();
        match monitor_logind(&seat, &events, &mut last).await {
            Ok(()) => {
                backoff = LOGIND_RETRY_MIN;
            }
            Err(MonitorStop::ChannelClosed) => return,
            Err(MonitorStop::Unavailable(reason)) => {
                tracing::warn!(seat = %seat, %reason, "systemd-logind monitor unavailable; retrying");
                if !emit_logind(&events, &mut last, LogindState::default()).await {
                    return;
                }
                if started.elapsed() >= LOGIND_REFRESH {
                    backoff = LOGIND_RETRY_MIN;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(LOGIND_RETRY_MAX);
            }
        }
    }
}

/// Watch logind's PrepareForSleep signal on its own system-bus connection.
/// Connect, proxy, and subscription attempts are bounded; without a system bus
/// the daemon keeps running without sleep notifications and retries with
/// backoff instead of stalling the focus loop.
#[cfg(unix)]
pub(crate) async fn sleep_monitor(events: mpsc::Sender<Event>) {
    let mut backoff = LOGIND_RETRY_MIN;
    let mut warned = false;
    loop {
        match monitor_prepare_for_sleep(&events, &mut backoff, &mut warned).await {
            Ok(()) => return,
            Err(MonitorStop::ChannelClosed) => return,
            Err(MonitorStop::Unavailable(reason)) => {
                if !warned {
                    tracing::warn!(
                        %reason,
                        "systemd-logind PrepareForSleep monitor unavailable; \
                         automatic release on suspend is disabled until it reconnects"
                    );
                    warned = true;
                } else {
                    tracing::debug!(
                        %reason,
                        "systemd-logind PrepareForSleep monitor still unavailable"
                    );
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(LOGIND_RETRY_MAX);
            }
        }
    }
}

#[cfg(unix)]
async fn monitor_prepare_for_sleep(
    events: &mpsc::Sender<Event>,
    backoff: &mut Duration,
    warned: &mut bool,
) -> Result<(), MonitorStop> {
    let connection = logind_timeout("system bus", zbus::Connection::system())
        .await
        .map_err(MonitorStop::Unavailable)?;
    let manager = login1_proxy(&connection, LOGIND_MANAGER_PATH, LOGIND_MANAGER_IFACE)
        .await
        .map_err(MonitorStop::Unavailable)?;
    let signals = logind_timeout(
        "PrepareForSleep stream",
        manager.receive_signal("PrepareForSleep"),
    )
    .await
    .map_err(MonitorStop::Unavailable)?;
    // The subscription is live: a later failure is a fresh outage, not part
    // of the startup retry loop.
    *backoff = LOGIND_RETRY_MIN;
    *warned = false;
    tokio::pin!(signals);
    loop {
        tokio::select! {
            signal = next_stream_item(&mut signals) => {
                let Some(message) = signal else {
                    return Err(MonitorStop::Unavailable(
                        "PrepareForSleep signal stream ended".to_owned(),
                    ));
                };
                let sleeping = match message.body().deserialize::<bool>() {
                    Ok(sleeping) => sleeping,
                    Err(err) => {
                        tracing::warn!(%err, "logind PrepareForSleep signal malformed");
                        continue;
                    }
                };
                if events.send(Event::PrepareForSleep(sleeping)).await.is_err() {
                    return Err(MonitorStop::ChannelClosed);
                }
            }
            _ = connection.closed() => {
                return Err(MonitorStop::Unavailable(
                    "system bus connection closed".to_owned(),
                ));
            }
        }
    }
}

/// Read a fresh logind snapshot for the configured seat. Used after wake so a
/// pre-sleep Allow snapshot cannot authorise capture while the session is now
/// locked. A timeout or D-Bus miss returns None and therefore stays fail-closed.
#[cfg(unix)]
async fn read_logind_snapshot(seat: &str) -> Option<LogindState> {
    let connection = logind_timeout("system bus", zbus::Connection::system())
        .await
        .ok()?;
    let manager = login1_proxy(&connection, LOGIND_MANAGER_PATH, LOGIND_MANAGER_IFACE)
        .await
        .ok()?;
    let seat_path: zbus::zvariant::OwnedObjectPath =
        logind_timeout("GetSeat", manager.call("GetSeat", &(seat,)))
            .await
            .ok()?;
    let seat_proxy = login1_proxy(&connection, seat_path.as_str(), LOGIND_SEAT_IFACE)
        .await
        .ok()?;
    let active_session: (String, zbus::zvariant::OwnedObjectPath) =
        logind_timeout("ActiveSession", seat_proxy.get_property("ActiveSession"))
            .await
            .ok()?;
    if active_session.1.as_str() == "/" {
        return Some(LogindState {
            locked: None,
            active: Some(false),
            active_uid: None,
        });
    }
    let session = login1_proxy(&connection, active_session.1.as_str(), LOGIND_SESSION_IFACE)
        .await
        .ok()?;
    Some(read_logind_state(&session).await)
}

#[cfg(unix)]
async fn monitor_logind(
    seat: &str,
    events: &mpsc::Sender<Event>,
    last: &mut Option<LogindState>,
) -> Result<(), MonitorStop> {
    let connection = logind_timeout("system bus", zbus::Connection::system())
        .await
        .map_err(MonitorStop::Unavailable)?;
    let manager = login1_proxy(&connection, LOGIND_MANAGER_PATH, LOGIND_MANAGER_IFACE)
        .await
        .map_err(MonitorStop::Unavailable)?;
    let seat_path: zbus::zvariant::OwnedObjectPath =
        logind_timeout("GetSeat", manager.call("GetSeat", &(seat,)))
            .await
            .map_err(MonitorStop::Unavailable)?;
    let seat_proxy = login1_proxy(&connection, seat_path.as_str(), LOGIND_SEAT_IFACE)
        .await
        .map_err(MonitorStop::Unavailable)?;
    let seat_properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(LOGIND_BUS)
        .map_err(|err| MonitorStop::Unavailable(format!("seat properties destination: {err}")))?
        .path(seat_path.clone())
        .map_err(|err| MonitorStop::Unavailable(format!("seat properties path: {err}")))?
        .build()
        .await
        .map_err(|err| MonitorStop::Unavailable(format!("seat properties proxy: {err}")))?;
    let seat_changes = logind_timeout(
        "seat properties stream",
        seat_properties.receive_properties_changed(),
    )
    .await
    .map_err(MonitorStop::Unavailable)?;
    tokio::pin!(seat_changes);
    let mut refresh = tokio::time::interval(LOGIND_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    refresh.tick().await;

    loop {
        let active_session: (String, zbus::zvariant::OwnedObjectPath) =
            logind_timeout("ActiveSession", seat_proxy.get_property("ActiveSession"))
                .await
                .map_err(MonitorStop::Unavailable)?;
        if active_session.1.as_str() == "/" {
            let inactive = LogindState {
                locked: None,
                active: Some(false),
                active_uid: None,
            };
            if !emit_logind(events, last, inactive).await {
                return Err(MonitorStop::ChannelClosed);
            }
            tokio::select! {
                changed = next_stream_item(&mut seat_changes) => {
                    if changed.is_none() {
                        return Err(MonitorStop::Unavailable(
                            "seat PropertiesChanged stream ended".to_owned(),
                        ));
                    }
                }
                _ = refresh.tick() => {}
            }
            continue;
        }

        let session_path = active_session.1.as_str().to_owned();
        let session = login1_proxy(&connection, &session_path, LOGIND_SESSION_IFACE)
            .await
            .map_err(MonitorStop::Unavailable)?;
        let session_properties = zbus::fdo::PropertiesProxy::builder(&connection)
            .destination(LOGIND_BUS)
            .map_err(|err| {
                MonitorStop::Unavailable(format!("session properties destination: {err}"))
            })?
            .path(active_session.1)
            .map_err(|err| MonitorStop::Unavailable(format!("session properties path: {err}")))?
            .build()
            .await
            .map_err(|err| MonitorStop::Unavailable(format!("session properties proxy: {err}")))?;
        let session_changes = logind_timeout(
            "session properties stream",
            session_properties.receive_properties_changed(),
        )
        .await
        .map_err(MonitorStop::Unavailable)?;
        tokio::pin!(session_changes);
        if !emit_logind(events, last, read_logind_state(&session).await).await {
            return Err(MonitorStop::ChannelClosed);
        }

        loop {
            tokio::select! {
                changed = next_stream_item(&mut session_changes) => {
                    if changed.is_none() {
                        return Err(MonitorStop::Unavailable(
                            "session PropertiesChanged stream ended".to_owned(),
                        ));
                    }
                    if !emit_logind(events, last, read_logind_state(&session).await).await {
                        return Err(MonitorStop::ChannelClosed);
                    }
                }
                changed = next_stream_item(&mut seat_changes) => {
                    if changed.is_none() {
                        return Err(MonitorStop::Unavailable(
                            "seat PropertiesChanged stream ended".to_owned(),
                        ));
                    }
                    // Seat properties include ActiveSession; rebuild the
                    // session proxy rather than trusting a stale path.
                    break;
                }
                _ = refresh.tick() => {
                    let current: (String, zbus::zvariant::OwnedObjectPath) = match logind_timeout(
                        "ActiveSession",
                        seat_proxy.get_property("ActiveSession"),
                    )
                    .await
                    {
                        Ok(current) => current,
                        Err(err) => return Err(MonitorStop::Unavailable(err)),
                    };
                    if current.1.as_str() != session_path {
                        break;
                    }
                    // Re-read even without a signal so a missed property
                    // notification cannot pin a stale lock state.
                    if !emit_logind(events, last, read_logind_state(&session).await).await {
                        return Err(MonitorStop::ChannelClosed);
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
async fn login1_proxy<'a>(
    connection: &'a zbus::Connection,
    path: &str,
    interface: &str,
) -> Result<zbus::Proxy<'a>, String> {
    // Read properties with an explicit Get every time instead of the proxy
    // cache: a lock transition must not wait for a background cache task to
    // process the same PropertiesChanged signal.
    zbus::proxy::Builder::<zbus::Proxy<'a>>::new(connection)
        .destination(LOGIND_BUS.to_owned())
        .map_err(|err| format!("{interface} destination: {err}"))?
        .path(path.to_owned())
        .map_err(|err| format!("{interface} path {path}: {err}"))?
        .interface(interface.to_owned())
        .map_err(|err| format!("{interface} interface: {err}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("{interface} proxy at {path}: {err}"))
}

#[cfg(unix)]
async fn logind_timeout<T>(
    what: &str,
    future: impl Future<Output = zbus::Result<T>>,
) -> Result<T, String> {
    match tokio::time::timeout(LOGIND_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(format!("{what}: {err}")),
        Err(_) => Err(format!("{what}: timed out")),
    }
}

#[cfg(unix)]
async fn read_logind_state(session: &zbus::Proxy<'_>) -> LogindState {
    let locked =
        match logind_timeout("LockedHint", session.get_property::<bool>("LockedHint")).await {
            Ok(locked) => Some(locked),
            Err(err) => {
                tracing::debug!(%err, "logind LockedHint unavailable");
                None
            }
        };
    let active = match logind_timeout("Active", session.get_property::<bool>("Active")).await {
        Ok(active) => Some(active),
        Err(err) => {
            tracing::debug!(%err, "logind Active unavailable");
            None
        }
    };
    let active_uid = match logind_timeout(
        "User",
        session.get_property::<(u32, zbus::zvariant::OwnedObjectPath)>("User"),
    )
    .await
    {
        Ok((uid, _)) => Some(uid),
        Err(err) => {
            tracing::debug!(%err, "logind User unavailable");
            None
        }
    };
    tracing::debug!(
        locked = ?locked,
        active = ?active,
        active_uid = ?active_uid,
        "logind session state"
    );
    LogindState {
        locked,
        active,
        active_uid,
    }
}

#[cfg(unix)]
async fn emit_logind(
    events: &mpsc::Sender<Event>,
    last: &mut Option<LogindState>,
    state: LogindState,
) -> bool {
    if *last == Some(state) {
        return true;
    }
    if events.send(Event::LogindState(state)).await.is_err() {
        return false;
    }
    *last = Some(state);
    true
}

#[cfg(unix)]
async fn next_stream_item<S>(stream: &mut std::pin::Pin<&mut S>) -> Option<S::Item>
where
    S: zbus::export::futures_core::Stream,
{
    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

#[cfg(any(windows, test))]
fn session_logind_state(
    session: Option<u32>,
    locked: Option<bool>,
    target_uid: u32,
) -> LogindState {
    match session {
        Some(_) => LogindState {
            locked,
            active: Some(locked.is_some()),
            active_uid: Some(target_uid),
        },
        None => LogindState {
            locked: None,
            active: Some(false),
            active_uid: None,
        },
    }
}

#[cfg(windows)]
async fn windows_session_monitor(events: mpsc::Sender<Event>, target_uid: u32) {
    let mut last = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let session = limina_ipc::active_session_id();
        let locked = session.and_then(limina_ipc::session_locked);
        let state = session_logind_state(session, locked, target_uid);
        if last == Some(state) {
            continue;
        }
        if events.send(Event::LogindState(state)).await.is_err() {
            return;
        }
        last = Some(state);
    }
}

pub(crate) async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    run_inner(args, None).await
}

#[cfg(windows)]
pub(crate) async fn run_with_shutdown(
    args: Args,
    shutdown: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_inner(args, Some(shutdown)).await
}

async fn run_inner(
    args: Args,
    shutdown: Option<Arc<AtomicBool>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let paths = match (&args.config_dir, &args.runtime_dir) {
        (Some(config), Some(runtime)) => Paths::from_dirs(config, runtime),
        (None, None) => Paths::from_env()?,
        _ => return Err("--config-dir and --runtime-dir must be used together".into()),
    };
    fs::create_dir_all(&paths.config_dir)?;
    #[cfg(unix)]
    let _ = fs::set_permissions(&paths.config_dir, fs::Permissions::from_mode(0o700));
    fs::create_dir_all(&paths.runtime_dir)?;
    let settings_path = paths.settings_path();
    let settings = match LocalSettings::load(&settings_path) {
        Ok(settings) => settings,
        Err(err) => {
            tracing::warn!(%err, "local settings invalid; using defaults");
            LocalSettings::default()
        }
    };
    let mut shortcut_rules: Vec<Shortcut> = Vec::with_capacity(settings.blocked_shortcuts.len());
    for shortcut in &settings.blocked_shortcuts {
        match parse_shortcut(shortcut) {
            Ok(rule) => {
                if let Some(reason) = rule.reserved_reason() {
                    tracing::warn!(%shortcut, reason, "ignoring reserved blocked shortcut");
                    continue;
                }
                if shortcut_rules
                    .iter()
                    .any(|existing| existing.same_chord(&rule))
                {
                    tracing::warn!(%shortcut, "ignoring duplicate blocked shortcut");
                    continue;
                }
                shortcut_rules.push(rule);
            }
            Err(err) => tracing::warn!(%err, "ignoring invalid blocked shortcut"),
        }
    }
    let mut pointer_scaler = PointerScaler::default();
    if !pointer_scaler.set_scale(settings.pointer_scale) {
        tracing::warn!("invalid pointer_scale in local settings; using 1.0");
    }
    let identity = Arc::new(Identity::load_or_create(&paths.config_dir)?);
    let store = Arc::new(Mutex::new(PeerStore::load(paths.peers_path())?));
    let layout_path = paths.layout_path();
    let layout = Arc::new(Mutex::new(load_layout(&layout_path)));
    let local = identity.peer_id();
    let daemon_uid = libc_getuid();
    let uid = args.target_uid.unwrap_or(daemon_uid);
    let hostname = gethostname::gethostname()
        .into_string()
        .ok()
        .and_then(|name| (!name.trim().is_empty()).then_some(name));
    let name = limina_node::naming::resolve_device_name(
        args.name.as_deref(),
        settings.device_name.as_deref(),
        hostname.as_deref(),
    );
    let mut network_state = NetworkState::load(NetworkStore::load(paths.networks_path())?, local)?;
    {
        let peers = store.lock().expect("peer store mutex");
        if network_state.store().is_empty() && peers.iter().next().is_some() {
            let legacy_layout = layout.lock().expect("layout mutex").announcement();
            network_state.migrate_legacy(&peers, Some(&legacy_layout))?;
        }
    }
    if let Some(topology) = network_state.topology() {
        let announcement = topology.local_layout(local);
        let _ = layout.lock().expect("layout mutex").apply(announcement);
    }
    if let Err(err) = network_state.migrate_names(&name) {
        tracing::warn!(%err, "legacy network/member names not migrated");
    }
    network_state.set_local_name(&name);
    let network_state = Arc::new(Mutex::new(network_state));
    let initial_peers = peer_views(&store.lock().expect("peer store mutex"), &HashSet::new());
    let initial_layout = layout.lock().expect("layout mutex").announcement();
    let (initial_active, initial_networks, initial_topology) = {
        let state = network_state.lock().expect("network state mutex");
        let active = state.active().map(ToOwned::to_owned);
        let networks = network_views(state.store(), &store, &HashSet::new(), active.as_deref());
        let topology = state.topology().map(|topology| topology.announcement());
        (active, networks, topology)
    };
    let initial_presence = if initial_active.is_some() {
        NetworkPresence::Active
    } else {
        NetworkPresence::Left
    };
    let status = Arc::new(Mutex::new(Status {
        role: "node".to_owned(),
        local_peer_id: hex(&local.0),
        mode: "Focus: self".to_owned(),
        lock: "Unknown".to_owned(),
        peer: None,
        epoch: 0,
        enabled: false,
        connected: false,
        armed: false,
        arm_required: false,
        layout_revision: Some(initial_layout.revision),
        session_target: None,
        auto_enable: true,
        remote_unlock: settings.remote_unlock,
        require_arm: false,
        seat: args.seat.clone(),
        emergency_allow_inactive: settings.emergency_allow_inactive,
        watchdog_last_action: String::new(),
        peers: initial_peers,
        layout: Some(initial_layout),
        active_network: initial_active,
        networks: initial_networks,
        topology: initial_topology,
        peer_outputs: Vec::new(),
        pairing_active: false,
        pairing: None,
        pairing_error: None,
        pairing_result: None,
        blocked_shortcuts: settings.blocked_shortcuts.clone(),
        corner_deadzone_px: settings.corner_deadzone_px,
        edge_dwell_ms: settings.edge_dwell_ms,
        pointer_scale_milli: (settings.pointer_scale * 1000.0).round() as u16,
        focus_lock: settings.focus_lock,
        presence: match initial_presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        }
        .to_owned(),
        capture: "off".to_owned(),
        capture_effective: false,
        session: "unknown".to_owned(),
        lease: None,
        reject: None,
        remote_lock_allowed: false,
        lock_grant: false,
        unlock_grace: "none".to_owned(),
        unlock_grace_expires_in_ms: None,
        conflict_cooldown_ms: settings.conflict_cooldown_ms,
        conflict_pointer_preempts: settings.conflict_pointer_preempts,
        emergency_shortcut: settings.emergency_shortcut.clone(),
        emergency_single_key: settings.emergency_single_key,
        emergency_hold_ms: settings.emergency_hold_ms,
        emergency_double_tap_ms: settings.emergency_double_tap_ms,
        watchdog_enabled: settings.watchdog_enabled,
        watchdog_timeout_ms: settings.watchdog_timeout_ms,
        watchdog_threshold: settings.watchdog_threshold,
        local_name: Some(name.clone()),
        pairing_peer_name: None,
        pairing_peer_fingerprint: None,
    }));
    let (events_tx, events_rx) = mpsc::channel::<Event>(CONTROL_CHANNEL);
    let (clipboard_tx, _) = broadcast::channel::<ClipboardMessage>(1024);
    let mut peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)> = HashMap::new();
    {
        let (revision, outputs) = local_outputs(&layout);
        peer_outputs.insert(local, (revision, outputs));
        publish_peer_outputs(&status, &peer_outputs);
    }
    let pairing = Arc::new(PairingService {
        identity: identity.clone(),
        store: store.clone(),
        status: status.clone(),
        local,
        default_listen: args.pair_listen.clone(),
        session_port: args
            .listen
            .parse::<std::net::SocketAddr>()
            .map(|a| a.port())
            .unwrap_or(SESSION_PORT),
        task: Arc::new(Mutex::new(None)),
        events: events_tx.clone(),
        operation: Arc::new(tokio::sync::Mutex::new(())),
        networks: network_state.clone(),
        local_name: Arc::new(Mutex::new(name.clone())),
        connect_cancel: Arc::new(Mutex::new(None)),
        cooldown_until: Arc::new(Mutex::new(None)),
        code_ttl: crate::pairing::PAIRING_CODE_TTL,
    });
    #[cfg(unix)]
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| paths.runtime_dir.join("control.sock"));
    #[cfg(windows)]
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(limina_ipc::WINDOWS_PIPE_PATH));
    #[cfg(windows)]
    let require_signature = args.require_signature;
    #[cfg(not(windows))]
    let require_signature = false;
    tokio::spawn(serve_control(
        socket,
        args.control_group.clone(),
        uid,
        require_signature,
        status.clone(),
        layout.clone(),
        layout_path.clone(),
        pairing.clone(),
        events_tx.clone(),
        clipboard_tx.clone(),
    ));
    #[cfg(unix)]
    {
        tokio::spawn(logind_monitor(args.seat.clone(), events_tx.clone()));
        tokio::spawn(sleep_monitor(events_tx.clone()));
    }
    #[cfg(windows)]
    tokio::spawn(windows_session_monitor(events_tx.clone(), uid));

    let listen: std::net::SocketAddr = args.listen.parse()?;
    if args.discovery {
        let pair_port = args
            .pair_listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(7382);
        let announcement = limina_discovery::Announcement::new(
            identity.peer_id(),
            Role::Controlled,
            name.clone(),
            listen.port(),
        )
        .with_pair_port(pair_port);
        match limina_discovery::bind(limina_discovery::DISCOVERY_PORT).await {
            Ok(socket) => {
                tokio::spawn(async move {
                    if let Err(err) = limina_discovery::serve(socket, announcement).await {
                        tracing::warn!(%err, "discovery responder stopped");
                    }
                });
            }
            Err(err) => tracing::warn!(%err, "discovery port unavailable"),
        }
    }
    let active_network_for_mesh = network_state
        .lock()
        .expect("network state mutex")
        .active()
        .unwrap_or("__inactive__")
        .to_owned();
    let (mesh_tx, mesh_rx) = mpsc::channel::<MeshEvent>(1024);
    let mesh: MeshHandle = start_mesh(
        identity.clone(),
        name.clone(),
        active_network_for_mesh.clone(),
        store.clone(),
        listen,
        args.udp_port,
        args.udp_advertise_port,
        mesh_tx,
    )
    .await?;

    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(1024);
    let (helper_tx, helper_rx) = mpsc::channel::<HelperCommand>(1024);
    let (helper_critical_tx, helper_critical_rx) = mpsc::unbounded_channel::<HelperCommand>();
    let (helper_warp_tx, helper_warp_rx) = mpsc::channel::<HelperCommand>(4);
    let helper = if args.dry_run_input {
        None
    } else if let Some(path) = args.helper_socket.clone() {
        let input_tx = input_tx.clone();
        #[cfg(windows)]
        let helper_exe = args.helper_exe.clone();
        #[cfg(not(windows))]
        let helper_exe = None;
        #[cfg(windows)]
        let helper_pipe_prefix = args.helper_pipe_prefix.clone();
        #[cfg(not(windows))]
        let helper_pipe_prefix = None;
        tokio::spawn(helper_loop(
            path,
            helper_exe,
            helper_pipe_prefix,
            input_tx,
            helper_rx,
            helper_critical_rx,
            helper_warp_rx,
            events_tx.clone(),
        ));
        Some(HelperHandle {
            apply: helper_tx,
            critical: helper_critical_tx,
            warp: helper_warp_tx,
        })
    } else {
        None
    };

    let focus_generation_path = paths.config_dir.join("focus.generation");
    let generation = fs::read_to_string(&focus_generation_path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0u64);
    let watchdog = tokio::time::interval(Duration::from_secs(5));
    let focus_announce = tokio::time::interval(Duration::from_millis(200));
    let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
    outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let emergency = EmergencyConfig::from_settings(&settings)
        .map(EmergencyRouter::new)
        .map_err(|err| tracing::warn!(%err, "emergency gesture disabled"))
        .ok();
    let mut focus_watchdog = FocusWatchdog::default();
    focus_watchdog.configure(
        settings.watchdog_enabled,
        settings.watchdog_timeout_ms,
        settings.watchdog_threshold,
    );
    let mut runtime = Runtime {
        peer_store: store,
        layout,
        layout_path,
        local,
        name,
        network_state,
        shared_status: status,
        identity,
        pairing: pairing.clone(),
        peer_outputs,
        mesh,
        helper,
        events_rx,
        mesh_rx,
        input_rx,
        // Keep the input sender alive even with no helper; otherwise the
        // receiver becomes permanently ready with None and can starve the
        // focus timers.
        _input_keepalive: input_tx,
        focus: local,
        generation,
        focus_generation_path,
        focus_initialized: false,
        force_focus_takeover: false,
        connected: HashSet::new(),
        seq: 0,
        pending: Vec::new(),
        last_input: HashMap::new(),
        watchdog,
        focus_announce,
        outputs_announce,
        edge_suppressed_until: None,
        entry_edge: None,
        last_warp: None,
        warp_pending: false,
        deferred_pointer: Vec::new(),
        early_pointer: Vec::new(),
        reconnect_grace_until: None,
        focus_guard_until: None,
        emergency,
        focus_watchdog,
        watchdog_pending: None,
        watchdog_last_action: String::new(),
        // Safe boot state: no capture and no forwarding until the user
        // explicitly presses Resume. This prevents a headless/background
        // daemon from stealing input before the GUI exists.
        network_presence: initial_presence,
        away_network: None,
        capture_intent: CaptureIntent::Off,
        platform_session: PlatformSession::Unknown,
        unlock_continuity: UnlockContinuity::Normal,
        remote_unlock_source: None,
        input_lease: TargetLeaseState::new(LeasePolicy::LocalPriority),
        last_input_reject: None,
        local_capture: false,
        target_uid: uid,
        seat: args.seat.clone(),
        logind_lockdown: true,
        remote_lock_allowed: false,
        conflict_cooldown_ms: settings.conflict_cooldown_ms,
        conflict_pointer_preempts: settings.conflict_pointer_preempts,
        last_logind: None,
        sleep_latch: SleepLatch::default(),
        clipboard_enabled: args.clipboard,
        clipboard_tx,
        clipboard_dedupe: ClipboardDedupe::default(),
        clipboard_active: HashMap::new(),
        shutdown_requested: false,
        shutdown,
        settings_path,
        settings,
        shortcut_filter: ShortcutFilter::new(shortcut_rules),
        pointer_scaler,
        events_tx: events_tx.clone(),
        pending_edge: None,
        pending_lease: None,
        last_input_applied: None,
        pending_input_ack: None,
        edge_token: 0,
    };
    runtime.run_loop().await
}

fn in_corner_deadzone(along: u16, extent: i32, deadzone_px: u16) -> bool {
    if deadzone_px == 0 || extent <= 0 {
        return false;
    }
    let threshold = ((u32::from(deadzone_px) * 1000).div_ceil(extent as u32)).min(500) as u16;
    along < threshold || along > 1000u16.saturating_sub(threshold)
}

fn apply_settings_patch(
    mut settings: LocalSettings,
    patch: &SettingsPatch,
) -> Result<(LocalSettings, Vec<Shortcut>), String> {
    if let Some(shortcuts) = &patch.blocked_shortcuts {
        let mut normalized = Vec::with_capacity(shortcuts.len());
        for shortcut in shortcuts {
            let shortcut = shortcut.trim();
            if shortcut.is_empty() {
                return Err("blocked shortcut must not be empty".to_owned());
            }
            if !normalized.iter().any(|existing| existing == shortcut) {
                normalized.push(shortcut.to_owned());
            }
        }
        settings.blocked_shortcuts = normalized;
    }
    if let Some(deadzone) = patch.corner_deadzone_px {
        settings.corner_deadzone_px = deadzone;
    }
    if let Some(dwell) = patch.edge_dwell_ms {
        settings.edge_dwell_ms = dwell;
    }
    if let Some(milli) = patch.pointer_scale_milli {
        if milli == 0 {
            return Err("pointer scale must be positive".to_owned());
        }
        settings.pointer_scale = f64::from(milli) / 1000.0;
    }
    if let Some(lock) = patch.focus_lock {
        settings.focus_lock = lock;
    }
    if let Some(remote_unlock) = patch.remote_unlock {
        settings.remote_unlock = remote_unlock;
    }
    if let Some(grace_ms) = patch.remote_unlock_grace_ms {
        settings.remote_unlock_grace_ms = grace_ms;
    }
    if let Some(shortcut) = patch.emergency_shortcut.clone() {
        settings.emergency_shortcut = shortcut;
    }
    if let Some(single_key) = patch.emergency_single_key {
        settings.emergency_single_key = single_key;
    }
    if let Some(hold_ms) = patch.emergency_hold_ms {
        settings.emergency_hold_ms = hold_ms;
    }
    if let Some(double_tap_ms) = patch.emergency_double_tap_ms {
        settings.emergency_double_tap_ms = double_tap_ms;
    }
    if let Some(allow_inactive) = patch.emergency_allow_inactive {
        settings.emergency_allow_inactive = allow_inactive;
    }
    if let Some(enabled) = patch.watchdog_enabled {
        settings.watchdog_enabled = enabled;
    }
    if let Some(timeout_ms) = patch.watchdog_timeout_ms {
        settings.watchdog_timeout_ms = timeout_ms;
    }
    if let Some(threshold) = patch.watchdog_threshold {
        settings.watchdog_threshold = threshold;
    }
    if let Some(cooldown) = patch.conflict_cooldown_ms {
        settings.conflict_cooldown_ms = cooldown;
    }
    if let Some(pointer) = patch.conflict_pointer_preempts {
        settings.conflict_pointer_preempts = pointer;
    }
    settings.validate().map_err(|err| err.to_string())?;
    let strict_shortcuts = patch.blocked_shortcuts.is_some();
    let mut rules = Vec::with_capacity(settings.blocked_shortcuts.len());
    for shortcut in &settings.blocked_shortcuts {
        let rule = match parse_shortcut(shortcut) {
            Ok(rule) => rule,
            Err(err) => {
                if strict_shortcuts {
                    return Err(err.to_string());
                }
                tracing::warn!(%err, "ignoring invalid blocked shortcut");
                continue;
            }
        };
        if let Some(reason) = rule.reserved_reason() {
            if strict_shortcuts {
                return Err(format!("shortcut `{shortcut}` is reserved: {reason}"));
            }
            tracing::warn!(%shortcut, reason, "ignoring reserved blocked shortcut");
            continue;
        }
        if rules
            .iter()
            .any(|existing: &Shortcut| existing.same_chord(&rule))
        {
            if strict_shortcuts {
                return Err(format!("shortcut `{shortcut}` duplicates another shortcut"));
            }
            tracing::warn!(%shortcut, "ignoring duplicate blocked shortcut");
            continue;
        }
        rules.push(rule);
    }
    Ok((settings, rules))
}

struct Runtime {
    peer_store: Arc<Mutex<PeerStore>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    local: PeerId,
    name: String,
    network_state: Arc<Mutex<NetworkState>>,
    shared_status: Arc<Mutex<Status>>,
    identity: Arc<Identity>,
    pairing: Arc<PairingService>,
    peer_outputs: HashMap<PeerId, (u64, Vec<OutputAnnounce>)>,
    mesh: MeshHandle,
    helper: Option<HelperHandle>,
    events_rx: mpsc::Receiver<Event>,
    mesh_rx: mpsc::Receiver<MeshEvent>,
    input_rx: mpsc::Receiver<InputEvent>,
    _input_keepalive: mpsc::Sender<InputEvent>,
    focus: PeerId,
    generation: u64,
    focus_generation_path: PathBuf,
    focus_initialized: bool,
    force_focus_takeover: bool,
    connected: HashSet<PeerId>,
    seq: u32,
    pending: Vec<InputEvent>,
    last_input: HashMap<PeerId, (u32, u32)>,
    watchdog: tokio::time::Interval,
    focus_announce: tokio::time::Interval,
    outputs_announce: tokio::time::Interval,
    edge_suppressed_until: Option<Instant>,
    entry_edge: Option<Side>,
    last_warp: Option<(Instant, String)>,
    warp_pending: bool,
    deferred_pointer: Vec<InputEvent>,
    early_pointer: Vec<(u32, PeerId, Instant, Vec<InputEvent>)>,
    reconnect_grace_until: Option<Instant>,
    focus_guard_until: Option<Instant>,
    emergency: Option<EmergencyRouter>,
    focus_watchdog: FocusWatchdog,
    watchdog_pending: Option<&'static str>,
    watchdog_last_action: String,
    network_presence: NetworkPresence,
    away_network: Option<String>,
    capture_intent: CaptureIntent,
    platform_session: PlatformSession,
    unlock_continuity: UnlockContinuity,
    remote_unlock_source: Option<PeerId>,
    input_lease: TargetLeaseState,
    last_input_reject: Option<(PeerId, u32, String)>,
    local_capture: bool,
    target_uid: u32,
    #[cfg_attr(windows, allow(dead_code))]
    seat: String,
    logind_lockdown: bool,
    /// True only for a confirmed locked target-user session with the local
    /// remote-unlock setting enabled. Local capture stays released.
    remote_lock_allowed: bool,
    conflict_cooldown_ms: u64,
    conflict_pointer_preempts: bool,
    last_logind: Option<LogindState>,
    sleep_latch: SleepLatch,
    clipboard_enabled: bool,
    clipboard_tx: broadcast::Sender<ClipboardMessage>,
    clipboard_dedupe: ClipboardDedupe,
    clipboard_active: HashMap<[u8; 16], PeerId>,
    shutdown_requested: bool,
    shutdown: Option<Arc<AtomicBool>>,
    settings_path: PathBuf,
    settings: LocalSettings,
    shortcut_filter: ShortcutFilter,
    pointer_scaler: PointerScaler,
    events_tx: mpsc::Sender<Event>,
    pending_edge: Option<PendingEdge>,
    pending_lease: Option<PendingLease>,
    last_input_applied: Option<(PeerId, u64, u32)>,
    pending_input_ack: Option<PendingInputAck>,
    edge_token: u64,
}

struct PendingEdge {
    token: u64,
    output: u16,
    side: Side,
    along: u16,
    reply: oneshot::Sender<Reply>,
}

struct PendingInputAck {
    peer: PeerId,
    epoch: u32,
    seq: u32,
    deadline: Instant,
}

struct PendingLease {
    target: PeerId,
    epoch: u64,
    side: Side,
    along: u16,
    to_output: u16,
    global_x: i32,
    global_y: i32,
    aligned: bool,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

enum Wake {
    Watchdog,
    FocusTick,
    OutputsTick,
    Control(Option<Event>),
    Mesh(Option<MeshEvent>),
    Input(Option<InputEvent>),
}

impl Runtime {
    fn session_enabled(&self) -> bool {
        self.network_presence == NetworkPresence::Active
            && self.platform_session == PlatformSession::Allowed
    }

    fn inbound_allowed_for(&self, source: PeerId) -> bool {
        limina_node::input_state::inbound_allowed_with_continuity(
            self.network_presence,
            self.platform_session,
            self.remote_lock_allowed,
            self.unlock_continuity,
            source,
            Self::now_ms(),
        )
        .is_ok()
    }

    fn inbound_reject_reason_for(&self, source: PeerId) -> RejectReason {
        limina_node::input_state::inbound_allowed_with_continuity(
            self.network_presence,
            self.platform_session,
            self.remote_lock_allowed,
            self.unlock_continuity,
            source,
            Self::now_ms(),
        )
        .err()
        .unwrap_or(RejectReason::NotTarget)
    }

    fn note_remote_unlock_source(&mut self, source: PeerId) {
        if self.platform_session == PlatformSession::Locked && self.remote_lock_allowed {
            self.remote_unlock_source = Some(source);
        }
    }

    fn recover_unlock_continuity_from_physical_input(&mut self) {
        self.unlock_continuity.recover_from_physical_input();
        self.remote_unlock_source = None;
    }

    fn recover_unlock_continuity_from_explicit_command(&mut self) {
        self.unlock_continuity.recover_from_explicit_command();
        self.remote_unlock_source = None;
    }

    fn capture_desired(&self) -> bool {
        limina_node::input_state::capture_desired(self.capture_intent, self.focus, self.local)
    }

    fn refresh_runtime_status(&self) {
        let presence = match self.network_presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        };
        let session = match self.platform_session {
            PlatformSession::Allowed => "allowed",
            PlatformSession::Locked => "locked",
            PlatformSession::Inactive => "inactive",
            PlatformSession::Unknown => "unknown",
        };
        let now = Self::now_ms();
        let lease = self.input_lease.lease().map(|lease| LeaseView {
            target: hex(&lease.target.0),
            source: hex(&lease.source.0),
            epoch: lease.epoch,
            remaining_ms: lease.expires_at_ms.saturating_sub(now),
            policy: match lease.policy {
                LeasePolicy::LocalPriority => "local_priority",
                LeasePolicy::Shared => "shared",
            }
            .to_owned(),
        });
        let reject = self
            .last_input_reject
            .as_ref()
            .map(|(peer, epoch, reason)| RejectView {
                peer: hex(&peer.0),
                epoch: *epoch,
                reason: reason.clone(),
            });
        let (unlock_grace, unlock_grace_expires_in_ms) = match self.unlock_continuity {
            UnlockContinuity::Normal => ("none", None),
            UnlockContinuity::Grace { expires_at_ms, .. } => {
                ("grace", Some(expires_at_ms.saturating_sub(now)))
            }
            UnlockContinuity::Expired => ("expired", None),
        };
        if let Ok(mut status) = self.shared_status.lock() {
            status.presence = presence.to_owned();
            status.capture = if self.capture_intent == CaptureIntent::On {
                "on"
            } else {
                "off"
            }
            .to_owned();
            status.capture_effective = self.local_capture;
            status.session = session.to_owned();
            status.lease = lease;
            status.reject = reject;
            status.remote_lock_allowed = self.remote_lock_allowed;
            status.lock_grant = self.remote_lock_allowed;
            status.unlock_grace = unlock_grace.to_owned();
            status.unlock_grace_expires_in_ms = unlock_grace_expires_in_ms;
            status.conflict_cooldown_ms = self.conflict_cooldown_ms;
            status.conflict_pointer_preempts = self.conflict_pointer_preempts;
            status.emergency_shortcut = self.settings.emergency_shortcut.clone();
            status.emergency_single_key = self.settings.emergency_single_key;
            status.emergency_hold_ms = self.settings.emergency_hold_ms;
            status.emergency_double_tap_ms = self.settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = self.settings.emergency_allow_inactive;
            status.watchdog_enabled = self.settings.watchdog_enabled;
            status.watchdog_timeout_ms = self.settings.watchdog_timeout_ms;
            status.watchdog_threshold = self.settings.watchdog_threshold;
            status.local_name = Some(self.name.clone());
        }
    }

    fn now_ms() -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START
            .get_or_init(Instant::now)
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    fn lease_active(&self) -> bool {
        self.input_lease.is_active(Self::now_ms())
    }

    async fn reject_input(&mut self, peer: PeerId, epoch: u32, seq: u32, reason: RejectReason) {
        let reason = format!("{reason:?}");
        let already_sent =
            self.last_input_reject
                .as_ref()
                .is_some_and(|(last_peer, last_epoch, last_reason)| {
                    *last_peer == peer && *last_epoch == epoch && last_reason == &reason
                });
        if already_sent {
            return;
        }
        self.last_input_reject = Some((peer, epoch, reason.clone()));
        self.mesh
            .send(
                peer,
                MeshMessage::InputRejected {
                    source: hex(&peer.0),
                    epoch,
                    seq,
                    reason,
                },
            )
            .await;
    }

    async fn release_outgoing_lease(&mut self) {
        let target = self.focus;
        if target != self.local {
            self.mesh
                .send(
                    target,
                    MeshMessage::LeaseRelease {
                        target: hex(&target.0),
                        source: hex(&self.local.0),
                        epoch: self.generation,
                    },
                )
                .await;
        }
    }

    async fn cancel_pending_lease(&mut self, message: &str) {
        if let Some(pending) = self.pending_lease.take() {
            self.mesh
                .send(
                    pending.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&pending.target.0),
                        source: hex(&self.local.0),
                        epoch: pending.epoch,
                    },
                )
                .await;
            let _ = pending
                .reply
                .send(Reply::coded(ReplyCode::CaptureSuspended, message));
        }
    }

    async fn commit_pending_lease(&mut self, pending: PendingLease, elapsed: Duration) {
        self.pending_edge = None;
        self.warp_pending = false;
        self.deferred_pointer.clear();
        self.shortcut_filter.reset();
        self.entry_edge = None;
        self.focus = pending.target;
        self.generation = pending.epoch;
        self.input_lease.clear();
        self.last_input_reject = None;
        self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
        let message = focus_message_with(
            self.focus,
            self.generation,
            Some(pending.side),
            pending.along,
            pending.to_output,
            pending.global_x,
            pending.global_y,
            pending.aligned,
            false,
        );
        self.mesh.broadcast(message).await;
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
        set_focus(
            &self.shared_status,
            self.focus,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        tracing::info!(
            elapsed_us = elapsed.as_micros() as u64,
            side = pending.side.as_str(),
            "edge switch completed"
        );
        let _ = pending.reply.send(Reply::ok("focus moved", None));
    }

    async fn return_to_source(
        &mut self,
        target: PeerId,
        side: Side,
        reply: oneshot::Sender<Reply>,
    ) {
        let Some(lease) = self.input_lease.lease() else {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusNotLocal,
                "no input lease to return",
            ));
            return;
        };
        if lease.source != target {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusNotLocal,
                "return edge is not the lease source",
            ));
            return;
        }
        self.input_lease.clear();
        self.last_input_reject = None;
        self.shortcut_filter.reset();
        self.entry_edge = None;
        self.focus = target;
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
        set_focus(
            &self.shared_status,
            self.focus,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        self.mesh
            .send(
                target,
                MeshMessage::LeaseRelease {
                    target: hex(&self.local.0),
                    source: hex(&target.0),
                    epoch: lease.epoch,
                },
            )
            .await;
        tracing::info!(peer = %hex(&target.0), side = side.as_str(), "input lease returned");
        let _ = reply.send(Reply::ok("focus returned", None));
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_lease_claim(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if target != self.local || source != peer {
            return;
        }
        let reason = if !focus_owner_can_handoff(self.focus, self.local, source) {
            Some(RejectReason::NotTarget)
        } else if !self.inbound_allowed_for(peer) {
            Some(self.inbound_reject_reason_for(peer))
        } else {
            None
        };
        if let Some(reason) = reason {
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseReject {
                        target: hex(&self.local.0),
                        source: hex(&peer.0),
                        epoch,
                        reason: format!("{reason:?}"),
                    },
                )
                .await;
            return;
        }
        if let Err(reason) =
            self.input_lease
                .try_acquire(self.local, source, epoch, Self::now_ms(), LEASE_TTL_MS)
        {
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseReject {
                        target: hex(&self.local.0),
                        source: hex(&peer.0),
                        epoch,
                        reason: format!("{reason:?}"),
                    },
                )
                .await;
            return;
        }
        self.note_remote_unlock_source(peer);
        self.focus = self.local;
        self.generation = epoch;
        self.last_input_reject = None;
        self.mesh
            .send(
                peer,
                MeshMessage::LeaseAck {
                    target: hex(&self.local.0),
                    source: hex(&peer.0),
                    epoch,
                },
            )
            .await;
        tracing::info!(peer = %hex(&peer.0), epoch, side = ?side, along, to_output, global_x, global_y, aligned, "input lease granted");
    }

    async fn on_lease_ack(&mut self, peer: PeerId, target: String, source: String, epoch: u64) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if source != self.local || target != peer {
            return;
        }
        let Some(pending) = self.pending_lease.take() else {
            self.mesh
                .send(
                    peer,
                    MeshMessage::LeaseRelease {
                        target: hex(&peer.0),
                        source: hex(&self.local.0),
                        epoch,
                    },
                )
                .await;
            return;
        };
        if pending.target != target || pending.epoch != epoch || self.focus != self.local {
            self.pending_lease = Some(pending);
            return;
        }
        let elapsed = LEASE_ACK_TIMEOUT
            .saturating_sub(pending.deadline.saturating_duration_since(Instant::now()));
        self.commit_pending_lease(pending, elapsed).await;
    }

    async fn on_lease_reject(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        reason: String,
    ) {
        if parse_peer(&source) != Some(self.local) || parse_peer(&target) != Some(peer) {
            return;
        }
        let Some(pending) = self.pending_lease.take() else {
            return;
        };
        if pending.target != peer || pending.epoch != epoch {
            self.pending_lease = Some(pending);
            return;
        }
        tracing::warn!(peer = %hex(&peer.0), epoch, %reason, "input lease rejected");
        let _ = pending.reply.send(Reply::coded(
            ReplyCode::CaptureSuspended,
            format!("lease rejected: {reason}"),
        ));
        self.mesh
            .send(
                peer,
                MeshMessage::LeaseRelease {
                    target: hex(&peer.0),
                    source: hex(&self.local.0),
                    epoch,
                },
            )
            .await;
    }

    async fn release_local_focus(&mut self) {
        if self.focus != self.local {
            self.mesh
                .send(
                    self.focus,
                    MeshMessage::LeaseRelease {
                        target: hex(&self.focus.0),
                        source: hex(&self.local.0),
                        epoch: self.generation,
                    },
                )
                .await;
        }
        self.focus = self.local;
        self.entry_edge = None;
        self.input_lease.clear();
        self.pending_input_ack = None;
        self.last_input_reject = None;
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.apply_capture(false).await;
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
    }

    async fn on_lease_release(&mut self, peer: PeerId, target: String, source: String, epoch: u64) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if target == self.local && source == peer {
            self.input_lease.release(source, epoch);
            return;
        }
        if source == self.local && target == peer && self.focus == peer {
            self.release_local_focus().await;
        }
    }

    fn note_outbound_input(&mut self, peer: PeerId, epoch: u32, seq: u32) {
        if !self.settings.watchdog_enabled || !self.session_enabled() {
            self.pending_input_ack = None;
            return;
        }
        self.pending_input_ack = Some(PendingInputAck {
            peer,
            epoch,
            seq,
            deadline: Instant::now() + Duration::from_millis(self.settings.watchdog_timeout_ms),
        });
    }

    async fn on_input_applied(
        &mut self,
        peer: PeerId,
        target: String,
        source: String,
        epoch: u64,
        seq: u32,
    ) {
        if parse_peer(&source) != Some(self.local)
            || parse_peer(&target) != Some(peer)
            || self.focus != peer
        {
            return;
        }
        if self.pending_input_ack.as_ref().is_some_and(|pending| {
            pending.peer == peer && u64::from(pending.epoch) == epoch && pending.seq <= seq
        }) {
            self.pending_input_ack = None;
        }
        self.last_input_applied = Some((peer, epoch, seq));
    }

    async fn on_heartbeat(&mut self, peer: PeerId, target: String, source: String, epoch: u64) {
        if parse_peer(&target) != Some(self.local) || parse_peer(&source) != Some(peer) {
            return;
        }
        if self.focus != self.local {
            return;
        }
        let now = Self::now_ms();
        if self
            .input_lease
            .lease()
            .is_some_and(|lease| lease.source == peer && lease.epoch == epoch)
            && self.input_lease.inbound(peer, now).is_ok()
        {
            let _ = self
                .input_lease
                .try_acquire(self.local, peer, epoch, now, LEASE_TTL_MS);
            self.last_input_reject = None;
        }
    }

    async fn on_input_rejected(
        &mut self,
        peer: PeerId,
        source: String,
        epoch: u32,
        seq: u32,
        reason: String,
    ) {
        if !limina_node::input_state::rejection_targets_local(&source, self.local)
            || self.focus != peer
            || epoch != self.generation as u32
        {
            return;
        }
        self.pending_input_ack = None;
        if let Some(action) = self
            .focus_watchdog
            .note_failure(Instant::now(), "input rejected")
        {
            self.note_watchdog_action(action);
        }
        tracing::warn!(
            peer = %hex(&peer.0),
            epoch,
            seq,
            %reason,
            "target rejected input; reclaiming local focus"
        );
        self.reclaim_local_focus().await;
    }

    async fn apply_capture(&mut self, desired: bool) {
        let enabled = self.session_enabled();
        set_local_capture(&self.helper, &mut self.local_capture, desired, enabled).await;
    }

    async fn run_loop(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            if self
                .shutdown
                .as_ref()
                .is_some_and(|shutdown| shutdown.load(Ordering::Acquire))
            {
                return Ok(());
            }
            let wake = tokio::select! {
                _ = self.watchdog.tick() => Wake::Watchdog,
                _ = self.focus_announce.tick() => Wake::FocusTick,
                _ = self.outputs_announce.tick() => Wake::OutputsTick,
                event = self.events_rx.recv() => Wake::Control(event),
                event = self.mesh_rx.recv() => Wake::Mesh(event),
                event = self.input_rx.recv() => Wake::Input(event),
            };
            match wake {
                Wake::Watchdog => {
                    #[cfg(unix)]
                    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                }
                Wake::FocusTick => self.on_focus_tick().await,
                Wake::OutputsTick => self.on_outputs_tick().await,
                Wake::Control(None) | Wake::Mesh(None) => break,
                Wake::Control(Some(event)) => {
                    self.on_control_event(event).await;
                    self.refresh_runtime_status();
                    if self.shutdown_requested {
                        return Ok(());
                    }
                }
                Wake::Mesh(Some(event)) => {
                    self.on_mesh_event(event).await;
                    self.refresh_runtime_status();
                }
                Wake::Input(None) => continue,
                Wake::Input(Some(event)) => {
                    self.on_input_event(event).await;
                    self.refresh_runtime_status();
                }
            }
        }
        Ok(())
    }

    async fn expire_unlock_grace(&mut self) {
        let source = match self.unlock_continuity {
            UnlockContinuity::Grace { source, .. } => Some(source),
            _ => None,
        };
        if !self.unlock_continuity.expire_if_due(Self::now_ms()) {
            return;
        }
        let lease = self.input_lease.lease();
        if let Some(lease) = lease {
            self.input_lease.clear();
            self.reject_input(
                lease.source,
                lease.epoch as u32,
                0,
                RejectReason::UnlockGraceExpired,
            )
            .await;
        } else if let Some(source) = source {
            self.reject_input(
                source,
                self.generation as u32,
                0,
                RejectReason::UnlockGraceExpired,
            )
            .await;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.deferred_pointer.clear();
        self.warp_pending = false;
        self.remote_unlock_source = None;
        tracing::info!("remote unlock grace expired; local recovery required");
    }

    async fn on_focus_tick(&mut self) {
        self.expire_unlock_grace().await;
        self.refresh_runtime_status();
        self.early_pointer
            .retain(|(_, _, at, _)| at.elapsed() < Duration::from_millis(100));
        // Holds produce no further input frames; poll the monitor-derived
        // gesture. It is independent of capture and focus, so this works
        // while another node owns focus and while this node is capturing
        // nothing.
        let now = Instant::now();
        let focus_local = self.focus == self.local;
        let lease_active = self.input_lease.lease().is_some();
        let emergency_outcome = self.emergency.as_mut().map(|router| {
            router.check(
                now,
                self.network_presence,
                self.platform_session,
                focus_local,
                lease_active,
            )
        });
        match emergency_outcome {
            Some(EmergencyOutcome::Reclaimed) => self.trigger_local_emergency().await,
            Some(EmergencyOutcome::Refused) => {
                tracing::info!("emergency gesture refused while inactive or rate-limited")
            }
            _ => {}
        }
        if let Some(reason) = self.watchdog_pending.take() {
            self.note_watchdog_action(reason);
            tracing::warn!(reason, "focus watchdog reclaiming local focus");
            self.reclaim_local_focus().await;
            self.focus_guard_until =
                Some(now + Duration::from_millis(self.settings.watchdog_timeout_ms.max(1_500)));
        }
        let reconnect_grace = self.reconnect_grace_until.is_some_and(|until| now < until);
        if self.focus != self.local && !self.connected.contains(&self.focus) && !reconnect_grace {
            if let Some(reason) = self.focus_watchdog.note_unreachable(now) {
                self.note_watchdog_action(reason);
            }
            tracing::warn!("focus watchdog: focus owner is unreachable; reclaiming local focus");
            self.reclaim_local_focus().await;
            self.focus_guard_until =
                Some(now + Duration::from_millis(self.settings.watchdog_timeout_ms.max(1_500)));
        }
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline && self.focus == pending.peer)
        {
            self.pending_input_ack = None;
            if let Some(reason) = self.focus_watchdog.note_failure(now, "input ack timeout") {
                self.note_watchdog_action(reason);
            }
            tracing::warn!("focus watchdog: input ack timed out; reclaiming local focus");
            self.reclaim_local_focus().await;
            self.focus_guard_until =
                Some(now + Duration::from_millis(self.settings.watchdog_timeout_ms.max(1_500)));
        }
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.cancel_pending_lease("input lease ack timed out").await;
            if let Some(reason) = self
                .focus_watchdog
                .note_failure(now, "input lease ack timeout")
            {
                self.note_watchdog_action(reason);
            }
        }
        // A target that still owns local focus must not hold an expired
        // remote lease. Clear synthetic state and record the bounded event.
        if self.focus == self.local
            && self
                .input_lease
                .lease()
                .is_some_and(|_| !self.input_lease.is_active(Self::now_ms()))
        {
            self.input_lease.clear();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            if let Some(reason) = self.focus_watchdog.note_lease_expired(now) {
                self.note_watchdog_action(reason);
            }
        }
        if self.pending_lease.is_none() && self.focus != self.local {
            self.mesh
                .broadcast(focus_message(self.focus, self.generation, None, 0, 0))
                .await;
            self.mesh
                .send(
                    self.focus,
                    MeshMessage::Heartbeat {
                        target: hex(&self.focus.0),
                        source: hex(&self.local.0),
                        epoch: self.generation,
                    },
                )
                .await;
        }
    }

    async fn on_outputs_tick(&mut self) {
        let (revision, outputs) = local_outputs(&self.layout);
        self.mesh
            .broadcast(MeshMessage::Outputs {
                peer: hex(&self.local.0),
                revision,
                outputs,
            })
            .await;
    }

    async fn on_control_event(&mut self, event: Event) {
        match event {
            Event::EdgePrepare => self.on_edge_prepare().await,
            Event::LocalActivity { key } => self.on_local_activity(key).await,
            Event::LocalKey { event } => self.on_local_key(event).await,
            Event::InputDevicesUnavailable => self.on_input_devices_unavailable(),
            Event::LogindState(state) => self.on_logind_state(state).await,
            Event::PrepareForSleep(sleeping) => self.on_prepare_for_sleep(sleeping).await,
            Event::ClipboardLocal { message } => self.on_clipboard_local(message).await,
            Event::WarpStarted { generation } => self.on_warp_started(generation),
            Event::WarpCompleted { generation } => self.on_warp_completed(generation).await,
            Event::Edge {
                output,
                side,
                along,
                reply,
            } => self.on_edge_command(output, side, along, reply).await,
            Event::UpdateSettings { patch, reply } => self.on_update_settings(patch, reply).await,
            Event::EdgeDwell { token } => self.on_edge_dwell(token).await,
            Event::EdgeCancel => {
                self.cancel_pending_edge();
                self.cancel_pending_lease("edge cancelled").await;
            }
            Event::OutputsReported { revision, outputs } => {
                self.peer_outputs
                    .insert(self.local, (revision, outputs.clone()));
                publish_peer_outputs(&self.shared_status, &self.peer_outputs);
                self.mesh
                    .broadcast(MeshMessage::Outputs {
                        peer: hex(&self.local.0),
                        revision,
                        outputs,
                    })
                    .await;
                // Topology edges are keyed by real output ids. A newly
                // reported id must be projected without waiting for another
                // topology edit, or a 2x2 setup silently loses its edge.
                sync_layout_from_topology(
                    &self.network_state,
                    &self.layout,
                    &self.layout_path,
                    &self.shared_status,
                    self.local,
                );
            }
            Event::PairDone => self.mesh.reload(),
            Event::PeerPaired {
                peer,
                network,
                inviter,
            } => self.on_peer_paired(peer, network, inviter).await,
            Event::NetworkPrepared { id } => {
                let active = self
                    .network_state
                    .lock()
                    .expect("network state mutex")
                    .active()
                    .map(ToOwned::to_owned);
                if active.as_deref() == Some(id.as_str()) {
                    if self.mesh.network() != id {
                        self.force_focus_takeover = true;
                        self.mesh.set_network(id.clone());
                        self.mesh.reconnect();
                        self.connected.clear();
                    }
                    refresh_network_status(
                        &self.shared_status,
                        &self.network_state,
                        &self.peer_store,
                        &self.connected,
                    );
                    sync_layout_from_topology(
                        &self.network_state,
                        &self.layout,
                        &self.layout_path,
                        &self.shared_status,
                        self.local,
                    );
                }
            }
            Event::NetworkCreate { name, reply } => self.on_network_create(name, reply).await,
            Event::NetworkActivate { id, reply } => self.on_network_activate(id, reply).await,
            Event::NetworkLeave { network, reply } => self.on_network_leave(network, reply).await,
            Event::NetworkClose { network, reply } => self.on_network_close(network, reply).await,
            Event::SetDeviceName { name, reply } => self.on_set_device_name(name, reply).await,
            Event::Away { reply } => self.on_away(reply).await,
            Event::ResumeNetwork { reply } => self.on_resume_network(reply).await,
            Event::SetTopology { topology, reply } => self.on_set_topology(topology, reply).await,
            Event::Reconnect { reply } => self.on_reconnect(reply).await,
            Event::Capture {
                enabled: false,
                reply,
            } => self.on_capture_off(reply).await,
            Event::Capture {
                enabled: true,
                reply,
            } => self.on_capture_on(reply).await,
            Event::Shutdown { reply } => self.on_shutdown(reply).await,
            Event::TakeFocus { reply } => self.on_take_focus(reply).await,
        }
    }

    async fn on_local_activity(&mut self, key: bool) {
        self.recover_unlock_continuity_from_physical_input();
        if !key && !self.conflict_pointer_preempts {
            return;
        }
        if self.input_lease.lease().is_none() {
            return;
        }
        let Some(lease) = self
            .input_lease
            .revoke_for_local_input(Self::now_ms(), self.conflict_cooldown_ms)
        else {
            return;
        };
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.last_input_reject = None;
        self.reject_input(
            lease.source,
            lease.epoch as u32,
            0,
            RejectReason::LocalInput,
        )
        .await;
        tracing::info!(
            source = %hex(&lease.source.0),
            cooldown_ms = self.conflict_cooldown_ms,
            pointer = !key,
            "local input preempted the remote lease"
        );
    }

    fn reset_emergency_gesture(&mut self) {
        if let Some(router) = self.emergency.as_mut() {
            router.reset();
        }
    }

    fn note_watchdog_action(&mut self, reason: &'static str) {
        self.watchdog_last_action = reason.to_owned();
        if let Ok(mut status) = self.shared_status.lock() {
            status.watchdog_last_action = reason.to_owned();
        }
    }

    async fn trigger_local_emergency(&mut self) {
        tracing::info!("local emergency gesture reclaimed focus");
        self.reclaim_local_focus().await;
    }

    async fn on_local_key(&mut self, event: InputEvent) {
        self.recover_unlock_continuity_from_physical_input();
        let now = Instant::now();
        let focus_local = self.focus == self.local;
        let lease_active = self.input_lease.lease().is_some();
        let outcome = self.emergency.as_mut().map(|router| {
            router.observe(
                event,
                now,
                self.network_presence,
                self.platform_session,
                focus_local,
                lease_active,
            )
        });
        match outcome {
            Some(EmergencyOutcome::Reclaimed) => self.trigger_local_emergency().await,
            Some(EmergencyOutcome::Refused) => {
                tracing::info!("emergency gesture refused while inactive or rate-limited")
            }
            _ => {}
        }
    }

    async fn on_edge_prepare(&mut self) {
        if self.settings.focus_lock
            || self.warp_pending
            || self
                .edge_suppressed_until
                .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        if self.session_enabled() && self.focus == self.local {
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .is_some();
            if active {
                tracing::info!("edge approach: preparing local devices");
                send_helper(&self.helper, HelperCommand::PrepareLocal).await;
            }
        }
    }

    fn on_input_devices_unavailable(&mut self) {
        // Keep the requested capture state. The helper loop owns the retry
        // and will grab as soon as a device appears or the helper restarts.
        // Dropping this flag here made a later hotplug look like "not
        // requested", so a remote focus could never get local input back.
        tracing::debug!("local helper has no input devices; capture intent retained");
    }

    fn on_warp_started(&mut self, warp_generation: u32) {
        // Suppress only the side the warp lands on, briefly.
        // Resetting three times for 120ms made rapid return
        // crossings hit a locked edge.
        if self.focus == self.local && warp_generation == self.generation as u32 {
            // Suppress every edge on the target briefly. At a
            // corner the compositor may report the
            // perpendicular edge first, so suppressing only
            // the side opposite the source is not enough.
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        }
    }

    async fn on_warp_completed(&mut self, warp_generation: u32) {
        if self.focus == self.local && warp_generation == self.generation as u32 {
            self.warp_pending = false;
            if !self.deferred_pointer.is_empty() {
                let events = std::mem::take(&mut self.deferred_pointer);
                send_helper(
                    &self.helper,
                    HelperCommand::ApplyNow(InputBatch {
                        epoch: self.generation as u32,
                        seq: 0,
                        events,
                    }),
                )
                .await;
            }
        }
    }

    async fn on_update_settings(&mut self, patch: SettingsPatch, reply: oneshot::Sender<Reply>) {
        let (settings, rules) = match apply_settings_patch(self.settings.clone(), &patch) {
            Ok(value) => value,
            Err(err) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("settings rejected: {err}"),
                ));
                return;
            }
        };
        let emergency = match EmergencyConfig::from_settings(&settings) {
            Ok(config) => EmergencyRouter::new(config),
            Err(err) => {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    format!("emergency gesture rejected: {err}"),
                ));
                return;
            }
        };
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("settings not persisted: {err}"),
            ));
            return;
        }
        self.settings = settings.clone();
        self.pending_input_ack = None;
        self.emergency = Some(emergency);
        self.focus_watchdog.configure(
            settings.watchdog_enabled,
            settings.watchdog_timeout_ms,
            settings.watchdog_threshold,
        );
        self.watchdog_pending = None;
        self.shortcut_filter.set_rules(rules);
        if let Some(milli) = patch.pointer_scale_milli {
            if !self.pointer_scaler.set_scale(f64::from(milli) / 1000.0) {
                let _ = reply.send(Reply::coded(
                    ReplyCode::InvalidSettings,
                    "pointer_scale_milli is out of range",
                ));
                return;
            }
        }
        if let Ok(mut status) = self.shared_status.lock() {
            status.blocked_shortcuts = settings.blocked_shortcuts.clone();
            status.corner_deadzone_px = settings.corner_deadzone_px;
            status.edge_dwell_ms = settings.edge_dwell_ms;
            status.pointer_scale_milli = (settings.pointer_scale * 1000.0).round() as u16;
            status.focus_lock = settings.focus_lock;
            status.emergency_shortcut = settings.emergency_shortcut.clone();
            status.emergency_single_key = settings.emergency_single_key;
            status.emergency_hold_ms = settings.emergency_hold_ms;
            status.emergency_double_tap_ms = settings.emergency_double_tap_ms;
            status.emergency_allow_inactive = settings.emergency_allow_inactive;
            status.watchdog_enabled = settings.watchdog_enabled;
            status.watchdog_timeout_ms = settings.watchdog_timeout_ms;
            status.watchdog_threshold = settings.watchdog_threshold;
            status.watchdog_last_action.clear();
        }
        self.conflict_cooldown_ms = settings.conflict_cooldown_ms;
        self.conflict_pointer_preempts = settings.conflict_pointer_preempts;
        self.remote_lock_allowed = self.last_logind.is_some_and(|state| {
            remote_lock_input_allowed(&state, self.target_uid, settings.remote_unlock)
        });
        if let Ok(mut status) = self.shared_status.lock() {
            status.remote_unlock = settings.remote_unlock;
        }
        if !settings.remote_unlock {
            self.recover_unlock_continuity_from_explicit_command();
        }
        if !self.remote_lock_allowed && self.logind_lockdown {
            // Turning the opt-in off while locked must not leave synthetic
            // keys held on the lock screen.
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.deferred_pointer.clear();
            self.warp_pending = false;
        }
        let _ = reply.send(Reply::ok("settings updated", None));
    }

    async fn on_edge_dwell(&mut self, token: u64) {
        let Some(pending) = self.pending_edge.as_ref() else {
            return;
        };
        if pending.token != token {
            return;
        }
        let Some(pending) = self.pending_edge.take() else {
            return;
        };
        self.on_edge_command_inner(
            pending.output,
            pending.side,
            pending.along,
            pending.reply,
            false,
        )
        .await;
    }

    fn cancel_pending_edge(&mut self) {
        self.entry_edge = None;
        if let Some(pending) = self.pending_edge.take() {
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::EdgeDwellCancelled,
                "edge dwell cancelled",
            ));
        }
    }

    fn corner_deadzone_hit(&self, output: u16, side: Side, along: u16) -> bool {
        let Some((_, _, width, height)) = output_rect(&self.layout, output) else {
            return false;
        };
        let extent = i32::from(match side {
            Side::Left | Side::Right => height,
            Side::Top | Side::Bottom => width,
        });
        in_corner_deadzone(along, extent, self.settings.corner_deadzone_px)
    }

    async fn on_edge_command(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
    ) {
        self.on_edge_command_inner(output, side, along, reply, true)
            .await;
    }

    async fn on_edge_command_inner(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
        allow_dwell: bool,
    ) {
        if !self.session_enabled() {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is suspended",
            ));
            return;
        }
        if self.settings.focus_lock {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusLocked,
                "this machine is blocked from edge handoff",
            ));
            return;
        }
        if self
            .edge_suppressed_until
            .is_some_and(|until| Instant::now() < until)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "entry edge suppressed",
            ));
            return;
        }
        if self.focus != self.local {
            let _ = reply.send(
                Reply::coded(ReplyCode::FocusNotLocal, "this node does not hold focus")
                    .with_param("peer", hex(&self.focus.0)),
            );
            return;
        }
        if self.corner_deadzone_hit(output, side, along) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgeDeadzone,
                "edge crossing is inside a corner deadzone",
            ));
            return;
        }
        let target = self
            .layout
            .lock()
            .expect("layout mutex")
            .resolve(output, side);
        let Some((target, target_output)) = target else {
            let _ = reply.send(
                Reply::coded(ReplyCode::NoPeerOnEdge, "no peer on that edge")
                    .with_param("output", output.to_string())
                    .with_param("side", side.as_str()),
            );
            return;
        };
        if target == self.local || !self.connected.contains(&target) {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::EdgePeerDisconnected,
                    "edge peer is not connected",
                )
                .with_param("peer", hex(&target.0)),
            );
            return;
        }
        let returning = self
            .input_lease
            .lease()
            .is_some_and(|lease| lease.source == target && self.lease_active());
        if self.entry_edge == Some(side) && !returning {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "entry edge is suppressed until the pointer leaves it",
            ));
            return;
        }
        let origin = if self.capture_intent == CaptureIntent::Off && returning {
            InputOrigin::LocalInjectedReturn
        } else {
            InputOrigin::LocalPhysical
        };
        if limina_node::input_state::edge_allowed(
            self.network_presence,
            self.capture_intent,
            origin,
        )
        .is_err()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is off for this edge origin",
            ));
            return;
        }
        if self
            .input_lease
            .lease()
            .is_some_and(|lease| lease.source == target && self.lease_active())
        {
            self.return_to_source(target, side, reply).await;
            return;
        }
        if allow_dwell && self.settings.edge_dwell_ms > 0 {
            self.edge_token = self.edge_token.wrapping_add(1);
            let token = self.edge_token;
            // The desktop bridge uses a 500ms request timeout. A dwell must
            // not hold that connection open, so acknowledge now and keep the
            // actual switch on a receiver-less reply channel.
            let _ = reply.send(Reply::ok("edge dwell pending", None));
            let (dummy_reply, _) = oneshot::channel();
            if let Some(previous) = self.pending_edge.replace(PendingEdge {
                token,
                output,
                side,
                along,
                reply: dummy_reply,
            }) {
                let _ = previous.reply.send(Reply::coded(
                    ReplyCode::EdgeDwellCancelled,
                    "edge dwell superseded",
                ));
            }
            let tx = self.events_tx.clone();
            let delay = Duration::from_millis(self.settings.edge_dwell_ms);
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = tx.send(Event::EdgeDwell { token }).await;
            });
            return;
        }
        if self.pending_lease.is_some() {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "input lease is already pending",
            ));
            return;
        }
        // A new outgoing edge invalidates any warp still in
        // flight for the old direction.
        self.pending_edge = None;
        self.warp_pending = false;
        self.deferred_pointer.clear();
        // Input already queued before the handoff belongs to
        // the old local cursor. Forwarding it after warp makes
        // the target overshoot and can immediately re-trigger
        // the entry edge; drop the stale frames.
        self.pending.clear();
        while self.input_rx.try_recv().is_ok() {}
        let (source_x, source_y, aligned) = {
            let state = self.network_state.lock().expect("network state mutex");
            state
                .topology()
                .and_then(|topology| {
                    topology
                        .nodes()
                        .iter()
                        .find(|node| node.peer == self.local)
                        .map(|node| (node.x, node.y, topology.aligned()))
                })
                .unwrap_or((0, 0, false))
        };
        let source_output =
            output_rect(&self.layout, output).unwrap_or_else(|| workspace_geometry(&self.layout));
        let local_x = i32::from(along.min(1000)) * i32::from(source_output.2) / 1000;
        let local_y = i32::from(along.min(1000)) * i32::from(source_output.3) / 1000;
        let global_x = source_x + source_output.0 + local_x;
        let global_y = source_y + source_output.1 + local_y;
        let epoch = next_generation(self.generation);
        let pending = PendingLease {
            target,
            epoch,
            side,
            along,
            to_output: target_output,
            global_x,
            global_y,
            aligned,
            deadline: Instant::now() + LEASE_ACK_TIMEOUT,
            reply,
        };
        self.pending_lease = Some(pending);
        self.mesh
            .send(
                target,
                MeshMessage::LeaseClaim {
                    target: hex(&target.0),
                    source: hex(&self.local.0),
                    epoch,
                    side: Some(side.as_str().to_owned()),
                    along,
                    to_output: target_output,
                    global_x,
                    global_y,
                    aligned,
                },
            )
            .await;
        tracing::info!(
            peer = %hex(&target.0),
            epoch,
            side = side.as_str(),
            "edge claim pending"
        );
    }

    async fn on_peer_paired(&mut self, peer: PeerId, network: String, inviter: bool) {
        tracing::info!(peer=%hex(&peer.0), %network, inviter, "peer paired event");
        if inviter {
            // Pairing may finish after the operator switched
            // networks. Do not touch the new active network.
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() == Some(network.as_str()) {
                if self.mesh.network() != network {
                    self.mesh.set_network(network.clone());
                    self.mesh.reconnect();
                }
                if let Some(snapshot) = build_snapshot(
                    &self.network_state,
                    &self.peer_store,
                    self.local,
                    &self.name,
                    self.identity.tls().cert_der(),
                ) {
                    self.mesh.broadcast(snapshot.clone()).await;
                    self.mesh.send(peer, snapshot).await;
                }
            }
        } else {
            let active = self
                .network_state
                .lock()
                .expect("network state mutex")
                .active()
                .map(ToOwned::to_owned);
            if active.as_deref() == Some(network.as_str()) && self.mesh.network() != network {
                self.mesh.set_network(network.clone());
                self.mesh.reconnect();
            }
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
    }

    async fn on_network_create(
        &mut self,
        requested_name: Option<String>,
        reply: oneshot::Sender<Reply>,
    ) {
        let requested_name = requested_name.unwrap_or_else(|| {
            format!(
                "Network {}",
                self.network_state
                    .lock()
                    .expect("network state mutex")
                    .store()
                    .iter()
                    .count()
                    + 1
            )
        });
        let created = self
            .network_state
            .lock()
            .expect("network state mutex")
            .create(&requested_name);
        match created {
            Ok((id, active)) => {
                if active {
                    self.network_presence = NetworkPresence::Active;
                    self.capture_intent = CaptureIntent::Off;
                    self.input_lease.clear();
                    self.last_input_reject = None;
                    self.mesh.set_network(id.clone());
                    self.mesh.reconnect();
                }
                refresh_network_status(
                    &self.shared_status,
                    &self.network_state,
                    &self.peer_store,
                    &self.connected,
                );
                sync_layout_from_topology(
                    &self.network_state,
                    &self.layout,
                    &self.layout_path,
                    &self.shared_status,
                    self.local,
                );
                let _ = reply.send(Reply::ok(
                    if active {
                        format!("network {requested_name} created and active")
                    } else {
                        format!("network {requested_name} created inactive")
                    },
                    None,
                ));
            }
            Err(err) => {
                let _ = reply.send(
                    Reply::coded(ReplyCode::NetworkSetupFailed, err.to_string())
                        .with_param("network", requested_name),
                );
            }
        }
    }

    async fn on_network_activate(&mut self, id: String, reply: oneshot::Sender<Reply>) {
        let already_active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
            == Some(id.clone());
        if already_active && self.network_presence == NetworkPresence::Active {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        let previous = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let activated = {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.activate(&id)
        };
        if let Err(err) = activated {
            let _ = reply.send(
                Reply::coded(ReplyCode::NetworkSetupFailed, err.to_string())
                    .with_param("network", id),
            );
            return;
        }
        self.release_outgoing_lease().await;
        if let Some(previous) = previous.filter(|previous| previous != &id) {
            let epoch = self
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&previous)
                .map(|record| record.membership_epoch)
                .unwrap_or(1);
            self.mesh
                .broadcast(MeshMessage::NetworkMemberPresence {
                    network: previous.clone(),
                    epoch,
                    peer: hex(&self.local.0),
                    away: true,
                })
                .await;
            self.away_network = Some(previous);
        }
        self.cancel_pending_lease("network switched").await;
        self.network_presence = NetworkPresence::Left;
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        self.network_presence = NetworkPresence::Active;
        if self.away_network.as_deref() == Some(id.as_str()) {
            self.away_network = None;
        }
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        self.force_focus_takeover = true;
        self.mesh.set_network(id.clone());
        self.mesh.reconnect();
        self.connected.clear();
        self.last_input.clear();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        let _ = reply.send(Reply::ok(format!("network {id} activated"), None));
    }

    async fn on_network_leave(&mut self, network: String, reply: oneshot::Sender<Reply>) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkNotActive,
                    "requested network is no longer active",
                )
                .with_param("network", network),
            );
            return;
        }
        self.release_outgoing_lease().await;
        self.cancel_pending_lease("network left").await;
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        self.mesh
            .broadcast(MeshMessage::NetworkMemberLeft {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
            })
            .await;
        self.network_presence = NetworkPresence::Left;
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self
            .network_state
            .lock()
            .expect("network state mutex")
            .leave_active();
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok(format!("left network {network}"), None));
    }

    async fn on_network_close(&mut self, network: String, reply: oneshot::Sender<Reply>) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::NetworkNotActive,
                    "requested network is no longer active",
                )
                .with_param("network", network),
            );
            return;
        }
        self.release_outgoing_lease().await;
        self.cancel_pending_lease("network closed").await;
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch + 1)
            .unwrap_or(2);
        self.mesh
            .broadcast(MeshMessage::NetworkClosed {
                network: network.clone(),
                epoch,
                by: hex(&self.local.0),
            })
            .await;
        self.network_presence = NetworkPresence::Closed;
        self.away_network = None;
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self
            .network_state
            .lock()
            .expect("network state mutex")
            .close_active(epoch);
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok(format!("network {network} closed"), None));
    }

    async fn on_set_topology(&mut self, topology: TopologyAnnounce, reply: oneshot::Sender<Reply>) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let Some(network) = active else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        let allowed: std::collections::HashSet<PeerId> = {
            let store = self.peer_store.lock().expect("peer store mutex");
            std::iter::once(self.local)
                .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                .collect()
        };
        let nodes: std::collections::HashSet<PeerId> =
            topology.nodes.iter().map(|node| node.peer).collect();
        if nodes != allowed {
            let _ = reply.send(Reply::coded(
                ReplyCode::TopologyMembersMismatch,
                "topology must include exactly the active network members",
            ));
            return;
        }
        let mut topology = topology;
        topology.author = self.local;
        if let Some(node) = topology
            .nodes
            .iter_mut()
            .find(|node| node.peer == self.local)
        {
            node.presence = if self.network_presence == NetworkPresence::Away {
                NodePresence::Away
            } else {
                NodePresence::Active
            };
        }
        let current_revision = self
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .map(|graph| graph.revision())
            .unwrap_or(0);
        if topology.revision <= current_revision {
            topology.revision = current_revision.saturating_add(1);
        }
        let stored = {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.replace_topology(topology.clone())
        };
        match stored {
            Ok(()) => {
                self.mesh
                    .broadcast(MeshMessage::Topology {
                        network: network.clone(),
                        topology,
                    })
                    .await;
                refresh_network_status(
                    &self.shared_status,
                    &self.network_state,
                    &self.peer_store,
                    &self.connected,
                );
                sync_layout_from_topology(
                    &self.network_state,
                    &self.layout,
                    &self.layout_path,
                    &self.shared_status,
                    self.local,
                );
                let _ = reply.send(Reply::ok("topology updated", None));
            }
            Err(err) => {
                let _ = reply.send(
                    Reply::coded(ReplyCode::TopologyRejected, err.to_string())
                        .with_param("network", network),
                );
            }
        }
    }

    async fn on_set_device_name(&mut self, requested: String, reply: oneshot::Sender<Reply>) {
        let Some(name) = limina_node::naming::normalize_name(&requested) else {
            let _ = reply.send(Reply::coded(
                ReplyCode::InvalidSettings,
                "device name must be 1..=128 visible characters and not a legacy placeholder",
            ));
            return;
        };
        let mut settings = self.settings.clone();
        settings.device_name = Some(name.clone());
        if let Err(err) = settings.save(&self.settings_path) {
            let _ = reply.send(Reply::coded(
                ReplyCode::SettingsRejected,
                format!("device name not persisted: {err}"),
            ));
            return;
        }
        self.settings = settings;
        self.name = name.clone();
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.set_local_name(&name);
        }
        self.pairing.set_local_name(&name);
        self.mesh.set_name(&name);
        self.mesh.reconnect();
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok(
            limina_node::naming::device_name_update_message(&name),
            self.shared_status.lock().ok().map(|status| status.clone()),
        ));
    }

    async fn on_away(&mut self, reply: oneshot::Sender<Reply>) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let Some(network) = active else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        if self.network_presence == NetworkPresence::Away {
            let _ = reply.send(Reply::ok("network already away", None));
            return;
        }
        self.release_outgoing_lease().await;
        self.cancel_pending_lease("network away").await;
        if let Some(lease) = self.input_lease.lease() {
            self.mesh
                .send(
                    lease.source,
                    MeshMessage::InputRejected {
                        source: hex(&lease.source.0),
                        epoch: lease.epoch as u32,
                        seq: 0,
                        reason: format!("{:?}", RejectReason::Away),
                    },
                )
                .await;
        }
        self.input_lease.clear();
        self.last_input_reject = None;
        self.network_presence = NetworkPresence::Away;
        self.local_capture = false;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.focus = self.local;
        self.entry_edge = None;
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.apply_capture(false).await;
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        self.mesh
            .broadcast(MeshMessage::NetworkMemberPresence {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
                away: true,
            })
            .await;
        let topology = self
            .network_state
            .lock()
            .expect("network state mutex")
            .set_local_presence(NodePresence::Away);
        if let Ok(Some(topology)) = topology {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
        }
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("network away", None));
    }

    async fn on_resume_network(&mut self, reply: oneshot::Sender<Reply>) {
        if self.network_presence != NetworkPresence::Away {
            let _ = reply.send(Reply::ok("network already active", None));
            return;
        }
        let Some(network) = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
        else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        };
        let epoch = self
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        self.network_presence = NetworkPresence::Active;
        self.last_input_reject = None;
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.capture_intent == CaptureIntent::On;
        }
        self.mesh.set_network(network.clone());
        self.mesh.reconnect();
        self.mesh
            .broadcast(MeshMessage::NetworkMemberPresence {
                network: network.clone(),
                epoch,
                peer: hex(&self.local.0),
                away: false,
            })
            .await;
        let topology = self
            .network_state
            .lock()
            .expect("network state mutex")
            .set_local_presence(NodePresence::Active);
        if let Ok(Some(topology)) = topology {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
        }
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("network active", None));
    }

    async fn on_reconnect(&mut self, reply: oneshot::Sender<Reply>) {
        self.cancel_pending_lease("mesh reconnect").await;
        self.reconnect_grace_until = Some(Instant::now() + Duration::from_secs(3));
        self.connected.clear();
        self.last_input.clear();
        self.last_input_reject = None;
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let _ = reply.send(Reply::ok("mesh reconnect requested", None));
    }

    async fn on_capture_off(&mut self, reply: oneshot::Sender<Reply>) {
        self.sleep_latch.forget();
        self.cancel_pending_lease("capture suspended").await;
        if self.capture_intent == CaptureIntent::Off && !self.local_capture {
            let _ = reply.send(Reply::ok("capture already suspended", None));
            return;
        }
        self.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        // Release injected keys/buttons before dropping the
        // grab, then release the physical devices. Both use the
        // critical FIFO so a queued Apply cannot re-press a key.
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        if self.helper.is_some() {
            let (ack_tx, ack_rx) = oneshot::channel();
            send_helper(&self.helper, HelperCommand::ReleaseLocalAck(ack_tx)).await;
            let _ = tokio::time::timeout(Duration::from_millis(250), ack_rx).await;
        } else {
            send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        }
        self.local_capture = false;
        self.reset_emergency_gesture();
        let _ = reply.send(Reply::ok("capture suspended", None));
    }

    async fn on_logind_state(&mut self, state: LogindState) {
        self.last_logind = Some(state);
        let label = lock_status_label(state.locked);
        if let Ok(mut status) = self.shared_status.lock() {
            if status.lock != label {
                status.lock = label.to_owned();
            }
        }
        let previous_session = self.platform_session;
        let was_lockdown = self.logind_lockdown;
        let previous_remote_lock_allowed = self.remote_lock_allowed;
        self.remote_lock_allowed =
            remote_lock_input_allowed(&state, self.target_uid, self.settings.remote_unlock);
        if remote_unlock_gate_closed(previous_remote_lock_allowed, self.remote_lock_allowed) {
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.deferred_pointer.clear();
            self.warp_pending = false;
        }
        let policy = logind_policy(&state, self.target_uid);
        self.platform_session = match policy {
            LogindPolicy::Allow => PlatformSession::Allowed,
            LogindPolicy::Locked => PlatformSession::Locked,
            LogindPolicy::Inactive | LogindPolicy::UserMismatch { .. } => PlatformSession::Inactive,
            LogindPolicy::Unknown => PlatformSession::Unknown,
        };
        match policy {
            LogindPolicy::Allow => {
                if previous_session == PlatformSession::Locked || was_lockdown {
                    let source = self
                        .remote_unlock_source
                        .take()
                        .filter(|_| self.settings.remote_unlock);
                    if let Some(source) = source {
                        let now = Self::now_ms();
                        self.unlock_continuity.on_unlock(
                            Some(source),
                            now,
                            self.settings.remote_unlock_grace_ms,
                        );
                        match self.unlock_continuity {
                            UnlockContinuity::Grace { expires_at_ms, .. } => tracing::info!(
                                source = hex(&source.0),
                                grace_ms = self.settings.remote_unlock_grace_ms,
                                expires_at_ms,
                                "remote unlock ended; starting bounded input grace"
                            ),
                            UnlockContinuity::Expired => tracing::info!(
                                source = hex(&source.0),
                                "remote unlock ended; no grace configured, local recovery required"
                            ),
                            UnlockContinuity::Normal => {}
                        }
                    }
                }
                if self.logind_lockdown && logind_confirms_unlock(&state, self.target_uid) {
                    tracing::info!(
                        "logind session is available again; capture remains suspended until resumed"
                    );
                    self.logind_lockdown = false;
                }
            }
            LogindPolicy::Locked => {
                if previous_session != PlatformSession::Locked {
                    self.unlock_continuity.on_lock();
                    self.remote_unlock_source = None;
                }
                if !self.logind_lockdown {
                    tracing::info!("logind session locked; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::Inactive => {
                self.unlock_continuity.on_lock();
                self.remote_unlock_source = None;
                if !self.logind_lockdown {
                    tracing::info!("logind session inactive; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::Unknown => {
                // Keep a locked-to-unlocked source across a transient unknown
                // snapshot so the bounded grace can begin once logind
                // confirms the target session.
                if !self.logind_lockdown {
                    tracing::warn!("logind session state unknown; releasing capture");
                }
                self.fail_closed_for_logind().await;
            }
            LogindPolicy::UserMismatch { uid } => {
                self.unlock_continuity.on_lock();
                self.remote_unlock_source = None;
                if !self.logind_lockdown {
                    tracing::info!(
                        active_uid = uid,
                        target_uid = self.target_uid,
                        "logind active user differs from the target user; releasing capture"
                    );
                }
                self.fail_closed_for_logind().await;
            }
        }
    }

    /// Lock screen, logout, a user switch, or system sleep is a hard stop:
    /// drop injected state and the local grab without waiting for a Suspend
    /// command. Focus is deliberately left unchanged so peers are not
    /// redirected into a locked or foreign session.
    async fn release_for_stop(&mut self) {
        // Release injected keys/buttons before the physical devices, matching
        // the explicit Suspend ordering so a queued Apply cannot re-press.
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.reset_emergency_gesture();
        self.pending.clear();
        self.deferred_pointer.clear();
        self.early_pointer.clear();
        self.warp_pending = false;
    }

    async fn fail_closed_for_logind(&mut self) {
        self.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        if self.logind_lockdown {
            return;
        }
        self.logind_lockdown = true;
        self.release_for_stop().await;
        // Do not reclaim or broadcast focus: moving focus would make peers
        // capture and send input into this locked/foreign session.
    }

    /// systemd-logind broadcasts PrepareForSleep before suspending and after
    /// waking. Sleep is a hard stop; a wake restores only what was explicitly
    /// enabled before sleep, and only while the latest logind snapshot still
    /// allows input. Repeated sleep notifications keep the first saved state.
    async fn on_prepare_for_sleep(&mut self, sleeping: bool) {
        if sleeping {
            let first = self.sleep_latch.enter_with_intent(
                self.session_enabled(),
                self.local_capture,
                self.capture_intent,
            );
            if first {
                tracing::info!(
                    restore_session = self.sleep_latch.restore_session,
                    restore_capture = self.sleep_latch.restore_capture,
                    "systemd-logind is preparing for sleep; releasing capture"
                );
            }
            // Even when a previous wake signal was lost, a new suspend must
            // release the grab. The first latch keeps the pre-sleep restore
            // state; Resume/Suspend invalidate a stale latch explicitly.
            self.capture_intent = CaptureIntent::Off;
            if let Ok(mut status) = self.shared_status.lock() {
                status.enabled = false;
            }
            self.release_for_stop().await;
            return;
        }

        let Some((restore_session, restore_capture, restore_intent)) =
            self.sleep_latch.leave_with_intent()
        else {
            return;
        };
        // Query logind after wake instead of trusting the last snapshot: the
        // session may have locked while suspended, and a stale pre-sleep
        // "Allow" must never re-enable capture. If the query fails, stay
        // fail-closed and let logind's normal monitor/Resume path recover.
        #[cfg(unix)]
        let fresh = if restore_session {
            read_logind_snapshot(&self.seat).await
        } else {
            None
        };
        #[cfg(windows)]
        let fresh = None;
        if let Some(state) = fresh {
            self.on_logind_state(state).await;
        }
        if !sleep_wake_restores(
            restore_session,
            self.logind_lockdown,
            fresh.as_ref(),
            self.target_uid,
        ) {
            tracing::info!(
                restore_session,
                logind_lockdown = self.logind_lockdown,
                logind_state = ?self.last_logind,
                fresh_logind = fresh.is_none(),
                "sleep ended; capture remains suspended"
            );
            // A control Resume could have raced the wake notification. Enforce
            // the fail-closed state instead of trusting the pre-sleep latch.
            self.capture_intent = CaptureIntent::Off;
            if let Ok(mut status) = self.shared_status.lock() {
                status.enabled = false;
            }
            self.release_for_stop().await;
            return;
        }
        self.capture_intent = restore_intent;
        self.reset_emergency_gesture();
        let desired =
            restore_capture && self.focus != self.local && self.capture_intent == CaptureIntent::On;
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.capture_intent == CaptureIntent::On;
        }
        tracing::info!("sleep ended; capture restored");
    }

    async fn on_capture_on(&mut self, reply: oneshot::Sender<Reply>) {
        if self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .is_none()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        }
        if self.logind_lockdown {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture blocked: the session is locked or another user is active",
            ));
            return;
        }
        self.recover_unlock_continuity_from_explicit_command();
        self.sleep_latch.forget();
        self.capture_intent = CaptureIntent::On;
        self.reset_emergency_gesture();
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = true;
        }
        let _ = reply.send(Reply::ok("capture resumed", None));
    }

    async fn on_shutdown(&mut self, reply: oneshot::Sender<Reply>) {
        self.cancel_pending_lease("daemon shutdown").await;
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        send_helper(&self.helper, HelperCommand::Shutdown).await;
        let _ = reply.send(Reply::ok("limina stopped", None));
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.shutdown_requested = true;
    }

    async fn on_take_focus(&mut self, reply: oneshot::Sender<Reply>) {
        if self.logind_lockdown {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture blocked: the session is locked, inactive, or another user is active",
            ));
            return;
        }
        if self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .is_none()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        }
        self.recover_unlock_continuity_from_explicit_command();
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
        self.input_lease.clear();
        self.pending_input_ack = None;
        self.last_input_reject = None;
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.apply_capture(false).await;
        let message =
            focus_message_with(self.focus, self.generation, None, 0, 0, 0, 0, false, true);
        self.mesh.broadcast(message).await;
        set_focus(
            &self.shared_status,
            self.focus,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        let _ = reply.send(Reply::ok("focus claimed", None));
    }

    async fn on_mesh_event(&mut self, event: MeshEvent) {
        match event {
            MeshEvent::Connected {
                peer,
                name: peer_name,
                network,
            } => self.on_connected(peer, peer_name, network).await,
            MeshEvent::Disconnected { peer, network } => self.on_disconnected(peer, network).await,
            MeshEvent::Pointer {
                peer,
                network,
                epoch,
                seq,
                events,
            } => self.on_pointer(peer, network, epoch, seq, events).await,
            MeshEvent::Message {
                peer,
                network,
                message,
            } => self.on_mesh_message(peer, network, message).await,
        }
    }

    async fn on_connected(&mut self, peer: PeerId, peer_name: String, network: String) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let stored_name = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .get_in(&network, peer)
            .map(|record| record.name.clone());
        let Some(stored_name) = stored_name else {
            tracing::warn!(peer=%hex(&peer.0), %network, "ignoring stale connected event");
            return;
        };
        if active.as_deref() != Some(network.as_str()) {
            tracing::warn!(peer=%hex(&peer.0), %network, "ignoring stale connected event");
            return;
        }
        let peer_name =
            limina_node::naming::trusted_peer_name(Some(&stored_name), Some(&peer_name));
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if let Some(mut record) = store.get_in(&network, peer).cloned() {
                if record.name != peer_name {
                    record.name = peer_name.clone();
                    let _ = store.upsert(record);
                }
            }
        }
        tracing::info!(peer=%hex(&peer.0), "mesh connected");
        self.connected.insert(peer);
        if self.focus == peer {
            self.reconnect_grace_until = None;
        }
        self.last_input.remove(&peer);
        {
            let (revision, outputs) = local_outputs(&self.layout);
            self.mesh
                .broadcast(MeshMessage::Outputs {
                    peer: hex(&self.local.0),
                    revision,
                    outputs,
                })
                .await;
        }
        let named = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let added = state.add_member(peer, &peer_name);
            let active = state.set_presence(peer, NodePresence::Active);
            let placed = state.place_new_member(peer);
            placed
                .ok()
                .flatten()
                .or(active.ok().flatten())
                .or(added.ok().flatten())
        };
        let active_network = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if let (Some(topology), Some(network)) = (named, active_network) {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
        }
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        if let Some(snapshot) = build_snapshot(
            &self.network_state,
            &self.peer_store,
            self.local,
            &self.name,
            self.identity.tls().cert_der(),
        ) {
            self.mesh.send(peer, snapshot).await;
        }
        if !self.focus_initialized {
            self.focus_initialized = true;
            let owner_changed = self.focus != self.local;
            self.focus = self.local;
            // Always stamp the first claim after a daemon start.
            // Sending generation 0 lets a peer with an older claim
            // keep focus indefinitely across restarts.
            self.generation = takeover_generation(self.generation);
            self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
            if owner_changed {
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            }
            set_focus(
                &self.shared_status,
                self.focus,
                self.generation,
                self.local,
                &self.focus_generation_path,
            );
            let desired = self.capture_desired();
            self.apply_capture(desired).await;
        } else if self.focus != self.local {
            self.mesh
                .send(peer, focus_message(self.focus, self.generation, None, 0, 0))
                .await;
        }
        self.force_focus_takeover = false;
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
    }

    async fn on_disconnected(&mut self, peer: PeerId, network: String) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        tracing::info!(peer=%hex(&peer.0), "mesh disconnected");
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer)
        {
            self.cancel_pending_lease("target disconnected").await;
        }
        self.connected.remove(&peer);
        let unreachable = {
            let mut state = self.network_state.lock().expect("network state mutex");
            state.set_presence(peer, NodePresence::Unreachable)
        };
        if let Ok(Some(topology)) = unreachable {
            self.mesh
                .broadcast(MeshMessage::Topology {
                    network: network.clone(),
                    topology,
                })
                .await;
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
        }
        if self
            .input_lease
            .lease()
            .is_some_and(|lease| lease.source == peer)
        {
            self.input_lease.clear();
        }
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| pending.peer == peer)
        {
            self.pending_input_ack = None;
        }
        self.last_input_reject = None;
        self.last_input.remove(&peer);
        self.warp_pending = false;
        self.deferred_pointer.clear();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let reconnect_grace = self
            .reconnect_grace_until
            .is_some_and(|until| Instant::now() < until);
        if self.focus == peer {
            if !reconnect_grace {
                self.reconnect_grace_until = Some(Instant::now() + Duration::from_secs(3));
            }
        } else {
            // A source that disappears can leave a held key or button in the
            // local injector; release them.
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        }
        let desired = self.capture_desired();
        self.apply_capture(desired).await;
    }

    async fn on_pointer(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u32,
        pointer_seq: u64,
        events: Vec<InputEvent>,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !self.connected.contains(&peer) {
            return;
        }
        if self.focus != self.local {
            self.reject_input(peer, epoch, pointer_seq as u32, RejectReason::NotTarget)
                .await;
            return;
        }
        if !self.inbound_allowed_for(peer) {
            let reason = self.inbound_reject_reason_for(peer);
            self.reject_input(peer, epoch, pointer_seq as u32, reason)
                .await;
            return;
        }
        if events.len() > 64
            || events
                .iter()
                .any(|event| event.kind != 0 && event.kind != 2)
        {
            self.reject_input(peer, epoch, pointer_seq as u32, RejectReason::InvalidInput)
                .await;
            return;
        }
        let mut events = events;
        self.pointer_scaler.apply(&mut events);
        if epoch != self.generation as u32 {
            // UDP can arrive before the reliable TCP Focus
            // message that establishes the new epoch. Hold it
            // briefly instead of dropping the first motion.
            if let Some(entry) = self
                .early_pointer
                .iter_mut()
                .find(|(candidate, source, _, _)| *candidate == epoch && *source == peer)
            {
                let room = 2048usize.saturating_sub(entry.3.len());
                entry.3.extend(events.into_iter().take(room));
            } else if self.early_pointer.len() < 16 {
                self.early_pointer
                    .push((epoch, peer, Instant::now(), events));
            }
            return;
        }
        let now = Self::now_ms();
        if let Err(reason) = self.input_lease.inbound(peer, now) {
            self.reject_input(peer, epoch, pointer_seq as u32, reason)
                .await;
            return;
        }
        if let Err(reason) =
            self.input_lease
                .try_acquire(self.local, peer, self.generation, now, LEASE_TTL_MS)
        {
            self.reject_input(peer, epoch, pointer_seq as u32, reason)
                .await;
            return;
        }
        self.note_remote_unlock_source(peer);
        self.last_input_reject = None;
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&peer.0),
                    epoch: self.generation,
                    seq: pointer_seq as u32,
                },
            )
            .await;
        // UDP has its own replay window and relative motion is
        // additive; the strict TCP sequence ordering below
        // must not discard an out-of-order UDP frame. Doing so
        // drops real relative displacement.
        if self.warp_pending {
            let room = 2048usize.saturating_sub(self.deferred_pointer.len());
            self.deferred_pointer.extend(events.into_iter().take(room));
            return;
        }
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: pointer_seq as u32,
                events,
            }),
        )
        .await;
    }

    async fn on_mesh_message(&mut self, peer: PeerId, network: String, message: MeshMessage) {
        // Events can be queued behind a network switch or a
        // replaced session. Only a currently connected peer in
        // the active network may drive focus, input, or membership.
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !self.connected.contains(&peer) {
            return;
        }
        match message {
            MeshMessage::Input {
                source,
                epoch,
                seq,
                events,
            } => {
                self.on_input_message(peer, source, epoch, seq, events)
                    .await
            }
            MeshMessage::InputRejected {
                source,
                epoch,
                seq,
                reason,
            } => {
                self.on_input_rejected(peer, source, epoch, seq, reason)
                    .await
            }
            MeshMessage::LeaseClaim {
                target,
                source,
                epoch,
                side,
                along,
                to_output,
                global_x,
                global_y,
                aligned,
            } => {
                self.on_lease_claim(
                    peer, target, source, epoch, side, along, to_output, global_x, global_y,
                    aligned,
                )
                .await
            }
            MeshMessage::LeaseAck {
                target,
                source,
                epoch,
            } => self.on_lease_ack(peer, target, source, epoch).await,
            MeshMessage::LeaseReject {
                target,
                source,
                epoch,
                reason,
            } => {
                self.on_lease_reject(peer, target, source, epoch, reason)
                    .await
            }
            MeshMessage::LeaseRelease {
                target,
                source,
                epoch,
            } => self.on_lease_release(peer, target, source, epoch).await,
            MeshMessage::InputApplied {
                target,
                source,
                epoch,
                seq,
            } => {
                self.on_input_applied(peer, target, source, epoch, seq)
                    .await
            }
            MeshMessage::Heartbeat {
                target,
                source,
                epoch,
            } => self.on_heartbeat(peer, target, source, epoch).await,
            MeshMessage::Focus {
                owner,
                generation,
                side,
                along,
                to_output,
                global_x,
                global_y,
                aligned,
                takeover,
            } => {
                self.on_focus_message(
                    peer, owner, generation, side, along, to_output, global_x, global_y, aligned,
                    takeover,
                )
                .await
            }
            MeshMessage::Placement { .. } => {
                // Legacy placement gossip was a remote layout mutation channel.
                // Topology is authoritative now.
            }
            MeshMessage::NetworkSnapshot {
                network,
                epoch,
                members,
                topology,
            } => {
                self.on_network_snapshot(peer, network, epoch, members, topology)
                    .await
            }
            MeshMessage::NetworkMemberJoined {
                network,
                epoch,
                inviter,
                member,
            } => {
                self.on_member_joined(peer, network, epoch, inviter, member)
                    .await
            }
            MeshMessage::NetworkMemberPresence {
                network,
                epoch,
                peer: member,
                away,
            } => {
                self.on_member_presence(peer, network, epoch, member, away)
                    .await
            }
            MeshMessage::NetworkMemberLeft {
                network,
                epoch,
                peer: left,
            } => self.on_member_left(peer, network, epoch, left).await,
            MeshMessage::NetworkClosed { network, epoch, by } => {
                self.on_remote_network_closed(peer, network, epoch, by)
                    .await
            }
            MeshMessage::Outputs {
                peer: reported,
                revision,
                outputs,
            } => {
                self.on_remote_outputs(peer, reported, revision, outputs)
                    .await
            }
            MeshMessage::Topology { network, topology } => {
                self.on_topology_message(peer, network, topology).await
            }
            MeshMessage::Clipboard { message } => self.on_remote_clipboard(peer, message).await,
            MeshMessage::Ping | MeshMessage::Hello { .. } => {}
        }
    }

    async fn on_clipboard_local(&mut self, mut message: ClipboardMessage) {
        if !self.clipboard_enabled {
            return;
        }
        if !message.validate() {
            tracing::warn!("rejecting invalid local clipboard payload");
            return;
        }
        match &mut message {
            ClipboardMessage::Offer(offer) => {
                if clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!("dropping local clipboard offer with password-manager MIME");
                    return;
                }
                // The local bridge is not authoritative for its own peer id.
                offer.origin = self.local;
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                if self.clipboard_active.len() >= 64 {
                    if let Some(oldest) = self.clipboard_active.keys().next().copied() {
                        self.clipboard_active.remove(&oldest);
                    }
                }
                self.clipboard_active.insert(offer.transfer_id, self.local);
            }
            ClipboardMessage::Chunk(chunk)
                if self.clipboard_active.get(&chunk.transfer_id) != Some(&self.local) =>
            {
                return;
            }
            ClipboardMessage::Complete { transfer_id }
            | ClipboardMessage::Cancel { transfer_id, .. }
                if self.clipboard_active.get(transfer_id) == Some(&self.local) =>
            {
                self.clipboard_active.remove(transfer_id);
            }
            ClipboardMessage::Complete { .. } | ClipboardMessage::Cancel { .. } => return,
            ClipboardMessage::Chunk(_) => {}
        }
        self.mesh
            .broadcast(MeshMessage::Clipboard { message })
            .await;
    }

    async fn on_remote_clipboard(&mut self, peer: PeerId, message: ClipboardMessage) {
        if !self.clipboard_enabled || !message.validate() {
            return;
        }
        match &message {
            ClipboardMessage::Offer(offer) => {
                if offer.origin != peer
                    || clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    tracing::warn!(peer = %hex(&peer.0), "dropping invalid clipboard offer");
                    self.clipboard_active.remove(&offer.transfer_id);
                    return;
                }
                if !self.clipboard_dedupe.observe(offer) {
                    return;
                }
                if self.clipboard_active.len() >= 64 {
                    self.clipboard_active.clear();
                }
                self.clipboard_active.insert(offer.transfer_id, self.local);
            }
            ClipboardMessage::Chunk(chunk)
                if self.clipboard_active.get(&chunk.transfer_id) != Some(&self.local) =>
            {
                return;
            }
            ClipboardMessage::Complete { transfer_id }
            | ClipboardMessage::Cancel { transfer_id, .. }
                if self.clipboard_active.get(transfer_id) == Some(&self.local) =>
            {
                self.clipboard_active.remove(transfer_id);
            }
            ClipboardMessage::Complete { .. } | ClipboardMessage::Cancel { .. } => return,
            ClipboardMessage::Chunk(_) => {}
        }
        // Do not relay a remote clipboard back into the mesh: the bridge only
        // applies it locally, and the hash latch prevents a copy loop.
        let _ = self.clipboard_tx.send(message);
    }

    async fn on_input_message(
        &mut self,
        peer: PeerId,
        source: String,
        epoch: u32,
        input_seq: u32,
        events: Vec<InputEvent>,
    ) {
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if source != peer {
            self.reject_input(peer, epoch, input_seq, RejectReason::SourceMismatch)
                .await;
            return;
        }
        if self.focus != self.local {
            self.reject_input(peer, epoch, input_seq, RejectReason::NotTarget)
                .await;
            return;
        }
        if !self.inbound_allowed_for(source) {
            let reason = self.inbound_reject_reason_for(source);
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        if epoch != self.generation as u32 {
            self.reject_input(peer, epoch, input_seq, RejectReason::SessionUnavailable)
                .await;
            return;
        }
        if events.len() > 512 || !inbound_input_allowed(&events) {
            self.reject_input(peer, epoch, input_seq, RejectReason::InvalidInput)
                .await;
            return;
        }
        let now = Self::now_ms();
        if let Err(reason) = self.input_lease.inbound(source, now) {
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        if let Err(reason) =
            self.input_lease
                .try_acquire(self.local, source, self.generation, now, LEASE_TTL_MS)
        {
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        self.note_remote_unlock_source(source);
        self.last_input_reject = None;
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&source.0),
                    epoch: self.generation,
                    seq: input_seq,
                },
            )
            .await;
        let mut events = self.shortcut_filter.filter(&events);
        self.pointer_scaler.apply(&mut events);
        if self.warp_pending
            && events
                .iter()
                .all(|event| event.kind == 0 || event.kind == 2)
        {
            let room = 2048usize.saturating_sub(self.deferred_pointer.len());
            self.deferred_pointer.extend(events.into_iter().take(room));
            return;
        }
        let last = self.last_input.entry(source).or_insert((epoch, 0));
        if last.0 == epoch && input_seq <= last.1 {
            return;
        }
        *last = (epoch, input_seq);
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch,
                seq: input_seq,
                events,
            }),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_focus_message(
        &mut self,
        peer: PeerId,
        owner: String,
        incoming: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
        takeover: bool,
    ) {
        let Some(owner) = parse_peer(&owner) else {
            return;
        };
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let owner_member = active.as_deref().is_some_and(|network| {
            owner == self.local
                || (self.connected.contains(&owner)
                    && self
                        .peer_store
                        .lock()
                        .expect("peer store mutex")
                        .contains_in(network, owner))
        });
        if !owner_member {
            return;
        }
        // A takeover may only name the sender or the
        // receiver; arbitrary third-party seizures are
        // rejected.
        if takeover && owner != peer && owner != self.local {
            return;
        }
        let guarded = self
            .focus_guard_until
            .is_some_and(|until| Instant::now() < until);
        let adopt = adopt_focus_claim(focus_claim(
            FocusState {
                local: self.local,
                focus: self.focus,
                generation: self.generation,
                guarded,
            },
            IncomingFocus {
                peer,
                owner,
                incoming,
                has_side: side.is_some(),
                takeover,
            },
        ));
        if adopt {
            // For an edge handoff or a claim from the
            // current owner, the peer's generation is
            // authoritative even if local logical-clock
            // skew made it numerically smaller. Without
            // this, the target drops every pointer UDP
            // packet until the 1s focus announcement.
            // A successfully adopted claim defines the
            // epoch the peers will use for pointer UDP.
            // Align unconditionally, even if the peer's
            // logical clock is numerically behind.
            self.generation = incoming;
            let owner_changed = self.focus != owner;
            self.focus = owner;
            self.last_input_reject = None;
            if self.focus != self.local {
                self.input_lease.clear();
            }
            // The source reports the edge it left. The receiving node enters
            // through the opposite edge; suppress that exact edge until KWin
            // reports the pointer has left it. Otherwise injected cursor
            // motion on the entry pixel immediately bounces focus back.
            self.entry_edge = if self.focus == self.local {
                side.as_deref().and_then(Side::parse).map(Side::opposite)
            } else {
                None
            };
            if self.focus != self.local {
                self.shortcut_filter.reset();
            }
            if self.focus != self.local || side.is_none() {
                self.warp_pending = false;
                self.deferred_pointer.clear();
            }
            if self.focus != self.local {
                self.last_warp = None;
            }
            if owner_changed {
                self.pending_input_ack = None;
                if self.focus != self.local {
                    if let Some(reason) = self.focus_watchdog.note_focus_change(Instant::now()) {
                        self.watchdog_pending = Some(reason);
                    }
                }
                // If set_local_capture is about to
                // release a live grab, it already
                // queues ReleaseAll. Remote->remote
                // changes still need an explicit one.
                let will_release =
                    self.local_capture && (self.focus == self.local || !self.session_enabled());
                if !will_release {
                    self.shortcut_filter.reset();
                    send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                }
                self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
            }
            if self.focus == self.local {
                // Old local frames must not be applied
                // after the target warp.
                self.pending.clear();
                while self.input_rx.try_recv().is_ok() {}
            }
            set_focus(
                &self.shared_status,
                self.focus,
                self.generation,
                self.local,
                &self.focus_generation_path,
            );
            let desired = self.capture_desired();
            self.apply_capture(desired).await;
            if self.focus == self.local {
                // A peer can enter an edge of a node that
                // already owns focus (for example the
                // first crossing after a manual takeover).
                // Warp on every edge-side handoff, not only
                // when the local focus bit changed.
                if let Some(side) = side.as_deref().filter(|_| self.inbound_allowed_for(peer)) {
                    // A warp leaves the target cursor
                    // on the outer pixel. KWin can
                    // emit one delayed entry edge after
                    // the compositor catches up; a 40ms
                    // guard is too short under load and
                    // causes a ping-pong crossing.
                    // The entry edge can arrive after the
                    // warp. Suppress it even when the
                    // warp itself is de-duplicated;
                    // otherwise a queued target edge
                    // immediately bounces focus back.
                    let duplicate_warp = self.last_warp.as_ref().is_some_and(|(at, previous)| {
                        *previous == side && at.elapsed() < Duration::from_millis(40)
                    });
                    if !duplicate_warp {
                        self.deferred_pointer.clear();
                        let workspace = workspace_geometry(&self.layout);
                        let output = output_rect(&self.layout, to_output).unwrap_or(workspace);
                        let entry = if aligned {
                            let (node_x, node_y) = {
                                let state = self.network_state.lock().expect("network state mutex");
                                state
                                    .topology()
                                    .and_then(|topology| {
                                        topology
                                            .nodes()
                                            .iter()
                                            .find(|node| node.peer == self.local)
                                            .map(|node| (node.x, node.y))
                                    })
                                    .unwrap_or((0, 0))
                            };
                            let width = i32::from(output.2.max(17));
                            let height = i32::from(output.3.max(17));
                            match side {
                                "right" => {
                                    Some((8, (global_y - node_y - output.1).clamp(8, height - 9)))
                                }
                                "left" => Some((
                                    width - 9,
                                    (global_y - node_y - output.1).clamp(8, height - 9),
                                )),
                                "top" => Some((
                                    (global_x - node_x - output.0).clamp(8, width - 9),
                                    height - 9,
                                )),
                                "bottom" => {
                                    Some(((global_x - node_x - output.0).clamp(8, width - 9), 8))
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        let queued = send_helper(
                            &self.helper,
                            HelperCommand::Warp {
                                side: side.to_owned(),
                                along,
                                generation: self.generation as u32,
                                output,
                                workspace,
                                entry,
                            },
                        )
                        .await;
                        self.warp_pending = queued;
                        if queued {
                            self.last_warp = Some((Instant::now(), side.to_owned()));
                        } else {
                            tracing::warn!("warp not queued; cursor stays on the source edge");
                        }
                    } else {
                        self.edge_suppressed_until =
                            Some(Instant::now() + Duration::from_millis(80));
                    }
                }
            }
            // Replay pointer packets that arrived
            // before the TCP Focus message established
            // this epoch.
            if self.focus == self.local && self.inbound_allowed_for(peer) {
                let expected = self.generation as u32;
                let mut early = Vec::new();
                let mut remaining = Vec::new();
                for (epoch, source, at, events) in self.early_pointer.drain(..) {
                    if epoch == expected && source == peer {
                        early.extend(events);
                    } else {
                        remaining.push((epoch, source, at, events));
                    }
                }
                self.early_pointer = remaining;
                if !early.is_empty() {
                    if self.warp_pending {
                        let room = 2048usize.saturating_sub(self.deferred_pointer.len());
                        self.deferred_pointer.extend(early.into_iter().take(room));
                    } else {
                        send_helper(
                            &self.helper,
                            HelperCommand::ApplyNow(InputBatch {
                                epoch: expected,
                                seq: 0,
                                events: early,
                            }),
                        )
                        .await;
                    }
                }
            }
        }
    }

    async fn on_network_snapshot(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        members: Vec<MemberInfo>,
        topology: Option<TopologyAnnounce>,
    ) {
        tracing::info!(peer=%hex(&peer.0), %network, members=members.len(), "network snapshot received");
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || !limina_mesh::validate_snapshot(&members)
        {
            tracing::warn!(peer=%hex(&peer.0), active=?active, %network, "snapshot rejected by network/validation");
            return;
        }
        let sender_is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, peer);
        if !sender_is_member {
            tracing::warn!(peer=%hex(&peer.0), %network, "snapshot sender not a member");
            return;
        }
        {
            let state = self.network_state.lock().expect("network state mutex");
            let current_epoch = state.membership_epoch();
            if epoch < current_epoch {
                tracing::debug!(peer=%hex(&peer.0), epoch, current_epoch, "stale network snapshot rejected");
                return;
            }
            if epoch == current_epoch
                && let Some(topology) = topology.as_ref()
            {
                let current: std::collections::HashSet<PeerId> = state
                    .topology()
                    .map(|graph| graph.nodes().iter().map(|node| node.peer).collect())
                    .unwrap_or_default();
                let incoming: std::collections::HashSet<PeerId> =
                    topology.nodes.iter().map(|node| node.peer).collect();
                if current != incoming {
                    tracing::debug!(peer=%hex(&peer.0), epoch, "same-epoch membership change rejected");
                    return;
                }
            }
        }
        let topology_nodes = topology.as_ref().map(|topology| {
            topology
                .nodes
                .iter()
                .map(|node| node.peer)
                .collect::<std::collections::HashSet<_>>()
        });
        for info in &members {
            if info.peer_id == hex(&self.local.0) {
                continue;
            }
            let Some(peer_id) = parse_peer(&info.peer_id) else {
                continue;
            };
            if topology_nodes
                .as_ref()
                .is_some_and(|nodes| !nodes.contains(&peer_id))
            {
                continue;
            }
            let Some(record) = member_record(info, &network) else {
                continue;
            };
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if !store.contains_in(&network, record.peer_id) {
                let _ = store.insert_if_absent(record);
            }
        }
        if let Some(topology) = topology {
            let allowed: std::collections::HashSet<PeerId> = {
                let store = self.peer_store.lock().expect("peer store mutex");
                std::iter::once(self.local)
                    .chain(store.iter_network(&network).map(|peer| peer.peer_id))
                    .collect()
            };
            let nodes: std::collections::HashSet<PeerId> =
                topology.nodes.iter().map(|node| node.peer).collect();
            // A newly joined node starts with a two-node
            // topology of its own. Never let that
            // smaller snapshot overwrite an established
            // network merely because its author id wins
            // the revision tie.
            let (current_epoch, current_nodes): (u64, std::collections::HashSet<PeerId>) = {
                let state = self.network_state.lock().expect("network state mutex");
                (
                    state.membership_epoch(),
                    state
                        .topology()
                        .map(|graph| {
                            graph
                                .nodes()
                                .iter()
                                .map(|node| node.peer)
                                .collect::<std::collections::HashSet<_>>()
                        })
                        .unwrap_or_default(),
                )
            };
            // A snapshot from the same or an older membership epoch may add
            // members but must not erase a node this daemon already removed.
            // A genuinely newer epoch may shrink membership, which is how a
            // quit/leave converges without waiting for a local timeout.
            let membership_changed = current_nodes != nodes;
            // Same-epoch snapshots may refresh presence, positions, or edges
            // only when they describe exactly the same member set. Any add or
            // remove needs a newer epoch, otherwise a peer that missed a leave
            // can silently resurrect the departed node.
            let applied = if nodes.is_subset(&allowed)
                && (epoch > current_epoch || (epoch == current_epoch && !membership_changed))
            {
                let mut state = self.network_state.lock().expect("network state mutex");
                let applied = state
                    .apply_remote_topology(topology, epoch)
                    .unwrap_or(false);
                let _ = state.add_member(self.local, &self.name);
                let local_presence = if self.network_presence == NetworkPresence::Away {
                    NodePresence::Away
                } else {
                    NodePresence::Active
                };
                let _ = state.set_local_presence(local_presence);
                applied
            } else {
                false
            };
            if applied && epoch > current_epoch {
                let mut store = self.peer_store.lock().expect("peer store mutex");
                for record in store
                    .iter_network(&network)
                    .map(|record| record.peer_id)
                    .collect::<Vec<_>>()
                {
                    if !nodes.contains(&record) && record != self.local {
                        let _ = store.remove_in(&network, record);
                    }
                }
            }
            if !applied && epoch < current_epoch {
                tracing::debug!(peer=%hex(&peer.0), epoch, current_epoch, "stale snapshot topology rejected");
            }
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }

    async fn on_member_joined(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        inviter: String,
        member: MemberInfo,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        let sender = parse_peer(&inviter);
        if sender != Some(peer) {
            return;
        }
        {
            let state = self.network_state.lock().expect("network state mutex");
            if epoch < state.membership_epoch() {
                return;
            }
        }
        let inviter_is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, peer);
        if !inviter_is_member {
            return;
        }
        if member.peer_id == hex(&self.local.0) {
            return;
        }
        let Some(record) = member_record(&member, &network) else {
            return;
        };
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            if store.contains_in(&network, record.peer_id) {
                return;
            }
            let _ = store.insert_if_absent(record);
        }
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.add_member(parse_peer(&member.peer_id).unwrap_or(peer), &member.name);
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }

    async fn on_member_presence(
        &mut self,
        sender: PeerId,
        network: String,
        _epoch: u64,
        target: String,
        away: bool,
    ) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        if target != sender || target == self.local {
            return;
        }
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        if away
            && self
                .input_lease
                .lease()
                .is_some_and(|lease| lease.source == target)
        {
            self.input_lease.clear();
            self.last_input_reject = None;
        }
        let changed = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let presence = if away {
                NodePresence::Away
            } else {
                NodePresence::Active
            };
            state.set_presence(target, presence)
        };
        if let Ok(Some(topology)) = changed {
            self.mesh
                .broadcast(MeshMessage::Topology { network, topology })
                .await;
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
        }
    }

    async fn on_member_left(&mut self, peer: PeerId, network: String, epoch: u64, left: String) {
        let Some(left) = parse_peer(&left) else {
            return;
        };
        if left != peer {
            return;
        }
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        // A graceful leave is authoritative for the sender even when this
        // node has since advanced its own membership epoch (for example by
        // admitting another member). Requiring a globally comparable epoch
        // would leave the departed node in the graph forever. The leave is
        // accepted only when the authenticated sender is the departed peer.
        let removed = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.raise_membership_epoch(epoch);
            state.remove_member(left)
        };
        if self
            .input_lease
            .lease()
            .is_some_and(|lease| lease.source == left)
        {
            self.input_lease.clear();
            self.last_input_reject = None;
        }
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_in(&network, left);
        }
        if let Ok(Some(topology)) = removed {
            self.mesh
                .broadcast(MeshMessage::Topology {
                    network: network.clone(),
                    topology,
                })
                .await;
        }
        self.connected.remove(&left);
        self.last_input.remove(&left);
        self.peer_outputs.remove(&left);
        publish_peer_outputs(&self.shared_status, &self.peer_outputs);
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        if self.focus == left {
            self.focus = self.local;
            self.entry_edge = None;
            self.generation = takeover_generation(self.generation);
            self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
            self.mesh
                .broadcast(focus_message(self.focus, self.generation, None, 0, 0))
                .await;
            set_focus(
                &self.shared_status,
                self.focus,
                self.generation,
                self.local,
                &self.focus_generation_path,
            );
            let desired = self.capture_desired();
            self.apply_capture(desired).await;
        }
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        sync_layout_from_topology(
            &self.network_state,
            &self.layout,
            &self.layout_path,
            &self.shared_status,
            self.local,
        );
        self.mesh.reload();
    }

    async fn on_remote_network_closed(
        &mut self,
        peer: PeerId,
        network: String,
        epoch: u64,
        by: String,
    ) {
        let Some(sender) = parse_peer(&by) else {
            return;
        };
        if sender != peer {
            return;
        }
        let is_member = self
            .peer_store
            .lock()
            .expect("peer store mutex")
            .contains_in(&network, sender);
        if !is_member {
            return;
        }
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) {
            return;
        }
        self.cancel_pending_lease("network closed by peer").await;
        self.network_presence = NetworkPresence::Closed;
        self.away_network = None;
        self.capture_intent = CaptureIntent::Off;
        self.input_lease.clear();
        self.last_input_reject = None;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
            status.pairing_error = Some(format!("network closed by {}", hex(&sender.0)));
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
        {
            let mut store = self.peer_store.lock().expect("peer store mutex");
            let _ = store.remove_network(&network);
        }
        {
            let mut state = self.network_state.lock().expect("network state mutex");
            let _ = state.close_remote(&network, epoch);
        }
        self.connected.clear();
        self.last_input.clear();
        self.mesh.set_network("__inactive__");
        self.mesh.reconnect();
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
    }

    async fn on_remote_outputs(
        &mut self,
        peer: PeerId,
        reported: String,
        revision: u64,
        outputs: Vec<OutputAnnounce>,
    ) {
        let Some(reported_peer) = parse_peer(&reported) else {
            return;
        };
        if reported_peer != peer || !self.connected.contains(&peer) || !valid_outputs(&outputs) {
            return;
        }
        let active_member = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned)
            .is_some_and(|network| {
                self.peer_store
                    .lock()
                    .expect("peer store mutex")
                    .contains_in(&network, peer)
            });
        if !active_member {
            return;
        }
        let replace = self
            .peer_outputs
            .get(&peer)
            .is_none_or(|(known, _)| revision >= *known);
        if replace {
            self.peer_outputs.insert(peer, (revision, outputs));
            publish_peer_outputs(&self.shared_status, &self.peer_outputs);
        }
    }

    async fn on_topology_message(
        &mut self,
        peer: PeerId,
        network: String,
        topology: TopologyAnnounce,
    ) {
        let active = self
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        if active.as_deref() != Some(network.as_str()) || topology.author != peer {
            return;
        }
        let allowed: std::collections::HashSet<PeerId> = {
            let store = self.peer_store.lock().expect("peer store mutex");
            if !store.contains_in(&network, peer) {
                return;
            }
            std::iter::once(self.local)
                .chain(store.iter_network(&network).map(|record| record.peer_id))
                .collect()
        };
        if !topology
            .nodes
            .iter()
            .all(|node| allowed.contains(&node.peer))
        {
            return;
        }
        let applied = {
            let mut state = self.network_state.lock().expect("network state mutex");
            let applied = state.apply_topology(topology).is_ok();
            if applied {
                let local_presence = if self.network_presence == NetworkPresence::Away {
                    NodePresence::Away
                } else {
                    NodePresence::Active
                };
                let _ = state.set_local_presence(local_presence);
            }
            applied
        };
        if applied {
            refresh_network_status(
                &self.shared_status,
                &self.network_state,
                &self.peer_store,
                &self.connected,
            );
            sync_layout_from_topology(
                &self.network_state,
                &self.layout,
                &self.layout_path,
                &self.shared_status,
                self.local,
            );
        }
    }

    /// Emergency escape: reclaim local focus with a fresh generation, drop
    /// injected keys and the physical grab, and tell the mesh this was an
    async fn reclaim_local_focus(&mut self) {
        if self.focus != self.local {
            self.mesh
                .send(
                    self.focus,
                    MeshMessage::LeaseRelease {
                        target: hex(&self.focus.0),
                        source: hex(&self.local.0),
                        epoch: self.generation,
                    },
                )
                .await;
        }
        self.focus = self.local;
        self.entry_edge = None;
        self.generation = takeover_generation(self.generation);
        self.focus_guard_until = Some(Instant::now() + Duration::from_millis(40));
        self.input_lease.clear();
        self.last_input_reject = None;
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.apply_capture(false).await;
        self.mesh
            .broadcast(focus_message_with(
                self.local,
                self.generation,
                None,
                0,
                0,
                0,
                0,
                false,
                true,
            ))
            .await;
        set_focus(
            &self.shared_status,
            self.local,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
    }

    async fn on_input_event(&mut self, event: InputEvent) {
        if event.kind == 2 {
            self.cancel_pending_edge();
        }
        self.pending.push(event);
        // EV_SYN(0)/SYN_REPORT(0) ends an input frame.
        let frame_end = self
            .pending
            .last()
            .is_some_and(|event| event.kind == 0 && event.code == 0);
        if !frame_end {
            return;
        }
        let events = std::mem::take(&mut self.pending);
        self.seq = self.seq.wrapping_add(1);
        if !self.session_enabled() {
            return;
        }
        if self.focus != self.local {
            let now = Instant::now();
            let lease_active = self.input_lease.lease().is_some();
            let mut consumed = false;
            let mut reclaimed = false;
            if let Some(router) = self.emergency.as_mut() {
                for event in &events {
                    consumed |= router.consumes(event);
                    if router.observe(
                        *event,
                        now,
                        self.network_presence,
                        self.platform_session,
                        false,
                        lease_active,
                    ) == EmergencyOutcome::Reclaimed
                    {
                        reclaimed = true;
                        break;
                    }
                }
            }
            if reclaimed {
                self.trigger_local_emergency().await;
                return;
            }
            if consumed {
                return;
            }
            self.note_outbound_input(self.focus, self.generation as u32, self.seq);
        }
        if self.focus == self.local {
            // Local physical input is never filtered by `blocked_shortcuts`;
            // the filter is applied only when remote events are injected.
            send_helper(
                &self.helper,
                HelperCommand::Apply(InputBatch {
                    epoch: self.generation as u32,
                    seq: self.seq,
                    events,
                }),
            )
            .await;
        } else if !events.is_empty()
            && events
                .iter()
                .all(|event| event.kind == 0 || event.kind == 2)
        {
            self.mesh
                .send_pointer(
                    self.focus,
                    InputBatch {
                        epoch: self.generation as u32,
                        seq: self.seq,
                        events,
                    },
                )
                .await;
        } else {
            self.mesh
                .send(
                    self.focus,
                    MeshMessage::Input {
                        source: hex(&self.local.0),
                        epoch: self.generation as u32,
                        seq: self.seq,
                        events,
                    },
                )
                .await;
        }
    }
}

#[cfg(test)]
mod logind_policy_tests {
    use super::{
        LogindPolicy, LogindState, focus_owner_can_handoff, lock_status_label,
        logind_confirms_unlock, logind_policy, remote_lock_input_allowed,
        remote_unlock_gate_closed,
    };
    use limina_proto::PeerId;

    const TARGET: u32 = 1000;

    fn state(locked: Option<bool>, active_uid: Option<u32>) -> LogindState {
        LogindState {
            locked,
            active: Some(true),
            active_uid,
        }
    }

    fn state_with_active(
        active: Option<bool>,
        locked: Option<bool>,
        active_uid: Option<u32>,
    ) -> LogindState {
        LogindState {
            locked,
            active,
            active_uid,
        }
    }

    #[test]
    fn locked_session_fails_closed() {
        assert_eq!(
            logind_policy(&state(Some(true), Some(TARGET)), TARGET),
            LogindPolicy::Locked
        );
    }

    #[test]
    fn unlocked_target_user_allows_capture() {
        assert_eq!(
            logind_policy(&state(Some(false), Some(TARGET)), TARGET),
            LogindPolicy::Allow
        );
    }

    #[test]
    fn unlocked_other_user_fails_closed() {
        assert_eq!(
            logind_policy(&state(Some(false), Some(2000)), TARGET),
            LogindPolicy::UserMismatch { uid: 2000 }
        );
    }

    #[test]
    fn unknown_state_fails_closed() {
        assert_eq!(
            logind_policy(&state(None, None), TARGET),
            LogindPolicy::Unknown
        );
        assert_eq!(
            logind_policy(&state(None, Some(TARGET)), TARGET),
            LogindPolicy::Unknown
        );
        assert_eq!(
            logind_policy(&state(Some(false), None), TARGET),
            LogindPolicy::Unknown
        );
    }

    #[test]
    fn closing_remote_unlock_gate_only_releases_on_true_to_false() {
        assert!(remote_unlock_gate_closed(true, false));
        assert!(!remote_unlock_gate_closed(false, true));
        assert!(!remote_unlock_gate_closed(true, true));
        assert!(!remote_unlock_gate_closed(false, false));
    }

    #[test]
    fn remote_lock_input_requires_locked_active_target_user_and_opt_in() {
        assert!(remote_lock_input_allowed(
            &state(Some(true), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(true), Some(TARGET)),
            TARGET,
            false
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(false), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(true), Some(2000)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state_with_active(Some(false), Some(true), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &LogindState::default(),
            TARGET,
            true
        ));
    }

    #[test]
    fn inactive_session_fails_closed() {
        assert_eq!(
            logind_policy(
                &state_with_active(Some(false), Some(false), Some(TARGET)),
                TARGET
            ),
            LogindPolicy::Inactive
        );
    }

    #[test]
    fn other_user_fails_closed_even_when_lock_is_unknown() {
        assert_eq!(
            logind_policy(&state(None, Some(2000)), TARGET),
            LogindPolicy::UserMismatch { uid: 2000 }
        );
    }

    #[test]
    fn only_a_confirmed_unlock_clears_a_lockdown() {
        assert!(logind_confirms_unlock(
            &state(Some(false), Some(TARGET)),
            TARGET
        ));
        assert!(!logind_confirms_unlock(&state(None, Some(TARGET)), TARGET));
        assert!(!logind_confirms_unlock(&state(Some(false), None), TARGET));
        assert!(!logind_confirms_unlock(
            &state(Some(false), Some(2000)),
            TARGET
        ));
    }

    #[test]
    fn status_lock_labels_match_the_cli_contract() {
        assert_eq!(lock_status_label(Some(true)), "Locked");
        assert_eq!(lock_status_label(Some(false)), "Unlocked");
        assert_eq!(lock_status_label(None), "Unknown");
    }

    #[test]
    fn wake_restores_only_prior_enabled_state_with_allowed_logind() {
        let allow = state(Some(false), Some(TARGET));
        let locked = state(Some(true), Some(TARGET));
        let inactive = state_with_active(Some(false), Some(false), Some(TARGET));
        let unknown = LogindState::default();
        let mismatch = state(Some(false), Some(2000));
        let cases = [
            (true, Some(&allow), true),
            (true, Some(&locked), false),
            (true, Some(&inactive), false),
            (true, Some(&unknown), false),
            (true, Some(&mismatch), false),
            (true, None, false),
            (false, Some(&allow), false),
            (false, Some(&locked), false),
            (false, Some(&inactive), false),
            (false, Some(&unknown), false),
            (false, Some(&mismatch), false),
            (false, None, false),
        ];
        for (restore_session, last_logind, expected) in cases {
            assert_eq!(
                super::sleep_wake_restores(restore_session, false, last_logind, TARGET),
                expected,
                "restore_session={restore_session} logind={last_logind:?}"
            );
        }
    }

    #[test]
    fn wake_never_bypasses_a_logind_lockdown() {
        let allow = state(Some(false), Some(TARGET));
        assert!(!super::sleep_wake_restores(
            true,
            true,
            Some(&allow),
            TARGET
        ));
        assert!(!super::sleep_wake_restores(
            false,
            true,
            Some(&allow),
            TARGET
        ));
    }

    #[test]
    fn sleep_latch_invalidates_duplicate_restore() {
        let mut latch = super::SleepLatch::default();
        assert!(latch.enter(true, true));
        // A duplicate PrepareForSleep(true) is a new release cycle but must
        // not restore the stale pre-first-sleep state.
        assert!(!latch.enter(true, true));
        assert_eq!(latch.leave(), Some((false, false)));
        // A duplicate wake without a new sleep must be a no-op.
        assert_eq!(latch.leave(), None);
    }

    #[test]
    fn sleep_latch_handles_a_disabled_session() {
        let mut latch = super::SleepLatch::default();
        assert!(latch.enter(false, false));
        assert_eq!(latch.leave(), Some((false, false)));
        assert!(latch.enter(true, false));
        assert_eq!(latch.leave(), Some((true, false)));
    }

    #[test]
    fn current_focus_owner_can_handoff_to_a_target() {
        let local = PeerId([1; 16]);
        let source = PeerId([2; 16]);
        let third = PeerId([3; 16]);
        assert!(focus_owner_can_handoff(local, local, source));
        assert!(focus_owner_can_handoff(source, local, source));
        assert!(!focus_owner_can_handoff(third, local, source));
    }

    #[test]
    fn sleep_latch_preserves_an_explicit_capture_intent() {
        let mut latch = super::SleepLatch::default();
        assert!(latch.enter_with_intent(true, false, super::CaptureIntent::Off));
        assert_eq!(
            latch.leave_with_intent(),
            Some((true, false, super::CaptureIntent::Off))
        );
        assert!(latch.enter_with_intent(true, true, super::CaptureIntent::On));
        assert_eq!(
            latch.leave_with_intent(),
            Some((true, true, super::CaptureIntent::On))
        );
    }
}

#[cfg(test)]
mod windows_session_policy_tests {
    use super::session_logind_state;

    #[test]
    fn unlocked_session_allows_and_locked_or_missing_session_fails_closed() {
        let unlocked = session_logind_state(Some(2), Some(false), 0);
        assert_eq!(unlocked.locked, Some(false));
        assert_eq!(unlocked.active, Some(true));
        assert_eq!(unlocked.active_uid, Some(0));

        let locked = session_logind_state(Some(2), Some(true), 0);
        assert_eq!(locked.locked, Some(true));

        let unavailable = session_logind_state(Some(2), None, 0);
        assert_eq!(unavailable.active, Some(false));

        let disconnected = session_logind_state(None, None, 0);
        assert_eq!(disconnected.active, Some(false));
        assert_eq!(disconnected.locked, None);
    }
}

#[cfg(test)]
mod local_settings_tests {
    use super::{apply_settings_patch, in_corner_deadzone};
    use limina_config::LocalSettings;
    use limina_ipc::SettingsPatch;

    #[test]
    fn unrelated_patches_tolerate_legacy_shortcut_entries() {
        let legacy = LocalSettings {
            blocked_shortcuts: vec!["Power".to_owned(), "Ctrl+Nope".to_owned()],
            ..Default::default()
        };
        let patch = SettingsPatch {
            focus_lock: Some(true),
            ..Default::default()
        };
        let (settings, rules) =
            apply_settings_patch(legacy, &patch).expect("unrelated patch must still apply");
        assert!(settings.focus_lock);
        assert!(rules.is_empty());
    }

    #[test]
    fn duplicate_chords_are_rejected_order_independently() {
        let patch = SettingsPatch {
            blocked_shortcuts: Some(vec!["a+b+c".to_owned(), "c+b+a".to_owned()]),
            ..Default::default()
        };
        let err = apply_settings_patch(LocalSettings::default(), &patch)
            .expect_err("duplicate chord must be rejected");
        assert!(err.contains("duplicates"), "{err}");
    }

    #[test]
    fn reserved_shortcuts_are_rejected_by_the_patch_path() {
        for shortcut in [
            "Power",
            "SysRq",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+F1",
            "Super+L",
        ] {
            let patch = SettingsPatch {
                blocked_shortcuts: Some(vec![shortcut.to_owned()]),
                ..Default::default()
            };
            let err = apply_settings_patch(LocalSettings::default(), &patch)
                .expect_err("reserved shortcut must be rejected");
            assert!(err.contains("reserved"), "{shortcut}: {err}");
        }
    }

    #[test]
    fn corner_deadzone_scales_with_edge_extent() {
        assert!(!in_corner_deadzone(500, 1080, 0));
        assert!(in_corner_deadzone(0, 1080, 32));
        assert!(in_corner_deadzone(29, 1080, 32));
        assert!(!in_corner_deadzone(30, 1080, 32));
        assert!(in_corner_deadzone(971, 1080, 32));
        assert!(!in_corner_deadzone(500, 1080, 32));
        assert!(in_corner_deadzone(0, 100, 512), "deadzone clamps at half");
        assert!(!in_corner_deadzone(500, 100, 512));
    }

    #[test]
    fn settings_patch_validates_and_builds_shortcut_rules() {
        let patch = SettingsPatch {
            blocked_shortcuts: Some(vec!["Ctrl+Alt+K".to_owned(), "a+b+c".to_owned()]),
            corner_deadzone_px: Some(24),
            edge_dwell_ms: Some(250),
            pointer_scale_milli: Some(1500),
            focus_lock: Some(true),
            remote_unlock: Some(true),
            remote_unlock_grace_ms: Some(60_000),
            emergency_shortcut: Some("Ctrl+Alt+Shift+F12".to_owned()),
            emergency_single_key: Some(true),
            emergency_hold_ms: Some(1200),
            emergency_double_tap_ms: Some(350),
            emergency_allow_inactive: None,
            watchdog_enabled: Some(true),
            watchdog_timeout_ms: Some(3000),
            watchdog_threshold: Some(3),
            conflict_cooldown_ms: Some(2200),
            conflict_pointer_preempts: Some(true),
        };
        let (settings, rules) =
            apply_settings_patch(LocalSettings::default(), &patch).expect("valid settings patch");
        assert_eq!(settings.blocked_shortcuts.len(), 2);
        assert_eq!(settings.corner_deadzone_px, 24);
        assert_eq!(settings.edge_dwell_ms, 250);
        assert_eq!(settings.pointer_scale, 1.5);
        assert_eq!(settings.conflict_cooldown_ms, 2200);
        assert!(settings.conflict_pointer_preempts);
        assert!(settings.focus_lock);
        assert!(settings.remote_unlock);
        assert_eq!(settings.remote_unlock_grace_ms, 60_000);
        assert_eq!(settings.emergency_shortcut, "Ctrl+Alt+Shift+F12");
        assert!(settings.emergency_single_key);
        assert!(settings.watchdog_enabled);
        assert_eq!(settings.watchdog_timeout_ms, 3000);
        assert_eq!(rules.len(), 2);

        let invalid = SettingsPatch {
            blocked_shortcuts: Some(vec!["Ctrl+Nope".to_owned()]),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid).is_err());
        let invalid_scale = SettingsPatch {
            pointer_scale_milli: Some(0),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_scale).is_err());
    }
}
