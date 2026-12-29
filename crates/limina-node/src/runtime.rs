use crate::status_feed::StatusFeed;
use std::collections::{HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use limina_config::{Identity, LocalSettings, NetworkStore, Paths, PeerRecord, PeerStore};
use limina_input::HeldInput;
use limina_input::pointer::PointerScaler;
use limina_input::shortcuts::{Shortcut, parse_shortcut, shortcuts_conflict};
use limina_ipc::{LeaseView, RejectView, Reply, ReplyCode, SettingsPatch, Status};
use limina_layout::{Layout, map_overlap_position};
use limina_mesh::{LeaseExit, MemberInfo, MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_node::focus::{next_generation, project_focus, set_focus, takeover_generation};
use limina_node::hex;
use limina_node::input_state::{
    CaptureIntent, EDGE_ATTRIBUTION_HOLD, ENTRY_EDGE_ARM_DISTANCE_PX, EdgeDecision, InboundLease,
    InputOrigin, LeaseBook, NetworkPresence, OutboundLease, OutboundState, PlatformSession,
    PointerLeasePolicy, RejectPeers, RejectReason, TargetHandoff, TargetHandoffSlot,
    claim_entry_edge, entry_motion_inward, handoff_already_resolved, handoff_candidate_matches,
    handoff_candidate_matches_wire, is_pointer_motion, lease_epoch_matches_wire,
    push_handoff_events, remote_pointer_attributed, target_edge_decision, validate_handoff_request,
};
use limina_node::network::NetworkState;
use limina_node::session::{LogindState, SessionGate, remote_lock_input_allowed};
use limina_proto::wire as lw;
use limina_proto::{
    InputBatch, InputEvent, NodePresence, OutputAnnounce, PeerId, Side, TopologyAnnounce,
};
use tokio::sync::{mpsc, oneshot};

use crate::cli::Args;
use crate::consts::SESSION_PORT;
use crate::control::{ControlMode, serve_control};
use crate::events::{Event, HelperEdgeCandidate};
use crate::helper_bridge::{
    HelperCommand, HelperHandle, HelperLoopChannels, HelperLoopConfig, helper_loop,
    inbound_input_allowed, output_rect, release_local_immediate, release_local_keep_keys_immediate,
    send_helper, set_local_capture, workspace_geometry,
};
use crate::pairing::PairingService;
use crate::platform::libc_getuid;
use crate::status_view::{network_views, peer_views, project_peer_live, publish_peer_outputs};
use limina_node::edge_push::EdgePush;
use limina_node::emergency::{EmergencyConfig, EmergencyOutcome, EmergencyRouter};
use limina_node::watchdog::FocusWatchdog;
use status::refresh_network_status_for;

mod bootstrap;
mod calibration;
mod dispatch;
pub(crate) mod edge;
mod focus;
mod input;
mod lease;
mod manual;
mod network;
pub(crate) mod network_state;
mod session;
#[cfg(test)]
use network_state::member_info;
use network_state::{
    build_snapshot, member_record, project_layout_from_topology, sync_layout_from_topology,
};
mod session_state;
mod settings;
mod status;
pub(crate) mod suppress;
mod visual;

pub(crate) use crate::runtime_support::{
    InboundShortcutFilter, calibration_seam_sort_key, calibration_session_order,
    emergency_gesture_pending, filter_action_hotkeys, in_corner_deadzone, lease_release_message,
    lease_return_message, local_outputs, observe_action_hotkey, parse_calibration_action,
    parse_peer, pointer_only_events, policy_suppression_started, pure_pointer_batch,
    reciprocal_claim_cancels_outbound, reject_game_mode_edge, sync_action_side_buttons,
    valid_outputs, validated_return_warp_side,
};

use bootstrap::run_inner;
use lease::HandoffState;
#[cfg(test)]
use settings::{apply_settings_patch, apply_settings_patch_for};

pub(crate) const CONTROL_CHANNEL: usize = 64;
const LEASE_TTL_MS: u64 = 300_000;
const LEASE_ACK_TIMEOUT: Duration = Duration::from_millis(450);
/// How long the source waits for the handoff candidate to acknowledge the
/// retarget claim before it returns to the old target.
const HANDOFF_ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a target keeps a handoff request outstanding. The source resolves
/// it with a commit (release) or a `LeaseHandoffReject` well before this.
const HANDOFF_PENDING_TTL_MS: u64 = 2_000;
pub(super) const WARP_PENDING_TIMEOUT: Duration = Duration::from_millis(500);

fn wake_is_hot_status(wake: &Wake) -> bool {
    match wake {
        Wake::PointerFlush => true,
        Wake::Input(Some(events)) => pointer_only_events(events),
        Wake::Mesh(Some(MeshEvent::Pointer { .. }))
        | Wake::Control(Some(Event::LocalActivity { .. }))
        | Wake::Control(Some(Event::EdgePrepare)) => true,
        Wake::Mesh(Some(MeshEvent::Message {
            message: MeshMessage::Input { events, .. },
            ..
        })) => pointer_only_events(events),
        _ => false,
    }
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
                if events
                    .send(Event::PrepareForSleep {
                        sleeping,
                        ack: None,
                    })
                    .await
                    .is_err()
                {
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
                    // notification cannot pin a stale lock state. Periodic
                    // refreshes are emitted even when unchanged, so a wake
                    // snapshot observed through a separate D-Bus query cannot
                    // leave the monitor cache suppressing the recovery state.
                    if !session::emit_logind_forced(events, last, read_logind_state(&session).await).await {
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
fn windows_power_session_state(target_uid: u32) -> Option<LogindState> {
    let session = limina_ipc::active_session_id()?;
    let locked = limina_ipc::session_locked(session);
    Some(session_logind_state(Some(session), locked, target_uid))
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

pub(crate) struct HelperRestart {
    pub(crate) request: mpsc::Receiver<()>,
}

pub(crate) async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    run_inner(args, None, None, None, None).await
}

#[cfg(windows)]
pub(crate) async fn run_with_shutdown(
    args: Args,
    shutdown: Arc<AtomicBool>,
    drained: Arc<AtomicBool>,
    power_events: Option<mpsc::Receiver<(bool, std::sync::mpsc::SyncSender<()>)>>,
    helper_restart: Option<HelperRestart>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_inner(
        args,
        Some(shutdown),
        Some(drained),
        power_events,
        helper_restart,
    )
    .await
}

#[derive(Default)]
struct InputPeerState {
    last: (u64, u64),
    reorder: lw::DiscreteReorderBuffer,
}

pub(crate) struct Runtime {
    pub(crate) network: network_state::NetworkRuntimeState,
    local: PeerId,
    shared_status: Arc<StatusFeed>,
    mesh: MeshHandle,
    helper: Option<HelperHandle>,
    events_rx: mpsc::Receiver<Event>,
    mesh_rx: mpsc::Receiver<MeshEvent>,
    input_rx: mpsc::Receiver<Vec<InputEvent>>,
    _input_keepalive: mpsc::Sender<Vec<InputEvent>>,
    focus_state: focus::FocusWatchdogCoordinator,
    seq: u64,
    pending: Vec<InputEvent>,
    last_input: HashMap<PeerId, InputPeerState>,
    watchdog: tokio::time::Interval,
    focus_announce: tokio::time::Interval,
    outputs_announce: tokio::time::Interval,
    pub(crate) edge_state: edge::EdgeCoordinator,
    inbound_held: HashMap<PeerId, HeldInput>,
    pub(crate) session_state: session_state::SessionGateCoordinator,
    leases: LeaseBook,
    last_input_reject: Option<(PeerId, u64, String)>,
    #[cfg_attr(windows, allow(dead_code))]
    seat: String,
    conflict_cooldown_ms: u64,
    conflict_pointer_preempts: bool,
    conflict_mode: limina_config::ConflictMode,
    pub(crate) clipboard: crate::clipboard::ClipboardCoordinator,
    calibration: calibration::CalibrationCoordinator,
    shutdown_requested: bool,
    shutdown: Option<Arc<AtomicBool>>,
    drained: Option<Arc<AtomicBool>>,
    settings_path: PathBuf,
    pub(crate) settings: LocalSettings,
    shortcut_filter: InboundShortcutFilter,
    pointer_scaler: PointerScaler,
    peer_pointer_scalers: HashMap<PeerId, PointerScaler>,
    events_tx: mpsc::Sender<Event>,
    pending_lease: Option<PendingLease>,
    input_telemetry: InputTelemetry,
    pending_input_ack: Option<PendingInputAck>,
    last_remote_pointer_at: Option<Instant>,
    last_local_pointer_at: Option<Instant>,
    #[cfg(test)]
    released_outbounds: Vec<(PeerId, u64)>,
    #[cfg(test)]
    presence_events: Vec<(Option<PeerId>, String, u64, bool)>,
    #[cfg(test)]
    presence_broadcast_mesh: Vec<String>,
    #[cfg(test)]
    topology_sent: Vec<(PeerId, String, PeerId)>,
}

pub(crate) struct PendingEdge {
    token: u64,
    pub(crate) output: u16,
    pub(crate) side: Side,
    pub(crate) along: u16,
    pub(crate) position: Option<i32>,
    reply: oneshot::Sender<Reply>,
    helper_edge: bool,
}

/// One local edge attempt waiting for outward raw displacement. The bridge
/// reply stays held until the barrier is satisfied, cancelled, or times out.
pub(crate) struct PendingPush {
    pub(crate) output: u16,
    pub(crate) side: Side,
    pub(crate) along: u16,
    pub(crate) position: Option<i32>,
    reply: oneshot::Sender<Reply>,
    push: EdgePush,
    /// True when no client waits on `reply` (the Windows helper edge report).
    /// A cancelled attempt must reset its edge latch so pushing again can
    /// re-report the same physical edge.
    helper_edge: bool,
}

/// Remote-injected edge push or dwell while the source's pointer is on this
/// target. Raw pre-scale displacement feeds `push`; the held edge reply is
/// answered only when the action runs or is cancelled.
pub(crate) struct PendingRemotePush {
    pub(crate) output: u16,
    pub(crate) side: Side,
    pub(crate) along: u16,
    pub(crate) position: Option<i32>,
    reply: oneshot::Sender<Reply>,
    push: EdgePush,
    source: PeerId,
    epoch: u64,
    helper_edge: bool,
}

use crate::input_telemetry::{InputTelemetry, percentile};

struct PendingInputAck {
    peer: PeerId,
    epoch: u64,
    seq: u64,
    deadline: Instant,
    sent_at: Instant,
}

struct PendingLease {
    target: PeerId,
    epoch: u64,
    /// The edge a claim crossed, or `None` for a manual target switch.
    side: Option<Side>,
    /// A zero-dwell edge handshake must survive a transient rebound
    /// `EdgeCancel`; manual and nonzero-dwell claims still cancel promptly.
    cancel_on_edge_cancel: bool,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

/// A target-requested retarget in flight. The active outbound lease and the
/// focus projection stay on `from`/`from_epoch` until the candidate acks.
#[derive(Debug, Clone, Copy)]
struct PendingHandoff {
    from: PeerId,
    from_epoch: u64,
    next: PeerId,
    next_epoch: u64,
    handoff_id: u64,
    deadline: Instant,
}

enum Wake {
    Watchdog,
    FocusTick,
    OutputsTick,
    EdgePushTimeout,
    PointerFlush,
    Control(Option<Event>),
    Mesh(Option<MeshEvent>),
    Input(Option<Vec<InputEvent>>),
    HelperRestart(Option<()>),
}

/// Sleep until an optional barrier deadline. `None` parks forever so the
/// select arm costs nothing when no push is pending.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

impl Runtime {
    fn record_rejection(&mut self, peer: PeerId, epoch: u64, reason: RejectReason) {
        self.record_rejection_text(peer, epoch, format!("{reason:?}"));
    }

    fn record_rejection_text(&mut self, peer: PeerId, epoch: u64, reason: String) {
        self.leases.record_rejection(peer, epoch, reason.clone());
        self.last_input_reject = Some((peer, epoch, reason));
    }

    fn clear_rejection(&mut self) {
        self.leases.clear_rejection();
        self.last_input_reject = None;
    }

    fn now_ms() -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START
            .get_or_init(Instant::now)
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }

    async fn reject_input(&mut self, peer: PeerId, epoch: u64, seq: u64, reason: RejectReason) {
        let text = format!("{reason:?}");
        let already_sent =
            self.last_input_reject
                .as_ref()
                .is_some_and(|(last_peer, last_epoch, last_reason)| {
                    *last_peer == peer && *last_epoch == epoch && last_reason == &text
                });
        if already_sent {
            return;
        }
        self.record_rejection(peer, epoch, reason);
        self.mesh
            .send(
                peer,
                MeshMessage::InputRejected {
                    source: hex(&peer.0),
                    epoch,
                    seq,
                    reason: text,
                },
            )
            .await;
    }

    async fn run_loop(
        &mut self,
        mut helper_restart: Option<HelperRestart>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        settings::configure_initial_action_hotkeys(self);
        crate::clipboard_runtime::enforce_clipboard_gate(self).await;
        let mut last_status_refresh: Option<Instant> = None;
        loop {
            if self
                .shutdown
                .as_ref()
                .is_some_and(|shutdown| shutdown.load(Ordering::Acquire))
            {
                self.input_telemetry.sync_high_res_timer(false);
                self.shutdown_for_service().await;
                if let Some(drained) = self.drained.as_ref() {
                    drained.store(true, Ordering::Release);
                }
                return Ok(());
            }
            let push_deadline = self.push_deadline();
            let pointer_deadline = self.input_telemetry.pointer.deadline();
            let wake = tokio::select! {
                _ = self.watchdog.tick() => Wake::Watchdog,
                _ = self.focus_announce.tick() => Wake::FocusTick,
                _ = self.outputs_announce.tick() => Wake::OutputsTick,
                _ = wait_until(push_deadline) => Wake::EdgePushTimeout,
                _ = wait_until(pointer_deadline) => Wake::PointerFlush,
                event = self.events_rx.recv() => Wake::Control(event),
                event = self.mesh_rx.recv() => Wake::Mesh(event),
                event = self.input_rx.recv() => Wake::Input(event),
                request = async {
                    match helper_restart.as_mut() {
                        Some(restart) => restart.request.recv().await,
                        None => std::future::pending().await,
                    }
                } => Wake::HelperRestart(request),
            };
            let hot_status_path = wake_is_hot_status(&wake);
            let focus_tick = matches!(wake, Wake::FocusTick);
            let mut focus_tick_refreshed_status = false;
            match wake {
                Wake::Watchdog => {
                    #[cfg(unix)]
                    let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                }
                Wake::FocusTick => {
                    focus_tick_refreshed_status = self.on_focus_tick().await;
                }
                Wake::OutputsTick => dispatch::on_outputs_tick(self).await,
                Wake::EdgePushTimeout => self.on_edge_push_timeout(),
                Wake::PointerFlush => self.on_pointer_flush().await,
                Wake::Control(None) | Wake::Mesh(None) => {
                    self.input_telemetry.sync_high_res_timer(false);
                    break;
                }
                Wake::Control(Some(event)) => {
                    dispatch::on_control_event(self, event).await;
                    if self.shutdown_requested {
                        self.input_telemetry.sync_high_res_timer(false);
                        return Ok(());
                    }
                }
                Wake::Mesh(Some(event)) => {
                    self.on_mesh_event(event).await;
                }
                Wake::Input(None) => continue,
                Wake::Input(Some(events)) => {
                    self.on_input_batch(events).await;
                }
                Wake::HelperRestart(Some(())) => {
                    self.restart_helper_for_mode_change().await;
                }
                Wake::HelperRestart(None) => {
                    helper_restart = None;
                }
            }
            focus::flush_focus_recovery(self).await;
            self.input_telemetry.sync_high_res_timer(
                self.outbound_active().is_some()
                    && self.network.network_presence == NetworkPresence::Active
                    && self.session_state.session.platform_session == PlatformSession::Allowed,
            );
            if focus_tick {
                if focus_tick_refreshed_status {
                    last_status_refresh = Some(Instant::now());
                }
            } else {
                self.maybe_refresh_runtime_status(&mut last_status_refresh, hot_status_path);
            }
        }
        Ok(())
    }

    async fn on_focus_tick(&mut self) -> bool {
        let mut status_changed = false;
        self.edge_state
            .early_pointer
            .retain(|(_, _, at, _)| at.elapsed() < Duration::from_millis(100));
        // Holds produce no further input frames; poll the monitor-derived
        // gesture. It is independent of capture and focus, so this works
        // while another node owns focus and while this node is capturing
        // nothing.
        let now = Instant::now();
        if self.edge_state.warp_pending
            && self
                .edge_state
                .warp_deadline
                .is_some_and(|deadline| now >= deadline)
        {
            let generation = self
                .edge_state
                .warp_generation
                .unwrap_or(self.focus_state.generation as u32);
            let warp_epoch = self
                .edge_state
                .warp_epoch
                .unwrap_or(self.focus_state.generation);
            let deferred = std::mem::take(&mut self.edge_state.deferred_pointer);
            self.edge_state.clear_warp_state();
            let current_epoch = self.focus_state.generation;
            if warp_epoch == current_epoch && !deferred.is_empty() {
                send_helper(
                    &self.helper,
                    HelperCommand::ApplyNow(InputBatch {
                        epoch: current_epoch,
                        seq: 0,
                        events: deferred,
                    }),
                )
                .await;
            }
            tracing::warn!(
                generation,
                "warp completion timed out; flushing deferred pointer"
            );
        }
        let now_ms = Self::now_ms();
        let focus_local = self.focus_state.focus == self.local;
        let lease_active = self.leases.has_active_inbound(now_ms);
        let emergency_outcome = self.edge_state.emergency.as_mut().map(|router| {
            router.check(
                now,
                self.network.network_presence,
                self.session_state.session.platform_session,
                focus_local,
                lease_active,
            )
        });
        match emergency_outcome {
            Some(EmergencyOutcome::Reclaimed) => {
                self.trigger_local_emergency().await;
                status_changed = true;
            }
            Some(EmergencyOutcome::Local) => suppress::clear(self),
            Some(EmergencyOutcome::Refused) => {
                tracing::info!("emergency gesture refused while inactive or rate-limited")
            }
            _ => {}
        }
        // A target that vanished must not keep the local grab closed. This is
        // a direct release; no global focus takeover is broadcast.
        let outbound_unreachable = self
            .outbound_active()
            .is_some_and(|lease| !self.network.connected.contains(&lease.target));
        if outbound_unreachable {
            if let Some(reason) = self.focus_state.focus_watchdog.note_unreachable(now) {
                self.focus_state.note_watchdog_action(reason);
            }
            tracing::warn!("outbound target is unreachable; returning local input");
            self.stop_outbound().await;
            status_changed = true;
        }
        if self.settings.watchdog_enabled
            && self
                .pending_input_ack
                .as_ref()
                .is_some_and(|pending| now >= pending.deadline)
        {
            self.pending_input_ack = None;
            if let Some(reason) = self
                .focus_state
                .focus_watchdog
                .note_failure(now, "input ack timeout")
            {
                self.focus_state.note_watchdog_action(reason);
            }
            tracing::warn!("input ack timed out; releasing the outbound lease");
            self.stop_outbound().await;
            status_changed = true;
        }
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.cancel_pending_lease("input lease ack timed out").await;
            status_changed = true;
            if let Some(reason) = self
                .focus_state
                .focus_watchdog
                .note_failure(now, "input lease ack timeout")
            {
                self.focus_state.note_watchdog_action(reason);
            }
        }
        if self
            .edge_state
            .handoff
            .pending
            .is_some_and(|handoff| now >= handoff.deadline)
        {
            self.abort_handoff("handoff ack timed out", true).await;
            status_changed = true;
            if let Some(reason) = self
                .focus_state
                .focus_watchdog
                .note_failure(now, "input handoff timeout")
            {
                self.focus_state.note_watchdog_action(reason);
            }
        }
        if self
            .edge_state
            .handoff
            .target
            .pending()
            .is_some_and(|handoff| handoff.is_expired(now_ms))
        {
            self.edge_state.pending_handoff_source = None;
            self.edge_state
                .handoff
                .target
                .reject("source did not resolve the handoff request in time");
            tracing::warn!(
                "source did not resolve the edge handoff request; keeping the inbound lease"
            );
        }
        let expired_inbounds = self.leases.take_expired_inbounds(now_ms);
        if !expired_inbounds.is_empty() {
            status_changed = true;
            suppress::clear(self);
            let remaining = self.leases.has_active_inbound(now_ms);
            if !remaining {
                self.inbound_held.clear();
                self.input_telemetry.sas_armed.clear();
                self.input_telemetry.lock_armed.clear();
                self.shortcut_filter.reset();
                self.edge_state.clear_entry_edge();
                self.edge_state.clear_warp_state();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            }
            for lease in &expired_inbounds {
                input::invalidate_input_reorder(self, lease.source);
                self.input_telemetry.sas_armed.remove(&lease.source);
                self.input_telemetry.lock_armed.remove(&lease.source);
                self.cancel_remote_edge_pending_for(
                    lease.source,
                    lease.epoch,
                    "inbound lease expired",
                );
                self.edge_state
                    .cancel_target_handoff_for_lease(lease.source, lease.epoch);
                self.edge_state.clear_entry_edge_for(lease.source);
                if remaining {
                    self.release_inbound_source_input(lease.source).await;
                }
                self.reject_input(lease.source, lease.epoch, 0, RejectReason::LeaseExpired)
                    .await;
            }
            self.focus_state.sync_projection(&self.leases);
            if !remaining {
                self.focus_state.note_focus_transition();
            }
            if let Some(reason) = self.focus_state.focus_watchdog.note_lease_expired(now) {
                self.focus_state.note_watchdog_action(reason);
            }
        }
        if self
            .leases
            .outbound()
            .is_some_and(|lease| lease.state == OutboundState::Active && lease.is_expired(now_ms))
        {
            if let Some(reason) = self.focus_state.focus_watchdog.note_lease_expired(now) {
                self.focus_state.note_watchdog_action(reason);
            }
            tracing::warn!("outbound lease expired; returning local input");
            self.stop_outbound().await;
            status_changed = true;
        }
        if let Some(lease) = self.outbound_active()
            && now_ms.saturating_sub(self.input_telemetry.lease_heartbeat_ms) >= 2_000
        {
            self.input_telemetry.lease_heartbeat_ms = now_ms;
            self.leases
                .refresh_outbound(lease.target, lease.epoch, now_ms, LEASE_TTL_MS);
            self.mesh
                .send(
                    lease.target,
                    MeshMessage::Heartbeat {
                        target: hex(&lease.target.0),
                        source: hex(&self.local.0),
                        epoch: lease.epoch,
                    },
                )
                .await;
        }
        if status_changed {
            self.refresh_runtime_status();
        }
        status_changed
    }

    async fn trigger_local_emergency(&mut self) {
        tracing::info!("local emergency gesture reclaimed focus");
        self.reclaim_local_focus().await;
    }

    async fn on_capture_off(&mut self, reply: oneshot::Sender<Reply>) {
        input::exit_game_mode(self).await;
        suppress::clear(self);
        self.session_state.session.forget_sleep();
        let had_local_capture = self.session_state.local_capture;
        self.session_state.local_capture = false;
        self.session_state.helper_release_grace = false;
        // Capture-off is a teardown: never replay input that was buffered
        // while a target handoff was waiting for its candidate ack.
        self.cancel_pending_edge();
        self.abort_handoff("capture suspended", false).await;
        self.cancel_pending_lease("capture suspended").await;
        self.edge_state.clear_transient_input();
        self.edge_state.pending_handoff_source = None;
        self.edge_state.handoff.target.reject("capture suspended");
        self.input_telemetry.sync_high_res_timer(false);
        if let Some(lease) = self.leases.clear_outbound() {
            self.mesh
                .send(
                    lease.target,
                    MeshMessage::LeaseRelease {
                        target: hex(&lease.target.0),
                        source: hex(&self.local.0),
                        epoch: lease.epoch,
                    },
                )
                .await;
            self.pending_input_ack = None;
            self.edge_state.entry_edge_armed = false;
            self.edge_state.edge_suppressed_until =
                Some(Instant::now() + Duration::from_millis(80));
            self.focus_state.sync_projection(&self.leases);
            #[cfg(test)]
            self.released_outbounds.push((lease.target, lease.epoch));
        }
        if self.session_state.session.capture_intent == CaptureIntent::Off && !had_local_capture {
            self.refresh_runtime_status();
            let _ = reply.send(Reply::ok("capture already suspended", None));
            return;
        }
        self.session_state.session.capture_intent = CaptureIntent::Off;
        // Release injected keys/buttons before dropping the grab unless an
        // active inbound target still owns its synthetic held keys.
        self.shortcut_filter.reset();
        if !self.leases.has_active_inbound(Self::now_ms()) {
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.inbound_held.clear();
            self.input_telemetry.sas_armed.clear();
            self.input_telemetry.lock_armed.clear();
            release_local_immediate(&self.helper).await;
        } else {
            release_local_keep_keys_immediate(&self.helper).await;
        }
        self.session_state.local_capture = false;
        self.edge_state.reset_emergency_gesture();
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok("capture suspended", None));
    }

    async fn on_capture_on(&mut self, reply: oneshot::Sender<Reply>) {
        if crate::pairing::lock_recover(&self.network.network_state)
            .active()
            .is_none()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoActiveNetwork,
                "no active network",
            ));
            return;
        }
        if self.network.network_presence == NetworkPresence::Away {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture suspended while away",
            ));
            return;
        }
        if let Some(refusal) = self.session_state.session.capture_on_refusal() {
            let _ = reply.send(session::capture_on_refusal_reply(refusal));
            return;
        }
        self.session_state.session.forget_sleep();
        self.session_state.session.capture_intent = CaptureIntent::On;
        self.edge_state.reset_emergency_gesture();
        let desired = self
            .session_state
            .session
            .capture_desired(self.focus_state.focus, self.local);
        self.apply_capture(desired).await;
        self.refresh_runtime_status();
        let _ = reply.send(Reply::ok("capture resumed", None));
    }

    /// Helper mode switch: release leases and ask the active helper to exit
    /// gracefully before the supervisor terminates leftovers.
    async fn restart_helper_for_mode_change(&mut self) {
        self.release_all_leases(RejectReason::NotTarget).await;
        self.edge_state.clear_transient_input();
        self.clear_rejection();
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.session_state.local_capture = false;
        self.refresh_runtime_status();
        send_helper(&self.helper, HelperCommand::Shutdown).await;
    }

    /// Service stop path: release every lease so peers can recover, ask the
    /// helper to release devices and exit, and give it a bounded moment to do
    /// so before the service terminates leftovers. Unlike an explicit
    /// `Shutdown` control command there is no reply to send.
    async fn shutdown_for_service(&mut self) {
        self.release_all_leases(RejectReason::NotTarget).await;
        self.edge_state.clear_transient_input();
        self.clear_rejection();
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.session_state.local_capture = false;
        self.refresh_runtime_status();
        send_helper(&self.helper, HelperCommand::Shutdown).await;
        if let Some(shutdown) = &self.shutdown {
            shutdown.store(true, Ordering::Release);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.shutdown_requested = true;
    }

    async fn on_shutdown(&mut self, reply: oneshot::Sender<Reply>) {
        self.release_all_leases(RejectReason::NotTarget).await;
        self.edge_state.clear_transient_input();
        self.clear_rejection();
        self.session_state.session.capture_intent = CaptureIntent::Off;
        self.session_state.local_capture = false;
        self.refresh_runtime_status();
        send_helper(&self.helper, HelperCommand::Shutdown).await;
        if let Some(shutdown) = &self.shutdown {
            shutdown.store(true, Ordering::Release);
        }
        let _ = reply.send(Reply::ok("limina stopped", None));
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.shutdown_requested = true;
    }
}

#[cfg(test)]
mod session_gate_runtime_tests {
    use limina_ipc::ReplyCode;
    use limina_node::input_state::{
        CaptureIntent, NetworkPresence, PlatformSession, RejectReason, capture_desired,
        inbound_verdict,
    };
    use limina_node::session::{CaptureRefusal, SessionGate};
    use limina_proto::PeerId;

    #[test]
    fn gate_enforces_capture_and_inbound_decisions() {
        let local = PeerId([0x11; 16]);
        let focus = PeerId([0x22; 16]);
        let presences = [
            NetworkPresence::Active,
            NetworkPresence::Away,
            NetworkPresence::Left,
            NetworkPresence::Closed,
        ];
        let sessions = [
            PlatformSession::Allowed,
            PlatformSession::Locked,
            PlatformSession::Inactive,
            PlatformSession::Unknown,
            PlatformSession::Blocked,
        ];
        for presence in presences {
            for platform_session in sessions {
                for remote_lock_allowed in [false, true] {
                    let gate = SessionGate {
                        platform_session,
                        remote_lock_allowed,
                        ..SessionGate::default()
                    };
                    assert_eq!(
                        gate.session_enabled(presence),
                        presence == NetworkPresence::Active
                            && platform_session == PlatformSession::Allowed
                    );
                    for intent in [CaptureIntent::Off, CaptureIntent::On] {
                        let gate = SessionGate {
                            capture_intent: intent,
                            ..gate
                        };
                        assert_eq!(
                            gate.capture_desired(focus, local),
                            capture_desired(intent, focus, local)
                        );
                    }
                    let expected = inbound_verdict(presence, platform_session, remote_lock_allowed);
                    assert_eq!(gate.inbound_allowed(presence), expected.is_ok());
                    assert_eq!(
                        gate.inbound_reject_reason(presence),
                        expected.err().unwrap_or(RejectReason::NotTarget)
                    );
                }
            }
        }
    }

    #[test]
    fn blocked_session_is_disabled_and_unavailable() {
        let gate = SessionGate {
            platform_session: PlatformSession::Blocked,
            remote_lock_allowed: true,
            ..SessionGate::default()
        };
        assert!(!gate.session_enabled(NetworkPresence::Active));
        assert!(!gate.inbound_allowed(NetworkPresence::Active));
        assert_eq!(
            gate.inbound_reject_reason(NetworkPresence::Active),
            RejectReason::SessionUnavailable
        );
    }

    #[test]
    fn capture_on_command_refuses_blocked_and_locked_sessions() {
        let blocked = SessionGate {
            platform_session: PlatformSession::Blocked,
            ..SessionGate::default()
        };
        assert_eq!(
            blocked.capture_on_refusal(),
            Some(CaptureRefusal::PlatformBlocked)
        );
        let reply = super::session::capture_on_refusal_reply(CaptureRefusal::PlatformBlocked);
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture blocked: the session is unavailable");

        let locked = SessionGate {
            platform_session: PlatformSession::Locked,
            logind_lockdown: true,
            ..SessionGate::default()
        };
        let refusal = locked
            .capture_on_refusal()
            .expect("a logind lockdown must refuse capture on");
        let reply = super::session::capture_on_refusal_reply(refusal);
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(
            reply.message,
            "capture blocked: the session is locked or another user is active"
        );

        let allowed = SessionGate {
            platform_session: PlatformSession::Allowed,
            logind_lockdown: false,
            ..SessionGate::default()
        };
        assert_eq!(allowed.capture_on_refusal(), None);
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
    use super::{apply_settings_patch, apply_settings_patch_for, in_corner_deadzone};
    use limina_config::LocalSettings;
    use limina_ipc::SettingsPatch;

    #[test]
    fn invalid_stored_blocked_shortcuts_fail_validation() {
        let invalid = LocalSettings {
            blocked_shortcuts: vec!["Power".to_owned(), "Ctrl+Nope".to_owned()],
            ..Default::default()
        };
        let patch = SettingsPatch {
            edge_suppress_shortcut: Some("Ctrl+Alt+Shift+Pause".to_owned()),
            ..Default::default()
        };
        let err = apply_settings_patch(invalid, &patch)
            .expect_err("invalid stored shortcut must not be silently skipped");
        assert!(err.contains("reserved") || err.contains("invalid"), "{err}");
    }

    #[test]
    fn windows_remote_unlock_requires_admin_windows_and_clears_on_disable() {
        let remote_only = SettingsPatch {
            remote_unlock: Some(true),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch_for(LocalSettings::default(), &remote_only, true).is_err());
        let (linux, _) = apply_settings_patch_for(LocalSettings::default(), &remote_only, false)
            .expect("Linux remote unlock stays independent");
        assert!(linux.remote_unlock);
        assert!(!linux.allow_admin_windows);

        let enabled = SettingsPatch {
            allow_admin_windows: Some(true),
            remote_unlock: Some(true),
            ..SettingsPatch::default()
        };
        let (both, _) = apply_settings_patch_for(LocalSettings::default(), &enabled, true)
            .expect("Windows both opt-ins");
        assert!(both.allow_admin_windows && both.remote_unlock);

        let disable = SettingsPatch {
            allow_admin_windows: Some(false),
            ..SettingsPatch::default()
        };
        let (off, _) = apply_settings_patch_for(both, &disable, true).expect("disable admin");
        assert!(!off.allow_admin_windows);
        assert!(!off.remote_unlock);

        let legacy = LocalSettings {
            remote_unlock: true,
            ..LocalSettings::default()
        };
        let (cleared, _) = apply_settings_patch_for(
            legacy,
            &SettingsPatch {
                edge_suppress_shortcut: Some("Ctrl+Alt+Shift+Pause".to_owned()),
                ..SettingsPatch::default()
            },
            true,
        )
        .expect("unrelated patch clears stale Windows remote unlock");
        assert!(!cleared.remote_unlock);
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
        let removed_power = SettingsPatch {
            blocked_shortcuts: Some(vec!["Power".to_owned()]),
            ..Default::default()
        };
        assert!(
            apply_settings_patch(LocalSettings::default(), &removed_power).is_err(),
            "Power is no longer a selectable shortcut"
        );
        for shortcut in [
            "SysRq",
            "LCtrl+LAlt+Delete",
            "LCtrl+LAlt+F1",
            "LCtrl+LAlt+F12",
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
            edge_push_px: Some(120),
            pointer_scale_milli: Some(1500),
            peer_pointer_scales: None,
            peer_scroll_scales: None,
            peer_natural_scroll: None,
            edge_suppress_shortcut: Some("Ctrl+Alt+Shift+Pause".to_owned()),
            action_hotkeys: None,
            remote_unlock: Some(true),
            allow_admin_windows: Some(true),
            visual_cues: None,
            shake_to_locate: None,
            remote_sas: None,
            emergency_shortcut: Some("Ctrl+Alt+Shift+F12".to_owned()),
            emergency_single_key: Some(false),
            emergency_hold_ms: Some(1200),
            emergency_double_tap_ms: Some(350),
            emergency_allow_inactive: None,
            emergency_trigger_mode: Some("multi_tap".to_owned()),
            emergency_tap_count: Some(3),
            watchdog_enabled: Some(true),
            watchdog_timeout_ms: Some(3000),
            watchdog_threshold: Some(3),
            conflict_cooldown_ms: Some(2200),
            conflict_pointer_preempts: Some(true),
            conflict_mode: Some("blend".to_owned()),
            clipboard_mode: Some(limina_proto::ClipboardMode::TextAndImage),
            clipboard_auto_file_mib: Some(32),
            clipboard_max_file_mib: Some(1024),
            prevent_sleep_while_active: Some(false),
            pause_edge_while_modifier_held: Some(true),
            ignore_third_party_injected_input: Some(true),
            capture_linux_touchpad: None,
        };
        let (settings, rules) =
            apply_settings_patch(LocalSettings::default(), &patch).expect("valid settings patch");
        assert_eq!(settings.blocked_shortcuts.len(), 2);
        assert_eq!(settings.corner_deadzone_px, 24);
        assert_eq!(settings.edge_dwell_ms, 250);
        assert_eq!(settings.pointer_scale, 1.5);
        assert_eq!(settings.conflict_cooldown_ms, 2200);
        assert!(settings.conflict_pointer_preempts);
        assert_eq!(
            settings.conflict_mode,
            limina_config::ConflictMode::BlendConcurrent
        );
        assert_eq!(settings.edge_suppress_shortcut, "Ctrl+Alt+Shift+Pause");
        assert!(settings.remote_unlock);
        assert_eq!(settings.emergency_shortcut, "Ctrl+Alt+Shift+F12");
        assert!(!settings.emergency_single_key);
        assert_eq!(
            settings.emergency_trigger_mode,
            limina_config::EmergencyTriggerMode::MultiTap
        );
        assert_eq!(settings.emergency_tap_count, 3);
        assert!(settings.watchdog_enabled);
        assert_eq!(settings.watchdog_timeout_ms, 3000);
        assert_eq!(rules.len(), 2);

        let sas = SettingsPatch {
            remote_sas: Some(true),
            ..SettingsPatch::default()
        };
        assert!(
            apply_settings_patch_for(LocalSettings::default(), &sas, true).is_err(),
            "remote SAS must require the admin-window opt-in"
        );
        let admin = LocalSettings {
            allow_admin_windows: true,
            ..LocalSettings::default()
        };
        let (admin, _) =
            apply_settings_patch_for(admin, &sas, true).expect("remote SAS with admin opt-in");
        assert!(admin.remote_sas);
        let disabled = SettingsPatch {
            allow_admin_windows: Some(false),
            ..SettingsPatch::default()
        };
        let (disabled, _) =
            apply_settings_patch_for(admin, &disabled, true).expect("disable admin windows");
        assert!(!disabled.remote_sas);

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
        for bad_scale in [1, 199, 5001] {
            let patch = SettingsPatch {
                pointer_scale_milli: Some(bad_scale),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &patch).is_err(),
                "pointer scale milli {bad_scale} accepted"
            );
        }
        for good_scale in [200, 5000] {
            let patch = SettingsPatch {
                pointer_scale_milli: Some(good_scale),
                ..SettingsPatch::default()
            };
            let (settings, _) = apply_settings_patch(LocalSettings::default(), &patch)
                .expect("pointer scale boundary accepted");
            assert_eq!(settings.pointer_scale, f64::from(good_scale) / 1000.0);
        }
        for shortcut in ["a", "1", "space", "enter", "tab", "esc", "up"] {
            let invalid = SettingsPatch {
                blocked_shortcuts: Some(vec![shortcut.to_owned()]),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &invalid).is_err(),
                "single-key blocked shortcut {shortcut} accepted"
            );
        }
        for conflicting in ["Ctrl+Alt+Shift+F12", "F12", "Ctrl+Alt+Shift+F12+Tab"] {
            let invalid = SettingsPatch {
                blocked_shortcuts: Some(vec![conflicting.to_owned()]),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &invalid).is_err(),
                "emergency-conflicting blocked shortcut {conflicting} accepted"
            );
        }
        let invalid_hold = SettingsPatch {
            emergency_hold_ms: Some(299),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_hold).is_err());
        let invalid_deadzone = SettingsPatch {
            corner_deadzone_px: Some(129),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_deadzone).is_err());
        let existing_blocked = LocalSettings {
            blocked_shortcuts: vec!["Ctrl+Shift+A".to_owned()],
            ..LocalSettings::default()
        };
        let emergency_conflict = SettingsPatch {
            emergency_shortcut: Some("Ctrl+Shift+A".to_owned()),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(existing_blocked, &emergency_conflict).is_err());
        for unsafe_emergency in ["a", "1", "space", "enter", "backspace", "tab", "esc", "up"] {
            let invalid = SettingsPatch {
                emergency_shortcut: Some(unsafe_emergency.to_owned()),
                emergency_single_key: Some(true),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &invalid).is_err(),
                "unsafe single-key emergency {unsafe_emergency} accepted"
            );
        }
        let safe_single = SettingsPatch {
            emergency_shortcut: Some("F12".to_owned()),
            emergency_single_key: Some(true),
            ..SettingsPatch::default()
        };
        apply_settings_patch(LocalSettings::default(), &safe_single)
            .expect("F12 single-key emergency accepted");
        let invalid_mode = SettingsPatch {
            emergency_trigger_mode: Some("nope".to_owned()),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_mode).is_err());
        let invalid_tap_count = SettingsPatch {
            emergency_tap_count: Some(1),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_tap_count).is_err());
        let invalid_conflict_mode = SettingsPatch {
            conflict_mode: Some("invalid".to_owned()),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &invalid_conflict_mode).is_err());
    }
}

#[cfg(test)]
mod runtime_event_tests {
    use std::time::Duration;

    use super::*;
    use limina_proto::{LastPeerError, PeerErrorCode};
    struct FakeHelper {
        handle: HelperHandle,
        apply: mpsc::Receiver<HelperCommand>,
        critical: mpsc::Receiver<HelperCommand>,
        warp: mpsc::Receiver<HelperCommand>,
    }

    fn fake_helper() -> FakeHelper {
        let (apply, apply_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::channel(crate::helper_bridge::CRITICAL_QUEUE);
        let (warp, warp_rx) = mpsc::channel(4);
        FakeHelper {
            handle: HelperHandle {
                apply,
                critical,
                warp,
                critical_retry: Arc::new(crate::helper_bridge::CriticalRetry::default()),
            },
            apply: apply_rx,
            critical: critical_rx,
            warp: warp_rx,
        }
    }

    struct TestNode {
        runtime: Runtime,
        _dir: tempfile::TempDir,
    }

    /// Minimal production-shaped runtime: real identity, stores, layout, and
    /// mesh on loopback, with a fake helper command sink. No D-Bus, devices, or
    /// peer sockets are touched.
    async fn test_node(helper: Option<HelperHandle>) -> TestNode {
        test_node_with_network(helper, "__inactive__", "127.0.0.1:0").await
    }

    async fn test_node_with_network(
        helper: Option<HelperHandle>,
        network: &str,
        listen: &str,
    ) -> TestNode {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let identity = Arc::new(Identity::load_or_create(&config_dir).expect("identity"));
        let local = identity.peer_id();
        let session_port = listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(0);
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let networks = NetworkStore::load(dir.path().join("networks.toml")).expect("network store");
        let network_state = Arc::new(Mutex::new(
            NetworkState::load(networks, local).expect("network state"),
        ));
        let layout = Arc::new(Mutex::new(Layout::new()));
        let status = Arc::new(StatusFeed::new(Status::default()));
        let (events_tx, events_rx) = mpsc::channel(CONTROL_CHANNEL);
        let (mesh_tx, mesh_rx) = mpsc::channel(64);
        let mesh = start_mesh(
            identity.clone(),
            "test-node".to_owned(),
            network.to_owned(),
            store.clone(),
            listen.parse().expect("listen address"),
            None,
            mesh_tx,
        )
        .await
        .expect("mesh starts on loopback");
        let pairing = Arc::new(PairingService {
            identity: identity.clone(),
            store: store.clone(),
            status: status.clone(),
            local,
            default_listen: "127.0.0.1:0".to_owned(),
            session_port,
            task: Arc::new(Mutex::new(None)),
            events: events_tx.clone(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks: network_state.clone(),
            local_name: Arc::new(Mutex::new("test-node".to_owned())),
            discovery_announcement: None,
            connect_cancel: Arc::new(Mutex::new(None)),
            install_token: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: crate::pairing::PAIRING_CODE_TTL,
            audit: None,
        });
        let (input_tx, input_rx) = mpsc::channel(16);
        let (clipboard_gate_tx, _clipboard_gate_rx) =
            tokio::sync::watch::channel(crate::bulk::ClipboardGateState::opened());
        let settings = LocalSettings::default();
        let mut watchdog = tokio::time::interval(Duration::from_secs(5));
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut focus_announce = tokio::time::interval(Duration::from_millis(200));
        focus_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
        outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let settings_path = dir.path().join("settings.toml");
        let focus_generation_path = dir.path().join("focus.generation");
        let active_network = network_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active()
            .map(ToOwned::to_owned);
        let runtime = Runtime {
            network: network_state::NetworkRuntimeState {
                peer_store: store,
                layout,
                local,
                name: "test-node".to_owned(),
                network_state,
                identity,
                pairing,
                peer_outputs: HashMap::new(),
                discovery_announcement: None,
                away_network: None,
                active_network,
                network_presence: NetworkPresence::Left,
                connected: HashSet::new(),
                outputs_revision: 0,
                peer_app_versions: HashMap::new(),
            },
            local,
            shared_status: status.clone(),
            mesh: mesh.clone(),
            helper,
            events_rx,
            mesh_rx,
            input_rx,
            _input_keepalive: input_tx,
            focus_state: focus::FocusWatchdogCoordinator::new(
                local,
                status.clone(),
                1,
                focus_generation_path,
                FocusWatchdog::default(),
            ),
            seq: 0,
            pending: Vec::new(),
            last_input: HashMap::new(),
            watchdog,
            focus_announce,
            outputs_announce,
            edge_state: edge::EdgeCoordinator::new(None),
            inbound_held: HashMap::new(),
            session_state: session_state::SessionGateCoordinator::new(SessionGate::default(), 0),
            leases: LeaseBook::with_conflict_mode(settings.conflict_mode),
            last_input_reject: None,
            seat: "seat-test".to_owned(),
            conflict_cooldown_ms: settings.conflict_cooldown_ms,
            conflict_pointer_preempts: settings.conflict_pointer_preempts,
            conflict_mode: settings.conflict_mode,
            clipboard: crate::clipboard::ClipboardCoordinator::new(
                limina_proto::ClipboardMode::Off,
                false,
                local,
                status.clone(),
                Some(mesh.clone()),
                clipboard_gate_tx,
                Arc::new(crate::bulk::BulkCoordinator::new(None)),
            ),
            calibration: calibration::CalibrationCoordinator::default(),
            shutdown_requested: false,
            shutdown: None,
            drained: None,
            settings_path,
            settings,
            shortcut_filter: InboundShortcutFilter::new(Vec::new()),
            pointer_scaler: PointerScaler::default(),
            peer_pointer_scalers: HashMap::new(),
            events_tx,
            pending_lease: None,
            input_telemetry: InputTelemetry::default(),
            pending_input_ack: None,
            last_remote_pointer_at: None,
            last_local_pointer_at: None,
            #[cfg(test)]
            released_outbounds: Vec::new(),
            #[cfg(test)]
            presence_events: Vec::new(),
            #[cfg(test)]
            presence_broadcast_mesh: Vec::new(),
            #[cfg(test)]
            topology_sent: Vec::new(),
        };
        TestNode { runtime, _dir: dir }
    }

    fn free_loopback_addr() -> String {
        // Mesh listeners bind QUIC on UDP while pairing fallback uses TCP. A
        // process-unique starting port plus probing both stacks avoids two
        // tests selecting and dropping the same port before their servers bind.
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let pid = u64::from(std::process::id());
        for attempt in 0..1024u64 {
            let offset = u64::from(NEXT.fetch_add(1, Ordering::Relaxed));
            let port = 20_000
                + ((pid
                    .wrapping_mul(2_654_435_761)
                    .wrapping_add(offset.wrapping_mul(40_503))
                    .wrapping_add(attempt))
                    % 9_000) as u16;
            let address = format!("127.0.0.1:{port}");
            let udp = std::net::UdpSocket::bind(&address);
            let tcp = std::net::TcpListener::bind(&address);
            if udp.is_ok() && tcp.is_ok() {
                drop(udp);
                drop(tcp);
                return address;
            }
        }
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve loopback port");
        udp.local_addr()
            .expect("reserved loopback address")
            .to_string()
    }

    async fn wait_for_mesh_connected(events: &mut mpsc::Receiver<MeshEvent>, peer: PeerId) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match events.recv().await {
                    Some(MeshEvent::Connected {
                        peer: connected, ..
                    }) if connected == peer => {
                        return;
                    }
                    Some(_) => {}
                    None => panic!("mesh event channel closed"),
                }
            }
        })
        .await
        .expect("mesh connection timeout");
    }

    struct RemoteMesh {
        peer: PeerId,
        events: mpsc::Receiver<MeshEvent>,
        handle: MeshHandle,
        _dir: tempfile::TempDir,
    }

    async fn start_remote_mesh(
        runtime: &mut Runtime,
        local_listen: String,
        network: &str,
    ) -> RemoteMesh {
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let remote_identity =
            Arc::new(Identity::load_or_create(remote_dir.path()).expect("remote identity"));
        let remote_peer = remote_identity.peer_id();
        let remote_listen = free_loopback_addr();
        let remote_store = Arc::new(Mutex::new(
            PeerStore::load(remote_dir.path().join("peers.toml")).expect("remote peer store"),
        ));
        let local_record = PeerRecord::new_with_cert(
            runtime.local,
            "local",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local peer record")
        .with_address(local_listen)
        .expect("local peer address")
        .with_network(network)
        .expect("local peer network");
        remote_store
            .lock()
            .expect("remote peer store")
            .upsert(local_record)
            .expect("store local peer");
        let remote_record = PeerRecord::new_with_cert(
            remote_peer,
            "remote",
            remote_identity.tls().cert_der().to_vec(),
        )
        .expect("remote peer record")
        .with_address(remote_listen.clone())
        .expect("remote peer address")
        .with_network(network)
        .expect("remote peer network");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store")
            .upsert(remote_record)
            .expect("store remote peer");
        let (remote_events_tx, mut events) = mpsc::channel(64);
        let handle = start_mesh(
            remote_identity,
            "remote".to_owned(),
            network.to_owned(),
            remote_store,
            remote_listen.parse().expect("remote listen address"),
            None,
            remote_events_tx,
        )
        .await
        .expect("remote mesh starts");
        wait_for_mesh_connected(&mut runtime.mesh_rx, remote_peer).await;
        wait_for_mesh_connected(&mut events, runtime.local).await;
        RemoteMesh {
            peer: remote_peer,
            events,
            handle,
            _dir: remote_dir,
        }
    }

    fn allow_session(runtime: &mut Runtime) {
        runtime.session_state.session.platform_session = PlatformSession::Allowed;
        runtime.session_state.session.logind_lockdown = false;
        runtime.network.network_presence = NetworkPresence::Active;
    }

    fn manual_ready(runtime: &mut Runtime, target: PeerId) {
        allow_session(runtime);
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        runtime.network.sync_active_network();
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn linux_logind_lock_releases_outbound_and_pending_leases() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0x44; 16]);
        let pending_target = PeerId([0x55; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("provisional outbound");
        runtime
            .leases
            .activate_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("active outbound");
        let (reply, _reply_rx) = oneshot::channel();
        runtime.pending_lease = Some(PendingLease {
            target: pending_target,
            epoch: 8,
            side: None,
            cancel_on_edge_cancel: false,
            deadline: Instant::now() + Duration::from_secs(5),
            reply,
        });
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;

        session::on_logind_state(
            runtime,
            LogindState {
                locked: Some(true),
                active: Some(true),
                active_uid: Some(0),
            },
        )
        .await;

        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.pending_lease.is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(!runtime.session_state.local_capture);
        assert_eq!(
            runtime.released_outbounds,
            vec![(pending_target, 8), (target, 7)]
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
    }

    #[tokio::test]
    async fn remote_unlock_after_lock_keeps_capture_off_and_keeps_inbound_session() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.remote_unlock = true;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        runtime.network.network_presence = NetworkPresence::Active;
        let source = PeerId([0xaa; 16]);
        let third = PeerId([0xdd; 16]);
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;

        session::on_logind_state(
            runtime,
            LogindState {
                locked: Some(true),
                active: Some(true),
                active_uid: Some(0),
            },
        )
        .await;
        assert!(runtime.session_state.session.logind_lockdown);
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Locked
        );
        assert!(runtime.session_state.session.remote_lock_allowed);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(!runtime.session_state.local_capture);

        runtime
            .leases
            .accept_claim(runtime.local, source, 10, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("remote unlock source enters while locked");
        session::on_logind_state(
            runtime,
            LogindState {
                locked: Some(false),
                active: Some(true),
                active_uid: Some(0),
            },
        )
        .await;
        assert!(!runtime.session_state.session.logind_lockdown);
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Allowed
        );
        assert!(!runtime.session_state.session.remote_lock_allowed);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(!runtime.session_state.local_capture);
        assert!(runtime.leases.inbound_for(source).is_some());
        assert!(
            runtime
                .session_state
                .session
                .inbound_allowed(NetworkPresence::Active)
        );

        runtime
            .leases
            .accept_claim(runtime.local, third, 20, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("another member can enter after unlock");
        assert!(runtime.leases.inbound_for(third).is_some());
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn linux_sleep_releases_outbound_lease_and_wake_does_not_regrab() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0x66; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("provisional outbound");
        runtime
            .leases
            .activate_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("active outbound");
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        // Keep the sleep latch restore_session false so the wake path does
        // not need a live logind/D-Bus connection in this unit test.
        runtime.session_state.session.platform_session = PlatformSession::Unknown;

        session::on_prepare_for_sleep(runtime, true).await;
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(!runtime.session_state.local_capture);
        assert_eq!(runtime.released_outbounds, vec![(target, 7)]);

        session::on_prepare_for_sleep(runtime, false).await;
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(!runtime.session_state.local_capture);
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert_eq!(runtime.released_outbounds, vec![(target, 7)]);
    }

    async fn operate(runtime: &mut Runtime, target: PeerId) -> oneshot::Receiver<Reply> {
        let (reply, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Operate {
                target: hex(&target.0),
                reply,
            },
        )
        .await;
        reply_rx
    }

    async fn release_target(runtime: &mut Runtime) -> Reply {
        let (reply, reply_rx) = oneshot::channel();
        dispatch::on_control_event(runtime, Event::ReleaseTarget { reply }).await;
        reply_rx.await.expect("release reply")
    }

    #[tokio::test]
    async fn helper_capture_block_pauses_and_ready_restores_from_logind() {
        use limina_node::session::LogindState;

        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.session.last_logind = Some(LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(0),
        });
        runtime.session_state.target_uid = 0;

        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "higher integrity".to_owned(),
                generation: 1,
            },
        )
        .await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
        assert!(
            !runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );

        // Duplicate and stale blocked/ready generations are ignored.
        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "duplicate".to_owned(),
                generation: 1,
            },
        )
        .await;
        dispatch::on_control_event(runtime, Event::HelperCaptureReady { generation: 1 }).await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );

        dispatch::on_control_event(runtime, Event::HelperCaptureReady { generation: 2 }).await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Allowed
        );
        assert!(
            runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
    }

    #[tokio::test]
    async fn disabling_remote_sas_settings_clears_lock_and_sas_arming() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let source = PeerId([0x9a; 16]);
        runtime.input_telemetry.sas_armed.insert(source);
        runtime.input_telemetry.lock_armed.insert(source);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    remote_sas: Some(false),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert!(runtime.input_telemetry.sas_armed.is_empty());
        assert!(
            runtime.input_telemetry.lock_armed.is_empty(),
            "settings updates must clear both remote chord arming sets"
        );
    }

    #[tokio::test]
    async fn helper_capture_ready_refreshes_status_for_reconnect_and_recovery() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xaa; 16]);
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = false;

        // Normal reconnect generation 1: no prior block to clear.
        dispatch::on_control_event(runtime, Event::HelperCaptureReady { generation: 1 }).await;
        assert!(runtime.session_state.local_capture);
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(status.enabled);
            assert!(status.capture_effective);
        }

        runtime.session_state.session.last_logind = Some(LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(0),
        });
        runtime.session_state.target_uid = 0;
        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 1,
            },
        )
        .await;
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(!status.enabled);
            assert!(!status.capture_effective);
        }
        // Stale ready generation must not clear the active block or claim
        // effective capture.
        dispatch::on_control_event(runtime, Event::HelperCaptureReady { generation: 1 }).await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );
        assert!(!runtime.session_state.local_capture);
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(!status.enabled);
            assert!(!status.capture_effective);
        }

        // The block teardown may return focus locally; re-establish remote
        // focus before verifying the recovered capture projection.
        runtime.focus_state.focus = target;
        dispatch::on_control_event(runtime, Event::HelperCaptureReady { generation: 2 }).await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Allowed
        );
        assert!(runtime.session_state.local_capture);
        let status = runtime.shared_status.lock().expect("status mutex");
        assert!(status.enabled);
        assert!(status.capture_effective);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_power_suspend_releases_leases_capture_and_pending_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xcc; 16]);
        let source = PeerId([0xdd; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 4, now, LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(target, 4, now, LEASE_TTL_MS)
            .expect("active outbound lease");
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.focus_state.focus = target;
        runtime.session_state.local_capture = true;
        runtime.edge_state.pending_handoff_source = Some(source);
        runtime.pending.push(InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        });
        runtime.edge_state.deferred_pointer.push(InputEvent {
            kind: 2,
            code: 0,
            value: 1,
        });
        runtime.edge_state.early_pointer.push((
            1,
            source,
            std::time::Instant::now(),
            vec![InputEvent {
                kind: 1,
                code: 30,
                value: 0,
            }],
        ));
        runtime.edge_state.handoff.buffer.push(InputEvent {
            kind: 1,
            code: 31,
            value: 1,
        });

        session::on_windows_power_suspend(runtime).await;

        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(!runtime.session_state.local_capture);
        assert!(runtime.pending.is_empty());
        assert!(runtime.edge_state.deferred_pointer.is_empty());
        assert!(runtime.edge_state.early_pointer.is_empty());
        assert!(runtime.edge_state.handoff.buffer.is_empty());
        assert!(runtime.edge_state.pending_handoff_source.is_none());
        assert!(runtime.pending_input_ack.is_none());
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.session_state.session.logind_lockdown);
        assert!(
            !runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(!status.enabled);
            assert!(!status.capture_effective);
        }

        // Inbound leases are also released on Windows power suspend.
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let local = runtime.local;
        let source = PeerId([0xdd; 16]);
        runtime
            .leases
            .accept_claim(local, source, 3, now, LEASE_TTL_MS)
            .expect("inbound lease");
        session::on_windows_power_suspend(runtime).await;
        assert!(runtime.leases.inbounds().first().copied().is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_power_event_ack_and_sleep_lockdown_survive_background_session_updates() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xcc; 16]);
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: true,
                ack: Some(ack_tx),
            },
        )
        .await;
        assert!(ack_rx.try_recv().is_ok());
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(runtime.session_state.session.logind_lockdown);
        assert!(
            !runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );

        let allowed = LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(0),
        };
        dispatch::on_control_event(runtime, Event::LogindState(allowed)).await;
        assert!(runtime.session_state.session.logind_lockdown);
        assert!(
            !runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );

        runtime.focus_state.focus = target;
        session::on_windows_power_resume_with(runtime, Some(allowed)).await;
        assert!(
            runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_power_resume_restores_capture_only_when_session_allowed() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xcc; 16]);
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        runtime.network.connected.insert(target);
        session::on_windows_power_suspend(runtime).await;
        // Lease release projects focus back to the local node; re-establish
        // remote focus to exercise the local-capture restore path.
        runtime.focus_state.focus = target;

        let allowed = LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(0),
        };
        session::on_windows_power_resume_with(runtime, Some(allowed)).await;
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
        assert!(runtime.session_state.local_capture);
        assert!(runtime.network.connected.is_empty());
        assert!(
            runtime
                .session_state
                .session
                .session_enabled(NetworkPresence::Active)
        );
        let status = runtime.shared_status.lock().expect("status mutex");
        assert!(status.enabled);
        assert!(status.capture_effective);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_power_resume_locked_or_unknown_session_stays_fail_closed() {
        let cases = [
            None,
            Some(LogindState {
                locked: Some(true),
                active: Some(true),
                active_uid: Some(0),
            }),
            Some(LogindState {
                locked: None,
                active: Some(true),
                active_uid: Some(0),
            }),
        ];
        for fresh in cases {
            let mut node = test_node(None).await;
            let runtime = &mut node.runtime;
            allow_session(runtime);
            let target = PeerId([0xcc; 16]);
            runtime.focus_state.focus = target;
            runtime.session_state.session.capture_intent = CaptureIntent::On;
            runtime.session_state.local_capture = true;
            session::on_windows_power_suspend(runtime).await;
            session::on_windows_power_resume_with(runtime, fresh).await;
            assert_eq!(
                runtime.session_state.session.capture_intent,
                CaptureIntent::Off
            );
            assert!(!runtime.session_state.local_capture);
            assert!(
                !runtime
                    .session_state
                    .session
                    .session_enabled(NetworkPresence::Active)
            );
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(!status.enabled);
            assert!(!status.capture_effective);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_power_resume_keeps_capture_off_when_it_was_disabled_before_suspend() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xcc; 16]);
        runtime.focus_state.focus = target;
        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        runtime.session_state.local_capture = false;
        session::on_windows_power_suspend(runtime).await;
        let allowed = LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(0),
        };
        session::on_windows_power_resume_with(runtime, Some(allowed)).await;
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(!runtime.session_state.local_capture);
        let status = runtime.shared_status.lock().expect("status mutex");
        assert!(!status.enabled);
        assert!(!status.capture_effective);
    }

    #[tokio::test]
    async fn helper_capture_block_releases_active_leases_and_reports_reason() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        let local = runtime.local;
        let target = PeerId([0xcc; 16]);
        let source = PeerId([0xdd; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 4, now, LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(target, 4, now, LEASE_TTL_MS)
            .expect("active outbound lease");

        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 1,
            },
        )
        .await;

        assert!(
            runtime.leases.outbound().is_none(),
            "a blocked capture must stop the outbound session"
        );
        assert_eq!(
            runtime.session_state.capture_block_reason.as_deref(),
            Some("secure desktop")
        );

        // The inbound direction is released by the next block generation.
        runtime
            .leases
            .accept_claim(local, source, 3, now, LEASE_TTL_MS)
            .expect("inbound lease");
        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 2,
            },
        )
        .await;
        assert!(
            runtime.leases.inbounds().first().copied().is_none(),
            "a blocked capture must release the inbound lease"
        );
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.session, "blocked");
        assert_eq!(
            status.capture_block_reason.as_deref(),
            Some("secure desktop")
        );
    }

    #[tokio::test]
    async fn helper_reconnect_restarts_block_generations() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 1,
            },
        )
        .await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );

        dispatch::on_control_event(runtime, Event::HelperDisconnected).await;
        assert_eq!(runtime.session_state.session.capture_block_generation, 0);
        assert_ne!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );
        assert_eq!(runtime.session_state.capture_block_reason, None);

        dispatch::on_control_event(runtime, Event::HelperConnected).await;
        dispatch::on_control_event(
            runtime,
            Event::HelperCaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 1,
            },
        )
        .await;
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Blocked
        );
    }

    #[tokio::test]
    async fn manual_operate_rejects_bad_targets_and_unready_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let local = runtime.local;
        let target = PeerId([0xbb; 16]);

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Operate {
                target: "not-a-peer".to_owned(),
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("invalid target reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert!(runtime.pending_lease.is_none());

        let mut reply_rx = operate(runtime, local).await;
        let reply = reply_rx
            .try_recv()
            .expect("self target is rejected immediately");
        assert_eq!(reply.code, Some(ReplyCode::FocusNotLocal));
        assert!(runtime.pending_lease.is_none());

        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("missing network is rejected");
        assert_eq!(reply.code, Some(ReplyCode::NoActiveNetwork));

        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        runtime.network.sync_active_network();
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("offline target is rejected");
        assert_eq!(reply.code, Some(ReplyCode::EdgePeerDisconnected));

        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.session.platform_session = PlatformSession::Allowed;
        runtime.network.network_presence = NetworkPresence::Active;
        suppress::set_explicit(runtime, true, false);
        let mut reply_rx = operate(runtime, target).await;
        assert!(
            runtime.pending_lease.is_some(),
            "edge suppression must not block manual Operate"
        );
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let _ = release_target(runtime).await;
        let reply = reply_rx.try_recv().expect("manual release reply");
        assert!(!reply.ok);
        assert_eq!(reply.message, "manual release");
        runtime.session_state.session.platform_session = PlatformSession::Unknown;
        runtime.network.network_presence = NetworkPresence::Left;
        suppress::set_explicit(runtime, false, false);

        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("capture off is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is off");

        runtime.session_state.session.capture_intent = CaptureIntent::On;
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("blocked session is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is suspended");

        allow_session(runtime);
        let (dwell_tx, mut dwell_rx) = oneshot::channel();
        runtime.edge_state.pending_edge = Some(PendingEdge {
            token: 9,
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply: dwell_tx,
            helper_edge: false,
        });
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("pending edge dwell is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "edge dwell is pending");
        assert!(
            runtime.edge_state.pending_edge.is_some(),
            "operate must not cancel the edge dwell"
        );
        runtime.cancel_pending_edge();
        let cancelled = dwell_rx.try_recv().expect("cancelled dwell reply");
        assert_eq!(cancelled.code, Some(ReplyCode::EdgeDwellCancelled));

        runtime
            .leases
            .accept_claim(
                local,
                PeerId([0xee; 16]),
                3,
                Runtime::now_ms(),
                LEASE_TTL_MS,
            )
            .expect("inbound lease");
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("inbound lease is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert!(reply.message.contains("receiving input"));
        runtime.leases.clear_inbounds();

        runtime
            .leases
            .begin_outbound(target, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(target, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound lease");
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("existing outbound is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert!(reply.message.contains("already operating"));
        runtime.leases.clear_outbound();

        // A valid claim leaves the reply pending; a second command is refused
        // without replacing it.
        let mut first_rx = operate(runtime, target).await;
        let (pending_target, pending_side, pending_epoch) = {
            let pending = runtime.pending_lease.as_ref().expect("claim pending");
            (pending.target, pending.side, pending.epoch)
        };
        assert_eq!(pending_target, target);
        assert_eq!(pending_side, None);
        assert!(matches!(
            first_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let mut second_rx = operate(runtime, target).await;
        let reply = second_rx.try_recv().expect("pending claim is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "input lease is already pending");
        assert_eq!(
            runtime.pending_lease.as_ref().map(|pending| pending.epoch),
            Some(pending_epoch)
        );

        let _ = release_target(runtime).await;
        let reply = first_rx.await.expect("cancelled claim reply");
        assert!(!reply.ok);
        assert_eq!(reply.message, "manual release");
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
    }

    #[tokio::test]
    async fn edge_suppress_blocks_local_edge_claim_and_prepare() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        runtime.network.sync_active_network();
        let target = PeerId([0xc1; 16]);
        runtime.network.connected.insert(target);
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        suppress::set_explicit(runtime, true, false);

        runtime.on_edge_prepare().await;
        assert!(
            critical.try_recv().is_err(),
            "edge suppression blocks local edge capture preparation"
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("edge reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert_eq!(reply.message, "edge switching is temporarily paused");
        assert!(runtime.pending_lease.is_none());

        suppress::set_explicit(runtime, false, false);
        runtime.on_edge_prepare().await;
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::PrepareLocal)
        ));
    }

    #[tokio::test]
    async fn modifier_hold_pauses_edge_crossing_until_released() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.settings.pause_edge_while_modifier_held = true;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("edge-modifier")
            .expect("active network");
        runtime.network.sync_active_network();
        let target = PeerId([0xc2; 16]);
        runtime.network.connected.insert(target);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        runtime
            .on_local_key(InputEvent {
                kind: 1,
                code: 29,
                value: 1,
            })
            .await;
        assert_ne!(runtime.edge_state.local_modifiers, 0);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, false, false, true)
            .await;
        let reply = reply_rx.await.expect("edge reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert_eq!(reply.message, "modifier key is down");
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.edge_state.helper_edge_held);

        runtime
            .on_local_key(InputEvent {
                kind: 1,
                code: 29,
                value: 0,
            })
            .await;
        assert_eq!(runtime.edge_state.local_modifiers, 0);
        assert!(!runtime.edge_state.helper_edge_held);
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::ApplyNow(InputBatch {
                epoch: 0,
                seq: 0,
                ..
            }))
        ));
        let (reply_tx, mut reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, false, false, false)
            .await;
        assert!(
            runtime.pending_lease.is_some(),
            "released modifier allows the edge claim"
        );
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        runtime.edge_state.local_modifiers = 1;
        suppress::set_explicit(runtime, true, false);
        assert_eq!(runtime.edge_state.local_modifiers, 0);
    }

    #[tokio::test]
    async fn edge_prepare_requires_a_connected_peer_and_cooldown() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        create_active_network(runtime, "edge-prepare");
        runtime.on_edge_prepare().await;
        assert!(
            critical.try_recv().is_err(),
            "no connected peer means no edge approach hint"
        );
        runtime.network.connected.insert(PeerId([0xd1; 16]));
        runtime.on_edge_prepare().await;
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::PrepareLocal)
        ));
        runtime.on_edge_prepare().await;
        assert!(
            critical.try_recv().is_err(),
            "a second approach inside the 5 s cooldown must be skipped"
        );
        runtime.edge_state.last_edge_prepare_at = Some(Instant::now() - Duration::from_secs(6));
        runtime.on_edge_prepare().await;
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::PrepareLocal)
        ));
    }

    #[tokio::test]
    async fn edge_suppress_does_not_block_manual_take_focus() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        runtime.network.sync_active_network();
        suppress::set_explicit(runtime, true, false);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_take_focus(reply_tx).await;
        let reply = reply_rx.await.expect("take focus reply");
        assert!(reply.ok);
        assert!(!runtime.edge_state.suppress.active());
        suppress::set_explicit(runtime, false, false);

        let source = PeerId([0xa1; 16]);
        let target = PeerId([0xb2; 16]);
        let lease = InboundLease {
            source,
            epoch: 7,
            expires_at_ms: Runtime::now_ms() + LEASE_TTL_MS,
        };
        runtime.session_state.local_monitor_available = true;
        runtime.last_remote_pointer_at = Some(Instant::now());
        let (reply_tx, mut reply_rx) = oneshot::channel();
        runtime
            .request_target_handoff(reply_tx, lease, target, 0, 0, Side::Right, 500, None)
            .await;
        assert!(runtime.edge_state.handoff.target.pending().is_some());
        assert_eq!(runtime.edge_state.pending_handoff_source, Some(source));
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        runtime.edge_state.handoff.target.reject("test cleanup");
        runtime.edge_state.pending_handoff_source = None;
    }

    #[tokio::test]
    async fn edge_cancel_preserves_zero_dwell_claim_but_cancels_dwell_and_manual() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("edge-cancel-network")
            .expect("active edge network");
        runtime.network.sync_active_network();
        let target = PeerId([0xe3; 16]);
        runtime.network.connected.insert(target);
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");

        runtime.settings.edge_dwell_ms = 0;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let pending = runtime
            .pending_lease
            .as_ref()
            .expect("zero-dwell edge claim pending");
        assert_eq!(pending.side, Some(Side::Right));
        assert!(!pending.cancel_on_edge_cancel);
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        // The policy is fixed at claim creation; a later settings change must
        // not turn this zero-dwell handshake into a cancellable one.
        runtime.settings.edge_dwell_ms = 250;
        dispatch::on_control_event(runtime, Event::EdgeCancel).await;
        assert!(
            runtime.pending_lease.is_some(),
            "zero-dwell edge claim must survive a rebound EdgeCancel"
        );
        assert!(matches!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        runtime.release_all_leases(RejectReason::LocalInput).await;

        runtime.settings.edge_dwell_ms = 250;
        let (reply_tx, mut reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        assert!(
            matches!(
                reply_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "a dwell must not acknowledge ok before its claim is resolved"
        );
        assert!(runtime.edge_state.pending_edge.is_some());
        dispatch::on_control_event(runtime, Event::EdgeCancel).await;
        assert!(
            runtime.edge_state.pending_edge.is_none(),
            "EdgeCancel cancels an active dwell"
        );
        let cancelled = reply_rx.try_recv().expect("dwell cancellation reply");
        assert_eq!(cancelled.code, Some(ReplyCode::EdgeDwellCancelled));
        assert!(runtime.pending_lease.is_none());

        let (reply_tx, _reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let token = runtime
            .edge_state
            .pending_edge
            .as_ref()
            .expect("dwell pending")
            .token;
        runtime.on_edge_dwell(token).await;
        assert!(
            runtime
                .pending_lease
                .as_ref()
                .is_some_and(|pending| pending.cancel_on_edge_cancel),
            "nonzero-dwell claim remains cancellable"
        );
        dispatch::on_control_event(runtime, Event::EdgeCancel).await;
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());

        runtime.settings.edge_dwell_ms = 0;
        let manual_rx = operate(runtime, target).await;
        assert!(
            runtime
                .pending_lease
                .as_ref()
                .is_some_and(|pending| pending.side.is_none())
        );
        dispatch::on_control_event(runtime, Event::EdgeCancel).await;
        assert!(runtime.pending_lease.is_none());
        let reply = manual_rx.await.expect("manual cancel reply");
        assert!(!reply.ok);
        assert_eq!(reply.message, "edge cancelled");
    }

    #[tokio::test]
    async fn corner_deadzone_resets_helper_edge_latch() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                Vec::new(),
            )
            .expect("layout");
        runtime.settings.corner_deadzone_px = 24;
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 0,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("deadzone reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeDeadzone));
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::ApplyNow(batch)) if batch.events.is_empty()
        ));
    }

    #[tokio::test]
    async fn helper_corner_candidate_falls_through_to_connected_side() {
        let target = PeerId([0xe1; 16]);
        let FakeHelper {
            handle,
            apply: _apply,
            critical: _critical,
            warp: _warp,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        runtime.settings.edge_dwell_ms = 0;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        dispatch::on_control_event(
            runtime,
            Event::HelperEdge {
                candidates: vec![
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Left,
                        along: 500,
                        position: 500,
                    },
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Right,
                        along: 500,
                        position: 500,
                    },
                ],
            },
        )
        .await;
        let pending = runtime
            .pending_lease
            .as_ref()
            .expect("connected candidate claims");
        assert_eq!(pending.target, target);
        assert_eq!(pending.side, Some(Side::Right));
    }

    #[tokio::test]
    async fn helper_no_connected_candidate_produces_no_claim() {
        let target = PeerId([0xe2; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.settings.edge_dwell_ms = 0;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        dispatch::on_control_event(
            runtime,
            Event::HelperEdge {
                candidates: vec![
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Left,
                        along: 500,
                        position: 500,
                    },
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Right,
                        along: 500,
                        position: 500,
                    },
                ],
            },
        )
        .await;
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.edge_state.pending_edge.is_none());
    }

    #[tokio::test]
    async fn helper_corner_entry_suppressed_candidate_falls_through() {
        let source = PeerId([0xe5; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.edge_state.entry_edge = Some(Side::Left);
        runtime.edge_state.entry_edge_armed = false;
        runtime.edge_state.entry_edge_source = Some(source);
        runtime.network.connected.insert(source);
        runtime.last_remote_pointer_at = Some(Instant::now());
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![
                    limina_proto::LayoutEdge {
                        from_output: 0,
                        side: Side::Left,
                        to_peer: source,
                        to_output: 0,
                    },
                    limina_proto::LayoutEdge {
                        from_output: 0,
                        side: Side::Top,
                        to_peer: source,
                        to_output: 0,
                    },
                ],
            )
            .expect("layout");
        dispatch::on_control_event(
            runtime,
            Event::HelperEdge {
                candidates: vec![
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Left,
                        along: 500,
                        position: 500,
                    },
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Top,
                        along: 500,
                        position: 500,
                    },
                ],
            },
        )
        .await;
        assert!(
            runtime.leases.inbound_for(source).is_none(),
            "usable top candidate should return despite suppressed left entry"
        );
    }

    #[tokio::test]
    async fn helper_corner_deadzone_candidate_is_skipped_for_usable_side() {
        let target = PeerId([0xe3; 16]);
        let FakeHelper {
            handle,
            apply: _apply,
            critical: _critical,
            warp: _warp,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        runtime.settings.edge_dwell_ms = 0;
        runtime.settings.corner_deadzone_px = 24;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![
                    limina_proto::LayoutEdge {
                        from_output: 0,
                        side: Side::Left,
                        to_peer: target,
                        to_output: 0,
                    },
                    limina_proto::LayoutEdge {
                        from_output: 0,
                        side: Side::Right,
                        to_peer: target,
                        to_output: 0,
                    },
                ],
            )
            .expect("layout");
        dispatch::on_control_event(
            runtime,
            Event::HelperEdge {
                candidates: vec![
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Left,
                        along: 0,
                        position: 0,
                    },
                    crate::events::HelperEdgeCandidate {
                        output: 0,
                        side: Side::Right,
                        along: 500,
                        position: 500,
                    },
                ],
            },
        )
        .await;
        let pending = runtime
            .pending_lease
            .as_ref()
            .expect("usable side still claims");
        assert_eq!(pending.side, Some(Side::Right));
    }

    #[tokio::test]
    async fn helper_deadzone_only_candidate_resets_latch_without_claim() {
        let target = PeerId([0xe4; 16]);
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        runtime.settings.edge_dwell_ms = 0;
        runtime.settings.corner_deadzone_px = 24;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        dispatch::on_control_event(
            runtime,
            Event::HelperEdge {
                candidates: vec![crate::events::HelperEdgeCandidate {
                    output: 0,
                    side: Side::Right,
                    along: 0,
                    position: 0,
                }],
            },
        )
        .await;
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::ApplyNow(batch)) if batch.events.is_empty()
        ));
    }

    #[tokio::test]
    async fn manual_operate_ack_activates_outbound_and_replies_once() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xcc; 16]);
        manual_ready(runtime, target);
        suppress::set_explicit(runtime, true, false);

        let reply_rx = operate(runtime, target).await;
        let pending = runtime.pending_lease.as_ref().expect("claim pending");
        let epoch = pending.epoch;
        assert_eq!(pending.side, None);
        assert_eq!(
            runtime.leases.outbound().map(|lease| lease.state),
            Some(OutboundState::Provisional)
        );
        assert_eq!(runtime.focus_state.focus, runtime.local);

        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        let reply = reply_rx.await.expect("ack reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "focus moved");
        assert!(runtime.pending_lease.is_none());
        assert_eq!(
            runtime.leases.outbound().map(|lease| lease.state),
            Some(OutboundState::Active)
        );
        assert_eq!(runtime.focus_state.focus, target);
    }

    #[tokio::test]
    async fn manual_operate_reject_and_timeout_clear_pending_once() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xdd; 16]);
        manual_ready(runtime, target);

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("claim pending").epoch;
        runtime
            .on_lease_reject(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                "LeaseBusy".to_owned(),
            )
            .await;
        let reply = reply_rx.await.expect("reject reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "lease rejected: LeaseBusy");
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);

        let reply_rx = operate(runtime, target).await;
        if let Some(pending) = runtime.pending_lease.as_mut() {
            pending.deadline = Instant::now() - Duration::from_millis(1);
        }
        runtime.on_focus_tick().await;
        let reply = reply_rx.await.expect("timeout reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "input lease ack timed out");
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[tokio::test]
    async fn manual_release_cancels_pending_stops_outbound_and_keeps_inbound() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xab; 16]);
        manual_ready(runtime, target);

        let operate_rx = operate(runtime, target).await;
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "target release cancelled");
        let reply = operate_rx.await.expect("cancelled operate reply");
        assert!(!reply.ok);
        assert_eq!(reply.message, "manual release");
        assert!(runtime.pending_lease.is_none());

        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "already local");

        let (dwell_tx, mut dwell_rx) = oneshot::channel();
        runtime.edge_state.pending_edge = Some(PendingEdge {
            token: 12,
            output: 0,
            side: Side::Left,
            along: 250,
            position: None,
            reply: dwell_tx,
            helper_edge: false,
        });
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "already local");
        assert!(
            runtime.edge_state.pending_edge.is_none(),
            "release cancels the edge dwell"
        );
        let cancelled = dwell_rx.try_recv().expect("cancelled dwell reply");
        assert_eq!(cancelled.code, Some(ReplyCode::EdgeDwellCancelled));
        runtime.on_edge_dwell(12).await;
        assert!(
            runtime.pending_lease.is_none(),
            "a cancelled timer cannot claim"
        );
        assert!(runtime.leases.outbound().is_none());

        let operate_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("claim pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(operate_rx.await.expect("ack reply").ok);
        assert!(runtime.leases.outbound().is_some());
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "returned to local");
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);

        runtime
            .leases
            .accept_claim(
                runtime.local,
                PeerId([0xef; 16]),
                7,
                Runtime::now_ms(),
                LEASE_TTL_MS,
            )
            .expect("inbound lease");
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "already local");
        assert!(
            runtime.leases.inbounds().first().copied().is_some(),
            "manual release never clears an inbound lease"
        );
    }

    fn create_active_network(runtime: &mut Runtime, name: &str) -> String {
        let id = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active(name)
            .expect("active network");
        runtime.network.sync_active_network();
        id
    }

    fn join_network(runtime: &mut Runtime, name: &str) -> String {
        let local = runtime.local;
        let topology = limina_layout::Topology::empty(local, "test-node");
        let mut state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        let id = format!("network-{name}");
        state
            .join(&id, name, topology.announcement())
            .expect("join network");
        drop(state);
        runtime.network.sync_active_network();
        id
    }

    #[tokio::test]
    async fn joining_a_network_while_another_is_active_switches_and_parks_the_old_one() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let previous = create_active_network(runtime, "home");
        runtime.mesh.set_network(previous.clone());
        let next = join_network(runtime, "office");
        let local = runtime.local;
        let target = PeerId([0xba; 16]);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        runtime.focus_state.focus = target;
        runtime
            .leases
            .begin_outbound(target, 3, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound");
        runtime
            .leases
            .activate_outbound(target, 3, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound");

        runtime
            .on_peer_paired(PeerId([0xbb; 16]), next.clone(), false)
            .await;

        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .active(),
            Some(next.as_str())
        );
        assert_eq!(runtime.network.active_network(), Some(next.as_str()));
        assert_eq!(
            runtime.network.away_network.as_deref(),
            Some(previous.as_str())
        );
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&previous)
                .is_some(),
            "the old membership must survive"
        );
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(runtime.focus_state.focus, local);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.mesh.network(), next);
        assert_eq!(
            runtime.presence_events,
            vec![(None, previous.clone(), 1, true)],
            "the old network is told it is away before the mesh switch"
        );
        assert_eq!(
            runtime.presence_broadcast_mesh,
            vec![previous],
            "the away broadcast must be issued while the mesh still uses the old network"
        );
    }

    #[tokio::test]
    async fn switching_back_parks_the_intermediate_network() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        runtime.mesh.set_network(home.clone());
        let office = join_network(runtime, "office");
        runtime
            .on_peer_paired(PeerId([0xbc; 16]), office.clone(), false)
            .await;

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_activate(home.clone(), reply_tx).await;
        let reply = reply_rx.await.expect("activate reply");
        assert!(reply.ok, "{}", reply.message);
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .active(),
            Some(home.as_str())
        );
        assert_eq!(runtime.network.active_network(), Some(home.as_str()));
        assert_eq!(
            runtime.network.away_network.as_deref(),
            Some(office.as_str())
        );
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&office)
                .is_some()
        );
        assert_eq!(runtime.mesh.network(), home);
        assert_eq!(
            runtime.presence_events.last(),
            Some(&(None, office.clone(), 1, true))
        );
        assert_eq!(runtime.presence_broadcast_mesh.last(), Some(&office));
    }

    #[tokio::test]
    async fn joining_with_no_active_network_activates_the_joined_network() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let joined = join_network(runtime, "home");
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .active(),
            Some(joined.as_str())
        );
        runtime.network.network_presence = NetworkPresence::Left;
        runtime
            .on_peer_paired(PeerId([0xbd; 16]), joined.clone(), false)
            .await;

        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(runtime.network.away_network, None);
        assert_eq!(runtime.mesh.network(), joined);
        assert!(
            runtime.presence_events.is_empty(),
            "there is no previous network to mark away"
        );
    }

    #[tokio::test]
    async fn network_prepared_promotes_left_presence_and_topology() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let id = create_active_network(runtime, "home");
        runtime.network.network_presence = NetworkPresence::Left;
        dispatch::on_control_event(runtime, Event::NetworkPrepared { id: id.clone() }).await;
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .and_then(|topology| topology.presence(runtime.local)),
            Some(NodePresence::Active)
        );
        assert_eq!(runtime.mesh.network(), id);
    }

    #[tokio::test]
    async fn joining_after_closed_presence_activates_and_resets_local_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let closed = create_active_network(runtime, "home");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .close_active(1)
            .expect("close active");
        runtime.network.network_presence = NetworkPresence::Closed;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let local = runtime.local;
        runtime.focus_state.focus = PeerId([0xc0; 16]);
        runtime
            .leases
            .begin_outbound(PeerId([0xc1; 16]), 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound");
        runtime
            .leases
            .activate_outbound(PeerId([0xc1; 16]), 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound");

        let joined = join_network(runtime, "office");
        assert_ne!(closed, joined);
        runtime
            .on_peer_paired(PeerId([0xc2; 16]), joined.clone(), false)
            .await;

        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(runtime.focus_state.focus, local);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.mesh.network(), joined);
        assert_eq!(runtime.network.away_network, None);
    }

    fn add_test_peer(
        runtime: &mut Runtime,
        network: &str,
        peer: PeerId,
        cert: Vec<u8>,
        name: &str,
    ) {
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(
                PeerRecord::new_with_cert(peer, name, cert)
                    .expect("peer record")
                    .with_network(network.to_owned())
                    .expect("network membership"),
            )
            .expect("store peer");
    }

    #[tokio::test]
    async fn dormant_network_leave_removes_membership_without_touching_active_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let active = create_active_network(runtime, "home");
        let dormant = join_network(runtime, "office");
        let (active_peer, active_cert) = valid_snapshot_identity(0xe1);
        let (dormant_peer, dormant_cert) = valid_snapshot_identity(0xe2);
        add_test_peer(runtime, &active, active_peer, active_cert, "active-peer");
        add_test_peer(
            runtime,
            &dormant,
            dormant_peer,
            dormant_cert,
            "dormant-peer",
        );
        runtime.network.connected.insert(active_peer);
        runtime.mesh.set_network(active.clone());
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        runtime.focus_state.focus = active_peer;
        runtime.network.away_network = Some(dormant.clone());
        runtime
            .leases
            .begin_outbound(active_peer, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound");

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_leave(dormant.clone(), reply_tx).await;
        assert!(reply_rx.await.expect("leave reply").ok);

        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(active.as_str()));
        assert!(state.store().get(&active).is_some());
        assert!(state.store().get(&dormant).is_none());
        drop(state);
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
        assert!(runtime.session_state.local_capture);
        assert_eq!(runtime.focus_state.focus, active_peer);
        assert!(runtime.leases.outbound().is_some());
        assert_eq!(runtime.mesh.network(), active);
        assert!(runtime.network.connected.contains(&active_peer));
        assert_eq!(runtime.network.away_network, None);
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(store.get_in(&active, active_peer).is_some());
        assert!(store.get_in(&dormant, dormant_peer).is_none());
    }

    #[tokio::test]
    async fn dormant_network_close_records_tombstone_without_touching_active_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let active = create_active_network(runtime, "home");
        let dormant = join_network(runtime, "office");
        let (active_peer, active_cert) = valid_snapshot_identity(0xe3);
        let (dormant_peer, dormant_cert) = valid_snapshot_identity(0xe4);
        add_test_peer(runtime, &active, active_peer, active_cert, "active-peer");
        add_test_peer(
            runtime,
            &dormant,
            dormant_peer,
            dormant_cert,
            "dormant-peer",
        );
        runtime.network.connected.insert(active_peer);
        runtime.mesh.set_network(active.clone());
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        runtime.focus_state.focus = active_peer;
        runtime.network.away_network = Some(dormant.clone());
        runtime
            .leases
            .begin_outbound(active_peer, 5, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound");

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_close(dormant.clone(), reply_tx).await;
        assert!(reply_rx.await.expect("close reply").ok);

        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(active.as_str()));
        assert!(
            state
                .store()
                .get(&dormant)
                .is_some_and(|record| record.closed)
        );
        assert_eq!(
            state
                .store()
                .get(&dormant)
                .map(|record| record.membership_epoch),
            Some(2)
        );
        drop(state);
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::On
        );
        assert!(runtime.session_state.local_capture);
        assert_eq!(runtime.focus_state.focus, active_peer);
        assert!(runtime.leases.outbound().is_some());
        assert_eq!(runtime.mesh.network(), active);
        assert!(runtime.network.connected.contains(&active_peer));
        assert_eq!(runtime.network.away_network, None);
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(store.get_in(&active, active_peer).is_some());
        assert!(store.get_in(&dormant, dormant_peer).is_none());
    }

    #[tokio::test]
    async fn remote_closure_of_a_dormant_network_requires_member_and_epoch() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let active = create_active_network(runtime, "home");
        let dormant = join_network(runtime, "office");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state.activate(&dormant).expect("activate dormant setup");
            state
                .raise_membership_epoch(2)
                .expect("raise dormant epoch");
            state.activate(&active).expect("restore active setup");
        }
        let (active_peer, active_cert) = valid_snapshot_identity(0xe5);
        let (dormant_peer, dormant_cert) = valid_snapshot_identity(0xe6);
        let stranger = PeerId([0xe7; 16]);
        add_test_peer(runtime, &active, active_peer, active_cert, "active-peer");
        add_test_peer(
            runtime,
            &dormant,
            dormant_peer,
            dormant_cert,
            "dormant-peer",
        );
        runtime.network.connected.insert(active_peer);
        runtime.mesh.set_network(active.clone());
        runtime.network.network_presence = NetworkPresence::Active;
        runtime.network.away_network = Some(dormant.clone());

        // Non-member and stale closures are ignored. A member closure whose
        // epoch equals the locally advanced epoch is still valid.
        runtime
            .on_remote_network_closed(stranger, dormant.clone(), 3, hex(&stranger.0))
            .await;
        runtime
            .on_remote_network_closed(dormant_peer, dormant.clone(), 1, hex(&dormant_peer.0))
            .await;
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&dormant)
                .is_some_and(|record| !record.closed)
        );

        runtime
            .on_remote_network_closed(dormant_peer, dormant.clone(), 2, hex(&dormant_peer.0))
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(active.as_str()));
        assert!(
            state
                .store()
                .get(&dormant)
                .is_some_and(|record| record.closed)
        );
        assert_eq!(
            state
                .store()
                .get(&dormant)
                .map(|record| record.membership_epoch),
            Some(3)
        );
        drop(state);
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert_eq!(runtime.mesh.network(), active);
        assert!(runtime.network.connected.contains(&active_peer));
        assert_eq!(runtime.network.away_network, None);
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(store.get_in(&active, active_peer).is_some());
        assert!(store.get_in(&dormant, dormant_peer).is_none());
    }

    #[tokio::test]
    async fn reconnect_tombstones_close_networks_missed_while_offline() {
        let mut closer_node = test_node(None).await;
        let closer = &mut closer_node.runtime;
        allow_session(closer);
        let office = join_network(closer, "office");
        let home = join_network(closer, "home");
        assert!(
            closer
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .close_network(&home, 5)
                .expect("close dormant home")
        );
        let tombstones = closer.network.closed_network_tombstones();
        assert_eq!(tombstones.len(), 1, "active network is not a tombstone");
        match &tombstones[0] {
            MeshMessage::NetworkClosed { network, epoch, by } => {
                assert_eq!(network, &home);
                assert_eq!(*epoch, u64::MAX);
                assert_eq!(by, &hex(&closer.local.0));
            }
            other => panic!("unexpected tombstone message: {other:?}"),
        }

        let mut receiver_node = test_node(None).await;
        let receiver = &mut receiver_node.runtime;
        allow_session(receiver);
        let receiver_office = join_network(receiver, "office");
        let receiver_home = join_network(receiver, "home");
        assert_eq!(receiver_office, office);
        assert_eq!(receiver_home, home);
        {
            let mut state = receiver
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state
                .activate(&receiver_home)
                .expect("activate home for epoch setup");
            state
                .raise_membership_epoch(9)
                .expect("advance home epoch while offline");
            state
                .activate(&receiver_office)
                .expect("restore active office");
        }
        let closer_cert = closer.network.identity.tls().cert_der().to_vec();
        add_test_peer(
            receiver,
            &receiver_home,
            closer.local,
            closer_cert,
            "closer",
        );
        receiver.network.connected.insert(closer.local);
        receiver.mesh.set_network(receiver_office.clone());
        receiver
            .on_mesh_message(closer.local, receiver_office.clone(), tombstones[0].clone())
            .await;
        {
            let state = receiver
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert_eq!(state.active(), Some(receiver_office.as_str()));
            let home_record = state.store().get(&receiver_home).expect("home record");
            assert!(home_record.closed);
            assert_eq!(home_record.membership_epoch, u64::MAX);
        }

        // An old snapshot must not resurrect the tombstone either.
        receiver
            .on_network_snapshot(closer.local, receiver_home.clone(), 100, vec![], None, None)
            .await;
        let topology = limina_layout::Topology::empty(receiver.local, "test-node").announcement();
        let mut state = receiver
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert!(
            state
                .store()
                .get(&receiver_home)
                .is_some_and(|record| record.closed)
        );
        assert_eq!(state.active(), Some(receiver_office.as_str()));
        assert!(
            state
                .join(&receiver_home, "home", topology)
                .expect_err("closed network must reject stale invitation")
                .to_string()
                .contains("closed")
        );
    }

    #[tokio::test]
    async fn remote_closure_of_active_network_advances_tombstone_and_clears_mesh() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state
                .raise_membership_epoch(3)
                .expect("advance active epoch");
        }
        let (member, member_cert) = valid_snapshot_identity(0xe8);
        add_test_peer(runtime, &home, member, member_cert, "member");
        runtime.network.connected.insert(member);
        runtime.mesh.set_network(home.clone());
        runtime.network.network_presence = NetworkPresence::Active;
        runtime.network.away_network = Some("stale-away".to_owned());

        runtime
            .on_remote_network_closed(member, home.clone(), 2, hex(&member.0))
            .await;

        assert_eq!(runtime.network.network_presence, NetworkPresence::Closed);
        assert_eq!(runtime.network.away_network, None);
        assert_eq!(runtime.mesh.network(), "__inactive__");
        assert!(runtime.network.connected.is_empty());
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), None);
        assert!(state.topology().is_none());
        let closed = state.store().get(&home).expect("home tombstone");
        assert!(closed.closed);
        assert_eq!(closed.membership_epoch, 4);
        assert!(
            !runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&home, member)
        );
        drop(state);
        let topology = limina_layout::Topology::empty(runtime.local, "test-node").announcement();
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .join(&home, "home", topology)
                .expect_err("closed active network must not be re-joined")
                .to_string()
                .contains("closed")
        );
    }

    fn valid_snapshot_identity(seed: u8) -> (PeerId, Vec<u8>) {
        let tls = limina_tls::TlsIdentity::from_ed25519_key([seed; 32]).expect("test TLS identity");
        let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(tls.cert_der())
            .expect("valid test certificate");
        (peer, tls.cert_der().to_vec())
    }

    fn add_snapshot_peer(
        runtime: &mut Runtime,
        network: &str,
        peer: PeerId,
        cert: Vec<u8>,
        name: &str,
    ) -> PeerRecord {
        let record = PeerRecord::new_with_cert(peer, name, cert)
            .expect("peer record")
            .with_network(network.to_owned())
            .expect("network membership");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(record.clone())
            .expect("store peer");
        record
    }

    fn add_member_peer(
        runtime: &mut Runtime,
        network: &str,
        peer: PeerId,
        cert: Vec<u8>,
        address: &str,
        name: &str,
    ) {
        let socket = address
            .parse::<std::net::SocketAddr>()
            .expect("peer address");
        let record = PeerRecord::new_with_cert(peer, name, cert)
            .expect("peer record")
            .with_address(address)
            .expect("peer address")
            .with_session_port(socket.port())
            .with_network(network.to_owned())
            .expect("network membership");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .upsert(record)
            .expect("store peer");
    }

    async fn pump_mesh_events(runtimes: &mut [&mut Runtime]) {
        for runtime in runtimes {
            while let Ok(event) = runtime.mesh_rx.try_recv() {
                runtime.on_mesh_event(event).await;
            }
        }
    }

    async fn three_connected_nodes(name: &str) -> (TestNode, TestNode, TestNode, String) {
        let addrs = [
            free_loopback_addr(),
            free_loopback_addr(),
            free_loopback_addr(),
        ];
        let network = format!("network-{name}");
        let mut a_node = test_node_with_network(None, &network, &addrs[0]).await;
        let mut b_node = test_node_with_network(None, &network, &addrs[1]).await;
        let mut c_node = test_node_with_network(None, &network, &addrs[2]).await;
        for node in [&mut a_node, &mut b_node, &mut c_node] {
            assert_eq!(join_network(&mut node.runtime, name), network);
            allow_session(&mut node.runtime);
        }
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let c = c_node.runtime.local;
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let c_cert = c_node.runtime.network.identity.tls().cert_der().to_vec();
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        c_node.runtime.network.name = "node-c".to_owned();
        add_member_peer(
            &mut a_node.runtime,
            &network,
            b,
            b_cert,
            &addrs[1],
            "node-b",
        );
        add_member_peer(
            &mut a_node.runtime,
            &network,
            c,
            c_cert,
            &addrs[2],
            "node-c",
        );
        add_member_peer(
            &mut b_node.runtime,
            &network,
            a,
            a_cert.clone(),
            &addrs[0],
            "node-a",
        );
        add_member_peer(
            &mut c_node.runtime,
            &network,
            a,
            a_cert,
            &addrs[0],
            "node-a",
        );
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let connected = a_node.runtime.network.connected.contains(&b)
                && a_node.runtime.network.connected.contains(&c)
                && b_node.runtime.network.connected.contains(&a)
                && b_node.runtime.network.connected.contains(&c)
                && c_node.runtime.network.connected.contains(&a)
                && c_node.runtime.network.connected.contains(&b);
            if connected {
                break;
            }
            assert!(Instant::now() < deadline, "three-node connect timed out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Drain all post-handshake topology/presence/snapshot chatter before
        // tests install their authoritative topology fixture.
        let mut quiet_since = Instant::now();
        let quiesce_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < quiesce_deadline {
            let mut had_event = false;
            for runtime in [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ] {
                while let Ok(event) = runtime.mesh_rx.try_recv() {
                    had_event = true;
                    runtime.on_mesh_event(event).await;
                }
            }
            if had_event {
                quiet_since = Instant::now();
            } else if quiet_since.elapsed() >= Duration::from_millis(200) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (a_node, b_node, c_node, network)
    }

    #[tokio::test]
    async fn discovery_announcement_tracks_active_network_and_device_name() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let shared = Arc::new(Mutex::new(limina_discovery::Announcement::node(
            runtime.local,
            "test-node",
            29381,
        )));
        runtime.network.discovery_announcement = Some(shared.clone());

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_network_create(Some("home".to_owned()), reply_tx)
            .await;
        assert!(reply_rx.await.expect("create reply").ok);
        let home = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .expect("active home")
            .to_owned();
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.network_id.as_deref(), Some(home.as_str()));
            assert_eq!(announcement.network_name.as_deref(), Some("home"));
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_network_rename(home.clone(), " Home Studio ".to_owned(), reply_tx)
            .await;
        let reply = reply_rx.await.expect("rename reply");
        assert!(reply.ok, "{reply:?}");
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.network_id.as_deref(), Some(home.as_str()));
            assert_eq!(announcement.network_name.as_deref(), Some("Home Studio"));
        }
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert_eq!(status.active_network.as_deref(), Some(home.as_str()));
            assert_eq!(
                status
                    .networks
                    .iter()
                    .find(|network| network.id == home)
                    .map(|network| network.name.as_str()),
                Some("Home Studio")
            );
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_network_rename(home.clone(), "bad\nname".to_owned(), reply_tx)
            .await;
        let reply = reply_rx.await.expect("invalid rename reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::InvalidSettings));
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.network_name.as_deref(), Some("Home Studio"));
        }

        let office = join_network(runtime, "office");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_activate(office.clone(), reply_tx).await;
        assert!(reply_rx.await.expect("activate reply").ok);
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.network_id.as_deref(), Some(office.as_str()));
            assert_eq!(announcement.network_name.as_deref(), Some("office"));
        }
        assert_eq!(runtime.network.active_network(), Some(office.as_str()));

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_device_name("renamed".to_owned(), reply_tx)
            .await;
        assert!(reply_rx.await.expect("rename reply").ok);
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.name, "renamed");
            assert_eq!(announcement.network_id.as_deref(), Some(office.as_str()));
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_leave(office.clone(), reply_tx).await;
        assert!(reply_rx.await.expect("leave reply").ok);
        assert_eq!(runtime.network.active_network(), None);
        {
            let announcement = shared.lock().expect("announcement mutex");
            assert_eq!(announcement.network_id, None);
            assert_eq!(announcement.network_name, None);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_network_create(Some("temporary".to_owned()), reply_tx)
            .await;
        assert!(reply_rx.await.expect("create temporary reply").ok);
        let temporary = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .active()
            .expect("active temporary")
            .to_owned();
        assert_eq!(runtime.network.active_network(), Some(temporary.as_str()));
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_close(temporary, reply_tx).await;
        assert!(reply_rx.await.expect("close reply").ok);
        assert_eq!(runtime.network.active_network(), None);
        let announcement = shared.lock().expect("announcement mutex");
        assert_eq!(announcement.network_id, None);
        assert_eq!(announcement.network_name, None);
    }

    #[tokio::test]
    async fn network_leave_persistence_failure_is_reported() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let home = create_active_network(runtime, "home");
        let path = node._dir.path().join("networks.toml");
        std::fs::remove_file(&path).expect("remove networks file");
        std::fs::create_dir(&path).expect("block networks path");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_leave(home.clone(), reply_tx).await;
        let reply = reply_rx.await.expect("leave reply");
        assert!(!reply.ok, "persistence failure must not report success");
        assert_eq!(reply.code, Some(ReplyCode::PeerStoreFailed));
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(home.as_str()));
        assert!(
            state.topology().is_some(),
            "a failed leave must restore the in-memory active topology"
        );
    }

    #[tokio::test]
    async fn network_leave_peer_store_failure_rolls_back_both_stores() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let home = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0xe4);
        add_snapshot_peer(runtime, &home, peer, cert, "peer-e");
        let networks = node._dir.path().join("networks.toml");
        let peers = node._dir.path().join("peers.toml");
        let _ = std::fs::remove_file(&peers);
        std::fs::create_dir(&peers).expect("block peers path");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_leave(home.clone(), reply_tx).await;
        let reply = reply_rx.await.expect("leave reply");
        assert!(!reply.ok, "peer-store failure must not report success");
        assert_eq!(reply.code, Some(ReplyCode::PeerStoreFailed));
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(home.as_str()));
        assert!(
            state.topology().is_some(),
            "peer-store failure must not clear the active topology"
        );
        drop(state);
        let reloaded = limina_config::NetworkStore::load(&networks).expect("reload networks");
        assert_eq!(
            reloaded.active(),
            Some(home.as_str()),
            "failed leave must not become effective on disk after restart"
        );
    }

    #[tokio::test]
    async fn newer_snapshot_removal_revokes_connected_member_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0xe2);
        let _b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        let (a, a_cert) = valid_snapshot_identity(0xe3);
        let a_record = add_snapshot_peer(runtime, &home, a, a_cert, "peer-a");
        runtime.network.connected.insert(b);
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&home)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(a, "peer-a").expect("a node");
        runtime
            .on_network_snapshot(
                a,
                home.clone(),
                epoch.saturating_add(1),
                vec![member_info(&local_record), member_info(&a_record)],
                Some(topology.announcement()),
                None,
            )
            .await;
        assert!(!runtime.network.connected.contains(&b));
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(!store.contains_in(&home, b));
    }

    #[tokio::test]
    async fn same_epoch_snapshot_omitting_local_member_keeps_membership() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (b, b_cert) = valid_snapshot_identity(0xe1);
        let b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        let current_epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(&home)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                current_epoch,
                vec![member_info(&b_record)],
                None,
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), Some(home.as_str()));
        assert!(
            state.store().get(&home).is_some(),
            "local network must survive a same-epoch snapshot that omits it"
        );
    }

    #[tokio::test]
    async fn same_epoch_snapshot_merges_membership_and_topology_then_stays_stable() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0xf1);
        let (c, c_cert) = valid_snapshot_identity(0xf2);
        let (d, d_cert) = valid_snapshot_identity(0xf3);
        let b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        let _c_record = add_snapshot_peer(runtime, &home, c, c_cert, "peer-c");
        let d_record = add_snapshot_peer(runtime, &home, d, d_cert, "peer-d");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut local_topology = limina_layout::Topology::empty(local, "test-node");
            local_topology.upsert_node(b, "peer-b").expect("b node");
            local_topology.upsert_node(c, "peer-c").expect("c node");
            let mut announcement = local_topology
                .set_edge(local, local, Side::Right, b)
                .expect("local edge");
            announcement.revision = 2;
            state
                .replace_topology(announcement)
                .expect("local topology");
        }
        let mut incoming_topology = limina_layout::Topology::empty(b, "peer-b");
        incoming_topology
            .upsert_node(local, "test-node")
            .expect("local node");
        incoming_topology.upsert_node(d, "peer-d").expect("d node");
        let mut incoming_announcement = incoming_topology
            .set_edge(b, b, Side::Right, d)
            .expect("incoming edge");
        incoming_announcement.revision = 2;
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let incoming_members = vec![
            member_info(&local_record),
            member_info(&b_record),
            member_info(&d_record),
        ];

        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                1,
                incoming_members.clone(),
                Some(incoming_announcement.clone()),
                None,
            )
            .await;

        let merged = {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert_eq!(
                state
                    .store()
                    .get(&home)
                    .map(|record| record.membership_epoch),
                Some(2)
            );
            state.topology().expect("merged topology").announcement()
        };
        let nodes: std::collections::HashSet<PeerId> =
            merged.nodes.iter().map(|node| node.peer).collect();
        assert_eq!(nodes, [local, b, c, d].into_iter().collect());
        assert!(
            merged
                .edges
                .iter()
                .any(|edge| edge.from == local && edge.side == Side::Right && edge.to == b)
        );
        assert!(
            merged
                .edges
                .iter()
                .any(|edge| edge.from == b && edge.side == Side::Right && edge.to == d)
        );
        {
            let store = runtime.network.peer_store.lock().expect("peer store mutex");
            assert!(store.contains_in(&home, b));
            assert!(store.contains_in(&home, c));
            assert!(store.contains_in(&home, d));
        }

        let snapshot = build_snapshot(
            &runtime.network.network_state,
            &runtime.network.peer_store,
            runtime.local,
            &runtime.network.name,
            runtime.network.identity.tls().cert_der(),
            runtime.network.pairing.session_port,
        )
        .expect("merged snapshot");
        let MeshMessage::NetworkSnapshot {
            epoch,
            members,
            topology,
            ..
        } = snapshot
        else {
            panic!("snapshot message");
        };
        runtime
            .on_network_snapshot(b, home.clone(), epoch, members, topology, None)
            .await;
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .get(&home)
                .map(|record| record.membership_epoch),
            Some(2),
            "repeated merged snapshots must not bump the epoch"
        );

        let before_stale = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                1,
                incoming_members,
                Some(incoming_announcement),
                None,
            )
            .await;
        let after_stale = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(
            after_stale.topology().expect("topology").announcement(),
            before_stale
        );
        assert_eq!(
            after_stale
                .store()
                .get(&home)
                .map(|record| record.membership_epoch),
            Some(2)
        );
    }

    fn snapshot_parts(runtime: &Runtime) -> (u64, Vec<MemberInfo>, Option<TopologyAnnounce>) {
        match build_snapshot(
            &runtime.network.network_state,
            &runtime.network.peer_store,
            runtime.local,
            &runtime.network.name,
            runtime.network.identity.tls().cert_der(),
            runtime.network.pairing.session_port,
        )
        .expect("snapshot")
        {
            MeshMessage::NetworkSnapshot {
                epoch,
                members,
                topology,
                ..
            } => (epoch, members, topology),
            other => panic!("unexpected snapshot message: {other:?}"),
        }
    }

    fn seed_runtime_members(
        runtime: &mut Runtime,
        network: &str,
        members: &[(PeerId, Vec<u8>, &str)],
    ) {
        for (peer, cert, name) in members {
            add_snapshot_peer(runtime, network, *peer, cert.clone(), name);
            let _ = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .add_member(*peer, name);
        }
        let local_name = runtime.network.name.clone();
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .set_local_name(&local_name)
            .expect("persist local device name");
    }

    #[tokio::test]
    async fn four_node_sequential_kicks_keep_epochs_aligned_and_prevent_revival() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let (x, x_cert) = valid_snapshot_identity(0x41);
        let (y, y_cert) = valid_snapshot_identity(0x42);
        seed_runtime_members(
            &mut a_node.runtime,
            &network,
            &[
                (b, b_cert.clone(), "node-b"),
                (x, x_cert.clone(), "node-x"),
                (y, y_cert.clone(), "node-y"),
            ],
        );
        seed_runtime_members(
            &mut b_node.runtime,
            &network,
            &[
                (a, a_cert.clone(), "node-a"),
                (x, x_cert.clone(), "node-x"),
                (y, y_cert.clone(), "node-y"),
            ],
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(&mut a_node.runtime, network.clone(), hex(&x.0), reply_tx)
            .await;
        assert!(reply_rx.await.expect("kick x reply").ok);
        let (epoch_after_x, members_after_x, topology_after_x) = snapshot_parts(&a_node.runtime);
        b_node
            .runtime
            .on_network_snapshot(
                a,
                network.clone(),
                epoch_after_x,
                members_after_x,
                topology_after_x,
                None,
            )
            .await;
        assert_eq!(
            b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .membership_epoch(),
            epoch_after_x
        );

        let (stale_epoch, stale_members, stale_topology) = snapshot_parts(&a_node.runtime);
        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(&mut a_node.runtime, network.clone(), hex(&y.0), reply_tx)
            .await;
        assert!(reply_rx.await.expect("kick y reply").ok);
        let (epoch_after_y, members_after_y, topology_after_y) = snapshot_parts(&a_node.runtime);
        b_node
            .runtime
            .on_network_snapshot(
                a,
                network.clone(),
                epoch_after_y,
                members_after_y.clone(),
                topology_after_y.clone(),
                None,
            )
            .await;

        let a_epoch = a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("a state")
            .membership_epoch();
        assert_eq!(a_epoch, epoch_after_y);
        {
            let b_state = b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("b state");
            assert_eq!(b_state.membership_epoch(), a_epoch);
            assert!(b_state.removed_members().contains(&x));
            assert!(b_state.removed_members().contains(&y));
            assert!(
                !b_state
                    .topology()
                    .expect("b topology")
                    .nodes()
                    .iter()
                    .any(|node| node.peer == x || node.peer == y)
            );
        }
        {
            let b_store = b_node.runtime.network.peer_store.lock().expect("b store");
            assert!(!b_store.contains_in(&network, x));
            assert!(!b_store.contains_in(&network, y));
        }

        let (mismatched_epoch, mismatched_members, mismatched_topology) =
            (stale_epoch, stale_members, stale_topology);
        b_node
            .runtime
            .on_network_snapshot(
                a,
                network.clone(),
                mismatched_epoch,
                mismatched_members,
                mismatched_topology,
                None,
            )
            .await;
        assert_eq!(
            b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("b state")
                .membership_epoch(),
            a_epoch,
            "stale snapshot must not lower or bump the converged epoch"
        );
        assert!(
            !b_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("b store")
                .contains_in(&network, y),
            "stale snapshot must not revive a kicked member"
        );

        b_node
            .runtime
            .on_network_snapshot(
                y,
                network.clone(),
                epoch_after_y.saturating_add(1),
                members_after_y,
                topology_after_y,
                None,
            )
            .await;
        assert_eq!(
            b_node
                .runtime
                .shared_status
                .lock()
                .expect("status")
                .network_sync_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("sender")
        );
    }

    #[tokio::test]
    async fn graceful_leave_snapshot_removes_member_and_keeps_layout_editable() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let (c, c_cert) = valid_snapshot_identity(0x51);
        seed_runtime_members(
            &mut a_node.runtime,
            &network,
            &[(b, b_cert.clone(), "node-b"), (c, c_cert.clone(), "node-c")],
        );
        seed_runtime_members(
            &mut b_node.runtime,
            &network,
            &[(a, a_cert.clone(), "node-a"), (c, c_cert.clone(), "node-c")],
        );

        let leave_epoch = a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("a state")
            .membership_epoch();
        a_node
            .runtime
            .on_member_left(c, network.clone(), leave_epoch, hex(&c.0))
            .await;
        let (epoch, members, topology) = snapshot_parts(&a_node.runtime);
        b_node
            .runtime
            .on_network_snapshot(a, network.clone(), epoch, members, topology, None)
            .await;
        let current = {
            let b_state = b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("b state");
            assert_eq!(b_state.membership_epoch(), epoch);
            assert!(
                !b_state
                    .topology()
                    .expect("b topology")
                    .nodes()
                    .iter()
                    .any(|node| node.peer == c)
            );
            assert!(b_state.removed_members().contains(&c));
            b_state.topology().expect("b topology").announcement()
        };
        assert!(
            !b_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("b store")
                .contains_in(&network, c)
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        b_node
            .runtime
            .on_set_topology(current.clone(), network.clone(), current.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("layout reply");
        assert!(reply.ok, "layout save failed: {}", reply.message);
    }

    fn snapshot_with_tombstones(
        runtime: &Runtime,
    ) -> (u64, Vec<MemberInfo>, Option<TopologyAnnounce>, Vec<PeerId>) {
        match build_snapshot(
            &runtime.network.network_state,
            &runtime.network.peer_store,
            runtime.local,
            &runtime.network.name,
            runtime.network.identity.tls().cert_der(),
            runtime.network.pairing.session_port,
        )
        .expect("snapshot")
        {
            MeshMessage::NetworkSnapshot {
                epoch,
                members,
                topology,
                removed_members,
                ..
            } => (epoch, members, topology, removed_members),
            other => panic!("unexpected snapshot message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrent_same_epoch_removals_converge_without_epoch_climb() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let (x, x_cert) = valid_snapshot_identity(0x71);
        let (y, y_cert) = valid_snapshot_identity(0x72);
        seed_runtime_members(
            &mut a_node.runtime,
            &network,
            &[
                (b, b_cert.clone(), "node-b"),
                (x, x_cert.clone(), "node-x"),
                (y, y_cert.clone(), "node-y"),
            ],
        );
        seed_runtime_members(
            &mut b_node.runtime,
            &network,
            &[
                (a, a_cert.clone(), "node-a"),
                (x, x_cert.clone(), "node-x"),
                (y, y_cert.clone(), "node-y"),
            ],
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(&mut a_node.runtime, network.clone(), hex(&x.0), reply_tx)
            .await;
        assert!(reply_rx.await.expect("remove x reply").ok);
        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(&mut b_node.runtime, network.clone(), hex(&y.0), reply_tx)
            .await;
        assert!(reply_rx.await.expect("remove y reply").ok);
        let (epoch_a, members_a, topology_a, removed_a) = snapshot_with_tombstones(&a_node.runtime);
        let (epoch_b, members_b, topology_b, removed_b) = snapshot_with_tombstones(&b_node.runtime);
        assert_eq!(epoch_a, epoch_b);

        super::network::apply_network_snapshot(
            &mut a_node.runtime,
            b,
            network.clone(),
            epoch_b,
            members_b.clone(),
            topology_b.clone(),
            Some("home".to_owned()),
            removed_b.clone(),
        )
        .await;
        super::network::apply_network_snapshot(
            &mut b_node.runtime,
            a,
            network.clone(),
            epoch_a,
            members_a.clone(),
            topology_a.clone(),
            Some("home".to_owned()),
            removed_a.clone(),
        )
        .await;

        let (final_epoch_a, _, _, final_removed_a) = snapshot_with_tombstones(&a_node.runtime);
        let (final_epoch_b, _, _, final_removed_b) = snapshot_with_tombstones(&b_node.runtime);
        assert_eq!(final_epoch_a, final_epoch_b);
        assert!(final_epoch_a <= epoch_a + 1);
        for runtime in [&a_node.runtime, &b_node.runtime] {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert!(state.removed_members().contains(&x));
            assert!(state.removed_members().contains(&y));
            let nodes = state.topology().expect("topology").nodes();
            assert!(nodes.iter().all(|node| node.peer != x && node.peer != y));
        }
        {
            let store = a_node.runtime.network.peer_store.lock().expect("store");
            assert!(!store.contains_in(&network, x));
            assert!(!store.contains_in(&network, y));
        }
        assert!(final_removed_a.contains(&x) && final_removed_a.contains(&y));
        assert!(final_removed_b.contains(&x) && final_removed_b.contains(&y));

        let (epoch_a2, members_a2, topology_a2, removed_a2) =
            snapshot_with_tombstones(&a_node.runtime);
        let (epoch_b2, members_b2, topology_b2, removed_b2) =
            snapshot_with_tombstones(&b_node.runtime);
        super::network::apply_network_snapshot(
            &mut a_node.runtime,
            b,
            network.clone(),
            epoch_b2,
            members_b2,
            topology_b2,
            Some("home".to_owned()),
            removed_b2,
        )
        .await;
        super::network::apply_network_snapshot(
            &mut b_node.runtime,
            a,
            network.clone(),
            epoch_a2,
            members_a2,
            topology_a2,
            Some("home".to_owned()),
            removed_a2,
        )
        .await;
        assert_eq!(
            snapshot_with_tombstones(&a_node.runtime).0,
            snapshot_with_tombstones(&b_node.runtime).0
        );
    }

    #[tokio::test]
    async fn snapshot_topology_must_match_snapshot_membership() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (a, a_cert) = valid_snapshot_identity(0x73);
        let (c, c_cert) = valid_snapshot_identity(0x74);
        let a_record = add_snapshot_peer(runtime, &home, a, a_cert, "node-a");
        let c_record = PeerRecord::new_with_cert(c, "node-c", c_cert.clone())
            .expect("c record")
            .with_network(home.clone())
            .expect("network");
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(a, "node-a").expect("a node");
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("state")
            .membership_epoch();
        runtime
            .on_network_snapshot(
                a,
                home.clone(),
                epoch + 1,
                vec![
                    member_info(&local_record),
                    member_info(&a_record),
                    member_info(&c_record),
                ],
                Some(topology.announcement()),
                None,
            )
            .await;
        assert!(
            !runtime
                .network
                .peer_store
                .lock()
                .expect("store")
                .contains_in(&home, c)
        );
        let error = runtime
            .shared_status
            .lock()
            .expect("status")
            .network_sync_error
            .clone()
            .expect("membership diagnostic");
        assert_eq!(error.code, "membership");
        assert!(error.detail.contains("topology node set"));
    }

    #[tokio::test]
    async fn stale_same_epoch_snapshot_cannot_revert_network_rename() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        seed_runtime_members(
            &mut a_node.runtime,
            &network,
            &[(b, b_cert.clone(), "node-b")],
        );
        seed_runtime_members(
            &mut b_node.runtime,
            &network,
            &[(a, a_cert.clone(), "node-a")],
        );
        let stale = snapshot_with_tombstones(&b_node.runtime);
        let (reply_tx, reply_rx) = oneshot::channel();
        a_node
            .runtime
            .on_network_rename(network.clone(), "Office".to_owned(), reply_tx)
            .await;
        assert!(reply_rx.await.expect("rename reply").ok);
        let (epoch_b, members_b, topology_b, removed_b) = stale;
        super::network::apply_network_snapshot(
            &mut a_node.runtime,
            b,
            network.clone(),
            epoch_b,
            members_b,
            topology_b,
            Some("Home".to_owned()),
            removed_b,
        )
        .await;
        let renamed = snapshot_with_tombstones(&a_node.runtime);
        super::network::apply_network_snapshot(
            &mut b_node.runtime,
            a,
            network.clone(),
            renamed.0,
            renamed.1,
            renamed.2,
            Some("Office".to_owned()),
            renamed.3,
        )
        .await;
        for runtime in [&a_node.runtime, &b_node.runtime] {
            let state = runtime.network.network_state.lock().expect("state");
            assert_eq!(
                state
                    .store()
                    .get(&network)
                    .map(|record| record.name.as_str()),
                Some("Office")
            );
        }
    }

    #[tokio::test]
    async fn snapshot_updates_dhcp_address_but_preserves_connected_direct_address() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (a, a_cert) = valid_snapshot_identity(0x61);
        let (d, d_cert) = valid_snapshot_identity(0x62);
        let a_record = add_snapshot_peer(runtime, &home, a, a_cert, "node-a");
        add_member_peer(
            runtime,
            &home,
            d,
            d_cert.clone(),
            "198.51.100.10:29381",
            "node-d",
        );
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let moved_record = PeerRecord::new_with_cert(d, "node-d-moved", d_cert)
            .expect("moved record")
            .with_address("198.51.100.20:29382")
            .expect("moved address")
            .with_session_port(29382)
            .with_network(home.clone())
            .expect("network");
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(a, "node-a").expect("a node");
        topology.upsert_node(d, "node-d").expect("d node");
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("state")
            .membership_epoch();
        let members = vec![
            member_info(&local_record),
            member_info(&a_record),
            member_info(&moved_record),
        ];

        runtime.network.connected.insert(d);
        runtime
            .on_network_snapshot(
                a,
                home.clone(),
                epoch + 1,
                members.clone(),
                Some(topology.announcement()),
                None,
            )
            .await;
        {
            let store = runtime.network.peer_store.lock().expect("store");
            let record = store.get_in(&home, d).expect("d record");
            assert_eq!(
                record.address.as_deref(),
                Some("198.51.100.10:29381"),
                "connected direct address must win over gossip"
            );
            assert_eq!(
                record.session_port, 29381,
                "preserved direct address must keep its paired session port"
            );
            assert_eq!(record.name, "node-d-moved");
        }

        runtime.network.connected.remove(&d);
        runtime
            .on_network_snapshot(
                a,
                home.clone(),
                epoch + 2,
                members,
                Some(topology.announcement()),
                None,
            )
            .await;
        let store = runtime.network.peer_store.lock().expect("store");
        let record = store.get_in(&home, d).expect("d record");
        assert_eq!(record.address.as_deref(), Some("198.51.100.20:29382"));
        assert_eq!(record.session_port, 29382);
    }

    #[tokio::test]
    async fn network_rename_snapshot_synchronizes_remote_display_name() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        seed_runtime_members(&mut a_node.runtime, &network, &[(b, b_cert, "node-b")]);
        seed_runtime_members(&mut b_node.runtime, &network, &[(a, a_cert, "node-a")]);
        let (reply_tx, reply_rx) = oneshot::channel();
        a_node
            .runtime
            .on_network_rename(network.clone(), "Office".to_owned(), reply_tx)
            .await;
        assert!(reply_rx.await.expect("rename reply").ok);
        let snapshot = build_snapshot(
            &a_node.runtime.network.network_state,
            &a_node.runtime.network.peer_store,
            a,
            &a_node.runtime.network.name,
            a_node.runtime.network.identity.tls().cert_der(),
            a_node.runtime.network.pairing.session_port,
        )
        .expect("renamed snapshot");
        let MeshMessage::NetworkSnapshot {
            network: snapshot_network,
            network_name,
            epoch,
            members,
            topology,
            ..
        } = snapshot
        else {
            panic!("expected snapshot");
        };
        assert_eq!(network_name.as_deref(), Some("Office"));
        b_node
            .runtime
            .on_network_snapshot(a, snapshot_network, epoch, members, topology, network_name)
            .await;
        assert_eq!(
            b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("b state")
                .store()
                .get(&network)
                .map(|record| record.name.as_str()),
            Some("Office")
        );
    }

    #[tokio::test]
    async fn rejected_snapshot_reports_sync_error_and_success_clears_it() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0x71);
        let b_record = add_snapshot_peer(runtime, &home, b, b_cert, "node-b");
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("state")
            .membership_epoch();
        let malformed = MemberInfo {
            peer_id: hex(&PeerId([0xf9; 16]).0),
            name: "bad".to_owned(),
            address: None,
            cert: Some("not-hex".to_owned()),
            session_port: 0,
        };
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                epoch + 1,
                vec![member_info(&local_record), malformed],
                None,
                None,
            )
            .await;
        {
            let status = runtime.shared_status.lock().expect("status");
            let error = status.network_sync_error.as_ref().expect("sync error");
            assert_eq!(error.code, "certificate");
            assert_eq!(error.peer_id.as_deref(), Some(hex(&b.0).as_str()));
            assert_eq!(error.epoch, Some(epoch + 1));
            assert!(!error.detail.is_empty());
            assert!(error.timestamp_ms > 0);
        }
        runtime
            .on_network_snapshot(
                b,
                home,
                epoch + 1,
                vec![member_info(&local_record), member_info(&b_record)],
                None,
                None,
            )
            .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .network_sync_error
                .is_none(),
            "accepted snapshot must clear the stale rejection diagnostic"
        );
    }

    #[tokio::test]
    async fn topology_less_newer_snapshot_reconciles_membership_and_epoch() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (a, a_cert) = valid_snapshot_identity(0x81);
        let (b, b_cert) = valid_snapshot_identity(0x82);
        let a_record = add_snapshot_peer(runtime, &home, a, a_cert, "node-a");
        add_snapshot_peer(runtime, &home, b, b_cert, "node-b");
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        {
            let mut state = runtime.network.network_state.lock().expect("state");
            let mut base_topology = limina_layout::Topology::empty(local, "test-node");
            base_topology.upsert_node(a, "node-a").expect("a node");
            base_topology.upsert_node(b, "node-b").expect("b node");
            state
                .replace_topology(base_topology.announcement())
                .expect("base topology");
        }
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("state")
            .membership_epoch();
        // A topology-only proposal omitting a known member must not leave a
        // half-applied PeerStore/Topology mismatch.
        let mut short_topology = limina_layout::Topology::empty(local, "test-node");
        short_topology.upsert_node(a, "node-a").expect("a node");
        runtime
            .on_topology_message(a, home.clone(), short_topology.announcement())
            .await;
        {
            let state = runtime.network.network_state.lock().expect("state");
            assert!(
                state
                    .topology()
                    .expect("topology")
                    .nodes()
                    .iter()
                    .any(|node| node.peer == b),
                "topology omitting a known member must be ignored"
            );
        }

        runtime
            .on_network_snapshot(
                a,
                home.clone(),
                epoch + 1,
                vec![member_info(&local_record), member_info(&a_record)],
                None,
                None,
            )
            .await;
        let state = runtime.network.network_state.lock().expect("state");
        assert_eq!(state.membership_epoch(), epoch + 1);
        assert!(state.removed_members().contains(&b));
        let nodes: std::collections::HashSet<PeerId> = state
            .topology()
            .expect("topology")
            .nodes()
            .iter()
            .map(|node| node.peer)
            .collect();
        assert!(nodes.contains(&local));
        assert!(nodes.contains(&a));
        assert!(!nodes.contains(&b));
        drop(state);
        assert!(
            !runtime
                .network
                .peer_store
                .lock()
                .expect("store")
                .contains_in(&home, b)
        );
    }

    #[tokio::test]
    async fn two_nodes_exchange_concurrent_joins_and_converge() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        let (c, c_cert) = valid_snapshot_identity(0xf7);
        let (d, d_cert) = valid_snapshot_identity(0xf8);
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        add_snapshot_peer(&mut a_node.runtime, &network, b, b_cert, "node-b");
        add_snapshot_peer(&mut a_node.runtime, &network, c, c_cert, "node-c");
        add_snapshot_peer(&mut b_node.runtime, &network, a, a_cert, "node-a");
        add_snapshot_peer(&mut b_node.runtime, &network, d, d_cert, "node-d");
        {
            let mut state = a_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(a, "node-a");
            topology.upsert_node(b, "node-b").expect("b node");
            topology.upsert_node(c, "node-c").expect("c node");
            let mut announcement = topology.set_edge(a, a, Side::Right, b).expect("a edge");
            announcement.revision = 2;
            state.replace_topology(announcement).expect("a topology");
        }
        {
            let mut state = b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(b, "node-b");
            topology.upsert_node(a, "node-a").expect("a node");
            topology.upsert_node(d, "node-d").expect("d node");
            let mut announcement = topology.set_edge(b, b, Side::Right, d).expect("b edge");
            announcement.revision = 2;
            state.replace_topology(announcement).expect("b topology");
        }

        let (epoch_b, members_b, topology_b) = snapshot_parts(&b_node.runtime);
        a_node
            .runtime
            .on_network_snapshot(b, network.clone(), epoch_b, members_b, topology_b, None)
            .await;
        let (epoch_a, members_a, topology_a) = snapshot_parts(&a_node.runtime);
        assert_eq!(epoch_a, 2);
        b_node
            .runtime
            .on_network_snapshot(a, network.clone(), epoch_a, members_a, topology_a, None)
            .await;
        let merged_a = a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("a topology")
            .announcement();
        let (merged_b, epoch_b2, nodes_b) = {
            let state = b_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            (
                state.topology().expect("b topology").announcement(),
                state.membership_epoch(),
                state
                    .topology()
                    .expect("b topology")
                    .nodes()
                    .iter()
                    .map(|node| node.peer)
                    .collect::<std::collections::HashSet<_>>(),
            )
        };
        assert_eq!(epoch_b2, 2);
        assert_eq!(
            merged_a, merged_b,
            "both nodes must adopt the same merged topology"
        );
        assert_eq!(nodes_b, [a, b, c, d].into_iter().collect());

        let (epoch_back, members_back, topology_back) = snapshot_parts(&b_node.runtime);
        a_node
            .runtime
            .on_network_snapshot(
                b,
                network.clone(),
                epoch_back,
                members_back,
                topology_back,
                None,
            )
            .await;
        let state = a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.membership_epoch(), 2);
        assert_eq!(
            state.topology().expect("a topology").announcement(),
            merged_a,
            "a repeated merged snapshot must not oscillate"
        );
        drop(state);
        assert!(
            b_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network, c)
        );
        assert!(
            a_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network, d)
        );
    }

    #[tokio::test]
    async fn same_epoch_snapshot_does_not_resurrect_a_departed_member() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0xf9);
        let (departed, departed_cert) = valid_snapshot_identity(0xfa);
        let (joined, joined_cert) = valid_snapshot_identity(0xfb);
        let b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        let departed_record =
            add_snapshot_peer(runtime, &home, departed, departed_cert, "peer-left");
        let joined_record = add_snapshot_peer(runtime, &home, joined, joined_cert, "peer-joined");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(local, "test-node");
            topology.upsert_node(b, "peer-b").expect("b node");
            topology
                .upsert_node(departed, "peer-left")
                .expect("departed node");
            state
                .replace_topology(topology.announcement())
                .expect("topology");
        }
        runtime
            .on_member_left(departed, home.clone(), 1, hex(&departed.0))
            .await;
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .removed_members()
                .contains(&departed)
        );
        let current_epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .membership_epoch();
        {
            let path = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .store()
                .path()
                .to_path_buf();
            let reloaded = NetworkState::load(
                NetworkStore::load(path).expect("reload network store"),
                runtime.local,
            )
            .expect("reload network state");
            assert!(
                reloaded.removed_members().contains(&departed),
                "removed-member tombstones must survive restart"
            );
        }
        let mut incoming_topology = limina_layout::Topology::empty(b, "peer-b");
        incoming_topology
            .upsert_node(local, "test-node")
            .expect("local");
        incoming_topology
            .upsert_node(departed, "peer-left")
            .expect("departed");
        incoming_topology
            .upsert_node(joined, "peer-joined")
            .expect("joined");
        incoming_topology
            .set_edge(b, b, Side::Right, joined)
            .expect("joined edge");
        let local_record = PeerRecord::new_with_cert(
            local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let incoming_members = vec![
            member_info(&local_record),
            member_info(&b_record),
            member_info(&departed_record),
            member_info(&joined_record),
        ];

        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                current_epoch,
                incoming_members,
                Some(incoming_topology.announcement()),
                None,
            )
            .await;

        {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let nodes: std::collections::HashSet<PeerId> = state
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .map(|node| node.peer)
                .collect();
            assert!(!nodes.contains(&departed));
            assert!(nodes.contains(&joined));
            assert!(
                state
                    .store()
                    .get(&home)
                    .is_some_and(|record| record.membership_epoch > current_epoch)
            );
        }
        {
            let store = runtime.network.peer_store.lock().expect("peer store mutex");
            assert!(!store.contains_in(&home, departed));
            assert!(store.contains_in(&home, joined));
        }

        // A genuinely newer epoch may re-admit the former member.
        let next_epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .membership_epoch()
            .saturating_add(1);
        let mut readmit_topology = limina_layout::Topology::empty(local, "test-node");
        readmit_topology.upsert_node(b, "peer-b").expect("b");
        readmit_topology
            .upsert_node(joined, "peer-joined")
            .expect("joined");
        readmit_topology
            .upsert_node(departed, "peer-left")
            .expect("readmitted");
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                next_epoch,
                vec![
                    member_info(&local_record),
                    member_info(&b_record),
                    member_info(&departed_record),
                    member_info(&joined_record),
                ],
                Some(readmit_topology.announcement()),
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert!(
            state
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .any(|node| node.peer == departed)
        );
        assert!(!state.removed_members().contains(&departed));
        assert_eq!(
            state
                .store()
                .get(&home)
                .map(|record| record.membership_epoch),
            Some(next_epoch)
        );
        drop(state);
        assert!(
            runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&home, departed)
        );
    }

    #[tokio::test]
    async fn invalid_or_non_member_snapshots_do_not_mutate_local_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0xf4);
        let stranger = PeerId([0xf5; 16]);
        let b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(local, "test-node");
            topology.upsert_node(b, "peer-b").expect("b node");
            state
                .replace_topology(topology.announcement())
                .expect("topology");
        }
        let epoch_before = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .membership_epoch();
        let topology_before = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();

        runtime
            .on_network_snapshot(
                stranger,
                home.clone(),
                epoch_before + 1,
                vec![member_info(&b_record)],
                None,
                None,
            )
            .await;
        let malformed = MemberInfo {
            peer_id: hex(&PeerId([0xf6; 16]).0),
            name: "bad".to_owned(),
            address: None,
            cert: Some("not-hex".to_owned()),
            session_port: 1,
        };
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                epoch_before + 1,
                vec![malformed],
                None,
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.membership_epoch(), epoch_before);
        assert_eq!(
            state.topology().expect("topology").announcement(),
            topology_before
        );
        assert!(
            !runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&home, PeerId([0xf6; 16]))
        );
    }

    #[test]
    fn member_record_verifies_certificate_and_preserves_session_port() {
        let (peer, cert) = valid_snapshot_identity(0x61);
        let mut info = MemberInfo {
            peer_id: hex(&peer.0),
            name: "peer".to_owned(),
            address: Some("192.0.2.10:29381".to_owned()),
            cert: Some(hex(&cert)),
            session_port: 7444,
        };
        let record = member_record(&info, "home").expect("valid member");
        assert_eq!(record.peer_id, peer);
        assert_eq!(record.session_port, 7444);
        assert_eq!(record.cert, cert);
        assert_eq!(member_info(&record).session_port, 7444);

        info.peer_id = hex(&PeerId([0x99; 16]).0);
        assert!(member_record(&info, "home").is_none());

        info.peer_id = hex(&peer.0);
        let (_, other_cert) = valid_snapshot_identity(0x62);
        info.cert = Some(hex(&other_cert));
        assert!(member_record(&info, "home").is_none());
    }

    #[tokio::test]
    async fn forged_certificate_snapshot_does_not_mutate_local_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0x63);
        let _b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(local, "test-node");
            topology.upsert_node(b, "peer-b").expect("b node");
            state
                .replace_topology(topology.announcement())
                .expect("topology");
        }
        let (_, other_cert) = valid_snapshot_identity(0x64);
        let epoch_before = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .membership_epoch();
        let topology_before = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                epoch_before + 1,
                vec![MemberInfo {
                    peer_id: hex(&b.0),
                    name: "peer-b".to_owned(),
                    address: None,
                    cert: Some(hex(&other_cert)),
                    session_port: 29381,
                }],
                None,
                None,
            )
            .await;
        {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert_eq!(state.membership_epoch(), epoch_before);
            assert_eq!(
                state.topology().expect("topology").announcement(),
                topology_before
            );
        }

        runtime
            .on_network_snapshot(
                b,
                home.clone(),
                epoch_before + 1,
                vec![MemberInfo {
                    peer_id: hex(&b.0),
                    name: "peer-b".to_owned(),
                    address: None,
                    cert: Some(hex(&[1, 2, 3])),
                    session_port: 29381,
                }],
                None,
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.membership_epoch(), epoch_before);
        assert_eq!(
            state.topology().expect("topology").announcement(),
            topology_before
        );
    }

    #[tokio::test]
    async fn network_remove_member_tombstones_and_repairs_chain_topology() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let local = runtime.local;
        let (b, b_cert) = valid_snapshot_identity(0x65);
        let (c, c_cert) = valid_snapshot_identity(0x66);
        let _b_record = add_snapshot_peer(runtime, &home, b, b_cert, "peer-b");
        let _c_record = add_snapshot_peer(runtime, &home, c, c_cert, "peer-c");
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(local, "test-node");
            topology.upsert_node(b, "peer-b").expect("b node");
            topology.upsert_node(c, "peer-c").expect("c node");
            topology
                .set_position(local, b, 1920, 0)
                .expect("b position");
            topology
                .set_position(local, c, 3840, 0)
                .expect("c position");
            topology
                .set_edge(local, local, Side::Right, b)
                .expect("a-b");
            topology.set_edge(local, b, Side::Right, c).expect("b-c");
            state
                .replace_topology(topology.announcement())
                .expect("topology");
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(runtime, home.clone(), hex(&b.0), reply_tx).await;
        let reply = reply_rx.await.expect("remove reply");
        assert!(reply.ok, "{}", reply.message);
        {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert!(state.removed_members().contains(&b));
            assert_eq!(state.membership_epoch(), 2);
            let topology = state.topology().expect("topology").announcement();
            let nodes: std::collections::HashSet<PeerId> =
                topology.nodes.iter().map(|node| node.peer).collect();
            assert_eq!(nodes, [local, c].into_iter().collect());
            assert!(
                topology
                    .edges
                    .iter()
                    .any(|edge| edge.from == local && edge.side == Side::Right && edge.to == c),
                "removing the middle node must bridge the survivors: {:?}",
                topology.edges
            );
        }
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        assert!(!store.contains_in(&home, b));
        assert!(store.contains_in(&home, c));
    }

    #[tokio::test]
    async fn higher_epoch_snapshot_without_local_member_exits_the_network() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = join_network(runtime, "home");
        let local = runtime.local;
        let (kicker, kicker_cert) = valid_snapshot_identity(0x67);
        let kicker_record = add_snapshot_peer(runtime, &home, kicker, kicker_cert, "kicker");
        runtime.network.connected.insert(kicker);
        runtime.mesh.set_network(home.clone());
        let mut kicker_topology = limina_layout::Topology::empty(kicker, "kicker").announcement();
        kicker_topology.revision = 2;
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .membership_epoch()
            + 1;
        runtime
            .on_network_snapshot(
                kicker,
                home.clone(),
                epoch,
                vec![member_info(&kicker_record)],
                Some(kicker_topology),
                None,
            )
            .await;
        let state = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex");
        assert_eq!(state.active(), None);
        assert!(state.store().get(&home).is_none());
        assert!(state.topology().is_none());
        drop(state);
        assert_eq!(runtime.mesh.network(), "__inactive__");
        assert_eq!(runtime.network.network_presence, NetworkPresence::Left);
        assert_eq!(runtime.network.connected, HashSet::new());
        assert!(
            !runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .contains_in(&home, local)
        );
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .pairing_error
                .as_deref()
                .is_some_and(|error| error.contains("removed from network"))
        );
    }

    #[tokio::test]
    async fn authenticated_connections_record_learned_endpoints_and_preserve_certificate_pin() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0x68);
        let record = PeerRecord::new_with_cert(peer, "peer", cert.clone())
            .expect("peer record")
            .with_address("192.0.2.1:29381")
            .expect("old address")
            .with_network(home.clone())
            .expect("network");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .upsert(record)
            .expect("store peer");
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home.clone(),
                "192.0.2.55:49152".parse().expect("source address"),
                7444,
                true,
            )
            .await;
        {
            let store = runtime.network.peer_store.lock().expect("peer store mutex");
            let record = store.get_in(&home, peer).expect("healed record");
            assert_eq!(record.address.as_deref(), Some("192.0.2.55:7444"));
            assert_eq!(record.session_port, 7444);
            assert_eq!(record.cert, cert.clone());
        }
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home.clone(),
                "192.0.2.66:49153".parse().expect("source address"),
                7555,
                false,
            )
            .await;
        let store = runtime.network.peer_store.lock().expect("peer store mutex");
        let record = store.get_in(&home, peer).expect("record");
        assert_eq!(record.address.as_deref(), Some("192.0.2.66:7555"));
        assert_eq!(record.session_port, 7555);
        assert!(
            record
                .candidate_addresses
                .iter()
                .any(|endpoint| endpoint.address == "192.0.2.55:7444")
        );
        assert!(
            record
                .candidate_addresses
                .iter()
                .any(|endpoint| endpoint.address == "192.0.2.66:7555")
        );
        assert_eq!(record.cert, cert);
    }

    #[tokio::test]
    async fn pinned_address_survives_connected_and_migrated_endpoint_updates() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0x6a);
        let record = PeerRecord::new_with_cert(peer, "peer", cert)
            .expect("peer record")
            .with_address("192.0.2.1:29381")
            .expect("legacy address")
            .with_pinned_address("203.0.113.10:29381")
            .expect("pin address")
            .with_network(home.clone())
            .expect("network");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .upsert(record)
            .expect("store peer");
        runtime.input_telemetry.mesh_rtt.insert(peer, (12, 3));
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home.clone(),
                "192.0.2.55:49152".parse().expect("connected address"),
                7444,
                true,
            )
            .await;
        {
            let store = runtime.network.peer_store.lock().expect("peer store mutex");
            let record = store.get_in(&home, peer).expect("stored peer");
            assert_eq!(record.pinned_address.as_deref(), Some("203.0.113.10:29381"));
            assert_eq!(record.address.as_deref(), Some("203.0.113.10:29381"));
            assert_eq!(
                record
                    .candidate_addresses
                    .first()
                    .map(|endpoint| endpoint.source),
                Some(limina_config::EndpointSource::Pinned)
            );
            let learned = record
                .candidate_addresses
                .iter()
                .find(|endpoint| endpoint.address == "192.0.2.55:7444")
                .expect("learned connected endpoint");
            assert_eq!(learned.source, limina_config::EndpointSource::Learned);
            assert_eq!(learned.last_rtt_ms, Some(12));
        }
        {
            let status = runtime.shared_status.lock().expect("status");
            let view = status
                .peers
                .iter()
                .find(|view| view.peer_id == hex(&peer.0))
                .expect("peer view");
            assert_eq!(view.pinned_address.as_deref(), Some("203.0.113.10:29381"));
            assert_eq!(view.address.as_deref(), Some("203.0.113.10:29381"));
        }
        runtime.network.connected.insert(peer);
        runtime
            .on_mesh_event(MeshEvent::AddressChanged {
                peer,
                network: home.clone(),
                address: "192.0.2.77:50000".parse().expect("migrated address"),
                generation: 1,
            })
            .await;
        {
            let store = runtime.network.peer_store.lock().expect("peer store mutex");
            let record = store.get_in(&home, peer).expect("stored peer");
            assert_eq!(record.pinned_address.as_deref(), Some("203.0.113.10:29381"));
            assert_eq!(record.address.as_deref(), Some("203.0.113.10:29381"));
            let migrated = record
                .candidate_addresses
                .iter()
                .find(|endpoint| endpoint.address == "192.0.2.77:7444")
                .expect("migrated learned endpoint");
            assert_eq!(migrated.last_rtt_ms, Some(12));
        }
        let status = runtime.shared_status.lock().expect("status");
        let view = status
            .peers
            .iter()
            .find(|view| view.peer_id == hex(&peer.0))
            .expect("peer view");
        assert_eq!(view.pinned_address.as_deref(), Some("203.0.113.10:29381"));
    }

    #[tokio::test]
    async fn set_and_clear_pinned_address_command_persists_status_and_rejects_bad_input() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0x6b);
        let record = PeerRecord::new_with_cert(peer, "peer", cert)
            .expect("peer record")
            .with_address("198.51.100.10:29381")
            .expect("legacy address")
            .with_network(home.clone())
            .expect("network");
        let path = runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .path()
            .to_path_buf();
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .upsert(record)
            .expect("store peer");

        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::on_set_peer_pinned_address(
            runtime,
            hex(&peer.0),
            Some(" 203.0.113.10:29381 ".to_owned()),
            reply_tx,
        )
        .await;
        let reply = reply_rx.await.expect("pin reply");
        assert!(reply.ok, "{reply:?}");
        let status = reply.status.as_ref().expect("pin status");
        let view = status
            .peers
            .iter()
            .find(|view| view.peer_id == hex(&peer.0))
            .expect("peer view");
        assert_eq!(view.pinned_address.as_deref(), Some("203.0.113.10:29381"));
        assert_eq!(view.address.as_deref(), Some("203.0.113.10:29381"));
        let reloaded = PeerStore::load(&path).expect("reload pinned store");
        assert_eq!(
            reloaded
                .get_in(&home, peer)
                .and_then(|record| record.pinned_address.as_deref()),
            Some("203.0.113.10:29381")
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::on_set_peer_pinned_address(
            runtime,
            hex(&peer.0),
            Some("   ".to_owned()),
            reply_tx,
        )
        .await;
        let reply = reply_rx.await.expect("clear reply");
        assert!(reply.ok, "{reply:?}");
        let status = reply.status.as_ref().expect("clear status");
        let view = status
            .peers
            .iter()
            .find(|view| view.peer_id == hex(&peer.0))
            .expect("peer view");
        assert_eq!(view.pinned_address, None);
        let reloaded = PeerStore::load(&path).expect("reload cleared store");
        assert_eq!(
            reloaded
                .get_in(&home, peer)
                .and_then(|record| record.pinned_address.as_deref()),
            None
        );

        let unknown = PeerId([0x99; 16]);
        for (peer_id, address) in [
            (hex(&unknown.0), Some("203.0.113.10:29381".to_owned())),
            (hex(&peer.0), Some("bad address:1".to_owned())),
            (
                "not-a-peer".to_owned(),
                Some("203.0.113.10:29381".to_owned()),
            ),
        ] {
            let (reply_tx, reply_rx) = oneshot::channel();
            super::network::on_set_peer_pinned_address(runtime, peer_id, address, reply_tx).await;
            let reply = reply_rx.await.expect("rejected reply");
            assert!(!reply.ok);
        }
    }

    #[tokio::test]
    async fn successful_connection_clears_peer_independent_last_peer_error() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0x69);
        let record = PeerRecord::new_with_cert(peer, "peer", cert)
            .expect("peer record")
            .with_address("192.0.2.1:29381")
            .expect("address")
            .with_network(&home)
            .expect("network");
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .upsert(record)
            .expect("store peer");
        runtime
            .shared_status
            .lock()
            .expect("status")
            .last_peer_error = Some(LastPeerError {
            code: PeerErrorCode::TlsHandshake,
            peer_id: None,
            peer_version: None,
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 1,
        });
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home,
                "192.0.2.55:49152".parse().expect("address"),
                29381,
                true,
            )
            .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .last_peer_error
                .is_none(),
            "a successful authenticated connection clears a stale peer-independent TLS error"
        );
    }

    #[tokio::test]
    async fn removal_snapshot_applies_after_sender_disconnect_event() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = join_network(runtime, "remove-after-disconnect");
        let b_dir = tempfile::tempdir().expect("b dir");
        let b_identity = Arc::new(Identity::load_or_create(b_dir.path()).expect("b identity"));
        let b = b_identity.peer_id();
        let b_cert = b_identity.tls().cert_der().to_vec();
        let address = free_loopback_addr();
        add_member_peer(runtime, &network, b, b_cert.clone(), &address, "node-b");
        let local = runtime.local;
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .membership_epoch();
        runtime.on_disconnected(b, network.clone()).await;
        runtime
            .on_mesh_message(
                b,
                network.clone(),
                MeshMessage::NetworkSnapshot {
                    network: network.clone(),
                    network_name: None,
                    removed_members: vec![local],
                    epoch: epoch + 1,
                    members: vec![MemberInfo {
                        peer_id: hex(&b.0),
                        name: "node-b".to_owned(),
                        address: Some(address),
                        cert: Some(hex(&b_cert)),
                        session_port: 29381,
                    }],
                    topology: None,
                },
            )
            .await;
        let state = runtime.network.network_state.lock().expect("network state");
        assert_eq!(state.active(), None);
        assert!(runtime.network.network_presence == NetworkPresence::Left);
        assert_eq!(runtime.mesh.network(), "__inactive__");
    }

    #[tokio::test]
    async fn three_nodes_sync_certified_membership_and_remove_online_member() {
        let addrs = [
            free_loopback_addr(),
            free_loopback_addr(),
            free_loopback_addr(),
        ];

        let network = "network-home".to_owned();
        let mut a_node = test_node_with_network(None, &network, &addrs[0]).await;
        let mut b_node = test_node_with_network(None, &network, &addrs[1]).await;
        let mut c_node = test_node_with_network(None, &network, &addrs[2]).await;
        for node in [&mut a_node, &mut b_node, &mut c_node] {
            assert_eq!(join_network(&mut node.runtime, "home"), network);
            allow_session(&mut node.runtime);
        }
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let c = c_node.runtime.local;
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        let c_cert = c_node.runtime.network.identity.tls().cert_der().to_vec();
        a_node.runtime.network.name = "node-a".to_owned();
        b_node.runtime.network.name = "node-b".to_owned();
        c_node.runtime.network.name = "node-c".to_owned();
        add_member_peer(
            &mut a_node.runtime,
            &network,
            b,
            b_cert,
            &addrs[1],
            "node-b",
        );
        add_member_peer(
            &mut a_node.runtime,
            &network,
            c,
            c_cert,
            &addrs[2],
            "node-c",
        );
        add_member_peer(
            &mut b_node.runtime,
            &network,
            a,
            a_cert.clone(),
            &addrs[0],
            "node-a",
        );
        add_member_peer(
            &mut c_node.runtime,
            &network,
            a,
            a_cert.clone(),
            &addrs[0],
            "node-a",
        );
        {
            let mut state = a_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let mut topology = limina_layout::Topology::empty(a, "node-a");
            topology.upsert_node(b, "node-b").expect("b node");
            topology.upsert_node(c, "node-c").expect("c node");
            topology.set_position(a, b, 1920, 0).expect("b position");
            topology.set_position(a, c, 3840, 0).expect("c position");
            topology.set_edge(a, a, Side::Right, b).expect("a-b");
            topology.set_edge(a, b, Side::Right, c).expect("b-c");
            state
                .replace_topology(topology.announcement())
                .expect("a topology");
        }

        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let synced = {
                let b_store = b_node
                    .runtime
                    .network
                    .peer_store
                    .lock()
                    .expect("peer store");
                let c_store = c_node
                    .runtime
                    .network
                    .peer_store
                    .lock()
                    .expect("peer store");
                let a_epoch = a_node
                    .runtime
                    .network
                    .network_state
                    .lock()
                    .expect("network state")
                    .membership_epoch();
                let b_epoch = b_node
                    .runtime
                    .network
                    .network_state
                    .lock()
                    .expect("network state")
                    .membership_epoch();
                let c_epoch = c_node
                    .runtime
                    .network
                    .network_state
                    .lock()
                    .expect("network state")
                    .membership_epoch();
                b_store.contains_in(&network, c)
                    && c_store.contains_in(&network, b)
                    && b_node.runtime.network.connected.contains(&c)
                    && c_node.runtime.network.connected.contains(&b)
                    && b_node.runtime.network.connected.contains(&a)
                    && c_node.runtime.network.connected.contains(&a)
                    && a_epoch == b_epoch
                    && b_epoch == c_epoch
            };
            if synced {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "three-node snapshot sync/direct connection timed out"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for record in [&b, &c] {
            let store = a_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store");
            let member = store.get_in(&network, *record).expect("member record");
            let (cert_peer, _) =
                limina_tls::verify_self_signed_ed25519_cert(member.cert.as_slice())
                    .expect("verified member cert");
            assert_eq!(cert_peer, *record);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        super::network::remove_member(&mut b_node.runtime, network.clone(), hex(&c.0), reply_tx)
            .await;
        assert!(reply_rx.await.expect("remove reply").ok);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let a_has = a_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store")
                .contains_in(&network, c);
            let b_has = b_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store")
                .contains_in(&network, c);
            let a_conn = a_node.runtime.network.connected.contains(&c);
            let b_conn = b_node.runtime.network.connected.contains(&c);
            let c_connected = c_node.runtime.network.connected.len();
            let c_mesh = c_node.runtime.mesh.network();
            let c_active = c_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state")
                .active()
                .map(ToOwned::to_owned);
            let removed = !a_has
                && !b_has
                && !a_conn
                && !b_conn
                && c_connected == 0
                && c_mesh == "__inactive__"
                && c_active.is_none();
            if removed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "online member removal did not converge: a_has={a_has} b_has={b_has} a_conn={a_conn} b_conn={b_conn} c_connected={c_connected} c_mesh={c_mesh} c_active={c_active:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let state = a_node
                .runtime
                .network
                .network_state
                .lock()
                .expect("network state");
            assert!(state.removed_members().contains(&c));
            let nodes: std::collections::HashSet<PeerId> = state
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .map(|node| node.peer)
                .collect();
            assert_eq!(nodes, [a, b].into_iter().collect());
        }

        // The removed identity no longer has a server-side pin.
        let rustls = limina_tls::client_config(c_node.runtime.network.identity.tls(), &[a])
            .expect("client config");
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(rustls).expect("QUIC client config");
        let client_config = quinn::ClientConfig::new(Arc::new(crypto));
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp socket");
        socket.set_nonblocking(true).expect("nonblocking");
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .expect("quinn endpoint");
        let address: std::net::SocketAddr = addrs[0].parse().expect("mesh address");
        let connecting = endpoint
            .connect_with(client_config, address, limina_tls::SERVER_NAME)
            .expect("connect start");
        let rejected = match tokio::time::timeout(Duration::from_secs(2), connecting).await {
            Ok(Ok(connection)) => tokio::time::timeout(Duration::from_secs(2), connection.closed())
                .await
                .is_ok(),
            _ => true,
        };
        assert!(
            rejected,
            "removed peer must not reconnect with old credentials"
        );
    }

    #[tokio::test]
    async fn activating_another_network_cancels_pending_pairing_listener() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let _home = create_active_network(runtime, "home");
        let office = join_network(runtime, "office");
        let started = runtime.network.pairing.start(None).await;
        assert!(started.ok, "{}", started.message);
        assert!(runtime.shared_status.lock().expect("status").pairing_active);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_network_activate(office.clone(), reply_tx).await;
        assert!(reply_rx.await.expect("activate reply").ok);
        let status = runtime.shared_status.lock().expect("status");
        assert!(!status.pairing_active);
        assert!(status.pairing.is_none());
        drop(status);
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .active(),
            Some(office.as_str())
        );
        assert_eq!(runtime.mesh.network(), office);
    }

    #[tokio::test]
    async fn reconnect_delivers_local_presence_and_topology_per_peer() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, peer_cert) = valid_snapshot_identity(0xbe);
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(
                PeerRecord::new_with_cert(peer, "peer", peer_cert)
                    .expect("peer record")
                    .with_network(home.clone())
                    .expect("network membership"),
            )
            .expect("store peer");
        let remote_author = PeerId([0xbf; 16]);
        {
            let local = runtime.local;
            let mut topology = limina_layout::Topology::empty(local, "test-node");
            topology
                .upsert_node(peer, "peer")
                .expect("add peer topology");
            let mut announcement = topology
                .set_edge(local, local, Side::Right, peer)
                .expect("link peer");
            announcement.author = remote_author;
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .replace_topology(announcement)
                .expect("remote-authored topology");
        }
        runtime.network.network_presence = NetworkPresence::Away;

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_resume_network(reply_tx).await;
        let reply = reply_rx.await.expect("resume reply");
        assert!(reply.ok);
        assert_eq!(runtime.network.network_presence, NetworkPresence::Active);
        assert!(runtime.network.connected.is_empty());
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .and_then(|topology| topology.presence(runtime.local))
                == Some(NodePresence::Active)
        );

        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home.clone(),
                "127.0.0.1:29381".parse().expect("socket address"),
                0,
                false,
            )
            .await;

        assert!(runtime.network.connected.contains(&peer));
        assert!(
            runtime
                .presence_events
                .iter()
                .any(|(target, network, _, away)| {
                    *target == Some(peer) && network == &home && !away
                }),
            "the handshake must send away:false even though the resume broadcast raced"
        );
        assert_eq!(
            runtime.topology_sent,
            vec![(peer, home.clone(), remote_author)],
            "relaying a stored topology must preserve its original LWW author"
        );
    }

    #[tokio::test]
    async fn relayed_topology_from_a_member_is_accepted() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (sender, sender_cert) = valid_snapshot_identity(0xc4);
        let (author, author_cert) = valid_snapshot_identity(0xc5);
        for (peer, cert, name) in [
            (sender, sender_cert, "sender"),
            (author, author_cert, "author"),
        ] {
            runtime
                .network
                .peer_store
                .lock()
                .expect("peer store mutex")
                .insert_if_absent(
                    PeerRecord::new_with_cert(peer, name, cert)
                        .expect("peer record")
                        .with_network(home.clone())
                        .expect("network membership"),
                )
                .expect("store peer");
        }
        let announcement = {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state.add_member(sender, "sender").expect("sender node");
            state.add_member(author, "author").expect("author node");
            let mut announcement = state.topology().expect("topology").announcement();
            announcement.author = author;
            announcement.revision += 1;
            announcement
        };
        let revision = announcement.revision;
        runtime
            .on_topology_message(sender, home.clone(), announcement)
            .await;
        let stored = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        assert_eq!(stored.author, author);
        assert_eq!(stored.revision, revision);
    }

    #[tokio::test]
    async fn disconnect_preserves_an_away_peer() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let peer = PeerId([0xc6; 16]);
        {
            let mut state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            state.add_member(peer, "peer").expect("peer node");
            state
                .set_presence(peer, NodePresence::Away)
                .expect("away presence");
        }
        runtime.on_disconnected(peer, home).await;
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .and_then(|topology| topology.presence(peer)),
            Some(NodePresence::Away),
            "teardown after an intentional away must not downgrade to unreachable"
        );
    }

    #[tokio::test]
    async fn reconnect_while_not_active_advertises_away_and_topology_away() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let home = create_active_network(runtime, "home");
        let (peer, peer_cert) = valid_snapshot_identity(0xc3);
        runtime
            .network
            .peer_store
            .lock()
            .expect("peer store mutex")
            .insert_if_absent(
                PeerRecord::new_with_cert(peer, "peer", peer_cert)
                    .expect("peer record")
                    .with_network(home.clone())
                    .expect("network membership"),
            )
            .expect("store peer");
        runtime.network.network_presence = NetworkPresence::Left;

        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                home.clone(),
                "127.0.0.1:29381".parse().expect("socket address"),
                0,
                false,
            )
            .await;

        assert!(
            runtime
                .presence_events
                .iter()
                .any(|(target, network, _, away)| {
                    *target == Some(peer) && network == &home && *away
                }),
            "a non-active local presence must be advertised as away"
        );
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .and_then(|topology| topology.presence(runtime.local)),
            Some(NodePresence::Away)
        );
    }

    #[tokio::test]
    async fn capture_off_releases_outbound_and_returns_focus_local() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let local = runtime.local;
        let target = PeerId([0xab; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("provisional outbound");
        runtime
            .leases
            .activate_outbound(target, 7, now, LEASE_TTL_MS)
            .expect("active outbound");
        runtime.focus_state.focus = target;

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Capture {
                enabled: false,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("capture off reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "capture suspended");
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, local);
        assert_eq!(runtime.released_outbounds, vec![(target, 7)]);

        dispatch::on_control_event(
            runtime,
            Event::Capture {
                enabled: false,
                reply: oneshot::channel().0,
            },
        )
        .await;
        assert_eq!(
            runtime.released_outbounds,
            vec![(target, 7)],
            "a repeated capture-off must not send another release"
        );
    }

    #[tokio::test]
    async fn capture_off_preserves_an_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let local = runtime.local;
        let source = PeerId([0xcd; 16]);
        runtime
            .leases
            .accept_claim(local, source, 9, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Capture {
                enabled: false,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("capture off reply");
        assert!(reply.ok);
        assert_eq!(
            runtime
                .leases
                .inbounds()
                .first()
                .copied()
                .map(|lease| lease.source),
            Some(source),
            "capture-off stops outbound forwarding but never releases inbound"
        );
        assert!(runtime.released_outbounds.is_empty());
    }

    #[tokio::test]
    async fn blend_conflict_mode_keeps_inbound_lease_during_local_key_and_pointer_activity() {
        let FakeHelper {
            handle,
            mut apply,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.conflict_cooldown_ms = 50;
        runtime.conflict_pointer_preempts = true;
        let local = runtime.local;
        let source = PeerId([0xce; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(local, source, 5, now, LEASE_TTL_MS)
            .expect("inbound lease");

        runtime.on_local_activity(true).await;
        runtime.on_local_activity(false).await;

        assert_eq!(
            runtime
                .leases
                .inbounds()
                .first()
                .copied()
                .map(|lease| lease.source),
            Some(source),
            "blend mode must not revoke an inbound lease on local activity"
        );
        assert_eq!(runtime.leases.cooldown_until_ms(), None);
        assert!(runtime.last_input_reject.is_none());
        assert!(runtime.last_local_pointer_at.is_some());
        assert!(
            runtime
                .leases
                .inbound_allows(source, 5, Runtime::now_ms())
                .is_ok()
        );
        assert!(critical.try_recv().is_err());
        runtime
            .on_input_message(source, hex(&source.0), 5, 1, vec![rel_event(0, 3)])
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("remote injection must continue after local activity in blend mode");
        };
        assert_eq!(batch.events, vec![rel_event(0, 3)]);
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.conflict_mode, "blend");
    }

    #[tokio::test]
    async fn blend_conflict_mode_cancels_pending_handoff_without_revoking_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.conflict_cooldown_ms = 50;
        let local = runtime.local;
        let source = PeerId([0xce; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(local, source, 5, now, LEASE_TTL_MS)
            .expect("inbound lease");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .edge_state
            .handoff
            .target
            .begin(
                TargetHandoff {
                    next: PeerId([0x11; 16]),
                    epoch: 5,
                    handoff_id: 1,
                    deadline_ms: now + 5_000,
                },
                reply_tx,
            )
            .expect("pending handoff");
        runtime.edge_state.entry_edge = Some(Side::Right);
        runtime.edge_state.entry_edge_armed = true;

        runtime.on_local_activity(false).await;

        let reply = reply_rx.await.expect("pending handoff reply");
        assert!(!reply.ok);
        assert!(runtime.edge_state.handoff.target.pending().is_none());
        assert!(runtime.edge_state.entry_edge.is_none());
        assert_eq!(
            runtime
                .leases
                .inbounds()
                .first()
                .copied()
                .map(|lease| lease.source),
            Some(source)
        );
        assert_eq!(runtime.leases.cooldown_until_ms(), None);
        assert!(runtime.last_input_reject.is_none());
    }

    #[tokio::test]
    async fn blend_conflict_mode_accepts_and_isolates_two_inbound_sources() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0xa7; 16]);
        let peer_b = PeerId([0xb8; 16]);
        let source_a = hex(&peer_a.0);
        let source_b = hex(&peer_b.0);

        runtime
            .on_lease_claim(
                peer_a,
                local.clone(),
                source_a.clone(),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(
                peer_b,
                local.clone(),
                source_b.clone(),
                20,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        assert_eq!(runtime.leases.inbounds().len(), 2);
        assert!(
            runtime
                .leases
                .inbound_allows(peer_a, 10, Runtime::now_ms())
                .is_ok()
        );
        assert!(
            runtime
                .leases
                .inbound_allows(peer_b, 20, Runtime::now_ms())
                .is_ok()
        );
        assert_eq!(runtime.focus_state.focus, runtime.local);

        runtime.on_local_activity(true).await;
        runtime.on_local_activity(false).await;
        assert_eq!(runtime.leases.inbounds().len(), 2);
        assert_eq!(runtime.leases.cooldown_until_ms(), None);
        runtime.refresh_runtime_status();
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert_eq!(status.inbounds.len(), 2);
            assert_eq!(status.inbounds.first().map(|lease| lease.epoch), Some(10));
            assert!(status.inbounds.iter().all(|lease| lease.state == "active"));
        }

        runtime
            .on_input_message(peer_a, source_a.clone(), 10, 1, vec![rel_event(0, 1)])
            .await;
        let Some(HelperCommand::Apply(first)) = apply.try_recv().ok() else {
            panic!("source A input must be accepted");
        };
        assert_eq!(first.events, vec![rel_event(0, 1)]);
        runtime
            .on_input_message(peer_b, source_b.clone(), 20, 1, vec![rel_event(1, 2)])
            .await;
        let Some(HelperCommand::Apply(second)) = apply.try_recv().ok() else {
            panic!("source B input must be accepted");
        };
        assert_eq!(second.events, vec![rel_event(1, 2)]);
        runtime
            .on_input_message(peer_a, source_a.clone(), 11, 2, vec![rel_event(0, 3)])
            .await;
        assert!(runtime.last_input_reject.is_some());

        runtime
            .on_lease_release(peer_a, local.clone(), source_a, 10, None)
            .await;
        assert!(runtime.leases.inbound_for(peer_a).is_none());
        assert!(runtime.leases.inbound_for(peer_b).is_some());
        assert_eq!(runtime.leases.inbounds().len(), 1);
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.inbounds.len(), 1);
        assert_eq!(status.inbounds.first().map(|lease| lease.epoch), Some(20));
    }

    #[tokio::test]
    async fn blend_conflict_mode_expiry_and_release_all_isolate_sources() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        let local = runtime.local;
        let peer_a = PeerId([0xa9; 16]);
        let peer_b = PeerId([0xba; 16]);
        let now_ms = Runtime::now_ms();
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                11,
                now_ms,
                5,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("expired-later lease A");
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_b,
                22,
                now_ms,
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("active lease B");
        tokio::time::sleep(Duration::from_millis(10)).await;
        runtime.on_focus_tick().await;
        assert!(runtime.leases.inbound_for(peer_a).is_none());
        assert!(runtime.leases.inbound_for(peer_b).is_some());
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(peer, epoch, reason)| { (*peer, *epoch, reason.as_str()) }),
            Some((peer_a, 11, "LeaseExpired"))
        );

        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                12,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("lease A renewed");
        assert_eq!(runtime.leases.inbounds().len(), 2);
        runtime.release_all_leases(RejectReason::LocalInput).await;
        assert!(runtime.leases.inbounds().is_empty());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.leases.cooldown_until_ms(), None);
    }

    #[tokio::test]
    async fn blend_conflict_mode_releases_only_departed_source_held_keys() {
        let FakeHelper {
            handle,
            mut apply,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0xab; 16]);
        let peer_b = PeerId([0xbc; 16]);
        let source_a = hex(&peer_a.0);
        let source_b = hex(&peer_b.0);
        runtime
            .on_lease_claim(
                peer_a,
                local.clone(),
                source_a.clone(),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(
                peer_b,
                local.clone(),
                source_b.clone(),
                20,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime
            .on_input_message(peer_a, source_a.clone(), 10, 1, vec![key(30, 1)])
            .await;
        assert!(apply.try_recv().is_ok());
        runtime
            .on_input_message(peer_b, source_b, 20, 1, vec![key(31, 1)])
            .await;
        assert!(apply.try_recv().is_ok());

        runtime
            .on_lease_release(peer_a, local.clone(), source_a, 10, None)
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("departed source's held key must be released");
        };
        assert_eq!(
            batch.events,
            vec![
                key(30, 0),
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                }
            ]
        );
        assert!(apply.try_recv().is_err());
        while let Ok(command) = critical.try_recv() {
            assert!(
                matches!(command, HelperCommand::SetIdleInhibit(_)),
                "unexpected helper command after source release"
            );
        }
        assert!(runtime.leases.inbound_for(peer_b).is_some());
        assert_eq!(runtime.inbound_held.len(), 1);
    }

    #[tokio::test]
    async fn blend_conflict_mode_return_selects_matching_source_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = runtime.local;
        let peer_b = PeerId([0xbc; 16]);
        let peer_a = PeerId([0xab; 16]);
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_b,
                20,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("B claim");
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                10,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("A claim");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .return_to_source(peer_a, 0, Side::Right, 500, None, reply_tx)
            .await;
        let reply = reply_rx.await.expect("return reply");
        assert!(reply.ok);
        assert!(runtime.leases.inbound_for(peer_a).is_none());
        assert!(runtime.leases.inbound_for(peer_b).is_some());
    }

    #[tokio::test]
    async fn capture_block_clears_all_blend_inbound_sources() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        let local = runtime.local;
        let peer_a = PeerId([0xa7; 16]);
        let peer_b = PeerId([0xb8; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                10,
                now,
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("A claim");
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_b,
                20,
                now,
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("B claim");
        session::helper_capture_blocked(runtime, "secure desktop".to_owned(), 1).await;
        assert!(runtime.leases.inbounds().is_empty());
        let (_, _, reason) = runtime.last_input_reject.as_ref().expect("rejection");
        assert_eq!(reason, "SessionUnavailable");
    }

    #[tokio::test]
    async fn blend_source_expiry_cancels_its_pending_handoff() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = runtime.local;
        let peer_a = PeerId([0xa9; 16]);
        let peer_b = PeerId([0xba; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                10,
                now,
                5,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("A claim");
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_b,
                20,
                now,
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("B claim");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .edge_state
            .handoff
            .target
            .begin(
                TargetHandoff {
                    next: PeerId([0x11; 16]),
                    epoch: 10,
                    handoff_id: 1,
                    deadline_ms: now + 5_000,
                },
                reply_tx,
            )
            .expect("pending handoff");
        runtime.edge_state.pending_handoff_source = Some(peer_a);
        tokio::time::sleep(Duration::from_millis(10)).await;
        runtime.on_focus_tick().await;
        let reply = reply_rx.await.expect("pending handoff reply");
        assert!(!reply.ok);
        assert!(runtime.edge_state.handoff.target.pending().is_none());
        assert!(runtime.edge_state.pending_handoff_source.is_none());
        assert!(runtime.leases.inbound_for(peer_a).is_none());
        assert!(runtime.leases.inbound_for(peer_b).is_some());
    }

    #[tokio::test]
    async fn blend_shared_key_release_waits_for_last_holder() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0xab; 16]);
        let peer_b = PeerId([0xbc; 16]);
        let source_a = hex(&peer_a.0);
        let source_b = hex(&peer_b.0);
        runtime
            .on_lease_claim(
                peer_a,
                local.clone(),
                source_a.clone(),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(peer_b, local.clone(), source_b, 20, None, 0, 0, 0, 0, false)
            .await;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime
            .on_input_message(peer_a, source_a.clone(), 10, 1, vec![key(30, 1)])
            .await;
        assert!(apply.try_recv().is_ok());
        runtime
            .on_input_message(peer_b, hex(&peer_b.0), 20, 1, vec![key(30, 1)])
            .await;
        assert!(apply.try_recv().is_ok());
        runtime
            .on_input_message(peer_a, source_a, 10, 2, vec![key(30, 0)])
            .await;
        assert!(
            apply.try_recv().is_err(),
            "first holder release must not release the key held by the other source"
        );
        runtime
            .on_input_message(peer_b, hex(&peer_b.0), 20, 2, vec![key(30, 0)])
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("last holder release must be forwarded");
        };
        assert_eq!(batch.events, vec![key(30, 0)]);
    }

    #[tokio::test]
    async fn inbound_tail_fills_first_key_and_release_invalidates_reorder() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "tail-network");
        let peer = PeerId([0xb1; 16]);
        let source = hex(&peer.0);
        let local = hex(&runtime.local.0);
        runtime.network.connected.insert(peer);
        runtime
            .on_lease_claim(
                peer,
                local.clone(),
                source.clone(),
                30,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        let tail_key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        let entry = lw::DiscreteTailEntry {
            discrete_seq: 1,
            event: tail_key(30, 1),
        };
        runtime
            .on_mesh_event(MeshEvent::InputTail {
                peer,
                network: network.clone(),
                epoch: 30,
                entries: vec![entry],
                generation: 1,
            })
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("tail key must apply before the Lane 1 copy");
        };
        assert_eq!(batch.seq, 1);
        assert!(
            batch
                .events
                .iter()
                .any(|event| event.kind == 1 && event.code == 30 && event.value == 1)
        );
        runtime
            .on_mesh_event(MeshEvent::Message {
                peer,
                network: network.clone(),
                generation: 1,
                message: MeshMessage::Input {
                    source: source.clone(),
                    epoch: 30,
                    seq: 1,
                    events: vec![
                        tail_key(30, 1),
                        InputEvent {
                            kind: 0,
                            code: 0,
                            value: 0,
                        },
                    ],
                },
            })
            .await;
        assert!(
            apply.try_recv().is_err(),
            "late Lane 1 copy after a tail fill must not apply twice"
        );

        runtime
            .on_lease_release(peer, local.clone(), source.clone(), 30, None)
            .await;
        assert_eq!(
            runtime
                .last_input
                .get(&peer)
                .and_then(|state| state.reorder.active_epoch()),
            None,
            "lease release must invalidate the discrete reorder epoch"
        );
        runtime
            .on_mesh_event(MeshEvent::InputTail {
                peer,
                network: network.clone(),
                epoch: 30,
                entries: vec![entry],
                generation: 1,
            })
            .await;
        assert!(
            apply.try_recv().is_err(),
            "stale tail after release must be ignored"
        );

        runtime
            .on_lease_claim(peer, local, source, 31, None, 0, 0, 0, 0, false)
            .await;
        let next_entry = lw::DiscreteTailEntry {
            discrete_seq: 1,
            event: tail_key(31, 1),
        };
        runtime
            .on_mesh_event(MeshEvent::InputTail {
                peer,
                network,
                epoch: 31,
                entries: vec![next_entry],
                generation: 1,
            })
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("new lease epoch tail must apply");
        };
        assert_eq!(batch.seq, 1);
        assert!(
            batch
                .events
                .iter()
                .any(|event| event.kind == 1 && event.code == 31 && event.value == 1)
        );
    }

    #[tokio::test]
    async fn real_mesh_session_tail_reaches_runtime() {
        let (a_node, mut b_node, _c_node, network) = three_connected_nodes("runtime-tail").await;
        let a_peer = a_node.runtime.local;
        let b_peer = b_node.runtime.local;
        let local = hex(&b_peer.0);
        let source = hex(&a_peer.0);
        b_node
            .runtime
            .on_lease_claim(a_peer, local, source.clone(), 7, None, 0, 0, 0, 0, false)
            .await;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        a_node
            .runtime
            .mesh
            .send(
                b_peer,
                MeshMessage::Input {
                    source: source.clone(),
                    epoch: 7,
                    seq: 1,
                    events: vec![
                        key(30, 1),
                        InputEvent {
                            kind: 0,
                            code: 0,
                            value: 0,
                        },
                    ],
                },
            )
            .await;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut tail_seen = 0usize;
        while Instant::now() < deadline {
            let applied = b_node
                .runtime
                .last_input
                .get(&a_peer)
                .is_some_and(|state| state.last == (7, 1));
            if applied && tail_seen > 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, b_node.runtime.mesh_rx.recv()).await {
                Ok(Some(event)) => {
                    if matches!(
                        &event,
                        MeshEvent::InputTail {
                            epoch: 7,
                            network: event_network,
                            ..
                        } if event_network == &network
                    ) {
                        tail_seen = tail_seen.saturating_add(1);
                    }
                    b_node.runtime.on_mesh_event(event).await;
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
        assert_eq!(
            b_node
                .runtime
                .last_input
                .get(&a_peer)
                .map(|state| state.last),
            Some((7, 1)),
            "real mesh session input must apply through the runtime"
        );
        assert!(
            tail_seen > 0,
            "real mesh session must forward redundant tail events to the runtime"
        );
    }

    #[tokio::test]
    async fn complete_win_l_tap_in_one_batch_triggers_lock_workstation() {
        let _target = super::input::RemoteLockTestTarget::set(true);
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let local = hex(&runtime.local.0);
        let peer = PeerId([0xab; 16]);
        let source = hex(&peer.0);
        runtime
            .on_lease_claim(peer, local, source.clone(), 10, None, 0, 0, 0, 0, false)
            .await;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        // Complete Super+L tap delivered as one inbound batch.
        runtime
            .on_input_message(
                peer,
                source.clone(),
                10,
                1,
                vec![key(125, 1), key(38, 1), key(38, 0), key(125, 0)],
            )
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("tap batch must still be applied to the helper");
        };
        assert_eq!(
            batch.events,
            vec![key(125, 1), key(38, 1), key(38, 0), key(125, 0)]
        );
        assert!(
            matches!(apply.try_recv(), Ok(HelperCommand::LockWorkstation)),
            "a complete Win+L tap batch must trigger LockWorkstation"
        );

        // A second tap requires a new trigger; the trigger precedence must
        // not leave the source stuck armed after the complete batch.
        runtime
            .on_input_message(peer, source, 10, 2, vec![key(125, 1)])
            .await;
        assert!(matches!(apply.try_recv(), Ok(HelperCommand::Apply(_))));
        assert!(
            apply.try_recv().is_err(),
            "a released chord alone must not re-arm the lock"
        );
    }

    #[tokio::test]
    async fn blend_departing_source_does_not_leak_shortcut_filter_state() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        runtime
            .shortcut_filter
            .set_rules(vec![parse_shortcut("Super+L").expect("rule")]);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0xab; 16]);
        let peer_b = PeerId([0xbc; 16]);
        let source_a = hex(&peer_a.0);
        let source_b = hex(&peer_b.0);
        runtime
            .on_lease_claim(
                peer_a,
                local.clone(),
                source_a.clone(),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(
                peer_b,
                local.clone(),
                source_b.clone(),
                20,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime
            .on_input_message(peer_a, source_a, 10, 1, vec![key(125, 1)])
            .await;
        assert!(apply.try_recv().is_ok());
        runtime
            .on_lease_release(peer_a, local, hex(&peer_a.0), 10, None)
            .await;
        while apply.try_recv().is_ok() {}
        runtime
            .on_input_message(peer_b, source_b, 20, 1, vec![key(38, 1)])
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("departed source's Super must not filter the remaining source's L");
        };
        assert_eq!(batch.events, vec![key(38, 1)]);
    }

    #[tokio::test]
    async fn blend_to_exclusive_settings_transition_keeps_one_inbound_source() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0xab; 16]);
        let peer_b = PeerId([0xbc; 16]);
        runtime
            .on_lease_claim(
                peer_a,
                local.clone(),
                hex(&peer_a.0),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(peer_b, local, hex(&peer_b.0), 20, None, 0, 0, 0, 0, false)
            .await;
        assert_eq!(runtime.leases.inbounds().len(), 2);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    conflict_mode: Some("exclusive".to_owned()),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        let reply = reply_rx.await.expect("settings reply");
        assert!(reply.ok);
        assert_eq!(
            runtime.settings.conflict_mode,
            limina_config::ConflictMode::LocalExclusive
        );
        assert_eq!(
            runtime.leases.conflict_mode(),
            limina_config::ConflictMode::LocalExclusive
        );
        assert_eq!(runtime.leases.inbounds().len(), 1);
        assert!(runtime.leases.inbound_for(peer_a).is_some());
        assert!(runtime.leases.inbound_for(peer_b).is_none());
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(peer, epoch, reason)| { (*peer, *epoch, reason.as_str()) }),
            Some((peer_b, 20, "LeaseBusy"))
        );
    }

    #[tokio::test]
    async fn blend_early_pointer_for_new_source_is_buffered_and_flushed() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let network = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active network");
        runtime.network.sync_active_network();
        let local = runtime.local;
        let peer_a = PeerId([0xab; 16]);
        let peer_c = PeerId([0xcd; 16]);
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer_a,
                10,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("A claim");
        runtime.network.connected.insert(peer_c);
        runtime
            .on_pointer(peer_c, &network, 7, 1, vec![rel_event(0, 3)])
            .await;
        assert!(runtime.last_input_reject.is_none());
        assert_eq!(runtime.edge_state.early_pointer.len(), 1);
        runtime
            .on_lease_claim(
                peer_c,
                hex(&local.0),
                hex(&peer_c.0),
                7,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        let Some(HelperCommand::ApplyNow(batch)) = critical.try_recv().ok() else {
            panic!("early pointer must flush when the new source lease is accepted");
        };
        assert_eq!(batch.events, vec![rel_event(0, 3)]);
    }

    #[tokio::test]
    async fn last_source_expiry_resets_shortcut_filter_state() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        runtime
            .shortcut_filter
            .set_rules(vec![parse_shortcut("Super+L").expect("rule")]);
        let local = runtime.local;
        let peer = PeerId([0xab; 16]);
        let source = hex(&peer.0);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer,
                10,
                now,
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("initial claim");
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime
            .on_input_message(peer, source.clone(), 10, 1, vec![key(125, 1)])
            .await;
        assert!(apply.try_recv().is_ok());
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer,
                11,
                Runtime::now_ms(),
                5,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("short lease");
        tokio::time::sleep(Duration::from_millis(10)).await;
        runtime.on_focus_tick().await;
        assert!(runtime.leases.inbound_for(peer).is_none());
        runtime
            .leases
            .accept_claim_with_mode(
                local,
                peer,
                12,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("reclaim");
        runtime
            .on_input_message(peer, source, 12, 1, vec![key(38, 1)])
            .await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("stale Super state must not block L after last-source expiry");
        };
        assert_eq!(batch.events, vec![key(38, 1)]);
    }

    #[tokio::test]
    async fn exclusive_conflict_mode_rejects_second_inbound_source() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::LocalExclusive;
        let local = hex(&runtime.local.0);
        let first = PeerId([0xa7; 16]);
        let second = PeerId([0xb8; 16]);
        runtime
            .on_lease_claim(
                first,
                local.clone(),
                hex(&first.0),
                10,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        runtime
            .on_lease_claim(second, local, hex(&second.0), 20, None, 0, 0, 0, 0, false)
            .await;
        assert_eq!(runtime.leases.inbounds().len(), 1);
        assert!(runtime.leases.inbound_for(first).is_some());
        assert!(runtime.leases.inbound_for(second).is_none());
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(peer, epoch, reason)| { (*peer, *epoch, reason.as_str()) }),
            Some((second, 20, "LeaseBusy"))
        );
    }

    #[tokio::test]
    async fn exclusive_conflict_mode_preserves_local_preemption_and_cooldown() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::LocalExclusive;
        runtime.conflict_cooldown_ms = 50;
        runtime.conflict_pointer_preempts = false;
        let local = runtime.local;
        let source = PeerId([0xcf; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(local, source, 6, now, LEASE_TTL_MS)
            .expect("inbound lease");
        input::start_input_reorder(runtime, source, 6);

        runtime.on_local_activity(false).await;
        assert_eq!(
            runtime
                .leases
                .inbounds()
                .first()
                .copied()
                .map(|lease| lease.source),
            Some(source),
            "pointer activity does not preempt unless configured"
        );

        runtime.on_local_activity(true).await;
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert!(runtime.leases.cooldown_until_ms().is_some());
        assert!(
            runtime
                .last_input
                .get(&source)
                .and_then(|state| state.reorder.active_epoch())
                .is_none(),
            "local preemption must invalidate the source's input reorder epoch"
        );
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(peer, epoch, reason)| { (*peer, *epoch, reason.as_str()) }),
            Some((source, 6, "LocalInput"))
        );

        runtime.leases.reset();
        runtime.conflict_pointer_preempts = true;
        let pointer_source = PeerId([0xd0; 16]);
        runtime
            .leases
            .accept_claim(
                runtime.local,
                pointer_source,
                7,
                Runtime::now_ms(),
                LEASE_TTL_MS,
            )
            .expect("inbound lease");
        input::start_input_reorder(runtime, pointer_source, 7);
        runtime.on_local_activity(false).await;
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert!(runtime.leases.cooldown_until_ms().is_some());
        assert!(
            runtime
                .last_input
                .get(&pointer_source)
                .and_then(|state| state.reorder.active_epoch())
                .is_none(),
            "pointer preemption must invalidate the source's input reorder epoch"
        );
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(peer, epoch, reason)| { (*peer, *epoch, reason.as_str()) }),
            Some((pointer_source, 7, "LocalInput"))
        );
    }

    #[tokio::test]
    async fn capture_off_discards_handoff_buffer_instead_of_flushing_it_to_the_old_target() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let from = PeerId([0xca; 16]);
        let next = PeerId([0xcb; 16]);
        runtime
            .leases
            .begin_outbound(from, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound");
        runtime
            .leases
            .activate_outbound(from, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound");
        runtime.network.connected.insert(from);
        runtime.edge_state.handoff.pending = Some(PendingHandoff {
            from,
            from_epoch: 7,
            next,
            next_epoch: 8,
            handoff_id: 9,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        runtime.edge_state.handoff.buffer.push(InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        });

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::Capture {
                enabled: false,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("capture off reply");
        assert!(reply.ok);
        assert!(runtime.edge_state.handoff.pending.is_none());
        assert!(
            runtime.edge_state.handoff.buffer.is_empty(),
            "the buffered frame must be discarded"
        );
        assert!(
            !runtime.last_input.contains_key(&from),
            "no buffered input may be sent to the old target"
        );
        assert_eq!(
            runtime.seq, 0,
            "the unfixed flush would advance the outbound input sequence"
        );
        assert_eq!(runtime.released_outbounds, vec![(from, 7)]);
    }

    #[tokio::test]
    async fn capture_off_releases_keys_before_the_grab_and_replies_once() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let responder = tokio::spawn(async move {
            let mut critical = critical;
            let first = critical.recv().await.expect("release-all command");
            let second = critical.recv().await.expect("release-local ack command");
            let acked = match second {
                HelperCommand::ReleaseLocalAck(ack) => ack.send(true).is_ok(),
                _ => false,
            };
            (first, acked, critical)
        });
        let mut node = test_node(Some(handle)).await;
        node.runtime.session_state.session.capture_intent = CaptureIntent::On;
        node.runtime.session_state.local_capture = true;

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: false,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("capture off reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "capture suspended");
        assert_eq!(reply.code, None);

        let (first, acked, mut critical) = tokio::time::timeout(Duration::from_secs(2), responder)
            .await
            .expect("capture release commands timed out")
            .expect("capture release responder");
        assert!(matches!(first, HelperCommand::ReleaseAll));
        assert!(acked, "the release-local acknowledgement must be answered");
        assert!(
            !node
                .runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .enabled
        );

        // Repeating the command is a reply-only no-op.
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: false,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("repeated capture off reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "capture already suspended");
        assert!(
            critical.try_recv().is_err(),
            "no duplicate release commands"
        );
    }

    #[tokio::test]
    async fn capture_on_refuses_until_session_and_network_allow_then_grabs_once() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;

        // Capture-on checks the active network before the session gate.
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: true,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("networkless capture reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::NoActiveNetwork));
        assert_eq!(reply.message, "no active network");

        node.runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("test-network")
            .expect("active test network");
        node.runtime.network.sync_active_network();
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: true,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("locked capture reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(
            reply.message,
            "capture blocked: the session is locked or another user is active"
        );
        assert!(
            !node
                .runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .enabled
        );

        node.runtime.session_state.session.platform_session = PlatformSession::Allowed;
        node.runtime.session_state.session.logind_lockdown = false;
        node.runtime.network.network_presence = NetworkPresence::Active;
        node.runtime.focus_state.focus = PeerId([0x22; 16]);

        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: true,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("accepted capture reply");
        assert!(reply.ok);
        assert_eq!(reply.message, "capture resumed");
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::GrabLocal)));
        assert!(
            node.runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .enabled
        );

        // A repeated capture-on does not issue a second grab.
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Capture {
                enabled: true,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("repeated capture reply");
        assert!(reply.ok);
        assert!(
            node.runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .enabled
        );
        assert!(
            critical.try_recv().is_err(),
            "capture grab is not duplicated"
        );
    }

    #[tokio::test]
    async fn display_change_idle_updates_layout_and_releases_helper() {
        let FakeHelper {
            handle,
            apply: _,
            mut critical,
            warp: _,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 1,
                outputs: vec![OutputAnnounce {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
            },
        )
        .await;
        assert_eq!(
            runtime.network.layout.lock().expect("layout").outputs()[0].width,
            3440
        );
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .layout_warning
                .is_none()
        );
    }

    #[tokio::test]
    async fn display_change_clears_active_lease_and_releases_helper() {
        let source = PeerId([0xd2; 16]);
        let FakeHelper {
            handle,
            apply: _,
            mut critical,
            warp: _,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.network.connected.insert(source);
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: source,
                    to_output: 0,
                }],
            )
            .expect("layout");
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 2,
                outputs: vec![OutputAnnounce {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
            },
        )
        .await;
        assert!(runtime.leases.inbound_for(source).is_none());
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        let status = runtime.shared_status.lock().expect("status");
        assert!(
            status.layout_warning.is_some(),
            "dropped layout edges need a visible warning"
        );
    }

    #[tokio::test]
    async fn display_change_clears_held_keys_releases_helper_and_clears_pending_edge() {
        let source = PeerId([0xd3; 16]);
        let FakeHelper {
            handle,
            apply: _,
            mut critical,
            warp: _,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.network.connected.insert(source);
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime
            .leases
            .accept_claim(runtime.local, source, 8, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.observe_inbound_held(source, &[key(30, 1)]);
        let (reply_tx, _reply_rx) = oneshot::channel();
        runtime.edge_state.pending_edge = Some(PendingEdge {
            token: 1,
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply: reply_tx,
            helper_edge: false,
        });
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 3,
                outputs: vec![OutputAnnounce {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
            },
        )
        .await;
        assert!(runtime.inbound_held.is_empty());
        assert!(runtime.edge_state.pending_edge.is_none());
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        assert!(runtime.leases.inbound_for(source).is_none());
    }

    #[tokio::test]
    async fn outputs_hint_updates_status_and_unmapped_edges_are_refused() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical: _critical,
            warp: _warp,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;

        // Without an active network the edge command is suspended before any
        // layout resolution happens.
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("suspended edge reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is suspended");

        allow_session(&mut node.runtime);
        node.runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("test-network")
            .expect("active test network");
        node.runtime.network.sync_active_network();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::OutputsReported {
                revision: 5,
                outputs: vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
            },
        )
        .await;
        {
            let status = node.runtime.shared_status.lock().expect("status mutex");
            let local = hex(&node.runtime.local.0);
            let peer = status
                .peer_outputs
                .iter()
                .find(|peer| peer.peer_id == local)
                .expect("local output hint projected");
            assert!(peer.revision > 0, "node assigns a monotonic revision");
            assert_eq!(peer.outputs.len(), 1);
            assert_eq!(peer.outputs[0].width, 1280);
            assert_eq!(
                status
                    .layout
                    .as_ref()
                    .expect("layout projected from topology")
                    .outputs[0]
                    .width,
                1280,
                "helper OutputsReported must update the local layout graph"
            );
        }

        // The output exists but no topology edge maps it, so the hint resolves
        // to the explicit "no peer on that edge" reply.
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            &mut node.runtime,
            Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                position: None,
                reply: reply_tx,
            },
        )
        .await;
        let reply = reply_rx.await.expect("unmapped edge reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::NoPeerOnEdge));
        assert_eq!(reply.params.get("output").map(String::as_str), Some("0"));
        assert_eq!(reply.params.get("side").map(String::as_str), Some("right"));
    }

    #[tokio::test]
    async fn lease_claim_and_release_project_status_and_release_the_helper_once() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            mut warp,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        allow_session(&mut node.runtime);
        let peer = PeerId([0xaa; 16]);
        let local = node.runtime.local;
        let target = hex(&local.0);
        let source = hex(&peer.0);

        node.runtime
            .on_lease_claim(
                peer,
                target.clone(),
                source.clone(),
                7,
                None,
                500,
                0,
                0,
                0,
                false,
            )
            .await;
        node.runtime.refresh_runtime_status();
        {
            let status = node.runtime.shared_status.lock().expect("status mutex");
            let inbound = status.inbounds.first().expect("inbound lease projected");
            assert_eq!(inbound.target, target);
            assert_eq!(inbound.source, source);
            assert_eq!(inbound.epoch, 7);
            assert_eq!(inbound.state, "active");
        }
        assert!(
            critical.try_recv().is_err(),
            "a claim without a side does not warp"
        );

        node.runtime
            .on_lease_release(peer, target.clone(), source.clone(), 7, None)
            .await;
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        assert!(critical.try_recv().is_err());
        assert!(
            warp.try_recv().is_err(),
            "an inbound release must never warp the target"
        );
        node.runtime.refresh_runtime_status();
        {
            let status = node.runtime.shared_status.lock().expect("status mutex");
            assert!(status.inbounds.is_empty());
        }

        // A stale/duplicate release cannot release the helper again.
        node.runtime
            .on_lease_release(peer, target, source, 7, None)
            .await;
        assert!(critical.try_recv().is_err());
    }

    #[tokio::test]
    async fn matching_return_release_warps_source_to_opposite_edge() {
        let target = PeerId([0xaa; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        let local = hex(&runtime.local.0);
        let target_id = hex(&target.0);
        let generation = runtime.focus_state.generation as u32;
        runtime
            .on_lease_release(
                target,
                target_id,
                local,
                epoch,
                Some(LeaseExit {
                    side: "left".to_owned(),
                    along: 750,
                    global_x: 0,
                    global_y: 750,
                }),
            )
            .await;
        let Some(HelperCommand::Warp {
            side,
            along,
            generation: warp_generation,
            output,
            workspace,
            entry,
            absolute: _,
        }) = warp.try_recv().ok()
        else {
            panic!("matching return release did not queue a warp");
        };
        assert_eq!(side, "left");
        assert_eq!(along, 750);
        assert_eq!(warp_generation, generation);
        assert_eq!(output, workspace);
        assert_eq!(entry, None);
        assert!(runtime.edge_state.warp_pending);
        assert!(runtime.edge_state.last_warp.is_some());
        assert!(runtime.edge_state.edge_suppressed_until.is_some());
        runtime.edge_state.edge_suppressed_until = None;
        runtime.on_warp_started(generation);
        assert!(
            runtime.edge_state.edge_suppressed_until.is_some(),
            "delayed helper warp start must re-arm synthetic edge suppression"
        );
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[tokio::test]
    async fn calibrated_edge_maps_coordinates_and_protects_the_outer_range() {
        use limina_layout::{GeometryFingerprint, SeamCalibration, SeamEnd, SeamKey};
        let target = PeerId([0xc1; 16]);
        let fake = fake_helper();
        let FakeHelper { handle, .. } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let local_output = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        let target_output = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![local_output.clone()],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        runtime
            .network
            .peer_outputs
            .insert(target, (1, vec![target_output.clone()]));
        let local_end = SeamEnd {
            peer: runtime.local,
            output: 0,
            side: Side::Right,
        };
        let target_end = SeamEnd {
            peer: target,
            output: 0,
            side: Side::Left,
        };
        let key = SeamKey::new(local_end, target_end);
        let (first, second) = if key.first.peer == runtime.local {
            (local_output.clone(), target_output.clone())
        } else {
            (target_output.clone(), local_output.clone())
        };
        let geometry = GeometryFingerprint::new("", &first, &second);
        let (u0, u1, v0, v1) = if key.first.peer == runtime.local {
            (100.0, 900.0, 200.0, 1200.0)
        } else {
            (200.0, 1200.0, 100.0, 900.0)
        };
        let calibration = SeamCalibration::new(key, geometry, u0, u1, v0, v1).expect("calibration");
        let mut topology = limina_layout::Topology::empty(runtime.local, "local");
        topology.upsert_node(target, "remote").expect("target node");
        topology
            .set_edge_outputs(runtime.local, runtime.local, 0, Side::Right, target, 0)
            .expect("seam");
        let announce = topology
            .set_calibration(runtime.local, calibration)
            .expect("calibration set");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(announce)
            .expect("topology");
        let resolved = runtime
            .resolve_seam(0, Side::Right, Some(500), 260)
            .expect("calibrated target");
        assert_eq!(resolved.target, target);
        assert!((resolved.mapped_coordinate.expect("mapped") - 700.0).abs() <= 1.0);
        assert!(
            runtime.resolve_seam(0, Side::Right, Some(50), 0).is_none(),
            "protected range must reject the crossing"
        );
        let mut stale = local_output.clone();
        stale.scale_milli = 1500;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![stale],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("stale layout");
        let fallback = runtime
            .resolve_seam(0, Side::Right, Some(500), 260)
            .expect("stale geometry falls back");
        assert_eq!(fallback.target, target);
        assert!(fallback.mapped_coordinate.is_none());
    }

    fn configure_return_geometry(
        runtime: &mut Runtime,
        target: PeerId,
        source_output: OutputAnnounce,
        target_output: OutputAnnounce,
        target_x: i32,
        target_y: i32,
    ) {
        let local = runtime.local;
        let source_id = source_output.id;
        let target_output_id = target_output.id;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![source_output.clone()],
                vec![limina_proto::LayoutEdge {
                    from_output: source_id,
                    side: Side::Right,
                    to_peer: target,
                    to_output: target_output_id,
                }],
            )
            .expect("layout");
        runtime
            .network
            .peer_outputs
            .insert(target, (1, vec![target_output]));
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(target, "remote").expect("target node");
        topology
            .set_position(local, target, target_x, target_y)
            .expect("target position");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(topology.announcement())
            .expect("topology");
    }

    #[tokio::test]
    async fn inbound_warp_uses_proportional_mapping_when_topology_is_not_aligned() {
        let source = PeerId([0xd1; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle, mut warp, ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![],
            )
            .expect("layout");
        let mut topology = limina_layout::Topology::empty(runtime.local, "local");
        topology.upsert_node(source, "source").expect("source node");
        assert!(!topology.aligned(), "default topology is not aligned");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(topology.announcement())
            .expect("topology");
        for along in [0u16, 100, 250, 500, 750, 1000] {
            runtime.edge_state.last_warp = None;
            // Deliberately misleading global coordinates: unaligned topology
            // must use the normalized along-edge proportional mapping.
            runtime
                .begin_inbound_warp(source, Some("right"), along, 0, 9999, 9999, false, 1)
                .await;
            let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                panic!("inbound warp was not queued");
            };
            let (x, entry_y) = entry.expect("proportional entry when aligned is false");
            assert_eq!(x, 8);
            let expected = (i64::from(along) * 1440 / 1000) as i32;
            assert!(
                (entry_y - expected.clamp(8, 1440 - 9)).abs() <= 1,
                "along {along} landed at {entry_y}, expected {expected}"
            );
        }
        for along in [0u16, 250, 500, 750, 1000] {
            runtime.edge_state.last_warp = None;
            runtime
                .begin_inbound_warp(source, Some("bottom"), along, 0, 9999, 9999, false, 2)
                .await;
            let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                panic!("inbound horizontal warp was not queued");
            };
            let (entry_x, y) = entry.expect("proportional horizontal entry");
            let expected = (i64::from(along) * 3440 / 1000) as i32;
            assert!(
                (entry_x - expected.clamp(8, 3440 - 9)).abs() <= 1,
                "along {along} landed at {entry_x}, expected {expected}"
            );
            assert_eq!(y, 8);
        }
    }

    #[tokio::test]
    async fn aligned_inbound_warp_uses_exact_logical_coordinates() {
        let source = PeerId([0xd2; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle, mut warp, ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 40,
                    y: 30,
                    width: 1920,
                    height: 1080,
                    scale_milli: 2000,
                    seat: "seat-test".to_owned(),
                }],
                vec![],
            )
            .expect("layout");
        let mut topology = limina_layout::Topology::empty(runtime.local, "local");
        topology.upsert_node(source, "source").expect("source node");
        let aligned = topology
            .set_aligned(runtime.local, true)
            .expect("set aligned")
            .expect("alignment change");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(aligned)
            .expect("topology");
        for y in [0i32, 1, 200, 540, 1079] {
            runtime.edge_state.last_warp = None;
            runtime
                .begin_inbound_warp(source, Some("right"), 0, 0, 40 + 1920, 30 + y, true, 1)
                .await;
            let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                panic!("inbound warp was not queued");
            };
            let (x, entry_y) = entry.expect("exact aligned entry");
            assert_eq!(x, 8);
            assert_eq!(entry_y, y.clamp(8, 1080 - 9));
        }
    }

    #[tokio::test]
    async fn aligned_windows_4k_200_to_wayland_4k_200_round_trip_within_two_logical_pixels() {
        use limina_proto::physical_to_logical;

        for (scale_milli, physical_width, physical_height) in [
            (2000u16, 3840i32, 2160i32),
            (1500, 3840, 2160),
            (1250, 2560, 1440),
        ] {
            let width = u16::try_from(physical_to_logical(physical_width, scale_milli))
                .expect("logical width");
            let height = u16::try_from(physical_to_logical(physical_height, scale_milli))
                .expect("logical height");
            let target = PeerId([0xe3; 16]);
            let fake = fake_helper();
            let FakeHelper {
                handle, mut warp, ..
            } = fake;
            let mut node = test_node(Some(handle)).await;
            let runtime = &mut node.runtime;
            configure_return_geometry(
                runtime,
                target,
                OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    scale_milli,
                    seat: "seat-test".to_owned(),
                },
                OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    scale_milli,
                    seat: "seat-test".to_owned(),
                },
                i32::from(width),
                0,
            );
            let mut aligned = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .expect("topology")
                .announcement();
            aligned.aligned = true;
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .replace_topology(aligned)
                .expect("aligned topology");
            let logical_height = i32::from(height);
            for step in 0..=20 {
                let y = step * (logical_height - 1) / 20;
                let along = (i64::from(y) * 1000 / i64::from(logical_height)) as u16;
                let (Some(global_x), Some(global_y)) =
                    super::input::edge_global_exit(runtime, 0, Side::Right, along, Some(y))
                else {
                    panic!("logical exit coordinates");
                };
                assert_eq!(global_x, i32::from(width));
                assert_eq!(global_y, y);
                runtime
                    .warp_local_return(target, Side::Left, along, global_x, global_y)
                    .await;
                let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                    panic!("return warp was not queued");
                };
                let (entry_x, entry_y) = entry.expect("logical return entry");
                assert_eq!(entry_x, i32::from(width) - 9);
                assert!(
                    (entry_y - y).abs() <= 2,
                    "scale {scale_milli}: y {y} mapped to {entry_y}"
                );
            }
        }
    }

    #[tokio::test]
    async fn return_warp_uses_portrait_ultrawide_overlap() {
        let target = PeerId([0xe1; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle, mut warp, ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        configure_return_geometry(
            runtime,
            target,
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1080,
                height: 1920,
                scale_milli: 1000,
                seat: "seat-test".to_owned(),
            },
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 3440,
                height: 1440,
                scale_milli: 1000,
                seat: "seat-test".to_owned(),
            },
            1080,
            0,
        );
        for step in 0..=20 {
            let target_y = i32::from(step as u16) * 1440 / 20;
            let along = (target_y * 1000 / 1440) as u16;
            runtime
                .warp_local_return(target, Side::Left, along, 1080, target_y)
                .await;
            let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                panic!("new return release did not queue a warp");
            };
            let (_, y) = entry.expect("exact entry");
            let expected = target_y * 1920 / 1440;
            assert!(
                (y - expected).abs() <= 2,
                "step {step}: target y {target_y} should land near {expected}, got {y}"
            );
        }
    }

    #[tokio::test]
    async fn raw_exit_coordinates_sweep_wide_edges_without_quantization() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 3440,
                    height: 1440,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![],
            )
            .expect("layout");
        let topology = limina_layout::Topology::empty(runtime.local, "local");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(topology.announcement())
            .expect("topology");
        for position in [0, 1, 511, 521, 1023, 2439, 3439] {
            let (Some(global_x), Some(global_y)) =
                super::input::edge_global_exit(runtime, 0, Side::Bottom, 500, Some(position))
            else {
                panic!("raw wide exit coordinates");
            };
            assert_eq!((global_x, global_y), (position, 1440));
        }
        for position in [0, 1, 511, 521, 1023, 1439] {
            let (Some(global_x), Some(global_y)) =
                super::input::edge_global_exit(runtime, 0, Side::Right, 500, Some(position))
            else {
                panic!("raw tall exit coordinates");
            };
            assert_eq!((global_x, global_y), (3440, position));
        }
    }

    #[tokio::test]
    async fn return_warp_uses_offset_overlap_and_reports_exit_coordinates() {
        let target = PeerId([0xe2; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle, mut warp, ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        configure_return_geometry(
            runtime,
            target,
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat-test".to_owned(),
            },
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat-test".to_owned(),
            },
            1920,
            200,
        );
        for step in 0..=20 {
            let target_y = 200 + i32::from(step as u16) * 880 / 20;
            let along = (target_y * 1000 / 1080) as u16;
            runtime
                .warp_local_return(target, Side::Left, along, 1920, target_y)
                .await;
            let Some(HelperCommand::Warp { entry, .. }) = warp.try_recv().ok() else {
                panic!("offset return release did not queue a warp");
            };
            let (_, y) = entry.expect("exact entry");
            let expected = target_y - 200;
            assert!(
                (y - expected).abs() <= 2,
                "step {step}: target y {target_y} should land near {expected}, got {y}"
            );
        }
        let (Some(global_x), Some(global_y)) =
            super::input::edge_global_exit(runtime, 0, Side::Right, 500, None)
        else {
            panic!("global exit coordinates");
        };
        assert_eq!((global_x, global_y), (1920, 540));
        for position in [0, 511, 521, 1023, 1079] {
            let (Some(global_x), Some(global_y)) =
                super::input::edge_global_exit(runtime, 0, Side::Right, 500, Some(position))
            else {
                panic!("raw global exit coordinates");
            };
            assert_eq!((global_x, global_y), (1920, position));
        }
    }

    #[tokio::test]
    async fn return_warp_targets_source_output_facing_target() {
        let target = PeerId([0xdf; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![
                    OutputAnnounce {
                        id: 0,
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        scale_milli: 1000,
                        seat: "seat-test".to_owned(),
                    },
                    OutputAnnounce {
                        id: 1,
                        x: 0,
                        y: 1080,
                        width: 1920,
                        height: 1080,
                        scale_milli: 1000,
                        seat: "seat-test".to_owned(),
                    },
                ],
                vec![limina_proto::LayoutEdge {
                    from_output: 1,
                    side: Side::Right,
                    to_peer: target,
                    to_output: 0,
                }],
            )
            .expect("layout");
        runtime
            .on_lease_release(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                Some(LeaseExit {
                    side: "left".to_owned(),
                    along: 250,
                    global_x: 0,
                    global_y: 250,
                }),
            )
            .await;
        let Some(HelperCommand::Warp {
            side,
            along,
            output,
            workspace,
            entry,
            ..
        }) = warp.try_recv().ok()
        else {
            panic!("return release did not queue a warp");
        };
        assert_eq!(side, "left");
        assert_eq!(along, 250);
        assert_eq!(output, (0, 1080, 1920, 1080));
        assert_eq!(workspace, (0, 0, 1920, 2160));
        assert_eq!(entry, None);
    }

    #[tokio::test]
    async fn return_warp_records_locate_cursor_on_local_source_output_id() {
        let target = PeerId([0xe4; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle, mut warp, ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let local = runtime.local;
        let source_output = OutputAnnounce {
            id: 5,
            x: 0,
            y: 1080,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        let target_output = OutputAnnounce {
            id: 9,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![
                    OutputAnnounce {
                        id: 2,
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        scale_milli: 1000,
                        seat: "seat-test".to_owned(),
                    },
                    source_output.clone(),
                ],
                vec![limina_proto::LayoutEdge {
                    from_output: source_output.id,
                    side: Side::Right,
                    to_peer: target,
                    to_output: target_output.id,
                }],
            )
            .expect("layout");
        runtime
            .network
            .peer_outputs
            .insert(target, (1, vec![target_output.clone()]));
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(target, "remote").expect("target node");
        topology
            .set_position(local, target, 1920, 1080)
            .expect("target position");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(topology.announcement())
            .expect("topology");
        runtime
            .warp_local_return(target, Side::Left, 500, 1920, 1580)
            .await;
        let Some(HelperCommand::Warp {
            output: warp_rect,
            entry,
            ..
        }) = warp.try_recv().ok()
        else {
            panic!("return warp did not queue");
        };
        assert_eq!(warp_rect, (0, 1080, 1920, 1080));
        let Some((entry_x, entry_y)) = entry else {
            panic!("return warp entry expected");
        };
        let cursor = runtime
            .input_telemetry
            .last_local_cursor
            .expect("local cursor recorded");
        assert_eq!(
            cursor.output, source_output.id,
            "locate ring must use the local source output id, not remote output {}",
            target_output.id
        );
        assert_eq!((cursor.x, cursor.y), (entry_x, entry_y));
        assert_eq!(
            runtime.input_telemetry.last_local_cursor_bounds,
            Some((source_output.width, source_output.height))
        );
    }

    #[tokio::test]
    async fn return_release_racing_handoff_does_not_warp() {
        let target = PeerId([0xd1; 16]);
        let next = PeerId([0xd2; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        runtime.edge_state.handoff.pending = Some(PendingHandoff {
            from: target,
            from_epoch: epoch,
            next,
            next_epoch: epoch.saturating_add(1),
            handoff_id: 1,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        runtime.last_remote_pointer_at = Some(Instant::now());
        runtime
            .on_lease_release(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                Some(LeaseExit {
                    side: "left".to_owned(),
                    along: 500,
                    global_x: 0,
                    global_y: 500,
                }),
            )
            .await;
        assert!(runtime.edge_state.handoff.pending.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert!(warp.try_recv().is_err());
    }

    #[tokio::test]
    async fn manual_release_does_not_warp() {
        let target = PeerId([0xd3; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert!(runtime.leases.outbound().is_none());
        assert!(warp.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalid_or_stale_return_coordinates_do_not_warp() {
        for (exit, matching_epoch) in [
            (None, true),
            (
                Some(LeaseExit {
                    side: "sideways".to_owned(),
                    along: 500,
                    global_x: 0,
                    global_y: 500,
                }),
                true,
            ),
            (
                Some(LeaseExit {
                    side: "right".to_owned(),
                    along: 1001,
                    global_x: 0,
                    global_y: 500,
                }),
                true,
            ),
            (
                Some(LeaseExit {
                    side: "right".to_owned(),
                    along: 500,
                    global_x: 0,
                    global_y: 500,
                }),
                false,
            ),
        ] {
            let target = PeerId([0xbb; 16]);
            let fake = fake_helper();
            let FakeHelper {
                handle,
                critical: _critical,
                mut warp,
                ..
            } = fake;
            let mut node = test_node(Some(handle)).await;
            let runtime = &mut node.runtime;
            manual_ready(runtime, target);
            let _reply = operate(runtime, target).await;
            let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
            runtime
                .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
                .await;
            let mut release_epoch = epoch;
            if !matching_epoch {
                release_epoch = epoch.saturating_sub(1);
            }
            runtime
                .on_lease_release(
                    target,
                    hex(&target.0),
                    hex(&runtime.local.0),
                    release_epoch,
                    exit,
                )
                .await;
            assert!(
                warp.try_recv().is_err(),
                "invalid or stale return must not warp"
            );
            if matching_epoch {
                assert!(runtime.leases.outbound().is_none());
            } else {
                assert!(runtime.leases.outbound().is_some());
            }
        }
    }

    #[tokio::test]
    async fn non_matching_return_release_does_not_warp_or_clear_lease() {
        let target = PeerId([0xdd; 16]);
        let other = PeerId([0xee; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        runtime
            .on_lease_release(
                target,
                hex(&other.0),
                hex(&runtime.local.0),
                epoch,
                Some(LeaseExit {
                    side: "left".to_owned(),
                    along: 500,
                    global_x: 0,
                    global_y: 500,
                }),
            )
            .await;
        assert!(warp.try_recv().is_err());
        assert!(runtime.leases.outbound().is_some());
        assert_eq!(
            runtime.leases.outbound().map(|lease| lease.target),
            Some(target)
        );
    }

    #[tokio::test]
    async fn stale_lease_ack_sends_lease_release_to_peer() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "net", &local_listen).await;
        let runtime = &mut node.runtime;
        let RemoteMesh {
            peer: remote_peer,
            events: mut remote_events_rx,
            handle: remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "net").await;

        let (reply, _reply_rx) = oneshot::channel();
        runtime.pending_lease = Some(PendingLease {
            target: remote_peer,
            epoch: 99,
            side: None,
            cancel_on_edge_cancel: false,
            deadline: Instant::now() + Duration::from_secs(5),
            reply,
        });
        runtime
            .on_lease_ack(remote_peer, hex(&remote_peer.0), hex(&runtime.local.0), 7)
            .await;
        assert_eq!(
            runtime.pending_lease.as_ref().map(|pending| pending.epoch),
            Some(99),
            "a stale ack must not replace the current pending claim"
        );
        let released = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match remote_events_rx.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeaseRelease {
                                target,
                                source,
                                epoch,
                            },
                        ..
                    }) => {
                        return (target, source, epoch);
                    }
                    Some(_) => {}
                    None => panic!("remote mesh event channel closed"),
                }
            }
        })
        .await
        .expect("stale ack release did not reach the peer");
        assert_eq!(released.0, hex(&remote_peer.0));
        assert_eq!(released.1, hex(&runtime.local.0));
        assert_eq!(released.2, 7);
        drop(remote_mesh);
    }

    #[tokio::test]
    async fn pointer_packets_skip_tcp_ack_and_held_allocations() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "net", &local_listen).await;
        let runtime = &mut node.runtime;
        let network_id = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("net")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer,
            events: mut remote_events,
            handle: _remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "net").await;
        allow_session(runtime);
        runtime.network.connected.insert(peer);
        runtime
            .leases
            .accept_claim(runtime.local, peer, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        for seq in 1..=1000u64 {
            runtime
                .on_pointer(peer, &network_id, 7, seq, vec![rel_event(0, 1)])
                .await;
        }
        assert!(
            runtime.inbound_held.is_empty(),
            "pure pointer packets must not allocate held-input entries"
        );
        let got_input_applied = tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message: MeshMessage::InputApplied { .. },
                        ..
                    }) => break true,
                    Some(_) => {}
                    None => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            !got_input_applied,
            "pure pointer packets must not emit Lane 1 InputApplied"
        );
    }

    #[tokio::test]
    async fn tcp_fallback_pointer_packets_skip_ack_and_held_bookkeeping() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "net", &local_listen).await;
        let runtime = &mut node.runtime;
        let network_id = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("net")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer,
            events: mut remote_events,
            handle: _remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "net").await;
        let _ = network_id;
        allow_session(runtime);
        runtime.network.connected.insert(peer);
        runtime
            .leases
            .accept_claim(runtime.local, peer, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        for seq in 1..=1000u64 {
            runtime
                .on_input_message(peer, hex(&peer.0), 7, seq, vec![rel_event(0, 1)])
                .await;
        }
        assert!(
            runtime.inbound_held.is_empty(),
            "Lane 1 fallback pointer packets must not allocate held entries"
        );
        let got_input_applied = tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message: MeshMessage::InputApplied { .. },
                        ..
                    }) => break true,
                    Some(_) => {}
                    None => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            !got_input_applied,
            "Lane 1 fallback pointer packets must not emit InputApplied"
        );
    }

    #[test]
    fn pointer_input_messages_are_classified_as_hot_status_wakes() {
        assert!(wake_is_hot_status(&Wake::PointerFlush));
        assert!(wake_is_hot_status(&Wake::Control(Some(Event::EdgePrepare))));
        let peer = PeerId([0xd4; 16]);
        let wake = Wake::Mesh(Some(MeshEvent::Message {
            peer,
            network: "net".to_owned(),
            message: MeshMessage::Input {
                source: hex(&peer.0),
                epoch: 7,
                seq: 1,
                events: vec![rel_event(0, 1)],
            },
            generation: 0,
        }));
        assert!(wake_is_hot_status(&wake));
        let key_wake = Wake::Mesh(Some(MeshEvent::Message {
            peer,
            network: "net".to_owned(),
            message: MeshMessage::Input {
                source: hex(&peer.0),
                epoch: 7,
                seq: 2,
                events: vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            },
            generation: 0,
        }));
        assert!(!wake_is_hot_status(&key_wake));
    }

    #[tokio::test]
    async fn hot_input_wakes_do_not_rebuild_status_every_event() {
        let node = test_node(None).await;
        let runtime = &node.runtime;
        let before = super::status::status_refresh_calls();
        let snapshots_before = runtime.shared_status.snapshot_count();
        let mut last = Some(Instant::now());
        for _ in 0..1000 {
            runtime.maybe_refresh_runtime_status(&mut last, true);
        }
        assert_eq!(
            super::status::status_refresh_calls(),
            before,
            "hot pointer wakes inside the throttle window must not rebuild status"
        );
        assert_eq!(
            runtime.shared_status.snapshot_count(),
            snapshots_before,
            "hot pointer wakes must not snapshot or deep-copy status"
        );
        runtime.maybe_refresh_runtime_status(&mut last, false);
        assert_eq!(super::status::status_refresh_calls(), before + 1);
    }

    #[tokio::test]
    async fn active_lease_focus_ticks_do_not_rebuild_or_publish_status() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let peer = PeerId([0xaa; 16]);
        runtime
            .leases
            .accept_claim_with_mode(
                runtime.local,
                peer,
                7,
                Runtime::now_ms(),
                LEASE_TTL_MS,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("active inbound lease");
        let status = runtime.shared_status.clone();
        let mut rx = status.subscribe();
        let publisher = tokio::spawn(status.clone().run());
        let snapshots_before = status.snapshot_count();
        let refreshes_before = super::status::status_refresh_calls();
        for _ in 0..5 {
            assert!(
                !runtime.on_focus_tick().await,
                "an active lease focus tick changes no status"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            super::status::status_refresh_calls(),
            refreshes_before,
            "focus ticks during an active lease must not rebuild status"
        );
        assert_eq!(
            status.snapshot_count(),
            snapshots_before,
            "focus ticks during an active lease must not snapshot status"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.changed())
                .await
                .is_err(),
            "active lease focus ticks must not push snapshots"
        );

        let expired = PeerId([0xbb; 16]);
        runtime
            .leases
            .accept_claim_with_mode(
                runtime.local,
                expired,
                8,
                Runtime::now_ms(),
                5,
                limina_config::ConflictMode::BlendConcurrent,
            )
            .expect("short inbound lease");
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            runtime.on_focus_tick().await,
            "lease expiry must refresh the status projection"
        );
        assert_eq!(super::status::status_refresh_calls(), refreshes_before + 1);
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status lock")
                .inbounds
                .iter()
                .all(|lease| lease.epoch != 8),
            "expired lease must leave the projected inbound list"
        );
        publisher.abort();
    }

    #[tokio::test]
    async fn pointer_input_frames_do_not_snapshot_status() {
        let FakeHelper { handle, .. } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let publisher = tokio::spawn(runtime.shared_status.clone().run());
        let before = runtime.shared_status.snapshot_count();
        let mut last = Some(Instant::now());
        assert!(wake_is_hot_status(&Wake::PointerFlush));
        for _ in 0..1000 {
            runtime
                .on_input_event(InputEvent {
                    kind: 2,
                    code: 0,
                    value: 1,
                })
                .await;
            runtime
                .on_input_event(InputEvent {
                    kind: 2,
                    code: 1,
                    value: 0,
                })
                .await;
            runtime
                .on_input_event(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                })
                .await;
            runtime
                .maybe_refresh_runtime_status(&mut last, wake_is_hot_status(&Wake::PointerFlush));
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            runtime.shared_status.snapshot_count(),
            before,
            "pointer frames and PointerFlush wakes must not snapshot status"
        );
        publisher.abort();
    }

    #[tokio::test]
    async fn runtime_status_refresh_publishes_after_debounce() {
        let node = test_node(None).await;
        let status = node.runtime.shared_status.clone();
        let mut rx = status.subscribe();
        let publisher = tokio::spawn(status.clone().run());
        let snapshots_before = status.snapshot_count();
        let mut last = Some(Instant::now());
        for _ in 0..1000 {
            node.runtime.maybe_refresh_runtime_status(&mut last, true);
        }
        assert_eq!(status.snapshot_count(), snapshots_before);
        node.runtime.maybe_refresh_runtime_status(&mut last, false);
        tokio::time::timeout(Duration::from_millis(500), rx.changed())
            .await
            .expect("refreshed status must publish after debounce")
            .expect("watch channel open");
        let published = rx.borrow_and_update();
        assert_eq!(published.local_name.as_deref(), Some("test-node"));
        assert_eq!(status.snapshot_count(), snapshots_before + 1);
        publisher.abort();
    }

    #[tokio::test]
    async fn pending_lease_release_never_warps() {
        let target = PeerId([0xcc; 16]);
        let fake = fake_helper();
        let FakeHelper {
            handle,
            critical: _critical,
            mut warp,
            ..
        } = fake;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_release(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                Some(LeaseExit {
                    side: "left".to_owned(),
                    along: 500,
                    global_x: 0,
                    global_y: 500,
                }),
            )
            .await;
        let reply = reply.await.expect("pending release reply");
        assert!(!reply.ok);
        assert_eq!(reply.message, "target released the pending input lease");
        assert!(runtime.pending_lease.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert!(warp.try_recv().is_err());
    }

    #[tokio::test]
    async fn focus_watchdog_recovers_once_and_respects_cooldown() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd1; 16]);
        manual_ready(runtime, target);
        runtime.focus_state.focus_watchdog.configure(true, 1_000, 2);
        runtime.settings.watchdog_enabled = true;
        runtime.settings.watchdog_timeout_ms = 1_000;

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        assert_eq!(runtime.focus_state.focus, target);
        assert_eq!(runtime.focus_state.watchdog_last_action, "");

        let reply = release_target(runtime).await;
        assert!(reply.ok);
        focus::flush_focus_recovery(runtime).await;
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .watchdog_last_action,
            "focus ping-pong"
        );

        // Re-entering remote focus during cooldown must not trigger a second
        // recovery or count as another ping-pong.
        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        assert_eq!(runtime.focus_state.focus, target);
        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
        assert!(release_target(runtime).await.ok);
        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
    }

    #[tokio::test]
    async fn focus_watchdog_recovery_releases_a_live_outbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd6; 16]);
        manual_ready(runtime, target);
        runtime.focus_state.focus_watchdog.configure(true, 1_000, 2);
        runtime.settings.watchdog_enabled = true;

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        let _ = reply_rx.await.expect("ack reply");
        assert_eq!(runtime.focus_state.focus, target);
        assert!(runtime.leases.outbound().is_some());
        runtime.focus_state.note_focus_transition();
        assert!(runtime.focus_state.focus_recovery_pending.is_some());
        runtime.edge_state.warp_pending = true;
        runtime.edge_state.deferred_pointer.push(rel_event(0, 1));

        focus::flush_focus_recovery(runtime).await;
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(runtime.leases.outbound().is_none());
        assert!(!runtime.edge_state.warp_pending);
        assert!(runtime.edge_state.deferred_pointer.is_empty());
        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
    }

    #[tokio::test]
    async fn focus_watchdog_recovery_releases_a_live_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.focus_state.focus_watchdog.configure(true, 1_000, 2);
        runtime.settings.watchdog_enabled = true;
        let peer = PeerId([0xd7; 16]);
        let local = hex(&runtime.local.0);
        let source = hex(&peer.0);

        runtime
            .on_lease_claim(peer, local, source, 8, None, 500, 0, 0, 0, false)
            .await;
        assert!(runtime.leases.inbounds().first().copied().is_some());
        runtime.focus_state.note_focus_transition();
        assert!(runtime.focus_state.focus_recovery_pending.is_some());
        focus::flush_focus_recovery(runtime).await;
        assert!(runtime.leases.inbounds().first().copied().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
    }

    #[tokio::test]
    async fn focus_watchdog_below_threshold_does_not_trigger() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd2; 16]);
        manual_ready(runtime, target);
        runtime.focus_state.focus_watchdog.configure(true, 1_000, 3);
        runtime.settings.watchdog_enabled = true;

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        assert!(release_target(runtime).await.ok);

        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert_eq!(runtime.focus_state.watchdog_last_action, "");
        assert!(runtime.leases.outbound().is_none());
    }

    #[tokio::test]
    async fn disabled_focus_watchdog_never_acts() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd3; 16]);
        manual_ready(runtime, target);
        runtime
            .focus_state
            .focus_watchdog
            .configure(false, 1_000, 1);
        runtime.settings.watchdog_enabled = false;

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        assert!(release_target(runtime).await.ok);

        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert_eq!(runtime.focus_state.watchdog_last_action, "");
        assert!(runtime.leases.outbound().is_none());
    }

    #[tokio::test]
    async fn focus_watchdog_counts_inbound_claim_and_release() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.focus_state.focus_watchdog.configure(true, 1_000, 2);
        runtime.settings.watchdog_enabled = true;
        let peer = PeerId([0xd4; 16]);
        let local = hex(&runtime.local.0);
        let source = hex(&peer.0);

        runtime
            .on_lease_claim(
                peer,
                local.clone(),
                source.clone(),
                7,
                None,
                500,
                0,
                0,
                0,
                false,
            )
            .await;
        assert_eq!(runtime.focus_state.watchdog_last_action, "");
        runtime.on_lease_release(peer, local, source, 7, None).await;
        focus::flush_focus_recovery(runtime).await;

        assert_eq!(runtime.focus_state.watchdog_last_action, "focus ping-pong");
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(runtime.leases.inbounds().first().copied().is_none());
    }

    #[tokio::test]
    async fn pointer_only_input_does_not_arm_ack_timeout_but_tcp_input_does() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd5; 16]);
        manual_ready(runtime, target);
        runtime.settings.watchdog_enabled = true;
        runtime.settings.watchdog_timeout_ms = 20;
        runtime
            .focus_state
            .focus_watchdog
            .configure(true, 1_000, 10);

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);

        runtime.on_input_event(rel_event(0, 1)).await;
        runtime.on_input_event(syn_event()).await;
        assert!(
            runtime.pending_input_ack.is_none(),
            "pointer-only Lane 0 batches must not arm the ack watchdog"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.on_focus_tick().await;
        assert!(
            runtime.leases.outbound().is_some(),
            "a dropped pointer-only batch must not expire the outbound lease"
        );

        runtime
            .send_handoff_batch(target, epoch, vec![rel_event(0, 2), syn_event()])
            .await;
        assert!(runtime.pending_input_ack.is_none());

        runtime
            .send_handoff_batch(
                target,
                epoch,
                vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            )
            .await;
        assert!(
            runtime.pending_input_ack.is_some(),
            "keyboard Lane 1 input must arm the ack watchdog"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.on_focus_tick().await;
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(
            runtime.focus_state.watchdog_last_action,
            "input ack timeout"
        );
    }

    #[tokio::test]
    async fn explicit_shutdown_flag_is_released_before_grace_sleep() {
        let mut node = test_node(None).await;
        let flag = Arc::new(AtomicBool::new(false));
        node.runtime.shutdown = Some(flag.clone());
        let (reply_tx, reply_rx) = oneshot::channel();
        let timed = tokio::time::timeout(
            Duration::from_millis(80),
            node.runtime.on_shutdown(reply_tx),
        )
        .await;
        assert!(
            timed.is_err(),
            "shutdown must keep a short helper grace period"
        );
        assert!(
            flag.load(Ordering::Acquire),
            "shutdown flag must be released before the grace sleep so clipboard workers can exit"
        );
        assert!(reply_rx.await.expect("shutdown reply").ok);
    }

    #[tokio::test]
    async fn input_applied_records_end_to_end_latency() {
        let target = PeerId([0xca; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        runtime.note_outbound_input(target, epoch, 1);
        tokio::time::sleep(Duration::from_millis(3)).await;
        runtime
            .on_input_applied(target, hex(&target.0), hex(&runtime.local.0), epoch, 1)
            .await;
        assert_eq!(runtime.input_telemetry.latency.len(), 1);
        assert!(
            runtime
                .input_telemetry
                .latency
                .front()
                .copied()
                .unwrap_or(0)
                >= 1,
            "latency must include the wait before the ack"
        );
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.input_latency_samples, 1);
        assert!(status.input_latency_p50_ms.is_some());
        assert!(status.input_latency_p99_ms.is_some());
        assert!(
            !runtime.input_telemetry.rtt.contains_key(&target),
            "application ack latency must not feed the network RTT estimator"
        );
    }

    #[tokio::test]
    async fn high_epoch_input_applied_clears_the_pending_ack() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd6; 16]);
        manual_ready(runtime, target);
        // Persisted generations can legitimately exceed u32::MAX; the LWP
        // epoch carries the full 64-bit value without truncation.
        runtime.focus_state.generation = u64::from(u32::MAX) + 5;
        runtime.settings.watchdog_enabled = true;
        runtime.settings.watchdog_timeout_ms = 20;
        runtime
            .focus_state
            .focus_watchdog
            .configure(true, 1_000, 10);

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        assert!(epoch > u64::from(u32::MAX));
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);

        runtime
            .send_handoff_batch(
                target,
                epoch,
                vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            )
            .await;
        let pending = runtime
            .pending_input_ack
            .as_ref()
            .expect("keyboard Lane 1 input arms the ack watchdog");
        assert_eq!(pending.epoch, epoch);
        let seq = pending.seq;
        runtime
            .on_input_applied(target, hex(&target.0), hex(&runtime.local.0), epoch, seq)
            .await;
        assert!(
            runtime.pending_input_ack.is_none(),
            "matching InputApplied must clear the watchdog for timestamp-sized epochs"
        );

        tokio::time::sleep(Duration::from_millis(30)).await;
        runtime.on_focus_tick().await;
        assert!(
            runtime.leases.outbound().is_some(),
            "an acknowledged input must not release the outbound lease"
        );
        assert_ne!(
            runtime.focus_state.watchdog_last_action,
            "input ack timeout"
        );
    }

    #[tokio::test]
    async fn mismatched_input_applied_keeps_the_watchdog_pending() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xd7; 16]);
        let other = PeerId([0xd8; 16]);
        manual_ready(runtime, target);
        runtime.settings.watchdog_enabled = true;
        runtime.settings.watchdog_timeout_ms = 20;
        runtime
            .focus_state
            .focus_watchdog
            .configure(true, 1_000, 10);

        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        runtime
            .send_handoff_batch(
                target,
                epoch,
                vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            )
            .await;
        let pending = runtime
            .pending_input_ack
            .as_ref()
            .expect("keyboard Lane 1 input arms the ack watchdog");
        let seq = pending.seq;
        assert!(seq > 0);
        let stale_seq = seq.checked_sub(1).expect("fresh sequence is nonzero");
        let keep_pending = |runtime: &Runtime| {
            runtime.pending_input_ack.as_ref().is_some_and(|pending| {
                pending.peer == target && pending.epoch == epoch && pending.seq == seq
            })
        };

        runtime
            .on_input_applied(other, hex(&other.0), hex(&runtime.local.0), epoch, seq)
            .await;
        assert!(keep_pending(runtime), "mismatched peer must not clear ack");
        runtime
            .on_input_applied(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch + 1,
                seq,
            )
            .await;
        assert!(keep_pending(runtime), "mismatched epoch must not clear ack");
        runtime
            .on_input_applied(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                stale_seq,
            )
            .await;
        assert!(keep_pending(runtime), "stale sequence must not clear ack");

        runtime
            .pending_input_ack
            .as_mut()
            .expect("pending ack")
            .deadline = Instant::now() - Duration::from_millis(1);
        runtime.on_focus_tick().await;
        assert!(runtime.pending_input_ack.is_none());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(
            runtime.focus_state.watchdog_last_action,
            "input ack timeout"
        );
    }

    #[tokio::test]
    async fn runtime_status_projects_handshake_failure_details() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let peer = PeerId([0xa7; 16]);
        let error = LastPeerError {
            code: PeerErrorCode::VersionMismatch,
            peer_id: Some(hex(&peer.0)),
            peer_version: Some("0.5.0".to_owned()),
            local_version: limina_mesh::APP_VERSION.to_owned(),
            timestamp_ms: 1,
        };
        runtime
            .on_mesh_event(MeshEvent::HandshakeFailed {
                peer: Some(peer),
                network: "net".to_owned(),
                error: error.clone(),
            })
            .await;
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .last_peer_error,
            Some(error)
        );
    }

    #[tokio::test]
    async fn runtime_status_projects_helper_metrics_and_input_latency() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let metrics = limina_ipc::HelperMetrics {
            open_fds: Some(17),
            open_handles: None,
            collected_at_ms: 42,
        };
        dispatch::on_control_event(runtime, Event::HelperMetrics(metrics.clone())).await;
        for latency in 1..=100 {
            runtime.input_telemetry.latency.push_back(latency);
        }
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.helper_metrics, Some(metrics));
        assert_eq!(status.input_latency_samples, 100);
        assert_eq!(status.input_latency_p50_ms, Some(50));
        assert_eq!(status.input_latency_p99_ms, Some(99));
    }

    #[tokio::test]
    async fn runtime_status_projects_clipboard_enabled() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.clipboard.enabled = true;
        runtime.refresh_runtime_status();
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .clipboard_enabled
        );
        runtime.clipboard.enabled = false;
        runtime.refresh_runtime_status();
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status mutex")
                .clipboard_enabled
        );
    }

    #[tokio::test]
    async fn input_frames_wait_for_syn_and_forward_with_the_current_epoch() {
        let FakeHelper {
            handle,
            apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let mut apply = apply;
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        allow_session(&mut node.runtime);
        node.runtime.session_state.session.capture_intent = CaptureIntent::Off;
        node.runtime.focus_state.generation = 7;

        node.runtime.on_input_event(rel_event(0, 1)).await;
        assert!(
            apply.try_recv().is_err(),
            "a partial frame must wait for SYN_REPORT"
        );

        node.runtime.on_input_event(rel_event(1, 2)).await;
        node.runtime.on_input_event(syn_event()).await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("a completed local frame must be forwarded to the helper");
        };
        assert_eq!(batch.epoch, 7);
        assert_eq!(batch.seq, 1);
        assert_eq!(
            batch.events,
            vec![rel_event(0, 1), rel_event(1, 2), syn_event()]
        );

        // Capture-on with no outbound lease still consumes input locally.
        node.runtime.session_state.session.capture_intent = CaptureIntent::On;
        node.runtime.on_input_event(rel_event(0, 3)).await;
        node.runtime.on_input_event(syn_event()).await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("capture-on without a target must forward locally");
        };
        assert_eq!(batch.seq, 2);

        // A session-disabled frame is dropped after the sequence advances.
        node.runtime.session_state.session.capture_intent = CaptureIntent::Off;
        node.runtime.session_state.session.platform_session = PlatformSession::Locked;
        node.runtime.on_input_event(rel_event(0, 4)).await;
        node.runtime.on_input_event(syn_event()).await;
        assert!(
            apply.try_recv().is_err(),
            "session-disabled input is dropped"
        );
        assert!(critical.try_recv().is_err());
    }

    fn rel_event(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 2,
            code,
            value,
        }
    }

    fn syn_event() -> InputEvent {
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        }
    }

    #[tokio::test]
    async fn guarded_topology_edits_check_network_and_revision_atomically() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let local = runtime.local;
        allow_session(runtime);
        let network = create_active_network(runtime, "home");
        let base = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("base topology")
            .announcement();
        let mut graph =
            limina_layout::Topology::from_announcement(base.clone()).expect("base graph");
        let updated = graph
            .set_position(local, local, 120, 40)
            .expect("move")
            .expect("changed");

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(updated.clone(), network.clone(), base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("guarded apply reply");
        assert!(reply.ok, "{reply:?}");
        let before = {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            let applied = state.topology().expect("applied topology").announcement();
            assert!(applied.revision > base.revision);
            assert_eq!(applied.author, local);
            let local_node = applied
                .nodes
                .iter()
                .find(|node| node.peer == local)
                .expect("local node");
            assert_eq!((local_node.x, local_node.y), (120, 40));
            assert_eq!(local_node.presence, NodePresence::Active);
            applied
        };

        let mut stale_graph =
            limina_layout::Topology::from_announcement(before.clone()).expect("current graph");
        let stale_update = stale_graph
            .set_position(local, local, 999, 999)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(stale_update, network.clone(), base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("stale revision reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::TopologyRejected));
        assert!(reply.message.contains("revision"));
        assert_eq!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .expect("topology")
                .announcement(),
            before
        );

        let other = create_active_network(runtime, "office");
        let office_base = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("office topology")
            .announcement();
        let mut office_graph =
            limina_layout::Topology::from_announcement(office_base.clone()).expect("office graph");
        let office_update = office_graph
            .set_position(local, local, 10, 20)
            .expect("move")
            .expect("changed");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(
                office_update,
                network.clone(),
                office_base.revision,
                reply_tx,
            )
            .await;
        let reply = reply_rx.await.expect("network mismatch reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::TopologyRejected));
        assert!(reply.message.contains("network"));
        {
            let state = runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex");
            assert_eq!(state.active(), Some(other.as_str()));
            assert_eq!(
                state.topology().expect("office topology").announcement(),
                office_base
            );
        }

        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .leave_active()
            .expect("leave active");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(office_base.clone(), other, office_base.revision, reply_tx)
            .await;
        let reply = reply_rx.await.expect("missing active network reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::TopologyRejected));
        assert!(reply.message.contains("network"));
        assert!(
            runtime
                .network
                .network_state
                .lock()
                .expect("network state mutex")
                .topology()
                .is_none()
        );
    }

    #[tokio::test]
    async fn guarded_topology_keeps_monotonic_revisions() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "home");
        let base = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("base topology")
            .announcement();

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(base.clone(), network.clone(), base.revision, reply_tx)
            .await;
        assert!(reply_rx.await.expect("equal revision reply").ok);
        let equal = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        assert_eq!(equal.revision, base.revision + 1);
        assert_eq!(equal.author, runtime.local);

        let mut lower = equal.clone();
        lower.revision = base.revision;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_set_topology(lower, network, equal.revision, reply_tx)
            .await;
        assert!(reply_rx.await.expect("lower revision reply").ok);
        let lowered = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .announcement();
        assert_eq!(lowered.revision, equal.revision + 1);
    }

    #[tokio::test]
    async fn visual_cues_are_opt_in_sequenced_and_validated() {
        let TestNode { mut runtime, _dir } = test_node(None).await;
        assert!(!runtime.settings.visual_cues);
        visual::publish(
            &mut runtime,
            limina_ipc::VisualCue::edge_flash(0, 0, Side::Left),
        );
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        visual::identify_target(&mut runtime, None, 0, reply_tx).await;
        assert!(!reply_rx.await.expect("disabled reply").ok);

        runtime.settings.visual_cues = true;
        visual::publish(
            &mut runtime,
            limina_ipc::VisualCue::edge_flash(0, 0, Side::Left),
        );
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("edge cue");
            assert_eq!(cue.sequence, 1);
            assert_eq!(cue.kind, limina_ipc::VisualCueKind::EdgeFlash);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        let local_hex = hex(&runtime.local.0);
        visual::identify_target(&mut runtime, Some(local_hex), 0, reply_tx).await;
        assert!(reply_rx.await.expect("identify reply").ok);
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("identify cue");
            assert_eq!(cue.sequence, 2);
            assert_eq!(cue.kind, limina_ipc::VisualCueKind::IdentifyScreen);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        visual::identify_target(&mut runtime, Some("bad".to_owned()), 0, reply_tx).await;
        assert!(!reply_rx.await.expect("invalid target reply").ok);
    }

    #[tokio::test]
    async fn local_suppress_hotkey_toggles_without_reaching_local_apply_path() {
        let FakeHelper {
            handle, mut apply, ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        for event in [key(29, 1), key(56, 1), key(42, 1), key(119, 1), syn_event()] {
            runtime.on_input_event(event).await;
        }
        assert!(runtime.edge_state.suppress.active());
        {
            let status = runtime.shared_status.lock().expect("status");
            assert!(status.edge_suppressed);
            assert_eq!(status.edge_suppress_shortcut, "LCtrl+LAlt+LShift+Pause");
            assert_eq!(
                status
                    .edge_suppress_notice
                    .as_ref()
                    .map(|notice| (notice.enabled, notice.remote)),
                Some((true, false))
            );
        }
        match apply.try_recv().expect("local apply batch") {
            HelperCommand::Apply(batch) => {
                assert!(
                    !batch
                        .events
                        .iter()
                        .any(|event| event.kind == 1 && event.code == 119 && event.value == 1),
                    "toggle terminal key must not reach the local application"
                );
            }
            _ => panic!("expected Apply command"),
        }
        for event in [key(119, 0), key(42, 0), key(56, 0), key(29, 0), syn_event()] {
            runtime.on_input_event(event).await;
        }
        let _ = apply.try_recv();
        for event in [key(29, 1), key(56, 1), key(42, 1), key(119, 1), syn_event()] {
            runtime.on_input_event(event).await;
        }
        assert!(!runtime.edge_state.suppress.active());
        let status = runtime.shared_status.lock().expect("status");
        assert!(!status.edge_suppressed);
        assert_eq!(
            status
                .edge_suppress_notice
                .as_ref()
                .map(|notice| (notice.enabled, notice.sequence)),
            Some((false, 2))
        );
    }

    #[tokio::test]
    async fn remote_explicit_hotkey_toggles_target_suppress_and_shows_hint() {
        let FakeHelper { handle, .. } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "suppress-network");
        let source = PeerId([0x91; 16]);
        runtime.network.connected.insert(source);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(runtime.local, source, 5, now, LEASE_TTL_MS)
            .expect("inbound lease");
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        // Ordinary input never silently enables suppression on a target.
        runtime
            .on_input_message(source, hex(&source.0), 5, 1, vec![key(30, 1)])
            .await;
        assert!(!runtime.edge_state.suppress.active());

        runtime
            .on_mesh_message(
                source,
                network.clone(),
                MeshMessage::ToggleEdgeSuppress {
                    target: hex(&runtime.local.0),
                },
            )
            .await;
        assert!(runtime.edge_state.suppress.active());
        {
            let status = runtime.shared_status.lock().expect("status");
            assert!(status.edge_suppressed);
            let notice = status.edge_suppress_notice.as_ref().expect("hint notice");
            assert!(notice.enabled);
            assert!(notice.remote);
            assert!(notice.remaining_ms > 0);
            assert!(notice.remaining_ms <= 2200);
        }
        runtime
            .on_mesh_message(
                source,
                network.clone(),
                MeshMessage::ToggleEdgeSuppress {
                    target: hex(&runtime.local.0),
                },
            )
            .await;
        assert!(!runtime.edge_state.suppress.active());
        {
            let status = runtime.shared_status.lock().expect("status");
            assert!(!status.edge_suppressed);
            let notice = status.edge_suppress_notice.as_ref().expect("resume hint");
            assert!(!notice.enabled);
            assert!(notice.remote);
            assert_eq!(notice.sequence, 2);
        }

        // A peer without an active inbound lease cannot toggle suppression.
        let other = PeerId([0x92; 16]);
        runtime.network.connected.insert(other);
        runtime
            .on_mesh_message(
                other,
                network,
                MeshMessage::ToggleEdgeSuppress {
                    target: hex(&runtime.local.0),
                },
            )
            .await;
        assert!(!runtime.edge_state.suppress.active());
    }

    #[tokio::test]
    async fn emergency_clears_suppression_and_fail_safe_recovery_returns_local() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let emergency = EmergencyRouter::new(
            EmergencyConfig::from_settings(&LocalSettings::default()).expect("emergency config"),
        );
        runtime.edge_state.emergency = Some(emergency);
        suppress::set_explicit(runtime, true, false);
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        for event in [key(29, 1), key(56, 1), key(42, 1), key(88, 1)] {
            runtime.on_local_key(event).await;
        }
        assert!(!runtime.edge_state.suppress.active());

        let target = PeerId([0xd2; 16]);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .leases
            .begin_outbound(target, 10, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(target, 10, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound lease");
        runtime.focus_state.focus = target;
        suppress::set_explicit(runtime, true, false);
        runtime.stop_outbound().await;
        assert!(!runtime.edge_state.suppress.active());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        assert!(runtime.leases.outbound().is_none());

        suppress::set_explicit(runtime, true, false);
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(runtime, Event::Reconnect { reply: reply_tx }).await;
        assert!(reply_rx.await.expect("reconnect reply").ok);
        assert!(!runtime.edge_state.suppress.active());
        assert_eq!(runtime.focus_state.focus, runtime.local);

        suppress::set_explicit(runtime, true, false);
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: true,
                ack: None,
            },
        )
        .await;
        assert!(!runtime.edge_state.suppress.active());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[test]
    fn suppress_shortcut_roles_must_not_conflict_in_settings() {
        let current = LocalSettings::default();
        let same_as_emergency = SettingsPatch {
            edge_suppress_shortcut: Some("Ctrl+Alt+Shift+F12".to_owned()),
            ..SettingsPatch::default()
        };
        let error = apply_settings_patch(current.clone(), &same_as_emergency)
            .expect_err("suppress may not equal emergency");
        assert!(error.contains("emergency"), "{error}");

        let same_as_blocked = SettingsPatch {
            blocked_shortcuts: Some(vec!["Ctrl+Alt+Shift+Pause".to_owned()]),
            ..SettingsPatch::default()
        };
        let error = apply_settings_patch(current.clone(), &same_as_blocked)
            .expect_err("blocked may not equal suppress");
        assert!(error.contains("suppress"), "{error}");

        let suppressed_equals_blocked = SettingsPatch {
            edge_suppress_shortcut: Some("Alt+Space".to_owned()),
            blocked_shortcuts: Some(vec!["Alt+Space".to_owned()]),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(current, &suppressed_equals_blocked).is_err());
    }

    #[tokio::test]
    async fn disconnect_clears_suppression_and_returns_local_control() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "disconnect-suppress");
        let target = PeerId([0xd3; 16]);
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .leases
            .begin_outbound(target, 3, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("provisional outbound");
        runtime
            .leases
            .activate_outbound(target, 3, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound");
        runtime.focus_state.focus = target;
        suppress::set_explicit(runtime, true, false);
        runtime.on_disconnected(target, network).await;
        assert!(!runtime.edge_state.suppress.active());
        assert!(runtime.leases.outbound().is_none());
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[tokio::test]
    async fn remote_sas_arming_is_per_inbound_source() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.remote_sas = true;
        runtime.settings.allow_admin_windows = true;
        runtime.input_telemetry.service_mode = true;
        let source_a = PeerId([0xa1; 16]);
        let source_b = PeerId([0xb2; 16]);
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        let chord = [key(29, 1), key(56, 1), key(111, 1)];
        runtime.observe_inbound_held(source_a, &chord);
        runtime.observe_inbound_held(source_b, &chord);
        let mut sent = 0usize;
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 1, "same source chord must only fire once");
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 1);
        input::maybe_send_remote_sas_with(runtime, source_b, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 2, "second source has independent SAS arming");
        input::maybe_send_remote_sas_with(runtime, source_b, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 2);

        // B releasing its chord must not clear A's armed state.
        runtime.observe_inbound_held(source_b, &[key(111, 0)]);
        input::maybe_send_remote_sas_with(runtime, source_b, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 2);
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 2);
        // A can re-arm after releasing and pressing the chord again.
        runtime.observe_inbound_held(source_a, &[key(111, 0)]);
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 2);
        runtime.observe_inbound_held(source_a, &[key(111, 1)]);
        input::maybe_send_remote_sas_with(runtime, source_a, || {
            sent += 1;
            Ok(())
        })
        .await;
        assert_eq!(sent, 3);
    }

    #[tokio::test]
    async fn mesh_baseline_controls_are_available() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0xe1; 16]);
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .leases
            .begin_outbound(target, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("provisional outbound");
        runtime
            .leases
            .activate_outbound(target, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("active outbound");

        assert!(suppress::toggle_remote_target(runtime).await);
        let (reply_tx, reply_rx) = oneshot::channel();
        visual::identify_target(runtime, Some(hex(&target.0)), 0, reply_tx).await;
        assert!(reply_rx.await.expect("identify reply").ok);
    }

    #[tokio::test]
    async fn peer_away_clears_suppression() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "away-suppress");
        let source = PeerId([0xe2; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 6, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        suppress::set_explicit(runtime, true, false);
        runtime
            .on_member_presence(source, network, 1, hex(&source.0), true)
            .await;
        assert!(!runtime.edge_state.suppress.active());
    }

    #[tokio::test]
    async fn visual_cue_is_cleared_from_status_after_its_duration() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        let mut cue = limina_ipc::VisualCue::edge_flash(0, 0, Side::Left);
        cue.duration_ms = 100;
        visual::publish(runtime, cue);
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_some()
        );
        let event = tokio::time::timeout(Duration::from_millis(700), runtime.events_rx.recv())
            .await
            .expect("expiry event timeout")
            .expect("expiry event");
        dispatch::on_control_event(runtime, event).await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );
    }

    #[tokio::test]
    async fn latency_samples_are_collected_even_when_watchdog_is_disabled() {
        let target = PeerId([0xcb; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        runtime.settings.watchdog_enabled = false;
        runtime
            .focus_state
            .focus_watchdog
            .configure(false, 1_000, 1);
        let _reply = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        runtime.note_outbound_input(target, epoch, 1);
        tokio::time::sleep(Duration::from_millis(3)).await;
        runtime
            .on_input_applied(target, hex(&target.0), hex(&runtime.local.0), epoch, 1)
            .await;
        assert_eq!(runtime.input_telemetry.latency.len(), 1);
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.input_latency_samples, 1);
        assert!(status.input_latency_p50_ms.is_some());
    }

    fn acking_helper() -> (HelperHandle, mpsc::UnboundedReceiver<&'static str>) {
        let (apply, _apply_rx) = mpsc::channel(8);
        let (critical, mut critical_rx) = mpsc::channel(crate::helper_bridge::CRITICAL_QUEUE);
        let (warp, _warp_rx) = mpsc::channel(4);
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(command) = critical_rx.recv().await {
                match command {
                    HelperCommand::ReleaseLocalAck(ack) => {
                        let _ = seen_tx.send("ReleaseLocalAck");
                        let _ = ack.send(true);
                    }
                    HelperCommand::ReleaseLocalKeepKeys => {
                        let _ = seen_tx.send("ReleaseLocalKeepKeys");
                    }
                    HelperCommand::ReleaseLocalKeepKeysAck(ack) => {
                        let _ = seen_tx.send("ReleaseLocalKeepKeysAck");
                        let _ = ack.send(true);
                    }
                    HelperCommand::ReleaseAll => {
                        let _ = seen_tx.send("ReleaseAll");
                    }
                    HelperCommand::ReleaseLocal => {
                        let _ = seen_tx.send("ReleaseLocal");
                    }
                    HelperCommand::GrabLocal => {
                        let _ = seen_tx.send("GrabLocal");
                    }
                    _ => {}
                }
            }
        });
        (
            HelperHandle {
                apply,
                critical,
                warp,
                critical_retry: Arc::new(crate::helper_bridge::CriticalRetry::default()),
            },
            seen_rx,
        )
    }

    async fn drain_seen(seen: &mut mpsc::UnboundedReceiver<&'static str>) -> Vec<&'static str> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut values = Vec::new();
        while let Ok(value) = seen.try_recv() {
            values.push(value);
        }
        values
    }

    #[tokio::test]
    async fn helper_disconnect_clears_ghost_capture_and_reconnect_reconciles() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let target = PeerId([0xc1; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 9, now, LEASE_TTL_MS)
            .expect("outbound");
        runtime
            .leases
            .activate_outbound(target, 9, now, LEASE_TTL_MS)
            .expect("active outbound");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime.network.connected.insert(target);
        assert!(input::set_game_mode(runtime, true).await.is_ok());
        let generation = runtime.focus_state.generation as u32;
        runtime.edge_state.arm_warp(
            generation,
            u64::from(generation),
            true,
            WARP_PENDING_TIMEOUT,
        );
        runtime.edge_state.deferred_pointer.push(rel_event(0, 1));
        runtime
            .edge_state
            .early_pointer
            .push((4, target, Instant::now(), vec![rel_event(1, 1)]));
        let (dwell_reply_tx, mut dwell_reply_rx) = oneshot::channel();
        runtime.edge_state.pending_edge = Some(PendingEdge {
            token: 99,
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply: dwell_reply_tx,
            helper_edge: false,
        });

        dispatch::on_control_event(runtime, Event::HelperDisconnected).await;
        assert!(
            runtime.edge_state.pending_edge.is_none(),
            "helper disconnect must cancel pending edge dwell"
        );
        assert_eq!(
            dwell_reply_rx.try_recv().expect("dwell cancel reply").code,
            Some(ReplyCode::EdgeDwellCancelled)
        );
        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.leases.inbounds().is_empty());
        assert!(runtime.inbound_held.is_empty());
        assert!(runtime.input_telemetry.sas_armed.is_empty());
        assert!(!runtime.session_state.local_capture);
        assert!(!runtime.edge_state.warp_pending);
        assert!(runtime.edge_state.deferred_pointer.is_empty());
        assert!(runtime.edge_state.early_pointer.is_empty());
        assert_eq!(runtime.focus_state.focus, runtime.local);
        {
            let status = runtime.shared_status.lock().expect("status mutex");
            assert!(status.enabled);
            assert!(!status.capture_effective);
            assert!(!status.game_mode_active);
        }
        assert!(!runtime.input_telemetry.game_mode.is_active());

        // Reconnect explicitly reconciles desired capture; it never relies
        // on the helper having preserved its previous capture request.
        runtime.focus_state.focus = target;
        dispatch::on_control_event(runtime, Event::HelperConnected).await;
        assert!(
            matches!(
                critical.try_recv(),
                Ok(HelperCommand::SetInjectionPolicy(false))
            ),
            "HelperConnected must apply injection policy before capture"
        );
        assert!(
            matches!(critical.try_recv(), Ok(HelperCommand::SetIdleInhibit(_))),
            "HelperConnected must apply idle inhibition state"
        );
        assert!(
            matches!(
                critical.try_recv(),
                Ok(HelperCommand::SetShakeTracking(true))
            ),
            "HelperConnected must apply shake tracking from settings"
        );
        assert!(
            matches!(
                critical.try_recv(),
                Ok(HelperCommand::SetActionSideButtons {
                    mouse_back: false,
                    mouse_forward: false,
                })
            ),
            "HelperConnected must apply action side-button swallowing"
        );
        assert!(
            matches!(critical.try_recv(), Ok(HelperCommand::GrabLocal)),
            "HelperConnected must re-apply desired capture"
        );
        assert!(runtime.session_state.local_capture);
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .capture_effective
        );

        let mut inbound_node = test_node(None).await;
        let runtime = &mut inbound_node.runtime;
        allow_session(runtime);
        let source = PeerId([0xc2; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 4, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound");
        runtime.observe_inbound_held(
            source,
            &[InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        );
        runtime.input_telemetry.sas_armed.insert(source);
        dispatch::on_control_event(runtime, Event::HelperDisconnected).await;
        assert!(runtime.leases.inbounds().is_empty());
        assert!(runtime.inbound_held.is_empty());
        assert!(runtime.input_telemetry.sas_armed.is_empty());
    }

    #[tokio::test]
    async fn away_and_leave_release_local_capture_immediately() {
        let (handle, mut seen) = acking_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let _network = create_active_network(runtime, "immediate-away");
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let (reply_tx, reply_rx) = oneshot::channel();
        let started = Instant::now();
        runtime.on_away(reply_tx).await;
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "away waited for release grace: {:?}",
            started.elapsed()
        );
        assert!(reply_rx.await.expect("away reply").ok);
        let commands = drain_seen(&mut seen).await;
        assert!(commands.contains(&"ReleaseLocalAck"), "{commands:?}");
        assert!(!commands.contains(&"ReleaseLocal"), "{commands:?}");
        {
            let status = runtime.shared_status.lock().expect("status");
            assert!(!status.enabled, "away must disable status.enabled");
            assert!(!status.capture_effective);
        }

        let (handle, mut seen) = acking_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "immediate-leave");
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let (reply_tx, reply_rx) = oneshot::channel();
        let started = Instant::now();
        runtime.on_network_leave(network, reply_tx).await;
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "leave waited for release grace: {:?}",
            started.elapsed()
        );
        assert!(reply_rx.await.expect("leave reply").ok);
        let commands = drain_seen(&mut seen).await;
        assert!(commands.contains(&"ReleaseLocalAck"), "{commands:?}");
        assert!(!commands.contains(&"ReleaseLocal"), "{commands:?}");
    }

    #[tokio::test]
    async fn prepare_quit_releases_capture_but_keeps_the_daemon_alive() {
        let (handle, mut seen) = acking_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let _network = create_active_network(runtime, "prepare-quit");
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let (reply_tx, reply_rx) = oneshot::channel();
        session::prepare_quit(runtime, reply_tx).await;
        assert!(reply_rx.await.expect("prepare reply").ok);
        assert!(!runtime.shutdown_requested);
        assert!(!runtime.session_state.local_capture);
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        let commands = drain_seen(&mut seen).await;
        assert!(commands.contains(&"ReleaseAll"), "{commands:?}");
    }

    #[tokio::test]
    async fn capture_off_preserves_inbound_target_held_keys_and_skips_release_all() {
        let (handle, mut seen) = acking_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let source = PeerId([0xc3; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 6, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound");
        runtime.observe_inbound_held(
            source,
            &[
                InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                },
                syn_event(),
            ],
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_capture_off(reply_tx).await;
        assert!(reply_rx.await.expect("capture off reply").ok);
        let commands = drain_seen(&mut seen).await;
        assert!(
            commands.contains(&"ReleaseLocalKeepKeysAck"),
            "{commands:?}"
        );
        assert!(
            !commands.contains(&"ReleaseAll"),
            "active inbound target must keep its held keys: {commands:?}"
        );
        assert!(runtime.leases.inbound_for(source).is_some());
        assert!(runtime.inbound_held.contains_key(&source));
        assert!(!runtime.session_state.local_capture);
    }

    #[tokio::test]
    async fn warp_timeout_flushes_deferred_pointer() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let generation = runtime.focus_state.generation as u32;
        runtime.edge_state.arm_warp(
            generation,
            u64::from(generation),
            true,
            WARP_PENDING_TIMEOUT,
        );
        runtime.edge_state.deferred_pointer.push(rel_event(0, 1));
        runtime.edge_state.warp_deadline = Some(Instant::now() - Duration::from_millis(1));
        runtime.on_focus_tick().await;
        assert!(!runtime.edge_state.warp_pending);
        assert!(runtime.edge_state.deferred_pointer.is_empty());
        match critical.try_recv() {
            Ok(HelperCommand::ApplyNow(batch)) => {
                assert_eq!(batch.events, vec![rel_event(0, 1)]);
            }
            _ => panic!("warp timeout must flush deferred pointer"),
        }
    }

    #[tokio::test]
    async fn rapid_new_generation_claims_queue_warp_and_ignore_stale_completion() {
        let FakeHelper {
            handle,
            mut warp,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let peer = PeerId([0xc4; 16]);
        let local = hex(&runtime.local.0);
        let source = hex(&peer.0);
        runtime
            .on_lease_claim(
                peer,
                local.clone(),
                source.clone(),
                10,
                Some("right".to_owned()),
                500,
                0,
                0,
                0,
                false,
            )
            .await;
        assert!(matches!(warp.try_recv(), Ok(HelperCommand::Warp { .. })));
        let first_generation = 10u32;
        assert_eq!(runtime.edge_state.warp_generation, Some(first_generation));

        runtime
            .on_lease_claim(
                peer,
                local,
                source,
                11,
                Some("right".to_owned()),
                500,
                0,
                0,
                0,
                false,
            )
            .await;
        let second_generation = 11u32;
        match warp.try_recv() {
            Ok(HelperCommand::Warp { generation, .. }) => {
                assert_eq!(generation, second_generation);
            }
            _ => panic!("new lease epoch within 40ms must still warp"),
        }
        assert_eq!(runtime.edge_state.warp_generation, Some(second_generation));
        runtime.edge_state.deferred_pointer.push(rel_event(0, 2));
        while critical.try_recv().is_ok() {}

        runtime.on_warp_completed(first_generation).await;
        assert!(runtime.edge_state.warp_pending);
        assert_eq!(runtime.edge_state.deferred_pointer, vec![rel_event(0, 2)]);

        runtime.on_warp_completed(second_generation).await;
        assert!(!runtime.edge_state.warp_pending);
        assert!(runtime.edge_state.deferred_pointer.is_empty());
        let mut flushed = None;
        while let Ok(command) = critical.try_recv() {
            if let HelperCommand::ApplyNow(batch) = command {
                flushed = Some(batch);
            }
        }
        assert_eq!(
            flushed
                .expect("matching completion must flush deferred pointer")
                .events,
            vec![rel_event(0, 2)]
        );
    }

    #[tokio::test]
    async fn release_target_tears_down_expired_outbound_and_capture() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, PeerId([0xc7; 16]));
        let target = PeerId([0xc7; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(target, 7, now, 1)
            .expect("outbound");
        runtime
            .leases
            .activate_outbound(target, 7, now, 1)
            .expect("active outbound");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime.session_state.local_capture = true;
        tokio::time::sleep(Duration::from_millis(3)).await;
        let reply = release_target(runtime).await;
        assert!(reply.ok, "{reply:?}");
        assert!(runtime.leases.outbound().is_none());
        assert!(!runtime.session_state.local_capture);
        assert!(runtime.released_outbounds.contains(&(target, 7)));
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .capture_effective
        );
        let mut released = false;
        while let Ok(command) = critical.try_recv() {
            if matches!(
                command,
                HelperCommand::ReleaseAll | HelperCommand::ReleaseLocal
            ) {
                released = true;
            }
        }
        assert!(
            released,
            "expired release target must release helper capture"
        );
    }

    #[tokio::test]
    async fn expired_outbound_claim_releases_old_target_before_new_claim() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let old = PeerId([0xc8; 16]);
        let new = PeerId([0xc9; 16]);
        manual_ready(runtime, old);
        runtime.network.connected.insert(new);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(old, 5, now, 1)
            .expect("old outbound");
        runtime
            .leases
            .activate_outbound(old, 5, now, 1)
            .expect("old active");
        runtime.focus_state.sync_projection(&runtime.leases);
        assert!(runtime.input_telemetry.game_mode.enable(old));
        let mut warm = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, old, 5, &mut warm);
        assert_eq!(runtime.input_telemetry.scroll_owner, Some((old, 5)));
        tokio::time::sleep(Duration::from_millis(3)).await;
        let _reply = operate(runtime, new).await;
        assert_eq!(runtime.input_telemetry.scroll_owner, None);
        assert!(runtime.released_outbounds.contains(&(old, 5)));
        assert!(!runtime.input_telemetry.game_mode.is_active());
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .game_mode_active
        );
        assert!(runtime.edge_state.warp_pending || runtime.pending_lease.is_some());
        assert_eq!(
            runtime.pending_lease.as_ref().map(|pending| pending.target),
            Some(new)
        );
    }

    #[tokio::test]
    async fn expired_outbound_edge_claim_resets_scroll_scaler() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let old = PeerId([0xca; 16]);
        let new = PeerId([0xcb; 16]);
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("edge-scroll-reset")
            .expect("active network");
        runtime.network.sync_active_network();
        runtime.network.connected.insert(new);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: new,
                    to_output: 0,
                }],
            )
            .expect("layout");
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(old, 5, now, 1)
            .expect("old outbound");
        runtime
            .leases
            .activate_outbound(old, 5, now, 1)
            .expect("old active");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime.network.connected.insert(old);
        assert!(runtime.input_telemetry.game_mode.enable(old));
        let mut warm = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, old, 5, &mut warm);
        assert_eq!(runtime.input_telemetry.scroll_owner, Some((old, 5)));
        tokio::time::sleep(Duration::from_millis(3)).await;
        let (reply_tx, _reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, false, false, false)
            .await;
        assert_eq!(runtime.input_telemetry.scroll_owner, None);
        assert!(runtime.released_outbounds.contains(&(old, 5)));
        assert!(!runtime.input_telemetry.game_mode.is_active());
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .game_mode_active
        );
        assert_eq!(
            runtime.pending_lease.as_ref().map(|pending| pending.target),
            Some(new)
        );
    }

    #[tokio::test]
    async fn capture_on_rejects_away_and_take_focus_claims_blocked_session() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let _network = create_active_network(runtime, "session-replies");
        runtime.session_state.session.platform_session = PlatformSession::Blocked;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_take_focus(reply_tx).await;
        let reply = reply_rx.await.expect("take focus reply");
        assert!(reply.ok);
        assert_eq!(runtime.focus_state.focus, runtime.local);

        runtime.session_state.session.platform_session = PlatformSession::Allowed;
        runtime.network.network_presence = NetworkPresence::Away;
        runtime.session_state.session.capture_intent = CaptureIntent::Off;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_capture_on(reply_tx).await;
        let reply = reply_rx.await.expect("capture on reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert!(reply.message.contains("away"));
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
    }

    #[tokio::test]
    async fn take_focus_releases_helper_even_when_blocked_and_offline() {
        let FakeHelper {
            handle,
            apply: _apply,
            critical,
            warp: _warp,
        } = fake_helper();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_commands = Arc::clone(&seen);
        let responder = tokio::spawn(async move {
            let mut critical = critical;
            while let Some(command) = critical.recv().await {
                match command {
                    HelperCommand::ReleaseAll => seen_commands
                        .lock()
                        .expect("seen mutex")
                        .push("release_all"),
                    HelperCommand::ReleaseLocalAck(ack) => {
                        seen_commands
                            .lock()
                            .expect("seen mutex")
                            .push("release_local");
                        let _ = ack.send(true);
                    }
                    HelperCommand::ReleaseLocal => seen_commands
                        .lock()
                        .expect("seen mutex")
                        .push("release_local"),
                    _ => {}
                }
            }
        });
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime.session_state.session.platform_session = PlatformSession::Blocked;
        runtime.session_state.session.logind_lockdown = true;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.on_take_focus(reply_tx).await;
        let reply = reply_rx.await.expect("take focus reply");
        assert!(reply.ok);
        responder.abort();
        let _ = responder.await;
        let seen = seen.lock().expect("seen mutex");
        assert!(seen.contains(&"release_all"), "{seen:?}");
        assert!(seen.contains(&"release_local"), "{seen:?}");
        assert!(!runtime.session_state.local_capture);
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[tokio::test]
    async fn focus_recovery_rejects_pending_claim_without_persisting_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.focus_state.focus_recovery_pending = Some("focus ping-pong");
        let peer = PeerId([0xc5; 16]);
        let local = hex(&runtime.local.0);
        let source = hex(&peer.0);
        runtime
            .on_lease_claim(peer, local, source, 12, None, 0, 0, 0, 0, false)
            .await;
        assert!(runtime.leases.inbounds().is_empty());
        assert!(!runtime.edge_state.warp_pending);
    }

    #[tokio::test]
    async fn blend_local_shortcut_toggles_local_suppression_with_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let source = PeerId([0xc6; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 3, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound");
        for (code, value) in [(29, 1), (56, 1), (42, 1), (119, 1)] {
            runtime
                .on_local_key(InputEvent {
                    kind: 1,
                    code,
                    value,
                })
                .await;
        }
        assert!(runtime.edge_state.suppress.active());
        assert_eq!(runtime.focus_state.focus, runtime.local);
    }

    #[tokio::test]
    async fn unchanged_outputs_reported_preserves_active_leases() {
        let source = PeerId([0xd5; 16]);
        let FakeHelper {
            handle,
            apply: _,
            mut critical,
            warp: _,
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.network.connected.insert(source);
        let outputs = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        }];
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(outputs.clone(), Vec::new())
            .expect("layout");
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 99,
                outputs,
            },
        )
        .await;
        assert!(
            runtime.leases.inbound_for(source).is_some(),
            "harmless geometry report must keep active leases"
        );
        assert!(
            critical.try_recv().is_err(),
            "harmless geometry report must not release helper capture"
        );
    }

    #[tokio::test]
    async fn outputs_revision_is_monotonic_across_reports_and_ticks() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let outputs = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        }];
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: outputs.clone(),
            },
        )
        .await;
        let reported = runtime
            .network
            .peer_outputs
            .get(&runtime.local)
            .expect("peer outputs")
            .0;
        assert!(reported > 0);
        dispatch::on_outputs_tick(runtime).await;
        let after_tick = runtime.network.outputs_revision;
        assert_eq!(
            after_tick, reported,
            "an unchanged periodic tick must not broadcast or bump the outputs revision"
        );
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs,
            },
        )
        .await;
        let after_second_report = runtime
            .network
            .peer_outputs
            .get(&runtime.local)
            .expect("peer outputs")
            .0;
        assert!(
            after_second_report > after_tick,
            "a fresh report still advances the revision monotonically"
        );
    }

    #[tokio::test]
    async fn layout_warning_clears_after_valid_seams_are_restored() {
        let source = PeerId([0xd6; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.network.connected.insert(source);
        let mut topology = limina_layout::Topology::empty(runtime.local, "local");
        topology.upsert_node(source, "source").expect("source node");
        let announce = topology
            .set_edge(runtime.local, runtime.local, Side::Right, source)
            .expect("set edge");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(announce)
            .expect("topology");
        let base_output = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![base_output.clone()],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: source,
                    to_output: 0,
                }],
            )
            .expect("layout");
        // Changing the output id drops the projected edge and raises a warning.
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: vec![OutputAnnounce {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
            },
        )
        .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .layout_warning
                .is_some()
        );
        // Restoring the output lets the topology project the seam again.
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: vec![base_output],
            },
        )
        .await;
        let status = runtime.shared_status.lock().expect("status");
        assert!(
            status.layout_warning.is_none(),
            "valid seams must clear layout_warning: {:?}",
            status.layout_warning
        );
    }

    #[tokio::test]
    async fn dropped_edge_warning_survives_partial_projection_until_seam_restored() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let _network = create_active_network(runtime, "net");
        let b = PeerId([0xe1; 16]);
        let c = PeerId([0xe2; 16]);
        let mut topology = limina_layout::Topology::empty(runtime.local, "local");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology
            .set_edge_outputs(runtime.local, runtime.local, 0, Side::Right, b, 0)
            .expect("edge 0");
        topology
            .set_edge_outputs(runtime.local, runtime.local, 1, Side::Left, c, 0)
            .expect("edge 1");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .replace_topology(topology.announcement())
            .expect("topology");
        let out0 = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        let out1 = OutputAnnounce {
            id: 1,
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        runtime
            .network
            .layout
            .lock()
            .expect("layout mutex")
            .set(
                vec![out0.clone(), out1.clone()],
                vec![
                    limina_proto::LayoutEdge {
                        from_output: 0,
                        side: Side::Right,
                        to_peer: b,
                        to_output: 0,
                    },
                    limina_proto::LayoutEdge {
                        from_output: 1,
                        side: Side::Left,
                        to_peer: c,
                        to_output: 0,
                    },
                ],
            )
            .expect("layout");
        // Dropping output 1 drops its edge but leaves a valid seam on output 0.
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: vec![out0.clone()],
            },
        )
        .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .layout_warning
                .is_some(),
            "partial seam projection must not clear the dropped-edge warning"
        );
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: vec![out0, out1],
            },
        )
        .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .layout_warning
                .is_none(),
            "restored seam must clear the dropped-edge warning"
        );
    }

    #[tokio::test]
    async fn connect_and_report_outputs_share_one_monotonic_wire_sequence() {
        let listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "net", &listen).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "net");
        let (peer, cert) = valid_snapshot_identity(0x91);
        add_snapshot_peer(runtime, &network, peer, cert, "peer");
        let outputs0 = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        }];
        // Drive the layout graph revision above the shared wire sequence.
        for _ in 0..3 {
            runtime
                .network
                .layout
                .lock()
                .expect("layout mutex")
                .set(outputs0.clone(), Vec::new())
                .expect("layout set");
        }
        assert!(
            runtime.network.layout.lock().expect("layout").revision()
                > runtime.network.outputs_revision
        );
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                network.clone(),
                "192.0.2.9:4000".parse().expect("address"),
                0,
                false,
            )
            .await;
        let connect_revision = runtime
            .network
            .peer_outputs
            .get(&runtime.local)
            .expect("local outputs")
            .0;
        assert_eq!(connect_revision, 1);
        assert_eq!(connect_revision, runtime.network.outputs_revision);

        let outputs1 = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        }];
        dispatch::on_control_event(
            runtime,
            Event::OutputsReported {
                revision: 0,
                outputs: outputs1.clone(),
            },
        )
        .await;
        let report_revision = runtime
            .network
            .peer_outputs
            .get(&runtime.local)
            .expect("local outputs")
            .0;
        assert_eq!(report_revision, connect_revision + 1);

        // A remote peer accepts the newer monotonic wire revision and drops
        // the older connect snapshot.
        runtime.network.connected.insert(peer);
        runtime
            .on_remote_outputs(peer, hex(&peer.0), report_revision, outputs1.clone())
            .await;
        runtime
            .on_remote_outputs(peer, hex(&peer.0), connect_revision, outputs0)
            .await;
        let peer_entry = runtime
            .network
            .peer_outputs
            .get(&peer)
            .expect("peer outputs");
        assert_eq!(peer_entry.0, report_revision);
        assert_eq!(peer_entry.1, outputs1);
    }

    #[tokio::test]
    async fn visual_cue_sequence_survives_expiry() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        let mut first = limina_ipc::VisualCue::edge_flash(0, 0, Side::Left);
        first.duration_ms = 1000;
        visual::publish(runtime, first);
        let first_sequence = runtime
            .shared_status
            .lock()
            .expect("status")
            .visual_cue
            .as_ref()
            .expect("cue")
            .sequence;
        dispatch::on_control_event(
            runtime,
            Event::ExpireVisualCue {
                sequence: first_sequence,
            },
        )
        .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );
        let mut second = limina_ipc::VisualCue::identify_screen(0, 1);
        second.duration_ms = 1000;
        visual::publish(runtime, second);
        let second_sequence = runtime
            .shared_status
            .lock()
            .expect("status")
            .visual_cue
            .as_ref()
            .expect("cue")
            .sequence;
        assert!(
            second_sequence > first_sequence,
            "visual cue sequence reset after expiry: {first_sequence} -> {second_sequence}"
        );
    }

    #[tokio::test]
    async fn input_sequence_never_wraps_and_tcp_accepts_u64_sequences() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let peer = PeerId([0xea; 16]);
        runtime.network.connected.insert(peer);
        runtime
            .leases
            .accept_claim(runtime.local, peer, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.observe_inbound_held(
            peer,
            &[InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        );
        runtime.seq = u64::MAX - 1;
        runtime.input_telemetry.outbound_seq_epoch = Some(7);
        assert_eq!(super::input::next_input_sequence(runtime, 7), u64::MAX);
        assert_eq!(super::input::next_input_sequence(runtime, 7), u64::MAX);
        assert_eq!(super::input::next_input_sequence(runtime, 8), 1);

        runtime
            .leases
            .accept_claim(runtime.local, peer, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        let high = u64::from(u32::MAX) + 9;
        let events = vec![
            InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        runtime
            .on_input_message(peer, hex(&peer.0), 7, high, events.clone())
            .await;
        assert_eq!(
            runtime.last_input.get(&peer).map(|state| state.last),
            Some((7, high))
        );
        runtime
            .on_input_message(peer, hex(&peer.0), 7, high + 1, events)
            .await;
        assert_eq!(
            runtime.last_input.get(&peer).map(|state| state.last),
            Some((7, high + 1))
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn unix_wake_without_logind_snapshot_fails_closed_for_clipboard() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.seat = "limina-invalid-seat-for-test".to_owned();
        runtime.clipboard.enabled = true;
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: true,
                ack: None,
            },
        )
        .await;
        assert!(runtime.session_state.session.sleeping());
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: false,
                ack: None,
            },
        )
        .await;
        assert!(
            runtime.session_state.session.logind_lockdown,
            "missing post-wake logind snapshot must latch lock-down"
        );
        assert!(
            matches!(
                runtime.session_state.session.platform_session,
                PlatformSession::Unknown | PlatformSession::Blocked
            ),
            "platform session must not stay Allowed without confirmation"
        );
        assert!(
            !crate::clipboard_runtime::clipboard_allowed(runtime),
            "clipboard gate must be closed after unconfirmed wake"
        );
        assert!(
            !runtime.clipboard.gate_receiver().borrow().open,
            "clipboard gate state must remain closed after unconfirmed wake"
        );
    }

    #[tokio::test]
    async fn direct_file_gate_bypasses_clipboard_mode_but_honors_session_safety() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        assert_eq!(runtime.clipboard.mode, limina_proto::ClipboardMode::Off);
        assert!(!runtime.clipboard.enabled);
        runtime
            .clipboard
            .close_for_gate(limina_proto::ClipboardRevokeReason::Disabled)
            .await;
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(runtime.clipboard.direct.gate_receiver().borrow().open);
        assert!(!runtime.clipboard.gate_receiver().borrow().open);

        runtime.session_state.session.platform_session = PlatformSession::Blocked;
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(!runtime.clipboard.direct.gate_receiver().borrow().open);

        runtime.session_state.session.platform_session = PlatformSession::Allowed;
        runtime
            .session_state
            .session
            .enter_sleep(NetworkPresence::Active, false);
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(!runtime.clipboard.direct.gate_receiver().borrow().open);
        let _ = runtime.session_state.session.leave_sleep();
        runtime.session_state.session.forget_sleep();

        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(runtime.clipboard.direct.gate_receiver().borrow().open);
        runtime.session_state.session.logind_lockdown = true;
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(!runtime.clipboard.direct.gate_receiver().borrow().open);

        runtime.session_state.session.logind_lockdown = false;
        runtime.network.network_presence = NetworkPresence::Away;
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(!runtime.clipboard.direct.gate_receiver().borrow().open);

        runtime.network.network_presence = NetworkPresence::Active;
        crate::clipboard_runtime::enforce_clipboard_gate(runtime).await;
        assert!(runtime.clipboard.direct.gate_receiver().borrow().open);
        assert!(!runtime.clipboard.gate_receiver().borrow().open);
    }

    #[tokio::test]
    async fn direct_file_subscribe_rejects_peer_without_negotiated_capabilities() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let peer = PeerId([0x77; 16]);
        manual_ready(runtime, peer);
        let (events, _events_rx) = mpsc::channel(4);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        crate::direct_send::on_subscribe(
            runtime,
            hex(&peer.0),
            [0x11; 16],
            limina_proto::FileOfferSummary {
                entries: 1,
                total_bytes: 5,
                skipped_symlinks: 0,
                preview_names: Vec::new(),
            },
            events,
            reply_tx,
        )
        .await;
        let reply = reply_rx.await.expect("subscribe reply");
        assert!(!reply.ok);
        assert!(
            reply
                .message
                .contains("does not support direct file sending"),
            "{}",
            reply.message
        );
        assert!(runtime.clipboard.direct.pending_views().is_empty());
        assert!(runtime.network.connected.contains(&peer));
    }

    #[tokio::test]
    async fn direct_file_offer_rejects_active_clipboard_offer_id() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.clipboard.enabled = true;
        runtime.clipboard.mode = limina_proto::ClipboardMode::All;
        runtime.clipboard.open_gate();
        let offer_id = [0x7a; 16];
        runtime
            .clipboard
            .on_local_announce(limina_proto::ClipboardAnnounce {
                offer_id,
                origin: runtime.local,
                seq: 1,
                content_hash: [9; 32],
                total_bytes: 5,
                kind_flags: limina_proto::CLIPBOARD_HAS_TEXT,
                formats: vec![limina_proto::TEXT_PLAIN_MIME.to_owned()],
                file_summary: None,
            })
            .await
            .expect("clipboard announce");
        let peer = PeerId([0x7b; 16]);
        runtime.clipboard.direct.take_sent();
        crate::direct_send::on_offer(
            runtime,
            peer,
            limina_proto::DirectFileOffer {
                offer_id,
                origin: peer,
                file_summary: limina_proto::FileOfferSummary {
                    entries: 1,
                    total_bytes: 5,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
            },
        )
        .await;
        assert!(runtime.clipboard.direct.pending_views().is_empty());
        assert!(runtime.clipboard.direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    limina_mesh::MeshMessage::DirectFileDecision { decision }
                        if decision.offer_id == offer_id
                            && !decision.accepted
                            && decision.reason.as_deref() == Some("direct offer id conflict")
                )
        }));
    }

    #[tokio::test]
    async fn direct_file_accept_enforces_receiver_size_limit() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.settings.clipboard_max_file_mib = 1;
        let peer = PeerId([0x78; 16]);
        let offer_id = [0x79; 16];
        runtime
            .clipboard
            .direct
            .handle_offer(
                peer,
                limina_proto::DirectFileOffer {
                    offer_id,
                    origin: peer,
                    file_summary: limina_proto::FileOfferSummary {
                        entries: 1,
                        total_bytes: 2 * 1024 * 1024,
                        skipped_symlinks: 0,
                        preview_names: Vec::new(),
                    },
                },
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        crate::direct_send::on_respond(runtime, offer_id, true, None, reply_tx).await;
        let reply = reply_rx.await.expect("respond reply");
        assert!(!reply.ok);
        assert!(
            reply.message.contains("maximum transfer size"),
            "{}",
            reply.message
        );
        assert!(runtime.clipboard.direct.pending_views().is_empty());
        assert!(!matches!(
            runtime.clipboard.direct.fetch_auth(peer, offer_id),
            crate::direct_send::DirectFetchAuth::Accepted { .. }
        ));
        assert!(runtime.clipboard.direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    limina_mesh::MeshMessage::DirectFileDecision { decision }
                        if decision.offer_id == offer_id
                            && !decision.accepted
                            && decision.reason.as_deref() == Some("file offer exceeds receiver size limit")
                )
        }));
    }

    #[tokio::test]
    async fn member_removal_preserves_other_inbound_sources() {
        let FakeHelper {
            handle,
            mut apply,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0x91; 16]);
        let peer_b = PeerId([0x92; 16]);
        let peer_c = PeerId([0x93; 16]);
        for (peer, epoch) in [(peer_a, 10), (peer_b, 20)] {
            runtime
                .on_lease_claim(
                    peer,
                    local.clone(),
                    hex(&peer.0),
                    epoch,
                    None,
                    0,
                    0,
                    0,
                    0,
                    false,
                )
                .await;
        }
        while apply.try_recv().is_ok() {}
        while critical.try_recv().is_ok() {}
        runtime.observe_inbound_held(
            peer_a,
            &[InputEvent {
                kind: 1,
                code: 30,
                value: 1,
            }],
        );
        runtime.observe_inbound_held(
            peer_b,
            &[InputEvent {
                kind: 1,
                code: 31,
                value: 1,
            }],
        );

        super::network::forget_local_member(runtime, peer_c).await;
        assert!(runtime.leases.inbound_for(peer_a).is_some());
        assert!(runtime.leases.inbound_for(peer_b).is_some());
        assert!(runtime.inbound_held.contains_key(&peer_a));
        assert!(runtime.inbound_held.contains_key(&peer_b));
        assert!(apply.try_recv().is_err());
        assert!(critical.try_recv().is_err());

        super::network::forget_local_member(runtime, peer_b).await;
        assert!(runtime.leases.inbound_for(peer_a).is_some());
        assert!(runtime.inbound_held.contains_key(&peer_a));
        assert!(!runtime.inbound_held.contains_key(&peer_b));
        assert!(
            critical.try_recv().is_err(),
            "removing one source must not release unrelated held keys"
        );
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("expected a targeted key release for the removed source");
        };
        assert!(batch.events.contains(&InputEvent {
            kind: 1,
            code: 31,
            value: 0,
        }));
        assert!(!batch.events.contains(&InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        }));

        super::network::forget_local_member(runtime, peer_a).await;
        assert!(runtime.inbound_held.is_empty());
        let mut saw_release_all = false;
        while let Ok(command) = critical.try_recv() {
            if matches!(command, HelperCommand::ReleaseAll) {
                saw_release_all = true;
            }
        }
        assert!(saw_release_all);
    }

    #[tokio::test]
    async fn releasing_one_inbound_lease_preserves_other_suppress_and_warp_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime.settings.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        let local = hex(&runtime.local.0);
        let peer_a = PeerId([0x94; 16]);
        let peer_b = PeerId([0x95; 16]);
        for (peer, epoch) in [(peer_a, 10), (peer_b, 20)] {
            runtime
                .on_lease_claim(
                    peer,
                    local.clone(),
                    hex(&peer.0),
                    epoch,
                    None,
                    0,
                    0,
                    0,
                    0,
                    false,
                )
                .await;
        }
        super::suppress::set_explicit(runtime, true, false);
        runtime.edge_state.warp_source = Some(peer_b);
        runtime.edge_state.warp_pending = true;
        runtime.edge_state.warp_generation = Some(1);
        runtime.edge_state.warp_epoch = Some(20);
        runtime.edge_state.deferred_pointer.push(InputEvent {
            kind: 2,
            code: 0,
            value: 1,
        });

        runtime
            .on_lease_release(peer_a, local.clone(), hex(&peer_a.0), 10, None)
            .await;
        assert!(runtime.leases.inbound_for(peer_b).is_some());
        assert!(
            runtime.edge_state.suppress.active(),
            "another active inbound lease must keep suppression intact"
        );
        assert!(runtime.edge_state.warp_pending);
        assert_eq!(runtime.edge_state.warp_source, Some(peer_b));
        assert!(!runtime.edge_state.deferred_pointer.is_empty());

        runtime
            .on_lease_release(peer_b, local.clone(), hex(&peer_b.0), 20, None)
            .await;
        assert!(!runtime.edge_state.suppress.active());
        assert!(!runtime.edge_state.warp_pending);
        assert_eq!(runtime.edge_state.warp_source, None);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn unix_sleep_rejects_new_inbound_claims_until_wake() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let peer = PeerId([0x96; 16]);
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: true,
                ack: None,
            },
        )
        .await;
        assert!(runtime.session_state.session.sleeping());
        assert!(
            !runtime
                .session_state
                .session
                .inbound_allowed(NetworkPresence::Active)
        );
        runtime
            .on_lease_claim(
                peer,
                hex(&runtime.local.0),
                hex(&peer.0),
                7,
                None,
                0,
                0,
                0,
                0,
                false,
            )
            .await;
        assert!(runtime.leases.inbound_for(peer).is_none());
        assert_eq!(
            runtime
                .last_input_reject
                .as_ref()
                .map(|(_, _, reason)| reason.as_str()),
            Some("SessionUnavailable")
        );
        runtime.seat = "limina-invalid-seat-for-test".to_owned();
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: false,
                ack: None,
            },
        )
        .await;
        assert!(!runtime.session_state.session.sleeping());
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn unix_wake_while_away_does_not_wedge_session_lockdown() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.network.network_presence = NetworkPresence::Away;
        runtime.seat = "limina-invalid-seat-for-test".to_owned();
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: true,
                ack: None,
            },
        )
        .await;
        dispatch::on_control_event(
            runtime,
            Event::PrepareForSleep {
                sleeping: false,
                ack: None,
            },
        )
        .await;
        assert!(!runtime.session_state.session.sleeping());
        assert!(
            !runtime.session_state.session.logind_lockdown,
            "sleep while away must not force logind lock-down"
        );
        assert_eq!(
            runtime.session_state.session.platform_session,
            PlatformSession::Allowed
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
    }

    #[tokio::test]
    async fn pointer_scale_update_applies_and_persists_at_supported_maximum() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    pointer_scale_milli: Some(4500),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert!((runtime.pointer_scaler.scale() - 4.5).abs() < f64::EPSILON);
        assert_eq!(
            LocalSettings::load(&runtime.settings_path)
                .expect("persisted settings")
                .pointer_scale,
            4.5
        );
    }

    #[tokio::test]
    async fn touchpad_prefs_report_and_settings_patch_configure_helper_and_status() {
        let mut fake = fake_helper();
        let helper = fake.handle;
        let mut node = test_node(Some(helper)).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        assert_eq!(
            runtime.input_telemetry.touchpad_prefs.snapshot(),
            crate::touchpad_prefs::TouchpadPrefs::default()
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    capture_linux_touchpad: Some(false),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert!(!runtime.settings.capture_linux_touchpad);
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .capture_linux_touchpad
        );
        assert_eq!(
            runtime.input_telemetry.touchpad_prefs.snapshot(),
            crate::touchpad_prefs::TouchpadPrefs {
                enabled: false,
                tap_to_click: true,
                natural_scroll: false,
            }
        );
        assert!(matches!(
            fake.critical.try_recv(),
            Ok(HelperCommand::ConfigureTouchpad {
                enabled: false,
                tap_to_click: true,
                natural_scroll: false,
            })
        ));

        dispatch::on_control_event(
            runtime,
            Event::TouchpadPrefsReported {
                tap_to_click: false,
                natural_scroll: true,
            },
        )
        .await;
        assert_eq!(
            runtime.input_telemetry.touchpad_prefs.snapshot(),
            crate::touchpad_prefs::TouchpadPrefs {
                enabled: false,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
        assert!(matches!(
            fake.critical.try_recv(),
            Ok(HelperCommand::ConfigureTouchpad {
                enabled: false,
                tap_to_click: false,
                natural_scroll: true,
            })
        ));

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    capture_linux_touchpad: Some(true),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert!(runtime.settings.capture_linux_touchpad);
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .capture_linux_touchpad
        );
        assert_eq!(
            runtime.input_telemetry.touchpad_prefs.snapshot(),
            crate::touchpad_prefs::TouchpadPrefs {
                enabled: true,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
        assert!(matches!(
            fake.critical.try_recv(),
            Ok(HelperCommand::ConfigureTouchpad {
                enabled: true,
                tap_to_click: false,
                natural_scroll: true,
            })
        ));
    }

    #[tokio::test]
    async fn reconnect_drops_stale_peer_output_revision() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let network = create_active_network(runtime, "home");
        let (peer, cert) = valid_snapshot_identity(0x97);
        add_snapshot_peer(runtime, &network, peer, cert, "peer");
        let stale = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        runtime.network.peer_outputs.insert(peer, (9, stale));
        runtime
            .on_connected(
                peer,
                "peer".to_owned(),
                network.clone(),
                "192.0.2.1:29382".parse().expect("address"),
                0,
                false,
            )
            .await;
        assert!(!runtime.network.peer_outputs.contains_key(&peer));
        let fresh = vec![OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
            scale_milli: 1250,
            seat: "seat0".to_owned(),
        }];
        runtime
            .on_remote_outputs(peer, hex(&peer.0), 1, fresh.clone())
            .await;
        let (revision, outputs) = runtime
            .network
            .peer_outputs
            .get(&peer)
            .expect("low revision accepted after reconnect");
        assert_eq!(*revision, 1);
        assert_eq!(*outputs, fresh);
    }

    #[tokio::test]
    async fn preactivated_paired_network_still_parks_the_old_mesh_network() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let previous = create_active_network(runtime, "home");
        runtime.mesh.set_network(previous.clone());
        let next = join_network(runtime, "office");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .activate(&next)
            .expect("simulate pairing install activation");
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.session_state.local_capture = true;
        runtime
            .on_peer_paired(PeerId([0x98; 16]), next.clone(), false)
            .await;
        assert_eq!(
            runtime.network.away_network.as_deref(),
            Some(previous.as_str())
        );
        assert_eq!(
            runtime.presence_events,
            vec![(None, previous.clone(), 1, true)]
        );
        assert_eq!(
            runtime.session_state.session.capture_intent,
            CaptureIntent::Off
        );
        assert_eq!(runtime.mesh.network(), next);
    }

    #[tokio::test]
    async fn concurrent_same_epoch_network_renames_converge() {
        let mut a_node = test_node(None).await;
        let mut b_node = test_node(None).await;
        allow_session(&mut a_node.runtime);
        allow_session(&mut b_node.runtime);
        let network = join_network(&mut a_node.runtime, "home");
        assert_eq!(network, join_network(&mut b_node.runtime, "home"));
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let a_cert = a_node.runtime.network.identity.tls().cert_der().to_vec();
        let b_cert = b_node.runtime.network.identity.tls().cert_der().to_vec();
        seed_runtime_members(&mut a_node.runtime, &network, &[(b, b_cert, "node-b")]);
        seed_runtime_members(&mut b_node.runtime, &network, &[(a, a_cert, "node-a")]);
        let (reply_tx, reply_rx) = oneshot::channel();
        a_node
            .runtime
            .on_network_rename(network.clone(), "Office".to_owned(), reply_tx)
            .await;
        assert!(reply_rx.await.expect("rename a").ok);
        let (reply_tx, reply_rx) = oneshot::channel();
        b_node
            .runtime
            .on_network_rename(network.clone(), "Home".to_owned(), reply_tx)
            .await;
        assert!(reply_rx.await.expect("rename b").ok);
        let (epoch_a, members_a, topology_a, removed_a) = snapshot_with_tombstones(&a_node.runtime);
        let (epoch_b, members_b, topology_b, removed_b) = snapshot_with_tombstones(&b_node.runtime);
        assert_eq!(epoch_a, epoch_b);
        super::network::apply_network_snapshot(
            &mut a_node.runtime,
            b,
            network.clone(),
            epoch_b,
            members_b,
            topology_b,
            Some("Home".to_owned()),
            removed_b,
        )
        .await;
        super::network::apply_network_snapshot(
            &mut b_node.runtime,
            a,
            network.clone(),
            epoch_a,
            members_a,
            topology_a,
            Some("Office".to_owned()),
            removed_a,
        )
        .await;
        for runtime in [&a_node.runtime, &b_node.runtime] {
            assert_eq!(
                runtime
                    .network
                    .network_state
                    .lock()
                    .expect("state")
                    .store()
                    .get(&network)
                    .map(|record| record.name.as_str()),
                Some("Office")
            );
        }
    }

    #[tokio::test]
    async fn same_epoch_tombstone_snapshot_omits_removed_peer_from_members() {
        let local_listen = free_loopback_addr();
        let network = "network-home";
        let mut node = test_node_with_network(None, network, &local_listen).await;
        let runtime = &mut node.runtime;
        assert_eq!(join_network(runtime, "home"), network);
        allow_session(runtime);
        let RemoteMesh {
            peer: peer_c,
            events: mut remote_events,
            handle: remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, network).await;
        let (peer_b, b_cert) = valid_snapshot_identity(0x99);
        let b_record = add_snapshot_peer(runtime, network, peer_b, b_cert, "peer-b");
        let local_record = PeerRecord::new_with_cert(
            runtime.local,
            "test-node",
            runtime.network.identity.tls().cert_der().to_vec(),
        )
        .expect("local record");
        let mut topology = limina_layout::Topology::empty(runtime.local, "test-node");
        topology.upsert_node(peer_b, "peer-b").expect("peer-b node");
        let epoch = runtime
            .network
            .network_state
            .lock()
            .expect("network state mutex")
            .store()
            .get(network)
            .map(|record| record.membership_epoch)
            .unwrap_or(1);
        super::network::apply_network_snapshot(
            runtime,
            peer_b,
            network.to_owned(),
            epoch,
            vec![member_info(&local_record), member_info(&b_record)],
            Some(topology.announcement()),
            Some("home".to_owned()),
            vec![peer_c],
        )
        .await;
        let snapshot = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::NetworkSnapshot {
                                members,
                                removed_members,
                                ..
                            },
                        ..
                    }) => return (members, removed_members),
                    Some(_) => {}
                    None => panic!("remote mesh event channel closed"),
                }
            }
        })
        .await
        .expect("tombstone snapshot delivery timeout");
        assert!(snapshot.1.contains(&peer_c));
        assert!(
            !snapshot
                .0
                .iter()
                .any(|member| member.peer_id == hex(&peer_c.0)),
            "removed peer must not remain in snapshot members"
        );
        drop(remote_mesh);
        let _ = runtime;
    }
    #[tokio::test]
    async fn barrier_cancel_releases_reply_and_resets_helper_latch() {
        let FakeHelper {
            handle,
            apply: _,
            critical,
            warp: _,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let (reply, reply_rx) = oneshot::channel();
        runtime.edge_state.pending_push = Some(PendingPush {
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply,
            push: EdgePush::begin(Side::Right, 60, 0, Instant::now()),
            helper_edge: true,
        });
        runtime.edge_state.push_tracking_armed = true;
        runtime.cancel_pending_push(Reply::coded(ReplyCode::EdgeDwellCancelled, "test cancel"));
        let reply = reply_rx.await.expect("held reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeDwellCancelled));
        let mut disarmed = false;
        let mut reset = false;
        while let Ok(command) = critical.try_recv() {
            match command {
                HelperCommand::PushTrack(false) => disarmed = true,
                HelperCommand::ApplyNow(batch) if batch.events.is_empty() => reset = true,
                _ => {}
            }
        }
        assert!(disarmed, "cancel must disarm raw tracking");
        assert!(reset, "helper-origin cancel must reset the edge latch");
        assert!(!runtime.edge_state.push_tracking_armed);
    }

    #[tokio::test]
    async fn barrier_button_release_resets_a_held_helper_edge() {
        let FakeHelper {
            handle,
            apply: _,
            critical,
            warp: _,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime.edge_state.helper_edge_held = true;
        runtime.on_local_pointer_buttons(0);
        assert!(!runtime.edge_state.helper_edge_held);
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::ApplyNow(batch)) if batch.events.is_empty()
        ));
    }

    #[tokio::test]
    async fn barrier_inward_delta_cancels_the_held_attempt() {
        let FakeHelper {
            handle,
            apply: _,
            critical,
            warp: _,
        } = fake_helper();
        let mut critical = critical;
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let (reply, reply_rx) = oneshot::channel();
        runtime.edge_state.pending_push = Some(PendingPush {
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply,
            push: EdgePush::begin(Side::Right, 60, 0, Instant::now()),
            helper_edge: true,
        });
        runtime.edge_state.push_tracking_armed = true;
        runtime.on_local_pointer_delta(30, 0).await;
        assert!(runtime.edge_state.pending_push.is_some());
        runtime.on_local_pointer_delta(-12, 0).await;
        let reply = reply_rx.await.expect("cancelled reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeDwellCancelled));
        assert!(runtime.edge_state.pending_push.is_none());
        let mut reset = false;
        while let Ok(command) = critical.try_recv() {
            if matches!(command, HelperCommand::ApplyNow(batch) if batch.events.is_empty()) {
                reset = true;
            }
        }
        assert!(reset);
    }

    fn install_push_calibration(
        runtime: &mut Runtime,
        target: PeerId,
        source: OutputAnnounce,
        remote: OutputAnnounce,
        range: [f64; 4],
    ) {
        let [u0, u1, v0, v1] = range;
        configure_return_geometry(runtime, target, source.clone(), remote.clone(), 1000, 0);
        let local = runtime.local;
        let network_id = runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .active()
            .expect("active network")
            .to_owned();
        let seam = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: Side::Right,
            },
            limina_layout::SeamEnd {
                peer: target,
                output: 0,
                side: Side::Left,
            },
        );
        let local_first = seam.first.peer == local;
        let (first, second) = if local_first {
            (&source, &remote)
        } else {
            (&remote, &source)
        };
        let geometry = limina_layout::GeometryFingerprint::new(network_id, first, second);
        let (u0, u1, v0, v1) = if local_first {
            (u0, u1, v0, v1)
        } else {
            (v0, v1, u0, u1)
        };
        let calibration = limina_proto::SeamCalibration::new(seam, geometry, u0, u1, v0, v1)
            .expect("calibration");
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(target, "remote").expect("target node");
        topology
            .set_position(local, target, 1000, 0)
            .expect("target position");
        let announcement = topology
            .set_calibration(local, calibration)
            .expect("calibrated topology");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .replace_topology(announcement)
            .expect("replace topology");
    }

    #[tokio::test]
    async fn local_push_commits_with_the_latest_edge_position_after_calibration() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "push-coordinates", &local_listen).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("push-coordinates")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer: target,
            events: mut remote_events,
            handle: _remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "push-coordinates").await;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.network.connected.insert(target);
        let source = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        let remote = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        install_push_calibration(
            runtime,
            target,
            source,
            remote,
            [100.0, 900.0, 200.0, 800.0],
        );
        let (reply, mut reply_rx) = oneshot::channel();
        runtime.edge_state.pending_push = Some(PendingPush {
            output: 0,
            side: Side::Right,
            along: 50,
            position: Some(50),
            reply,
            push: EdgePush::begin(Side::Right, 120, 0, Instant::now()),
            helper_edge: false,
        });
        runtime.edge_state.push_tracking_armed = true;

        runtime.on_local_pointer_delta(30, 100).await;
        crate::edge_position::on_edge_position(
            &mut runtime.edge_state,
            0,
            Side::Right,
            700,
            Some(700),
        );
        assert_eq!(
            runtime
                .edge_state
                .pending_push
                .as_ref()
                .map(|pending| (pending.along, pending.position)),
            Some((700, Some(700)))
        );
        runtime.on_local_pointer_delta(150, 20).await;

        assert!(
            runtime.pending_lease.is_some(),
            "the updated 700px coordinate is inside the calibrated range"
        );
        assert!(
            reply_rx.try_recv().is_err(),
            "the accepted edge keeps its bridge reply until target ack"
        );
        let claim = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeaseClaim {
                                along, global_y, ..
                            },
                        ..
                    }) => return (along, global_y),
                    Some(_) => {}
                    None => panic!("remote mesh channel closed"),
                }
            }
        })
        .await
        .expect("lease claim reaches the peer");
        assert_eq!(
            claim,
            (650, 650),
            "source y=700 maps to target y=650 through the calibration"
        );
    }

    #[tokio::test]
    async fn local_push_rejects_a_final_coordinate_inside_the_protected_interval() {
        let target = PeerId([0xc2; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("push-protected")
            .expect("active network");
        runtime.network.sync_active_network();
        runtime.network.connected.insert(target);
        let source = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        let remote = OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        };
        install_push_calibration(
            runtime,
            target,
            source,
            remote,
            [100.0, 900.0, 200.0, 800.0],
        );
        let (reply, reply_rx) = oneshot::channel();
        runtime.edge_state.pending_push = Some(PendingPush {
            output: 0,
            side: Side::Right,
            along: 700,
            position: Some(700),
            reply,
            push: EdgePush::begin(Side::Right, 120, 0, Instant::now()),
            helper_edge: false,
        });
        runtime.edge_state.push_tracking_armed = true;

        runtime.on_local_pointer_delta(30, 100).await;
        crate::edge_position::on_edge_position(
            &mut runtime.edge_state,
            0,
            Side::Right,
            950,
            Some(950),
        );
        runtime.on_local_pointer_delta(150, 20).await;

        assert!(
            runtime.pending_lease.is_none(),
            "the final 950px coordinate is protected even though 700px was not"
        );
        let reply = reply_rx.await.expect("rejected edge reply");
        assert_eq!(reply.code, Some(ReplyCode::NoPeerOnEdge));
    }

    #[tokio::test]
    async fn local_push_rejects_a_final_coordinate_inside_the_corner_deadzone() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                Vec::new(),
            )
            .expect("layout");
        let (reply, reply_rx) = oneshot::channel();
        runtime.edge_state.pending_push = Some(PendingPush {
            output: 0,
            side: Side::Right,
            along: 500,
            position: Some(500),
            reply,
            push: EdgePush::begin(Side::Right, 120, 0, Instant::now()),
            helper_edge: false,
        });
        runtime.edge_state.push_tracking_armed = true;

        runtime.on_local_pointer_delta(30, 0).await;
        crate::edge_position::on_edge_position(
            &mut runtime.edge_state,
            0,
            Side::Right,
            10,
            Some(10),
        );
        runtime.on_local_pointer_delta(150, 0).await;

        assert!(runtime.pending_lease.is_none());
        let reply = reply_rx.await.expect("deadzone reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeDeadzone));
    }

    #[tokio::test]
    async fn edge_position_updates_remote_push_and_dwell_coordinates() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let (dwell_reply, _dwell_rx) = oneshot::channel();
        runtime.edge_state.pending_edge = Some(PendingEdge {
            token: 3,
            output: 0,
            side: Side::Right,
            along: 300,
            position: Some(300),
            reply: dwell_reply,
            helper_edge: false,
        });
        let source = PeerId([0xa1; 16]);
        let (remote_reply, _remote_rx) = oneshot::channel();
        runtime.edge_state.pending_remote_push = Some(PendingRemotePush {
            output: 0,
            side: Side::Right,
            along: 200,
            position: Some(200),
            reply: remote_reply,
            push: EdgePush::begin(Side::Right, 60, 0, Instant::now()),
            source,
            epoch: 7,
            helper_edge: false,
        });

        crate::edge_position::on_edge_position(
            &mut runtime.edge_state,
            0,
            Side::Left,
            100,
            Some(100),
        );
        assert_eq!(
            runtime
                .edge_state
                .pending_edge
                .as_ref()
                .map(|pending| (pending.along, pending.position)),
            Some((300, Some(300)))
        );
        assert_eq!(
            runtime
                .edge_state
                .pending_remote_push
                .as_ref()
                .map(|pending| (pending.along, pending.position)),
            Some((200, Some(200)))
        );

        dispatch::on_control_event(
            runtime,
            Event::EdgePosition {
                output: 0,
                side: Side::Right,
                along: 750,
                position: Some(750),
            },
        )
        .await;
        assert_eq!(
            runtime
                .edge_state
                .pending_edge
                .as_ref()
                .map(|pending| (pending.along, pending.position)),
            Some((750, Some(750)))
        );
        assert_eq!(
            runtime
                .edge_state
                .pending_remote_push
                .as_ref()
                .map(|pending| (pending.along, pending.position)),
            Some((750, Some(750)))
        );
    }

    #[tokio::test]
    async fn global_close_requires_the_opener_and_clears_a_cancel() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-close");
        let opener = runtime.local;
        let intruder = PeerId([0x44; 16]);
        let session = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: 1,
            counter: 7,
        };
        runtime
            .on_global_open(opener, network.clone(), session)
            .await;
        assert_eq!(runtime.calibration.session_opened_by(), Some(opener));
        runtime
            .on_global_close(
                intruder,
                network.clone(),
                session,
                limina_mesh::CalibrationCloseAction::Cancel,
                limina_mesh::CalibrationClosePhase::Cancelled,
                None,
                None,
            )
            .await;
        assert_eq!(
            runtime.calibration.session_opened_by(),
            Some(opener),
            "a non-opener terminal close must not end the session"
        );
        runtime
            .on_global_close(
                opener,
                network,
                session,
                limina_mesh::CalibrationCloseAction::Cancel,
                limina_mesh::CalibrationClosePhase::Cancelled,
                None,
                None,
            )
            .await;
        assert_eq!(runtime.calibration.session_opened_by(), None);
    }

    #[tokio::test]
    async fn failed_save_keeps_the_session_and_publishes_an_error() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-fail");
        let opener = runtime.local;
        let session = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: 1,
            counter: 9,
        };
        runtime
            .on_global_open(opener, network.clone(), session)
            .await;
        runtime
            .on_global_close(
                opener,
                network,
                session,
                limina_mesh::CalibrationCloseAction::Save,
                limina_mesh::CalibrationClosePhase::Failed,
                None,
                Some(limina_mesh::CalibrationCloseError::Conflict),
            )
            .await;
        assert_eq!(runtime.calibration.session_opened_by(), Some(opener));
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_error
                .is_some()
        );
    }

    #[tokio::test]
    async fn concurrent_openers_converge_on_the_higher_boot() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-open");
        let first = PeerId([1; 16]);
        let second = PeerId([2; 16]);
        let low = limina_mesh::CalibrationSessionId {
            opened_by: first,
            boot: 10,
            counter: 1,
        };
        let high = limina_mesh::CalibrationSessionId {
            opened_by: second,
            boot: 11,
            counter: 1,
        };
        runtime.on_global_open(first, network.clone(), low).await;
        runtime.on_global_open(second, network, high).await;
        assert_eq!(runtime.calibration.session_opened_by(), Some(second));
    }

    #[tokio::test]
    async fn invalid_open_with_huge_boot_does_not_close_the_active_session() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-open-close-race");
        let opener = PeerId([0x61; 16]);
        let valid = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: 10,
            counter: 5,
        };
        runtime.on_global_open(opener, network.clone(), valid).await;
        assert_eq!(runtime.calibration.session_opened_by(), Some(opener));
        let invalid = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: u64::MAX,
            counter: 0,
        };
        runtime.on_global_open(opener, network, invalid).await;
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .map(|session| session.session_id),
            Some(5),
            "an invalid replacement open must leave the current session intact"
        );
    }
    #[tokio::test]
    async fn non_opener_draft_is_canonicalized_and_published() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-draft");
        let local = runtime.local;
        let remote = PeerId([0x44; 16]);
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(remote, "peer").expect("remote");
        let announce = topology
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .expect("edge");
        runtime
            .network
            .network_state
            .lock()
            .expect("network")
            .replace_topology(announce)
            .expect("topology");
        runtime.network.connected.insert(remote);
        let session = limina_mesh::CalibrationSessionId {
            opened_by: local,
            boot: 1,
            counter: 11,
        };
        runtime
            .on_global_open(local, network.clone(), session)
            .await;
        let seam = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: remote,
                output: 0,
                side: limina_proto::Side::Left,
            },
        );
        runtime
            .on_global_draft(calibration::GlobalDraft {
                peer: remote,
                network,
                session,
                seq: 1,
                owner: remote,
                seam: seam.clone(),
                u0: 100,
                u1: 900,
                v0: 100,
                v1: 900,
                active: true,
            })
            .await;
        let session_view = runtime
            .shared_status
            .lock()
            .expect("status")
            .calibration_session
            .clone()
            .expect("calibration session");
        assert_eq!(session_view.session_id, 11);
        let draft = session_view
            .drafts
            .iter()
            .find(|draft| draft.seam_key == seam)
            .expect("seeded seam draft");
        let expected = if seam.first.peer == remote {
            (100, 900, 0, 1000)
        } else {
            (0, 1000, 100, 900)
        };
        assert_eq!((draft.u0, draft.u1, draft.v0, draft.v1), expected);
    }

    #[tokio::test]
    async fn sub_pixel_minimum_draft_span_is_rejected_without_mutation() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-min-span");
        let local = runtime.local;
        let remote = PeerId([0x45; 16]);
        let mut topology = limina_layout::Topology::empty(local, "test-node");
        topology.upsert_node(remote, "peer").expect("remote");
        let announce = topology
            .set_edge(local, local, limina_proto::Side::Right, remote)
            .expect("edge");
        runtime
            .network
            .network_state
            .lock()
            .expect("network")
            .replace_topology(announce)
            .expect("topology");
        runtime.network.connected.insert(remote);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 768,
                    scale_milli: 1000,
                    seat: "seat-local".to_owned(),
                }],
                Vec::new(),
            )
            .expect("local output");
        runtime.network.peer_outputs.insert(
            remote,
            (
                1,
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 1000,
                    y: 0,
                    width: 1000,
                    height: 768,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            ),
        );
        let session = limina_mesh::CalibrationSessionId {
            opened_by: local,
            boot: 1,
            counter: 15,
        };
        runtime
            .on_global_open(local, network.clone(), session)
            .await;
        let seam = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: limina_proto::Side::Right,
            },
            limina_layout::SeamEnd {
                peer: remote,
                output: 0,
                side: limina_proto::Side::Left,
            },
        );
        runtime
            .on_global_draft(calibration::GlobalDraft {
                peer: remote,
                network,
                session,
                seq: 1,
                owner: remote,
                seam: seam.clone(),
                u0: 0,
                u1: 104,
                v0: 0,
                v1: 104,
                active: true,
            })
            .await;
        let session_view = runtime
            .shared_status
            .lock()
            .expect("status")
            .calibration_session
            .clone()
            .expect("calibration session");
        let draft = session_view
            .drafts
            .iter()
            .find(|draft| draft.seam_key == seam)
            .expect("seeded seam draft");
        assert_eq!(
            (draft.u0, draft.u1, draft.v0, draft.v1),
            (0, 1000, 0, 1000),
            "a range below the 80 px minimum must not enter the session table"
        );
    }

    #[tokio::test]
    async fn pointer_relay_requires_the_opener_and_known_output() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-pointer");
        let local = runtime.local;
        let remote = PeerId([0x55; 16]);
        let session = limina_mesh::CalibrationSessionId {
            opened_by: local,
            boot: 1,
            counter: 12,
        };
        runtime
            .on_global_open(local, network.clone(), session)
            .await;
        runtime.network.peer_outputs.insert(
            remote,
            (
                1,
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            ),
        );
        runtime
            .on_global_pointer(
                remote,
                network.clone(),
                session,
                remote,
                1,
                0,
                500,
                500,
                true,
            )
            .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .and_then(|session| session.pointer.as_ref())
                .is_some()
        );
        runtime
            .on_global_pointer(remote, network, session, local, 2, 0, 500, 500, true)
            .await;
        assert_ne!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .and_then(|session| session.pointer.as_ref())
                .map(|pointer| pointer.seq),
            Some(2),
            "a peer cannot spoof another owner's pointer"
        );
    }

    #[tokio::test]
    async fn non_opener_applies_only_newer_global_pointer_orders() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-pointer-order");
        let opener = PeerId([0x62; 16]);
        let session = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: 1,
            counter: 21,
        };
        runtime
            .on_global_open(opener, network.clone(), session)
            .await;
        runtime.network.peer_outputs.insert(
            opener,
            (
                1,
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
            ),
        );
        runtime
            .on_global_pointer(
                opener,
                network.clone(),
                session,
                opener,
                7,
                0,
                400,
                600,
                true,
            )
            .await;
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .and_then(|session| session.pointer.as_ref())
                .map(|pointer| pointer.seq),
            Some(7)
        );
        runtime
            .on_global_pointer(opener, network, session, opener, 6, 0, 900, 900, true)
            .await;
        let pointer = runtime
            .shared_status
            .lock()
            .expect("status")
            .calibration_session
            .as_ref()
            .and_then(|session| session.pointer.clone())
            .expect("pointer");
        assert_eq!(pointer.seq, 7);
        assert_eq!((pointer.x_norm, pointer.y_norm), (400, 600));
    }
    #[test]
    fn peer_scroll_settings_patch_validates_normalizes_and_rejects_invalid() {
        let peer = "0a".repeat(16);
        let upper = "0A".repeat(16);
        let patch = SettingsPatch {
            peer_scroll_scales: Some(std::collections::BTreeMap::from([(upper.clone(), 1250)])),
            peer_natural_scroll: Some(std::collections::BTreeMap::from([(upper, true)])),
            ..SettingsPatch::default()
        };
        let (settings, _) =
            apply_settings_patch(LocalSettings::default(), &patch).expect("valid scroll settings");
        assert_eq!(
            settings.peer_scroll_scales,
            std::collections::BTreeMap::from([(peer.clone(), 1250)])
        );
        assert_eq!(
            settings.peer_natural_scroll,
            std::collections::BTreeMap::from([(peer.clone(), true)])
        );
        for milli in [0, 199, 5001] {
            let invalid = SettingsPatch {
                peer_scroll_scales: Some(std::collections::BTreeMap::from([(peer.clone(), milli)])),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &invalid).is_err(),
                "scroll scale {milli} must be rejected"
            );
        }
        for bad_peer in ["not-a-peer".to_owned(), "0a".repeat(15), "0g".repeat(16)] {
            let invalid = SettingsPatch {
                peer_scroll_scales: Some(std::collections::BTreeMap::from([(
                    bad_peer.clone(),
                    1000,
                )])),
                ..SettingsPatch::default()
            };
            assert!(
                apply_settings_patch(LocalSettings::default(), &invalid).is_err(),
                "scroll scale key {bad_peer} must be rejected"
            );
            let invalid = SettingsPatch {
                peer_natural_scroll: Some(std::collections::BTreeMap::from([(bad_peer, true)])),
                ..SettingsPatch::default()
            };
            assert!(apply_settings_patch(LocalSettings::default(), &invalid).is_err());
        }
    }

    #[tokio::test]
    async fn scroll_scale_update_persists_projects_status_and_resets_scaler() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let target = PeerId([0x71; 16]);
        let peer = hex(&target.0);
        let mut warm = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, target, 1, &mut warm);
        assert_eq!(runtime.input_telemetry.scroll_owner, Some((target, 1)));

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    peer_scroll_scales: Some(std::collections::BTreeMap::from([(
                        peer.clone(),
                        1250,
                    )])),
                    peer_natural_scroll: Some(std::collections::BTreeMap::from([(
                        peer.clone(),
                        true,
                    )])),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert_eq!(runtime.input_telemetry.scroll_owner, None);
        assert_eq!(runtime.settings.peer_scroll_scales.get(&peer), Some(&1250));
        assert_eq!(runtime.settings.peer_natural_scroll.get(&peer), Some(&true));
        let persisted = LocalSettings::load(&runtime.settings_path).expect("persisted settings");
        assert_eq!(persisted.peer_scroll_scales.get(&peer), Some(&1250));
        assert_eq!(persisted.peer_natural_scroll.get(&peer), Some(&true));
        let status = runtime.shared_status.lock().expect("status mutex");
        assert_eq!(status.peer_scroll_scales.get(&peer), Some(&1250));
        assert_eq!(status.peer_natural_scroll.get(&peer), Some(&true));
    }

    #[tokio::test]
    async fn outbound_scroll_scales_inverts_and_resets_across_targets_and_leases() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target_a = PeerId([0x72; 16]);
        let target_b = PeerId([0x73; 16]);
        runtime
            .settings
            .peer_scroll_scales
            .insert(hex(&target_a.0), 1500);
        runtime
            .settings
            .peer_scroll_scales
            .insert(hex(&target_b.0), 2000);
        runtime
            .settings
            .peer_natural_scroll
            .insert(hex(&target_b.0), true);

        let mut first = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, target_a, 1, &mut first);
        assert_eq!(first[0].value, 1);
        let mut second = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, target_a, 1, &mut second);
        assert_eq!(second[0].value, 2, "residual accumulates for the owner");

        let mut inverted = vec![rel_event(11, 120)];
        super::input::scale_outbound_scroll(runtime, target_b, 2, &mut inverted);
        assert_eq!(inverted.len(), 2);
        assert_eq!((inverted[0].code, inverted[0].value), (11, -240));
        assert_eq!((inverted[1].code, inverted[1].value), (8, -2));
        assert_eq!(runtime.input_telemetry.scroll_owner, Some((target_b, 2)));

        runtime.stop_outbound().await;
        assert_eq!(runtime.input_telemetry.scroll_owner, None);
        let mut fresh = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, target_a, 1, &mut fresh);
        assert_eq!(fresh[0].value, 1, "lease reset must drop stale residual");
    }

    #[tokio::test]
    async fn outbound_scroll_applies_once_on_reliable_send_and_handoff_replay() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0x74; 16]);
        manual_ready(runtime, target);
        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);
        runtime
            .settings
            .peer_scroll_scales
            .insert(hex(&target.0), 1500);

        runtime.on_input_event(rel_event(11, 1)).await;
        runtime.on_input_event(syn_event()).await;
        assert_eq!(runtime.input_telemetry.scroll_owner, Some((target, epoch)));
        let mut next = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, target, epoch, &mut next);
        assert_eq!(
            next[0].value, 2,
            "reliable send must scale the wheel frame exactly once"
        );

        let next_target = PeerId([0x75; 16]);
        let next_epoch = epoch + 1;
        runtime
            .settings
            .peer_scroll_scales
            .insert(hex(&next_target.0), 1500);
        runtime
            .send_handoff_batch(next_target, next_epoch, vec![rel_event(11, 1), syn_event()])
            .await;
        assert_eq!(
            runtime.input_telemetry.scroll_owner,
            Some((next_target, next_epoch))
        );
        let mut after = vec![rel_event(11, 1)];
        super::input::scale_outbound_scroll(runtime, next_target, next_epoch, &mut after);
        assert_eq!(
            after[0].value, 2,
            "handoff replay must scale buffered frames once under the new target"
        );
    }

    #[tokio::test]
    async fn per_peer_pointer_scale_overrides_only_its_source() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let source = PeerId([0x77; 16]);
        let other = PeerId([0x78; 16]);
        runtime
            .settings
            .peer_pointer_scales
            .insert(hex(&source.0), 2000);
        let mut events = vec![InputEvent {
            kind: 2,
            code: 0,
            value: 10,
        }];
        runtime.apply_peer_pointer_scale(source, &mut events);
        assert_eq!(events[0].value, 20);
        let mut untouched = vec![InputEvent {
            kind: 2,
            code: 0,
            value: 10,
        }];
        runtime.apply_peer_pointer_scale(other, &mut untouched);
        assert_eq!(untouched[0].value, 10);
    }

    #[tokio::test]
    async fn source_owned_pointer_policy_overrides_receiver_scale() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let source = PeerId([0x79; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, now, LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.edge_state.set_inbound_policy(
            source,
            7,
            PointerLeasePolicy {
                pointer_scale_milli: Some(500),
                ..PointerLeasePolicy::default()
            },
        );
        runtime
            .settings
            .peer_pointer_scales
            .insert(hex(&source.0), 2000);
        let mut events = vec![InputEvent {
            kind: 2,
            code: 0,
            value: 10,
        }];
        runtime.apply_peer_pointer_scale(source, &mut events);
        assert_eq!(events[0].value, 5);
    }

    #[tokio::test]
    async fn continuous_typing_preserves_earliest_pending_ack_deadline() {
        let target = PeerId([0xca; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        manual_ready(runtime, target);
        let reply_rx = operate(runtime, target).await;
        let epoch = runtime.pending_lease.as_ref().expect("pending claim").epoch;
        runtime
            .on_lease_ack(target, hex(&target.0), hex(&runtime.local.0), epoch)
            .await;
        assert!(reply_rx.await.expect("ack reply").ok);

        runtime.note_outbound_input(target, epoch, 1);
        let first = runtime.pending_input_ack.as_ref().expect("pending ack");
        let (first_seq, first_deadline) = (first.seq, first.deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
        runtime.note_outbound_input(target, epoch, 9);
        let pending = runtime.pending_input_ack.as_ref().expect("pending ack");
        assert_eq!(pending.seq, first_seq);
        assert_eq!(pending.deadline, first_deadline);
    }

    #[tokio::test]
    async fn remote_push_tolerates_jitter_and_actions_on_crossing() {
        let source = PeerId([0x91; 16]);
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime.edge_state.pending_remote_push = Some(PendingRemotePush {
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply: reply_tx,
            push: EdgePush::begin(Side::Right, 60, 0, Instant::now()),
            source,
            epoch: 7,
            helper_edge: false,
        });
        let rel = |value| InputEvent {
            kind: 2,
            code: 0,
            value,
        };
        assert!(
            !runtime
                .observe_remote_push_motion(source, 7, &[rel(30)])
                .await
        );
        assert!(
            !runtime
                .observe_remote_push_motion(source, 7, &[rel(-1)])
                .await
        );
        assert!(runtime.edge_state.pending_remote_push.is_some());
        assert!(
            runtime
                .observe_remote_push_motion(source, 7, &[rel(40)])
                .await
        );
        assert!(runtime.edge_state.pending_remote_push.is_none());
        assert!(reply_rx.await.is_ok(), "held edge reply must be answered");
    }

    #[tokio::test]
    async fn calibration_three_nodes_sync_seed_first_edit_and_close() {
        let (mut a_node, mut b_node, mut c_node, network) =
            three_connected_nodes("cal-three").await;
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let c = c_node.runtime.local;
        let seam_ab = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: a,
                output: 0,
                side: Side::Right,
            },
            limina_layout::SeamEnd {
                peer: b,
                output: 0,
                side: Side::Left,
            },
        );
        let mut topology = limina_layout::Topology::empty(a, "node-a");
        topology.upsert_node(b, "node-b").expect("b node");
        topology.upsert_node(c, "node-c").expect("c node");
        topology.set_position(a, b, 1920, 0).expect("b position");
        topology.set_position(a, c, 3840, 0).expect("c position");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        let shared = topology.announcement();
        for node in [&mut a_node, &mut b_node, &mut c_node] {
            node.runtime
                .network
                .network_state
                .lock()
                .expect("network state")
                .replace_topology(shared.clone())
                .expect("shared topology");
        }
        let first = limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-a".to_owned(),
        };
        let second = limina_proto::OutputAnnounce {
            id: 0,
            x: 1000,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat-b".to_owned(),
        };
        let b_first = seam_ab.first.peer == b;
        let geometry = if b_first {
            limina_layout::GeometryFingerprint::new(network.clone(), &second, &first)
        } else {
            limina_layout::GeometryFingerprint::new(network.clone(), &first, &second)
        };
        let (u0, u1, v0, v1) = if b_first {
            (250.0, 750.0, 100.0, 900.0)
        } else {
            (100.0, 900.0, 250.0, 750.0)
        };
        let saved = limina_layout::SeamCalibration::new(seam_ab.clone(), geometry, u0, u1, v0, v1)
            .expect("saved calibration");
        a_node
            .runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(vec![first.clone()], Vec::new())
            .expect("a outputs");
        a_node
            .runtime
            .network
            .peer_outputs
            .insert(b, (1, vec![second.clone()]));
        let mut a_topology = topology.clone();
        let a_announce = a_topology
            .set_calibration(a, saved)
            .expect("saved alignment");
        a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .replace_topology(a_announce)
            .expect("a topology");
        dispatch::on_control_event(&mut a_node.runtime, Event::CalibrationOpen { session: 7 })
            .await;
        let draft = |runtime: &Runtime, seam: &limina_layout::SeamKey| {
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .and_then(|session| {
                    session
                        .drafts
                        .iter()
                        .find(|draft| &draft.seam_key == seam)
                        .map(|draft| (draft.u0, draft.u1, draft.v0, draft.v1, draft.seq))
                })
        };
        let seeded = if b_first {
            (250, 750, 100, 900, 0)
        } else {
            (100, 900, 250, 750, 0)
        };
        let edited_ab = if b_first {
            (200, 800, 100, 900, 0)
        } else {
            (100, 900, 200, 800, 0)
        };
        let edited_bc = if b_first {
            (200, 800, 100, 900, 1)
        } else {
            (100, 900, 200, 800, 1)
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let applied = draft(&a_node.runtime, &seam_ab) == Some(seeded)
                && draft(&b_node.runtime, &seam_ab) == Some(seeded)
                && draft(&c_node.runtime, &seam_ab) == Some(seeded);
            if applied {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "seed snapshot did not apply with revision 0: a={:?} b={:?} c={:?}",
                draft(&a_node.runtime, &seam_ab),
                draft(&b_node.runtime, &seam_ab),
                draft(&c_node.runtime, &seam_ab)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dispatch::on_control_event(
            &mut b_node.runtime,
            Event::CalibrationDraft {
                session: 7,
                seam: seam_ab.clone(),
                start: 200,
                end: 800,
                revision: 1,
            },
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let edited = draft(&a_node.runtime, &seam_ab) == Some(edited_ab)
                && draft(&b_node.runtime, &seam_ab) == Some(edited_bc)
                && draft(&c_node.runtime, &seam_ab) == Some(edited_bc);
            if edited {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "first revision=1 edit did not sync: a={:?} b={:?} c={:?}",
                draft(&a_node.runtime, &seam_ab),
                draft(&b_node.runtime, &seam_ab),
                draft(&c_node.runtime, &seam_ab)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dispatch::on_control_event(
            &mut c_node.runtime,
            Event::CalibrationAction {
                session: 7,
                action: "cancel".to_owned(),
            },
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let closed = [&a_node.runtime, &b_node.runtime, &c_node.runtime]
                .into_iter()
                .all(|runtime| runtime.calibration.session_opened_by().is_none());
            if closed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "calibration close did not converge"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn calibration_seam_failover_survives_middle_disconnect_and_reconnect() {
        let (mut a_node, mut b_node, mut c_node, network) =
            three_connected_nodes("cal-failover").await;
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let c = c_node.runtime.local;
        let records: Vec<_> = {
            let store = a_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store");
            store
                .iter_network(&network)
                .filter(|record| record.peer_id == b || record.peer_id == c)
                .cloned()
                .collect()
        };
        {
            let mut store = b_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store");
            for record in records.iter().filter(|record| record.peer_id == c) {
                store.upsert(record.clone()).expect("b-c member record");
            }
        }
        {
            let mut store = c_node
                .runtime
                .network
                .peer_store
                .lock()
                .expect("peer store");
            for record in records.iter().filter(|record| record.peer_id == b) {
                store.upsert(record.clone()).expect("c-b member record");
            }
        }
        let quiet_deadline = Instant::now() + Duration::from_secs(1);
        let mut empty_polls = 0;
        while empty_polls < 5 && Instant::now() < quiet_deadline {
            let mut drained = false;
            for runtime in [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ] {
                while runtime.mesh_rx.try_recv().is_ok() {
                    drained = true;
                }
            }
            empty_polls = if drained { 0 } else { empty_polls + 1 };
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let output = |seat: &str| limina_proto::OutputAnnounce {
            id: 0,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: seat.to_owned(),
        };
        let out_a = output("seat-a");
        let out_b = output("seat-b");
        let out_c = output("seat-c");
        for (runtime, local_output) in [
            (&mut a_node.runtime, out_a.clone()),
            (&mut b_node.runtime, out_b.clone()),
            (&mut c_node.runtime, out_c.clone()),
        ] {
            runtime
                .network
                .layout
                .lock()
                .expect("layout")
                .set(vec![local_output], Vec::new())
                .expect("local outputs");
        }
        a_node
            .runtime
            .network
            .peer_outputs
            .insert(b, (1, vec![out_b.clone()]));
        a_node
            .runtime
            .network
            .peer_outputs
            .insert(c, (1, vec![out_c.clone()]));
        b_node
            .runtime
            .network
            .peer_outputs
            .insert(a, (1, vec![out_a.clone()]));
        b_node
            .runtime
            .network
            .peer_outputs
            .insert(c, (1, vec![out_c.clone()]));
        c_node
            .runtime
            .network
            .peer_outputs
            .insert(a, (1, vec![out_a.clone()]));
        c_node
            .runtime
            .network
            .peer_outputs
            .insert(b, (1, vec![out_b.clone()]));
        c_node.runtime.network.connected.insert(b);

        let mut topology = limina_layout::Topology::empty(a, "node-a");
        topology.upsert_node(b, "node-b").expect("b node");
        topology.upsert_node(c, "node-c").expect("c node");
        topology.set_position(a, a, 0, 0).expect("a position");
        topology.set_position(a, b, 1000, 0).expect("b position");
        topology.set_position(a, c, 2000, 0).expect("c position");
        topology.set_edge(a, a, Side::Right, b).expect("a-b edge");
        topology.set_edge(a, b, Side::Right, c).expect("b-c edge");
        let shared = topology.announcement();
        for runtime in [
            &mut a_node.runtime,
            &mut b_node.runtime,
            &mut c_node.runtime,
        ] {
            runtime
                .network
                .network_state
                .lock()
                .expect("network state")
                .replace_topology(shared.clone())
                .expect("shared topology");
            sync_layout_from_topology(&runtime.network, &runtime.shared_status);
        }
        let seam_key = |first: PeerId, second: PeerId| {
            limina_layout::SeamKey::new(
                limina_layout::SeamEnd {
                    peer: first,
                    output: 0,
                    side: Side::Right,
                },
                limina_layout::SeamEnd {
                    peer: second,
                    output: 0,
                    side: Side::Left,
                },
            )
        };
        let seam_ab = seam_key(a, b);
        let seam_bc = seam_key(b, c);
        let seam_ac = seam_key(a, c);

        dispatch::on_control_event(&mut a_node.runtime, Event::CalibrationOpen { session: 1 })
            .await;
        assert!(
            a_node.runtime.calibration.session_opened_by().is_some(),
            "opener calibration session did not start: connected={:?} layout={:?}",
            a_node.runtime.network.connected,
            a_node
                .runtime
                .network
                .layout
                .lock()
                .expect("layout")
                .edges()
        );
        assert!(
            a_node
                .runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .is_some_and(|session| session.drafts.len() == 2),
            "opener calibration drafts were not seeded: {:?}",
            a_node
                .runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
        );
        dispatch::on_control_event(
            &mut a_node.runtime,
            Event::CalibrationAction {
                session: 1,
                action: "save".to_owned(),
            },
        )
        .await;
        let calibration_count = |runtime: &Runtime| {
            runtime
                .network
                .network_state
                .lock()
                .expect("network state")
                .topology()
                .map_or(0, |topology| topology.calibrations().len())
        };
        assert_eq!(
            calibration_count(&a_node.runtime),
            2,
            "opener calibration save did not commit: error={:?}",
            a_node
                .runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_error
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let closed = [&a_node.runtime, &b_node.runtime, &c_node.runtime]
                .into_iter()
                .all(|runtime| runtime.calibration.session_opened_by().is_none());
            let calibrated =
                calibration_count(&a_node.runtime) == 2 && calibration_count(&c_node.runtime) == 2;
            if closed && calibrated {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "initial two-seam calibration did not converge: sessions={:?} counts=({},{},{}) error={:?}",
                [&a_node.runtime, &b_node.runtime, &c_node.runtime]
                    .map(|runtime| runtime.calibration.session_opened_by()),
                calibration_count(&a_node.runtime),
                calibration_count(&b_node.runtime),
                calibration_count(&c_node.runtime),
                a_node
                    .runtime
                    .shared_status
                    .lock()
                    .expect("status")
                    .calibration_error
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let alignment_path = a_node._dir.path().join(limina_config::ALIGNMENT_FILE);
        assert_eq!(
            limina_config::AlignmentStore::load(&alignment_path)
                .expect("alignment store")
                .seams()
                .len(),
            2
        );

        // Middle machine is absent from A's online set while its topology
        // presence and C's local view still report it as active.
        a_node.runtime.network.connected.remove(&b);
        a_node.runtime.network.peer_outputs.remove(&b);
        sync_layout_from_topology(&a_node.runtime.network, &a_node.runtime.shared_status);
        let layout_edges = |runtime: &Runtime| {
            runtime
                .network
                .layout
                .lock()
                .expect("layout")
                .edges()
                .to_vec()
        };
        assert!(
            layout_edges(&a_node.runtime)
                .iter()
                .any(|edge| edge.side == Side::Right && edge.to_peer == c)
        );
        assert!(
            layout_edges(&c_node.runtime)
                .iter()
                .all(|edge| edge.to_peer != a)
        );

        dispatch::on_control_event(&mut a_node.runtime, Event::CalibrationOpen { session: 2 })
            .await;
        let has_draft = |runtime: &Runtime, seam: &limina_layout::SeamKey| {
            runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .as_ref()
                .is_some_and(|session| session.drafts.iter().any(|draft| &draft.seam_key == seam))
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            if has_draft(&a_node.runtime, &seam_ac) && has_draft(&c_node.runtime, &seam_ac) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "non-opener C did not accept relayed A-C draft"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dispatch::on_control_event(
            &mut a_node.runtime,
            Event::CalibrationAction {
                session: 2,
                action: "save".to_owned(),
            },
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pump_mesh_events(&mut [
                &mut a_node.runtime,
                &mut b_node.runtime,
                &mut c_node.runtime,
            ])
            .await;
            let calibrated = [&a_node.runtime, &c_node.runtime]
                .into_iter()
                .all(|runtime| {
                    runtime
                        .network
                        .network_state
                        .lock()
                        .expect("network state")
                        .topology()
                        .is_some_and(|topology| topology.calibrations().len() == 3)
                });
            if calibrated {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "failover seam save did not reach all nodes"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stored = limina_config::AlignmentStore::load(&alignment_path).expect("alignment store");
        assert_eq!(stored.seams().len(), 3);
        assert!(
            stored
                .seams()
                .iter()
                .any(|calibration| calibration.key == seam_ac)
        );
        let resolved = a_node
            .runtime
            .resolve_seam(0, Side::Right, Some(500), 500)
            .expect("failover seam resolves");
        assert_eq!(resolved.target, c);
        assert!(resolved.mapped_coordinate.is_some());

        a_node.runtime.network.connected.insert(b);
        a_node
            .runtime
            .network
            .peer_outputs
            .insert(b, (2, vec![out_b.clone()]));
        sync_layout_from_topology(&a_node.runtime.network, &a_node.runtime.shared_status);
        let edges = layout_edges(&a_node.runtime);
        assert!(
            edges
                .iter()
                .any(|edge| edge.side == Side::Right && edge.to_peer == b)
        );
        assert!(edges.iter().all(|edge| edge.to_peer != c));
        let resolved = a_node
            .runtime
            .resolve_seam(0, Side::Right, Some(500), 500)
            .expect("reconnected direct seam resolves");
        assert_eq!(resolved.target, b);
        let topology = a_node
            .runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .topology()
            .cloned()
            .expect("topology");
        assert!(topology.calibration(&seam_ab).is_some());
        assert!(topology.calibration(&seam_bc).is_some());
        assert!(topology.calibration(&seam_ac).is_some());
        assert_eq!(
            limina_config::AlignmentStore::load(&alignment_path)
                .expect("alignment store")
                .seams()
                .len(),
            3
        );

        a_node.runtime.network.connected.remove(&b);
        a_node.runtime.network.peer_outputs.remove(&b);
        sync_layout_from_topology(&a_node.runtime.network, &a_node.runtime.shared_status);
        assert!(
            layout_edges(&a_node.runtime)
                .iter()
                .any(|edge| edge.side == Side::Right && edge.to_peer == c)
        );
        let resolved = a_node
            .runtime
            .resolve_seam(0, Side::Right, Some(500), 500)
            .expect("historical failover seam resolves again");
        assert_eq!(resolved.target, c);
        assert!(resolved.mapped_coordinate.is_some());
    }

    #[tokio::test]
    async fn calibration_refresh_preserves_edited_drafts_and_closes_invalid_seams() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-refresh");
        let local = runtime.local;
        let b = PeerId([0x44; 16]);
        let c = PeerId([0x45; 16]);
        let output = |id: u16| limina_proto::OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let out_local = output(0);
        let out_b = output(0);
        let out_c = output(0);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(vec![out_local.clone()], Vec::new())
            .expect("local output");
        runtime
            .network
            .peer_outputs
            .insert(b, (1, vec![out_b.clone()]));
        runtime
            .network
            .peer_outputs
            .insert(c, (1, vec![out_c.clone()]));
        runtime.network.connected.insert(b);
        let mut topology = limina_layout::Topology::empty(local, "local");
        topology.upsert_node(b, "b").expect("b node");
        topology.upsert_node(c, "c").expect("c node");
        topology
            .set_position(local, local, 0, 0)
            .expect("local pos");
        topology.set_position(local, b, 1000, 0).expect("b pos");
        topology.set_position(local, c, 2000, 0).expect("c pos");
        topology
            .set_edge(local, local, Side::Right, b)
            .expect("a-b edge");
        topology
            .set_edge(local, b, Side::Right, c)
            .expect("b-c edge");
        let seam_ab = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: local,
                output: 0,
                side: Side::Right,
            },
            limina_layout::SeamEnd {
                peer: b,
                output: 0,
                side: Side::Left,
            },
        );
        let seam_bc = limina_layout::SeamKey::new(
            limina_layout::SeamEnd {
                peer: b,
                output: 0,
                side: Side::Right,
            },
            limina_layout::SeamEnd {
                peer: c,
                output: 0,
                side: Side::Left,
            },
        );
        let (first_output, second_output) = if seam_ab.first.peer == local {
            (&out_local, &out_b)
        } else {
            (&out_b, &out_local)
        };
        let saved_ab = limina_layout::SeamCalibration::new(
            seam_ab.clone(),
            limina_layout::GeometryFingerprint::new(network.clone(), first_output, second_output),
            200.0,
            800.0,
            200.0,
            800.0,
        )
        .expect("saved calibration");
        let announce = topology
            .set_calibration(local, saved_ab)
            .expect("topology calibration");
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .replace_topology(announce)
            .expect("topology");
        dispatch::on_control_event(runtime, Event::CalibrationOpen { session: 1 }).await;
        dispatch::on_control_event(
            runtime,
            Event::CalibrationDraft {
                session: 1,
                seam: seam_ab.clone(),
                start: 100,
                end: 900,
                revision: 1,
            },
        )
        .await;
        let local_range = |runtime: &Runtime, seam: &limina_layout::SeamKey| {
            let session = runtime
                .shared_status
                .lock()
                .expect("status")
                .calibration_session
                .clone()
                .expect("calibration session");
            let draft = session
                .drafts
                .iter()
                .find(|draft| &draft.seam_key == seam)
                .cloned()?;
            if seam.first.peer == runtime.local {
                Some((draft.u0, draft.u1))
            } else {
                Some((draft.v0, draft.v1))
            }
        };
        assert_eq!(local_range(runtime, &seam_ab), Some((100, 900)));

        runtime.network.connected.insert(c);
        calibration::refresh_after_connectivity(runtime).await;
        assert_eq!(
            local_range(runtime, &seam_ab),
            Some((100, 900)),
            "connectivity refresh must not overwrite an edited draft"
        );
        assert!(local_range(runtime, &seam_bc).is_some());

        runtime.network.connected.remove(&b);
        calibration::refresh_after_connectivity(runtime).await;
        assert!(
            runtime.calibration.session_opened_by().is_none(),
            "invalidated session must close gracefully after a member goes offline"
        );
    }

    #[tokio::test]
    async fn pending_local_pointer_timeout_releases_deferred_pointer() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let network = create_active_network(runtime, "cal-pointer-timeout");
        let opener = PeerId([0x66; 16]);
        let session = limina_mesh::CalibrationSessionId {
            opened_by: opener,
            boot: 1,
            counter: 31,
        };
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
                Vec::new(),
            )
            .expect("layout outputs");
        runtime.network.peer_outputs.insert(
            opener,
            (
                1,
                vec![limina_proto::OutputAnnounce {
                    id: 0,
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat1".to_owned(),
                }],
            ),
        );
        runtime
            .on_global_open(opener, network.clone(), session)
            .await;
        runtime
            .on_calibration_pointer(calibration::LocalPointer {
                session: 31,
                output: 0,
                x_norm: 10,
                y_norm: 20,
            })
            .await;
        runtime
            .on_global_pointer(opener, network.clone(), session, opener, 2, 0, 30, 40, true)
            .await;
        assert!(runtime.calibration.deferred_pointer.is_some());
        runtime.calibration.pending_local_pointer_at =
            Some(Instant::now() - Duration::from_millis(600));
        runtime
            .on_global_pointer(opener, network, session, opener, 2, 0, 90, 90, true)
            .await;
        assert!(runtime.calibration.pending_local_pointer.is_none());
        let pointer = runtime
            .shared_status
            .lock()
            .expect("status")
            .calibration_session
            .as_ref()
            .and_then(|session| session.pointer.clone())
            .expect("recovered pointer");
        assert_eq!((pointer.x_norm, pointer.y_norm, pointer.seq), (30, 40, 2));
    }

    #[tokio::test]
    async fn lease_policy_refreshes_pending_remote_push_threshold() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let source = PeerId([0x9a; 16]);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, now, LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.edge_state.set_inbound_policy(
            source,
            7,
            PointerLeasePolicy {
                edge_push_px: Some(120),
                ..PointerLeasePolicy::default()
            },
        );
        let (reply, _reply_rx) = oneshot::channel();
        runtime.edge_state.pending_remote_push = Some(PendingRemotePush {
            output: 0,
            side: Side::Right,
            along: 500,
            position: None,
            reply,
            push: EdgePush::begin(Side::Right, 120, 0, Instant::now()),
            source,
            epoch: 7,
            helper_edge: false,
        });
        let rel = |value| InputEvent {
            kind: 2,
            code: 0,
            value,
        };
        assert!(
            !runtime
                .observe_remote_push_motion(source, 7, &[rel(70)])
                .await
        );
        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                edge_push_px: Some(60),
                ..PointerLeasePolicy::default()
            },
        );
        let pending = runtime
            .edge_state
            .pending_remote_push
            .as_ref()
            .expect("pending push");
        assert_eq!(pending.push.threshold_px(), 60);
        assert!(pending.push.crossed());
    }

    #[tokio::test]
    async fn blend_non_attributed_helper_edge_does_not_hold_latch() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime.conflict_mode = limina_config::ConflictMode::BlendConcurrent;
        runtime
            .leases
            .set_conflict_mode(limina_config::ConflictMode::BlendConcurrent);
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("blend-edge")
            .expect("active network");
        runtime.network.sync_active_network();
        let source = PeerId([0x9b; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.network.connected.insert(source);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: source,
                    to_output: 0,
                }],
            )
            .expect("layout");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, true, false, true)
            .await;
        let reply = reply_rx.await.expect("edge reply");
        assert_eq!(reply.code, Some(ReplyCode::EntryEdgeSuppressed));
        assert!(
            !runtime.edge_state.helper_edge_held,
            "parallel mode local edges must not retain the helper latch"
        );
    }

    #[tokio::test]
    async fn remote_held_button_suppresses_edge_action() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        let source = PeerId([0x9c; 16]);
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        let mut held = HeldInput::default();
        held.observe(&InputEvent {
            kind: 1,
            code: 272,
            value: 1,
        });
        runtime.inbound_held.insert(source, held);
        runtime.last_remote_pointer_at = Some(Instant::now());
        runtime.edge_state.entry_edge = Some(Side::Left);
        runtime.edge_state.entry_edge_armed = false;
        runtime.edge_state.entry_edge_source = Some(source);
        runtime.network.connected.insert(source);
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: source,
                    to_output: 0,
                }],
            )
            .expect("layout");
        runtime.network.peer_outputs.insert(
            source,
            (
                1,
                vec![OutputAnnounce {
                    id: 0,
                    x: 1000,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-remote".to_owned(),
                }],
            ),
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, true, false, true)
            .await;
        let reply = reply_rx.await.expect("edge reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert_eq!(reply.message, "remote mouse button is down");
        assert!(runtime.edge_state.helper_edge_held);
    }

    #[tokio::test]
    async fn outbound_lease_timer_guard_drops_on_release() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let peer = PeerId([0x9e; 16]);
        manual_ready(runtime, peer);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("active lease");
        runtime.input_telemetry.sync_high_res_timer(true);
        assert!(runtime.input_telemetry.high_res_timer.is_some());
        runtime.stop_outbound().await;
        assert!(runtime.input_telemetry.high_res_timer.is_none());
    }

    #[tokio::test]
    async fn idle_inhibit_follows_active_lease_and_activity_window() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let peer = PeerId([0x9f; 16]);
        manual_ready(runtime, peer);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("active lease");
        runtime.input_telemetry.mark_activity(Runtime::now_ms());
        runtime.refresh_runtime_status();
        assert!(runtime.shared_status.snapshot().inhibit_idle_active);
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::SetIdleInhibit(true))
        ));

        runtime.session_state.session.platform_session = PlatformSession::Locked;
        runtime.refresh_runtime_status();
        assert!(!runtime.shared_status.snapshot().inhibit_idle_active);
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::SetIdleInhibit(false))
        ));
    }

    #[tokio::test]
    async fn mesh_rtt_events_update_status_and_pointer_window() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let peer = PeerId([0x9d; 16]);
        manual_ready(runtime, peer);
        let now = Runtime::now_ms();
        runtime
            .leases
            .begin_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("outbound lease");
        runtime
            .leases
            .activate_outbound(peer, 7, now, LEASE_TTL_MS)
            .expect("active lease");
        runtime
            .on_mesh_event(MeshEvent::Rtt {
                peer,
                network: "manual-network".to_owned(),
                generation: 0,
                srtt_ms: 40.0,
                rttvar_ms: 10.0,
                loss_hint: 0.05,
            })
            .await;
        runtime.refresh_runtime_status();
        let status = runtime.shared_status.lock().expect("status");
        assert_eq!(status.mesh_rtt_ms, Some(40));
        assert_eq!(status.mesh_rttvar_ms, Some(10));
        drop(status);
        runtime
            .on_input_event(InputEvent {
                kind: 2,
                code: 0,
                value: 1,
            })
            .await;
        runtime
            .on_input_event(InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            })
            .await;
        assert!(
            runtime.input_telemetry.pointer.window_ms() > limina_input::coalesce::COALESCE_MIN_MS,
            "measured loss must widen the coalescing window"
        );
    }

    #[tokio::test]
    async fn control_event_dispatch_routes_representative_events() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let (reply_tx, reply_rx) = oneshot::channel();
        dispatch::on_control_event(
            runtime,
            Event::SetEdgeSuppress {
                suppressed: true,
                reply: reply_tx,
            },
        )
        .await;
        assert!(reply_rx.await.expect("suppress reply").ok);
        assert!(runtime.edge_state.suppress.active());
        let metrics = limina_ipc::HelperMetrics {
            open_fds: Some(9),
            open_handles: None,
            collected_at_ms: 7,
        };
        dispatch::on_control_event(runtime, Event::HelperMetrics(metrics.clone())).await;
        assert_eq!(
            runtime.shared_status.lock().expect("status").helper_metrics,
            Some(metrics)
        );
    }

    #[tokio::test]
    async fn frozen_three_node_tcp_reader_does_not_block_healthy_peer() {
        let (a_node, mut b_node, _c_node, _network) = three_connected_nodes("frozen-tcp").await;
        let a = a_node.runtime.local;
        let b = b_node.runtime.local;
        let c = _c_node.runtime.local;
        let mesh = a_node.runtime.mesh.clone();
        let payload: Vec<InputEvent> = (0..2048).map(|_| rel_event(0, 1)).collect();
        for seq in 1..=512u64 {
            mesh.send(
                c,
                MeshMessage::Input {
                    source: hex(&a.0),
                    epoch: 3,
                    seq,
                    events: payload.clone(),
                },
            )
            .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        mesh.send(
            b,
            MeshMessage::Input {
                source: hex(&a.0),
                epoch: 3,
                seq: 1,
                events: vec![InputEvent {
                    kind: 1,
                    code: 30,
                    value: 1,
                }],
            },
        )
        .await;
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match b_node.runtime.mesh_rx.recv().await {
                    Some(MeshEvent::Message {
                        message: MeshMessage::Input { seq: 1, events, .. },
                        ..
                    }) => return events,
                    Some(_) => {}
                    None => panic!("mesh event channel closed"),
                }
            }
        })
        .await
        .expect("healthy peer input blocked by frozen peer");
        assert_eq!(received[0].code, 30);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "healthy A->B forwarding stalled behind frozen C: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pointer_only_classification_excludes_wheel_events() {
        let motion = vec![
            InputEvent {
                kind: 2,
                code: 0,
                value: 1,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ];
        assert!(pointer_only_events(&motion));
        for code in [6, 7, 8, 11] {
            let wheel = vec![InputEvent {
                kind: 2,
                code,
                value: 1,
            }];
            assert!(
                !pointer_only_events(&wheel),
                "REL code {code} must stay on the reliable lane"
            );
        }
    }

    #[test]
    fn action_hotkey_settings_reject_emergency_and_duplicate_conflicts() {
        let valid = SettingsPatch {
            action_hotkeys: Some(vec![limina_proto::ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleGameMode,
            }]),
            ..SettingsPatch::default()
        };
        let (settings, _) = apply_settings_patch(LocalSettings::default(), &valid)
            .expect("side-button action hotkey accepted");
        assert_eq!(settings.action_hotkeys, valid.action_hotkeys.unwrap());

        let emergency_conflict = SettingsPatch {
            action_hotkeys: Some(vec![limina_proto::ActionHotkeyBinding {
                shortcut: "LCtrl+LAlt+LShift+F12".to_owned(),
                action: limina_proto::HotkeyAction::NextPeer,
            }]),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &emergency_conflict).is_err());

        let duplicate_action = SettingsPatch {
            action_hotkeys: Some(vec![
                limina_proto::ActionHotkeyBinding {
                    shortcut: "MouseBack".to_owned(),
                    action: limina_proto::HotkeyAction::ToggleCapture,
                },
                limina_proto::ActionHotkeyBinding {
                    shortcut: "F8".to_owned(),
                    action: limina_proto::HotkeyAction::ToggleCapture,
                },
            ]),
            ..SettingsPatch::default()
        };
        assert!(apply_settings_patch(LocalSettings::default(), &duplicate_action).is_err());
    }

    #[tokio::test]
    async fn action_hotkey_consumes_remote_capture_input_without_leaking_events() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "hotkey-leak", &local_listen).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("hotkey-leak")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer: target,
            events: mut remote_events,
            handle: _remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "hotkey-leak").await;
        allow_session(runtime);
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .leases
            .begin_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound begin");
        runtime
            .leases
            .activate_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound active");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime.settings.action_hotkeys = vec![limina_proto::ActionHotkeyBinding {
            shortcut: "MouseBack".to_owned(),
            action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
        }];
        settings::configure_initial_action_hotkeys(runtime);

        runtime
            .on_input_batch(vec![
                InputEvent {
                    kind: 1,
                    code: 0x113,
                    value: 1,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ])
            .await;

        let mut saw_toggle = false;
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, remote_events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::ToggleEdgeSuppress { .. },
                    ..
                })) => saw_toggle = true,
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { .. },
                    ..
                })) => panic!("consumed hotkey leaked a discrete input batch"),
                Ok(Some(MeshEvent::Pointer { .. })) => {
                    panic!("consumed hotkey leaked a pointer event")
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) => break,
            }
            if saw_toggle {
                break;
            }
        }
        assert!(
            saw_toggle,
            "local hotkey must execute the remote edge toggle"
        );
        while let Ok(event) = remote_events.try_recv() {
            match event {
                MeshEvent::Message {
                    message: MeshMessage::Input { .. },
                    ..
                } => panic!("consumed hotkey leaked input after action"),
                MeshEvent::Pointer { .. } => {
                    panic!("consumed hotkey leaked pointer after action")
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn game_mode_policy_coalescer_bypass_and_restore_paths() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "game-mode", &local_listen).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("game-mode")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer: target,
            events: mut remote_events,
            handle: _remote_mesh,
            _dir: _remote_dir,
        } = start_remote_mesh(runtime, local_listen, "game-mode").await;
        allow_session(runtime);
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.settings.pointer_scale = 1.5;
        runtime
            .leases
            .begin_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound begin");
        runtime
            .leases
            .activate_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound active");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime
            .on_input_batch(vec![rel_event(0, 8), syn_event()])
            .await;
        runtime
            .on_input_batch(vec![rel_event(0, 9), syn_event()])
            .await;
        assert!(
            runtime.input_telemetry.pointer.has_pending(),
            "pre-mode motion must still be coalesced before entering game mode"
        );
        assert!(
            input::set_game_mode(runtime, true).await.is_ok(),
            "game mode enables with an active outbound target"
        );
        assert!(runtime.input_telemetry.game_mode.is_active());
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .game_mode_active
        );

        let policy = async {
            let mut flushed_dx = 0i32;
            let mut game_policy = None;
            loop {
                if flushed_dx >= 17
                    && let Some((scale, suppress)) = game_policy
                {
                    break (flushed_dx, scale, suppress);
                }
                match remote_events.recv().await {
                    Some(MeshEvent::Pointer { events, .. }) => {
                        flushed_dx += events
                            .iter()
                            .filter(|event| event.kind == 2 && event.code == 0)
                            .map(|event| event.value)
                            .sum::<i32>();
                    }
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeasePolicy {
                                pointer_scale_milli,
                                suppress_edges,
                                ..
                            },
                        ..
                    }) if game_policy.is_none() => {
                        game_policy = Some((pointer_scale_milli, suppress_edges));
                    }
                    Some(_) => {}
                    None => panic!("remote mesh closed"),
                }
            }
        };
        let (flushed_dx, scale, suppress) = tokio::time::timeout(Duration::from_secs(2), policy)
            .await
            .expect("game policy delivered");
        assert!(
            flushed_dx >= 17,
            "pending pre-mode pointer motion must flush when entering game mode: {flushed_dx}"
        );
        assert_eq!((scale, suppress), (Some(1000), Some(true)));

        runtime
            .on_input_batch(vec![
                rel_event(0, 5),
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ])
            .await;
        let pointer = tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Pointer { events, .. }) => return events,
                    Some(_) => {}
                    None => panic!("remote mesh closed"),
                }
            }
        })
        .await
        .expect("game mode bypasses pointer coalescing");
        assert!(
            pointer.contains(&rel_event(0, 5)),
            "raw relative motion reaches the target without waiting for a flush window: {pointer:?}"
        );

        assert!(input::set_game_mode(runtime, false).await.is_ok());
        assert!(!runtime.input_telemetry.game_mode.is_active());
        let restored = async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeasePolicy {
                                pointer_scale_milli,
                                suppress_edges,
                                ..
                            },
                        ..
                    }) => return (pointer_scale_milli, suppress_edges),
                    Some(_) => {}
                    None => panic!("remote mesh closed"),
                }
            }
        };
        let restored = tokio::time::timeout(Duration::from_secs(2), restored)
            .await
            .expect("restored policy delivered");
        assert_eq!(restored, (Some(1500), Some(false)));

        assert!(input::set_game_mode(runtime, true).await.is_ok());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message: MeshMessage::LeasePolicy { .. },
                        ..
                    }) => break,
                    Some(_) => {}
                    None => panic!("remote mesh closed"),
                }
            }
        })
        .await
        .expect("re-enabled policy delivered");
        runtime.release_all_leases(RejectReason::Locked).await;
        assert!(
            !runtime.input_telemetry.game_mode.is_active(),
            "lock fail-safe clears game mode"
        );
        let lock_policy = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match remote_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeasePolicy {
                                pointer_scale_milli,
                                suppress_edges,
                                ..
                            },
                        ..
                    }) => return (pointer_scale_milli, suppress_edges),
                    Some(_) => {}
                    None => panic!("remote mesh closed"),
                }
            }
        })
        .await
        .expect("lock restore policy delivered");
        assert_eq!(lock_policy, (Some(1500), Some(false)));

        assert!(
            input::set_game_mode(runtime, true).await.is_err(),
            "game mode requires an active outbound target"
        );
    }

    #[tokio::test]
    async fn target_edge_suppression_blocks_remote_return_without_clearing_inbound_lease() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("game-edge")
            .expect("active network");
        runtime.network.sync_active_network();
        let source = PeerId([0xb7; 16]);
        runtime.network.connected.insert(source);
        let now = Runtime::now_ms();
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, now, LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.edge_state.set_inbound_policy(
            source,
            7,
            PointerLeasePolicy {
                pointer_scale_milli: Some(1000),
                suppress_edges: Some(true),
                ..PointerLeasePolicy::default()
            },
        );
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: source,
                    to_output: 0,
                }],
            )
            .expect("layout edge");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_edge_command(0, Side::Right, 500, None, reply_tx, false, false, false)
            .await;
        let reply = reply_rx.await.expect("edge reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert!(
            reply.message.contains("relative pointer mode"),
            "{}",
            reply.message
        );
        assert!(
            runtime.leases.inbound_for(source).is_some(),
            "suppressed game-mode edge must not clear the inbound lease"
        );
    }

    async fn remote_action_runtime(
        name: &str,
        bindings: Vec<limina_proto::ActionHotkeyBinding>,
    ) -> (TestNode, RemoteMesh, PeerId) {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, name, &local_listen).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active(name)
            .expect("active network");
        runtime.network.sync_active_network();
        let remote = start_remote_mesh(runtime, local_listen, name).await;
        let target = remote.peer;
        allow_session(runtime);
        runtime.network.connected.insert(target);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime
            .leases
            .begin_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound begin");
        runtime
            .leases
            .activate_outbound(target, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound active");
        runtime.focus_state.sync_projection(&runtime.leases);
        runtime.settings.action_hotkeys = bindings;
        settings::configure_initial_action_hotkeys(runtime);
        (node, remote, target)
    }

    #[tokio::test]
    async fn modifier_action_chord_leaks_zero_remote_frames() {
        let (
            mut node,
            RemoteMesh {
                mut events,
                handle: _remote_mesh,
                _dir: _remote_dir,
                ..
            },
            _,
        ) = remote_action_runtime(
            "hotkey-modifier-leak",
            vec![limina_proto::ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
            }],
        )
        .await;
        let runtime = &mut node.runtime;
        runtime
            .on_input_batch(vec![
                InputEvent {
                    kind: 1,
                    code: 29,
                    value: 1,
                },
                InputEvent {
                    kind: 1,
                    code: 0x113,
                    value: 1,
                },
                syn_event(),
            ])
            .await;
        runtime
            .on_input_batch(vec![
                InputEvent {
                    kind: 1,
                    code: 0x113,
                    value: 0,
                },
                InputEvent {
                    kind: 1,
                    code: 29,
                    value: 0,
                },
                syn_event(),
            ])
            .await;
        let mut saw_toggle = false;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let wait = if saw_toggle {
                Duration::from_millis(50)
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            match tokio::time::timeout(wait, events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::ToggleEdgeSuppress { .. },
                    ..
                })) => saw_toggle = true,
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { .. },
                    ..
                }))
                | Ok(Some(MeshEvent::Pointer { .. })) => {
                    panic!("modifier action chord leaked remote input")
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) if saw_toggle => break,
                Err(_) => panic!("action toggle was not delivered"),
            }
        }
        assert!(saw_toggle, "modifier chord must execute its action");
    }

    #[tokio::test]
    async fn modifier_wheel_frame_flushes_modifier_before_wheel_without_orphan_tap() {
        let (
            mut node,
            RemoteMesh {
                mut events,
                handle: _remote_mesh,
                _dir: _remote_dir,
                ..
            },
            _,
        ) = remote_action_runtime(
            "hotkey-wheel-flush",
            vec![limina_proto::ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
            }],
        )
        .await;
        let runtime = &mut node.runtime;
        let ctrl = |value| InputEvent {
            kind: 1,
            code: 29,
            value,
        };
        let wheel = rel_event(11, 1);
        runtime.on_input_batch(vec![ctrl(1), syn_event()]).await;
        runtime.on_input_batch(vec![wheel, syn_event()]).await;
        runtime.on_input_batch(vec![ctrl(0), syn_event()]).await;
        let mut forwarded = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline && forwarded.len() < 3 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { events, .. },
                    ..
                }))
                | Ok(Some(MeshEvent::Pointer { events, .. })) => {
                    forwarded.extend(events.into_iter().filter(|event| event.kind != 0));
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) => break,
            }
        }
        assert_eq!(
            forwarded,
            vec![ctrl(1), wheel, ctrl(0)],
            "modifier must precede the wheel event and release must not become an orphan tap"
        );
    }

    #[tokio::test]
    async fn action_residual_events_are_forwarded_after_trigger() {
        let (
            mut node,
            RemoteMesh {
                mut events,
                handle: _remote_mesh,
                _dir: _remote_dir,
                ..
            },
            _,
        ) = remote_action_runtime(
            "hotkey-residual",
            vec![limina_proto::ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
            }],
        )
        .await;
        let runtime = &mut node.runtime;
        let release = InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        };
        let motion = rel_event(0, 7);
        runtime
            .on_input_batch(vec![
                release,
                motion,
                InputEvent {
                    kind: 1,
                    code: 0x113,
                    value: 1,
                },
                syn_event(),
            ])
            .await;
        let mut saw_action = false;
        let mut saw_input = false;
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline && !(saw_action && saw_input) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::ToggleEdgeSuppress { .. },
                    ..
                })) => saw_action = true,
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { events, .. },
                    ..
                })) => {
                    assert!(events.contains(&release), "{events:?}");
                    assert!(events.contains(&motion), "{events:?}");
                    assert!(
                        !events
                            .iter()
                            .any(|event| event.kind == 1 && event.code == 0x113),
                        "trigger leaked: {events:?}"
                    );
                    saw_input = true;
                }
                Ok(Some(MeshEvent::Pointer { events, .. })) => {
                    assert!(
                        !events
                            .iter()
                            .any(|event| event.kind == 1 && event.code == 0x113),
                        "trigger leaked: {events:?}"
                    );
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) => break,
            }
        }
        assert!(saw_action && saw_input, "action or residual input missing");
    }

    #[tokio::test]
    async fn action_hotkey_during_pending_handoff_executes_locally_and_replays_nothing() {
        let (
            mut node,
            RemoteMesh {
                mut events,
                handle: _remote_mesh,
                _dir: _remote_dir,
                ..
            },
            old,
        ) = remote_action_runtime(
            "hotkey-handoff-leak",
            vec![limina_proto::ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
            }],
        )
        .await;
        let runtime = &mut node.runtime;
        let next = PeerId([0xbb; 16]);
        runtime.network.connected.insert(next);
        runtime.edge_state.handoff.pending = Some(PendingHandoff {
            from: old,
            from_epoch: 7,
            next,
            next_epoch: 8,
            handoff_id: 1,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        runtime.on_input_batch(vec![key(29, 1), syn_event()]).await;
        runtime
            .on_input_batch(vec![key(0x113, 1), key(0x113, 0), key(29, 0), syn_event()])
            .await;
        assert!(
            runtime.edge_state.handoff.buffer.is_empty(),
            "consumed chord events must never enter the replay buffer"
        );
        runtime
            .on_lease_reject(
                next,
                hex(&next.0),
                hex(&runtime.local.0),
                8,
                "test abort".to_owned(),
            )
            .await;
        assert!(runtime.edge_state.handoff.pending.is_none());
        assert!(runtime.edge_state.handoff.buffer.is_empty());
        let mut saw_toggle = false;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            let wait = if saw_toggle {
                Duration::from_millis(50)
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            match tokio::time::timeout(wait, events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::ToggleEdgeSuppress { .. },
                    ..
                })) => saw_toggle = true,
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { .. },
                    ..
                }))
                | Ok(Some(MeshEvent::Pointer { .. })) => {
                    panic!("consumed hotkey leaked remote input or replay")
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) if saw_toggle => break,
                Err(_) => panic!("pending handoff action was not delivered locally"),
            }
        }
        assert!(
            saw_toggle,
            "hotkey pressed during pending handoff must execute its action"
        );
    }

    #[tokio::test]
    async fn pending_handoff_replay_routes_residual_events_without_consumed_chord_leak() {
        let (
            mut node,
            RemoteMesh {
                mut events,
                handle: _remote_mesh,
                _dir: _remote_dir,
                ..
            },
            old,
        ) = remote_action_runtime(
            "hotkey-handoff-residual",
            vec![limina_proto::ActionHotkeyBinding {
                shortcut: "LCtrl+MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleEdgeSuppress,
            }],
        )
        .await;
        let runtime = &mut node.runtime;
        let next = PeerId([0xbc; 16]);
        runtime.network.connected.insert(next);
        runtime.edge_state.handoff.pending = Some(PendingHandoff {
            from: old,
            from_epoch: 7,
            next,
            next_epoch: 8,
            handoff_id: 2,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        let key = |code, value| InputEvent {
            kind: 1,
            code,
            value,
        };
        let residual = key(30, 0);
        runtime.on_input_batch(vec![key(29, 1), syn_event()]).await;
        runtime
            .on_input_batch(vec![key(0x113, 1), residual, syn_event()])
            .await;
        assert_eq!(
            runtime.edge_state.handoff.buffer,
            vec![residual, syn_event()],
            "only residual events may be replayed"
        );
        runtime
            .on_lease_reject(
                next,
                hex(&next.0),
                hex(&runtime.local.0),
                8,
                "test abort".to_owned(),
            )
            .await;
        let mut saw_toggle = false;
        let mut saw_residual = false;
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline && !(saw_toggle && saw_residual) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::ToggleEdgeSuppress { .. },
                    ..
                })) => saw_toggle = true,
                Ok(Some(MeshEvent::Message {
                    message: MeshMessage::Input { events, .. },
                    ..
                })) => {
                    assert!(events.contains(&residual), "{events:?}");
                    assert!(
                        !events
                            .iter()
                            .any(|event| event.code == 29 || event.code == 0x113),
                        "consumed modifier or trigger leaked on replay: {events:?}"
                    );
                    saw_residual = true;
                }
                Ok(Some(MeshEvent::Pointer { events, .. })) => {
                    panic!("unexpected pointer frame on replay: {events:?}")
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("remote mesh closed"),
                Err(_) => break,
            }
        }
        assert!(
            saw_toggle && saw_residual,
            "action or residual replay missing"
        );
    }

    #[tokio::test]
    async fn emergency_pending_suppresses_action_hotkeys_without_resetting_gesture() {
        for trigger in [
            limina_config::EmergencyTriggerMode::Hold,
            limina_config::EmergencyTriggerMode::MultiTap,
        ] {
            let mut node = test_node(None).await;
            let runtime = &mut node.runtime;
            allow_session(runtime);
            runtime.session_state.session.capture_intent = CaptureIntent::On;
            runtime.settings.emergency_shortcut = "Ctrl+Alt+K".to_owned();
            runtime.settings.emergency_trigger_mode = trigger;
            runtime.settings.emergency_hold_ms = 1000;
            runtime.settings.emergency_tap_count = 2;
            runtime.settings.emergency_double_tap_ms = 350;
            runtime.settings.action_hotkeys = vec![limina_proto::ActionHotkeyBinding {
                shortcut: "MouseBack".to_owned(),
                action: limina_proto::HotkeyAction::ToggleCapture,
            }];
            runtime.edge_state.emergency = Some(EmergencyRouter::new(
                EmergencyConfig::from_settings(&runtime.settings).expect("emergency config"),
            ));
            settings::configure_initial_action_hotkeys(runtime);
            let key = |code| InputEvent {
                kind: 1,
                code,
                value: 1,
            };
            let up = |code| InputEvent {
                kind: 1,
                code,
                value: 0,
            };
            for code in [29, 56, 37] {
                runtime.on_local_key(key(code)).await;
            }
            if trigger == limina_config::EmergencyTriggerMode::MultiTap {
                for code in [37, 56, 29] {
                    runtime.on_local_key(up(code)).await;
                }
            }
            assert!(
                runtime
                    .edge_state
                    .emergency
                    .as_ref()
                    .expect("emergency")
                    .in_progress(Instant::now())
            );
            runtime.on_local_key(key(0x113)).await;
            runtime.on_local_key(up(0x113)).await;
            assert_eq!(
                runtime.session_state.session.capture_intent,
                CaptureIntent::On
            );
            assert!(
                runtime
                    .edge_state
                    .emergency
                    .as_ref()
                    .expect("emergency")
                    .in_progress(Instant::now()),
                "action must not reset a pending emergency gesture"
            );
            runtime.edge_state.reset_emergency_gesture();
            runtime.on_local_key(key(0x113)).await;
            runtime.on_local_key(up(0x113)).await;
            assert_eq!(
                runtime.session_state.session.capture_intent,
                CaptureIntent::Off,
                "action works after the emergency gesture is gone"
            );
        }
    }

    #[tokio::test]
    async fn handoff_commit_exits_game_mode_and_restores_old_target_policy() {
        let local_listen = free_loopback_addr();
        let mut node = test_node_with_network(None, "game-handoff", &local_listen).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("game-handoff")
            .expect("active network");
        runtime.network.sync_active_network();
        let RemoteMesh {
            peer: old,
            events: mut old_events,
            handle: _old_mesh,
            _dir: _old_dir,
        } = start_remote_mesh(runtime, local_listen, "game-handoff").await;
        allow_session(runtime);
        runtime.network.connected.insert(old);
        runtime.session_state.session.capture_intent = CaptureIntent::On;
        runtime.settings.pointer_scale = 1.5;
        runtime
            .leases
            .begin_outbound(old, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound begin");
        runtime
            .leases
            .activate_outbound(old, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound active");
        runtime.focus_state.sync_projection(&runtime.leases);
        assert!(input::set_game_mode(runtime, true).await.is_ok());
        let enabled_policy = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match old_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeasePolicy {
                                pointer_scale_milli,
                                suppress_edges,
                                ..
                            },
                        ..
                    }) => return (pointer_scale_milli, suppress_edges),
                    Some(_) => {}
                    None => panic!("old remote mesh closed"),
                }
            }
        })
        .await
        .expect("enabled policy delivered");
        assert_eq!(enabled_policy, (Some(1000), Some(true)));
        let next = PeerId([0xba; 16]);
        runtime.network.connected.insert(next);
        runtime.edge_state.handoff.pending = Some(PendingHandoff {
            from: old,
            from_epoch: 7,
            next,
            next_epoch: 8,
            handoff_id: 1,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        runtime
            .on_lease_ack(next, hex(&next.0), hex(&runtime.local.0), 8)
            .await;
        assert!(!runtime.input_telemetry.game_mode.is_active());
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .game_mode_active
        );
        assert_eq!(
            runtime.leases.outbound().map(|lease| lease.target),
            Some(next)
        );
        let restored = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match old_events.recv().await {
                    Some(MeshEvent::Message {
                        message:
                            MeshMessage::LeasePolicy {
                                pointer_scale_milli,
                                suppress_edges,
                                ..
                            },
                        ..
                    }) => return (pointer_scale_milli, suppress_edges),
                    Some(_) => {}
                    None => panic!("old remote mesh closed"),
                }
            }
        })
        .await
        .expect("restored policy delivered");
        assert_eq!(restored, (Some(1500), Some(false)));
    }

    #[tokio::test]
    async fn reciprocal_claim_cancels_game_mode_and_clears_status() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let source = PeerId([0; 16]);
        assert!(source.0 < runtime.local.0);
        manual_ready(runtime, source);
        runtime
            .leases
            .begin_outbound(source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound begin");
        runtime
            .leases
            .activate_outbound(source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("outbound active");
        runtime.focus_state.sync_projection(&runtime.leases);
        assert!(input::set_game_mode(runtime, true).await.is_ok());
        runtime
            .on_lease_claim(
                source,
                hex(&runtime.local.0),
                hex(&source.0),
                5,
                None,
                500,
                0,
                0,
                0,
                false,
            )
            .await;
        assert!(!runtime.input_telemetry.game_mode.is_active());
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .game_mode_active
        );
        assert!(runtime.leases.outbound().is_none());
        assert!(runtime.leases.inbound_for(source).is_some());
    }

    #[tokio::test]
    async fn game_mode_edge_suppression_cancels_probe_and_rejects_handoff() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        allow_session(runtime);
        runtime
            .network
            .network_state
            .lock()
            .expect("network state")
            .create_active("game-probe")
            .expect("active network");
        runtime.network.sync_active_network();
        let source = PeerId([0xb1; 16]);
        let next = PeerId([0xb2; 16]);
        runtime.network.connected.insert(source);
        runtime.network.connected.insert(next);
        runtime.session_state.local_monitor_available = true;
        runtime
            .leases
            .accept_claim(runtime.local, source, 7, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("inbound lease");
        runtime.edge_state.set_inbound_policy(
            source,
            7,
            PointerLeasePolicy {
                suppress_edges: Some(false),
                ..PointerLeasePolicy::default()
            },
        );
        runtime
            .network
            .layout
            .lock()
            .expect("layout")
            .set(
                vec![OutputAnnounce {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1000,
                    height: 1000,
                    scale_milli: 1000,
                    seat: "seat-test".to_owned(),
                }],
                vec![limina_proto::LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: next,
                    to_output: 0,
                }],
            )
            .expect("layout edge");
        runtime.last_remote_pointer_at = Some(Instant::now());
        runtime.edge_state.handoff_probe = Some((source, 7, 0, Side::Right));
        runtime.edge_state.handoff_probe_edge = Some((0, Side::Right, 500, None));
        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                suppress_edges: Some(true),
                ..PointerLeasePolicy::default()
            },
        );
        assert!(runtime.edge_state.handoff_probe_cancelled);
        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                suppress_edges: Some(false),
                ..PointerLeasePolicy::default()
            },
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_edge_handoff_probe(
                0,
                Side::Right,
                super::input::EdgePosition {
                    along: 500,
                    position: None,
                },
                source,
                7,
                reply_tx,
            )
            .await;
        let reply = reply_rx.await.expect("probe reply");
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert!(
            reply.message.contains("relative pointer mode"),
            "{}",
            reply.message
        );

        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                suppress_edges: Some(true),
                ..PointerLeasePolicy::default()
            },
        );
        let lease = runtime.leases.inbound_for(source).expect("lease");
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .request_target_handoff(reply_tx, lease, next, 0, 0, Side::Right, 500, None)
            .await;
        let reply = reply_rx.await.expect("handoff reject");
        assert_eq!(reply.code, Some(ReplyCode::EdgeSuppressed));
        assert!(!runtime.edge_state.handoff.target.is_pending());

        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                suppress_edges: Some(false),
                ..PointerLeasePolicy::default()
            },
        );
        let (held_tx, mut held_rx) = oneshot::channel();
        runtime.edge_state.pending_handoff_source = Some(source);
        runtime
            .edge_state
            .handoff
            .target
            .begin(
                TargetHandoff {
                    next,
                    epoch: 7,
                    handoff_id: 9,
                    deadline_ms: Runtime::now_ms().saturating_add(5_000),
                },
                held_tx,
            )
            .expect("target handoff pending");
        runtime.on_lease_policy(
            source,
            hex(&runtime.local.0),
            hex(&source.0),
            7,
            PointerLeasePolicy {
                suppress_edges: Some(true),
                ..PointerLeasePolicy::default()
            },
        );
        let cancelled = held_rx.try_recv().expect("pending handoff rejected");
        assert!(!cancelled.ok);
        assert_eq!(cancelled.code, Some(ReplyCode::EntryEdgeSuppressed));
        assert!(!runtime.edge_state.handoff.target.is_pending());
        assert!(
            runtime
                .edge_state
                .inbound_policy(source, 7)
                .is_some_and(crate::game_mode::edges_suppressed_for_target),
            "suppression policy must survive pending-handoff cancellation"
        );
    }

    fn locate_output(id: u16, x: i32, y: i32, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat-test".to_owned(),
        }
    }

    #[tokio::test]
    async fn locate_cursor_target_uses_helper_position_and_matching_expiry() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&queries);
        let responder = tokio::spawn(async move {
            while let Some(command) = critical.recv().await {
                if let HelperCommand::QueryCursorPosition(reply) = command {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = reply.send(Some((350, 250)));
                }
            }
        });
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(7, 100, 50, 1000, 800)], Vec::new())
            .expect("layout outputs");
        let network = create_active_network(runtime, "locate");
        let source = PeerId([0x77; 16]);
        runtime.network.connected.insert(source);
        runtime
            .on_mesh_message(
                source,
                network.clone(),
                limina_mesh::MeshMessage::LocateCursor,
            )
            .await;
        assert_eq!(
            queries.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "visual cues disabled must not query helper"
        );
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );

        runtime.settings.visual_cues = true;
        runtime
            .on_mesh_message(
                source,
                network.clone(),
                limina_mesh::MeshMessage::LocateCursor,
            )
            .await;
        assert_eq!(queries.load(std::sync::atomic::Ordering::SeqCst), 1);
        let sequence = {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("locate cue");
            assert_eq!(cue.kind, limina_ipc::VisualCueKind::LocateCursor);
            assert_eq!(cue.output, 7);
            assert_eq!(cue.x, Some(250));
            assert_eq!(cue.y, Some(200));
            cue.sequence
        };
        runtime
            .on_mesh_message(source, network, limina_mesh::MeshMessage::LocateCursor)
            .await;
        assert_eq!(
            queries.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "rate-limited burst must not query helper again"
        );
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .as_ref()
                .map(|cue| cue.sequence),
            Some(sequence)
        );
        assert_eq!(
            runtime
                .input_telemetry
                .last_local_cursor
                .map(|point| (point.output, point.x, point.y)),
            Some((7, 250, 200))
        );
        dispatch::on_control_event(
            runtime,
            Event::ExpireVisualCue {
                sequence: sequence + 1,
            },
        )
        .await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_some()
        );
        dispatch::on_control_event(runtime, Event::ExpireVisualCue { sequence }).await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );
        responder.abort();
    }

    #[tokio::test]
    async fn locate_cursor_timeout_falls_back_without_clearing_leases() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let responder = tokio::spawn(async move {
            if let Some(HelperCommand::QueryCursorPosition(reply)) = critical.recv().await {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = reply.send(Some((350, 250)));
            }
        });
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(7, 100, 50, 1000, 800)], Vec::new())
            .expect("layout outputs");
        let target = PeerId([0x5c; 16]);
        let epoch = 11;
        runtime
            .leases
            .begin_outbound(target, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("begin outbound");
        runtime
            .leases
            .activate_outbound(target, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("activate outbound");
        let started = Instant::now();
        visual::locate_cursor(runtime).await;
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "helper timeout must not delay fallback until the delayed reply"
        );
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("fallback cue");
            assert_eq!(cue.output, 7);
            assert_eq!(cue.x, Some(500));
            assert_eq!(cue.y, Some(400));
        }
        assert!(
            runtime
                .leases
                .outbound()
                .is_some_and(|lease| lease.target == target && lease.epoch == epoch),
            "cursor query timeout must preserve active leases"
        );
        let mut disconnected = false;
        while let Ok(event) = runtime.events_rx.try_recv() {
            if matches!(event, Event::HelperDisconnected) {
                disconnected = true;
            }
        }
        assert!(
            !disconnected,
            "cursor query timeout must not disconnect helper"
        );
        responder.abort();
    }

    #[tokio::test]
    async fn locate_cursor_falls_back_to_last_known_then_primary_center() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(4, -20, 10, 800, 600)], Vec::new())
            .expect("layout outputs");
        visual::locate_cursor(runtime).await;
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("center fallback cue");
            assert_eq!(cue.output, 4);
            assert_eq!(cue.x, Some(400));
            assert_eq!(cue.y, Some(300));
        }
        runtime.input_telemetry.last_local_cursor = Some(crate::locate_cursor::CursorPoint {
            output: 4,
            x: 12,
            y: 34,
        });
        runtime.input_telemetry.last_locate_at_ms = None;
        visual::locate_cursor(runtime).await;
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("last cursor cue");
            assert_eq!(cue.x, Some(12));
            assert_eq!(cue.y, Some(34));
        }
        runtime.settings.visual_cues = false;
        runtime.shared_status.lock().expect("status").visual_cue = None;
        visual::locate_cursor(runtime).await;
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );
    }

    #[tokio::test]
    async fn local_motion_and_edge_positions_refresh_locate_fallback() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(4, 0, 0, 800, 600)], Vec::new())
            .expect("layout outputs");
        dispatch::on_control_event(
            runtime,
            Event::EdgePosition {
                output: 4,
                side: Side::Left,
                along: 500,
                position: Some(100),
            },
        )
        .await;
        assert_eq!(
            runtime
                .input_telemetry
                .last_local_cursor
                .map(|point| (point.output, point.x, point.y)),
            Some((4, 0, 100))
        );
        runtime.on_local_pointer_delta(120, 30).await;
        assert_eq!(
            runtime
                .input_telemetry
                .last_local_cursor
                .map(|point| (point.output, point.x, point.y)),
            Some((4, 120, 130))
        );
        runtime
            .on_input_event(InputEvent {
                kind: 2,
                code: 0,
                value: 20,
            })
            .await;
        runtime
            .on_input_event(InputEvent {
                kind: 2,
                code: 1,
                value: 10,
            })
            .await;
        runtime
            .on_input_event(InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            })
            .await;
        assert_eq!(
            runtime
                .input_telemetry
                .last_local_cursor
                .map(|point| (point.output, point.x, point.y)),
            Some((4, 140, 140))
        );
        visual::locate_cursor(runtime).await;
        {
            let status = runtime.shared_status.lock().expect("status");
            let cue = status.visual_cue.as_ref().expect("last cursor cue");
            assert_eq!(cue.kind, limina_ipc::VisualCueKind::LocateCursor);
            assert_eq!(cue.output, 4);
            assert_eq!(cue.x, Some(140));
            assert_eq!(cue.y, Some(140));
        }
    }

    #[tokio::test]
    async fn shake_to_locate_triggers_local_after_frames_and_local_deltas() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        runtime.settings.visual_cues = true;
        runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(3, 0, 0, 800, 600)], Vec::new())
            .expect("layout outputs");
        for dx in [60, -60, 60, -60, 60] {
            runtime
                .on_input_event(InputEvent {
                    kind: 2,
                    code: 0,
                    value: dx,
                })
                .await;
            runtime
                .on_input_event(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                })
                .await;
        }
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .as_ref()
                .map(|cue| (cue.kind, cue.output)),
            Some((limina_ipc::VisualCueKind::LocateCursor, 3))
        );

        runtime.shared_status.lock().expect("status").visual_cue = None;
        runtime.input_telemetry.reset_shake();
        runtime.settings.shake_to_locate = false;
        for dx in [60, -60, 60, -60, 60] {
            runtime
                .on_input_event(InputEvent {
                    kind: 2,
                    code: 0,
                    value: dx,
                })
                .await;
            runtime
                .on_input_event(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                })
                .await;
        }
        assert!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none()
        );

        runtime.settings.shake_to_locate = true;
        runtime.input_telemetry.reset_shake();
        for dx in [60, -60, 60, -60, 60] {
            runtime.on_local_pointer_delta(dx, 0).await;
        }
        assert_eq!(
            runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .as_ref()
                .map(|cue| (cue.kind, cue.output)),
            Some((limina_ipc::VisualCueKind::LocateCursor, 3))
        );
    }

    #[tokio::test]
    async fn shake_setting_change_disables_helper_tracking_and_status() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    shake_to_locate: Some(false),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        assert!(!runtime.settings.shake_to_locate);
        assert!(
            !runtime
                .shared_status
                .lock()
                .expect("status")
                .shake_to_locate
        );
        assert!(matches!(
            critical.try_recv(),
            Ok(HelperCommand::SetShakeTracking(false))
        ));
    }

    #[tokio::test]
    async fn shake_to_locate_sends_capability_gated_locate_cursor_to_remote() {
        let (mut a_node, mut b_node, _c_node, _network) =
            three_connected_nodes("shake-locate").await;
        let b_peer = b_node.runtime.local;
        let epoch = 7;
        a_node
            .runtime
            .leases
            .begin_outbound(b_peer, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("begin outbound");
        a_node
            .runtime
            .leases
            .activate_outbound(b_peer, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("activate outbound");
        b_node.runtime.settings.visual_cues = true;
        b_node
            .runtime
            .network
            .layout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set(vec![locate_output(4, 0, 0, 800, 600)], Vec::new())
            .expect("target outputs");
        for dx in [60, -60, 60, -60, 60] {
            a_node
                .runtime
                .on_input_event(InputEvent {
                    kind: 2,
                    code: 0,
                    value: dx,
                })
                .await;
            a_node
                .runtime
                .on_input_event(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                })
                .await;
        }
        assert!(
            a_node
                .runtime
                .shared_status
                .lock()
                .expect("status")
                .visual_cue
                .is_none(),
            "remote shake must not render the cue on the source"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received = None;
        while Instant::now() < deadline && received.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, b_node.runtime.mesh_rx.recv()).await {
                Ok(Some(event)) => {
                    b_node.runtime.on_mesh_event(event).await;
                    received = b_node
                        .runtime
                        .shared_status
                        .lock()
                        .expect("status")
                        .visual_cue
                        .clone();
                }
                _ => break,
            }
        }
        let cue = received.expect("remote target must publish a locate cue");
        assert_eq!(cue.kind, limina_ipc::VisualCueKind::LocateCursor);
        assert_eq!(cue.output, 4);
        assert_eq!(cue.x, Some(400));
        assert_eq!(cue.y, Some(300));
    }

    #[tokio::test]
    async fn lease_reject_resets_shake_history() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0x5a; 16]);
        let epoch = 9;
        runtime
            .leases
            .begin_outbound(target, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("begin outbound");
        runtime
            .leases
            .activate_outbound(target, epoch, Runtime::now_ms(), LEASE_TTL_MS)
            .expect("activate outbound");
        let frame = |dx: i32, now: u64, telemetry: &mut InputTelemetry| {
            let triggered = telemetry.observe_shake_event(
                &InputEvent {
                    kind: 2,
                    code: 0,
                    value: dx,
                },
                now,
            );
            triggered
                | telemetry.observe_shake_event(
                    &InputEvent {
                        kind: 0,
                        code: 0,
                        value: 0,
                    },
                    now,
                )
        };
        for (index, dx) in [40, -40, 40, -40].into_iter().enumerate() {
            let now = 1_000 + u64::try_from(index).unwrap_or(0) * 100;
            assert!(!frame(dx, now, &mut runtime.input_telemetry));
        }
        runtime
            .on_lease_reject(
                target,
                hex(&target.0),
                hex(&runtime.local.0),
                epoch,
                "rejected".to_owned(),
            )
            .await;
        assert!(
            !frame(40, 2_000, &mut runtime.input_telemetry),
            "lease rejection must reset shake detector history"
        );
    }

    #[tokio::test]
    async fn action_hotkey_update_sends_side_button_mask_to_helper() {
        let FakeHelper {
            handle,
            mut critical,
            ..
        } = fake_helper();
        let mut node = test_node(Some(handle)).await;
        let runtime = &mut node.runtime;
        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_update_settings(
                SettingsPatch {
                    action_hotkeys: Some(vec![limina_proto::ActionHotkeyBinding {
                        shortcut: "MouseBack".to_owned(),
                        action: limina_proto::HotkeyAction::ToggleGameMode,
                    }]),
                    ..SettingsPatch::default()
                },
                reply_tx,
            )
            .await;
        assert!(reply_rx.await.expect("settings reply").ok);
        let mut sent = false;
        while let Ok(command) = critical.try_recv() {
            if matches!(
                command,
                HelperCommand::SetActionSideButtons {
                    mouse_back: true,
                    mouse_forward: false,
                }
            ) {
                sent = true;
            }
        }
        assert!(sent, "settings change must update helper side-button mask");
    }
}
