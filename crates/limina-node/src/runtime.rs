use std::collections::{HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use limina_config::{Identity, LocalSettings, NetworkStore, Paths, PeerRecord, PeerStore};
use limina_input::pointer::PointerScaler;
use limina_input::shortcuts::{Shortcut, ShortcutFilter, parse_shortcut};
use limina_ipc::{LeaseView, RejectView, Reply, ReplyCode, SettingsPatch, Status};
use limina_layout::Layout;
use limina_mesh::{MemberInfo, MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_node::focus::{next_generation, project_focus, set_focus, takeover_generation};
use limina_node::hex;
use limina_node::input_state::{
    CaptureIntent, EDGE_ATTRIBUTION_HOLD, EdgeDecision, InboundLease, InputOrigin, LeaseBook,
    NetworkPresence, OutboundLease, OutboundState, PlatformSession, RejectReason, TargetHandoff,
    TargetHandoffSlot, UnlockContinuity, claim_entry_edge, entry_motion_arms,
    handoff_already_resolved, handoff_candidate_matches, handoff_candidate_matches_wire,
    is_pointer_motion, lease_epoch_matches_wire, push_handoff_events, remote_pointer_attributed,
    target_edge_decision, validate_handoff_request,
};
use limina_node::network::NetworkState;
use limina_node::session::{LogindState, SessionGate, remote_lock_input_allowed};
use limina_proto::Role;
use limina_proto::{
    ClipboardDedupe, ClipboardMessage, InputBatch, InputEvent, NodePresence, OutputAnnounce,
    PeerId, Side, TopologyAnnounce, clipboard_offer_is_sensitive,
};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::cli::Args;
use crate::consts::SESSION_PORT;
use crate::control::{ControlMode, serve_control};
use crate::events::Event;
use crate::helper_bridge::{
    HelperCommand, HelperHandle, helper_loop, inbound_input_allowed, output_rect, send_helper,
    set_local_capture, workspace_geometry,
};
use crate::layout_store::{load_layout, sync_layout_from_topology};
use crate::pairing::PairingService;
use crate::platform::libc_getuid;
use crate::status_view::{network_views, peer_views, publish_peer_outputs, refresh_network_status};
use limina_node::emergency::{EmergencyConfig, EmergencyOutcome, EmergencyRouter};
use limina_node::watchdog::FocusWatchdog;

mod manual;
mod session;

pub(crate) const CONTROL_CHANNEL: usize = 64;
const LEASE_TTL_MS: u64 = 300_000;
const LEASE_ACK_TIMEOUT: Duration = Duration::from_millis(450);
/// How long the source waits for the handoff candidate to acknowledge the
/// retarget claim before it returns to the old target.
const HANDOFF_ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a target keeps a handoff request outstanding. The source resolves
/// it with a commit (release) or a `LeaseHandoffReject` well before this.
const HANDOFF_PENDING_TTL_MS: u64 = 2_000;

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

pub(crate) fn local_outputs(layout: &Arc<Mutex<Layout>>) -> (u64, Vec<OutputAnnounce>) {
    let graph = layout.lock().expect("layout mutex");
    (graph.revision(), graph.outputs().to_vec())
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
        outbound: None,
        inbound: None,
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
        .unwrap_or_else(|| PathBuf::from(limina_ipc::windows_control_pipe_path(args.service)));
    #[cfg(windows)]
    let mode = ControlMode::new(!args.service, args.require_signature);
    #[cfg(not(windows))]
    let mode = ControlMode::new(false, false);
    tokio::spawn(serve_control(
        socket,
        mode,
        args.control_group.clone(),
        uid,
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
        connected: HashSet::new(),
        seq: 0,
        pending: Vec::new(),
        last_input: HashMap::new(),
        watchdog,
        focus_announce,
        outputs_announce,
        edge_suppressed_until: None,
        entry_edge: None,
        entry_edge_armed: false,
        last_warp: None,
        warp_pending: false,
        deferred_pointer: Vec::new(),
        early_pointer: Vec::new(),
        emergency,
        focus_watchdog,
        watchdog_last_action: String::new(),
        // Safe boot state: no capture and no forwarding until the user
        // explicitly presses Resume. This prevents a headless/background
        // daemon from stealing input before the GUI exists.
        network_presence: initial_presence,
        away_network: None,
        session: SessionGate::default(),
        leases: LeaseBook::new(),
        last_input_reject: None,
        local_capture: false,
        target_uid: uid,
        seat: args.seat.clone(),
        conflict_cooldown_ms: settings.conflict_cooldown_ms,
        conflict_pointer_preempts: settings.conflict_pointer_preempts,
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
        handoff: None,
        handoff_buffer: Vec::new(),
        target_handoff: TargetHandoffSlot::new(),
        last_resolved_handoff: None,
        handoff_id: 0,
        last_remote_pointer_at: None,
        last_local_pointer_at: None,
        local_monitor_available: false,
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
    connected: HashSet<PeerId>,
    seq: u32,
    pending: Vec<InputEvent>,
    last_input: HashMap<PeerId, (u32, u32)>,
    watchdog: tokio::time::Interval,
    focus_announce: tokio::time::Interval,
    outputs_announce: tokio::time::Interval,
    edge_suppressed_until: Option<Instant>,
    entry_edge: Option<Side>,
    entry_edge_armed: bool,
    last_warp: Option<(Instant, String)>,
    warp_pending: bool,
    deferred_pointer: Vec<InputEvent>,
    early_pointer: Vec<(u32, PeerId, Instant, Vec<InputEvent>)>,
    emergency: Option<EmergencyRouter>,
    focus_watchdog: FocusWatchdog,
    watchdog_last_action: String,
    network_presence: NetworkPresence,
    away_network: Option<String>,
    session: SessionGate,
    leases: LeaseBook,
    last_input_reject: Option<(PeerId, u32, String)>,
    local_capture: bool,
    target_uid: u32,
    #[cfg_attr(windows, allow(dead_code))]
    seat: String,
    conflict_cooldown_ms: u64,
    conflict_pointer_preempts: bool,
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
    handoff: Option<PendingHandoff>,
    handoff_buffer: Vec<InputEvent>,
    target_handoff: TargetHandoffSlot,
    /// Last handoff this node committed or aborted, used to reject a replay.
    last_resolved_handoff: Option<(PeerId, u64, u64)>,
    handoff_id: u64,
    last_remote_pointer_at: Option<Instant>,
    last_local_pointer_at: Option<Instant>,
    /// `false` until the helper confirms a trustworthy attribution state: a
    /// live local activity monitor, or no local pointer devices at all.
    /// Without it a local crossing can never be attributed remotely.
    local_monitor_available: bool,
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
    /// The edge a claim crossed, or `None` for a manual target switch.
    side: Option<Side>,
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
    Control(Option<Event>),
    Mesh(Option<MeshEvent>),
    Input(Option<InputEvent>),
}

impl Runtime {
    /// The active outbound lease: input may only leave this node after the
    /// target acknowledged the claim.
    fn outbound_active(&self) -> Option<OutboundLease> {
        let now = Self::now_ms();
        self.leases
            .outbound()
            .filter(|lease| lease.state == OutboundState::Active && !lease.is_expired(now))
    }

    /// Keep `focus`/`generation` as a pure projection of the outbound lease.
    /// The inbound lease never changes local ownership.
    fn sync_focus_projection(&mut self) {
        let projection = project_focus(
            self.local,
            self.generation,
            self.leases
                .outbound()
                .filter(|lease| !lease.is_expired(Self::now_ms())),
            self.leases
                .inbound()
                .filter(|lease| !lease.is_expired(Self::now_ms())),
        );
        if self.focus == projection.owner && self.generation == projection.epoch {
            return;
        }
        self.focus = projection.owner;
        self.generation = projection.epoch;
        set_focus(
            &self.shared_status,
            self.focus,
            self.generation,
            self.local,
            &self.focus_generation_path,
        );
    }

    fn record_rejection(&mut self, peer: PeerId, epoch: u64, reason: RejectReason) {
        self.record_rejection_text(peer, epoch, format!("{reason:?}"));
    }

    fn record_rejection_text(&mut self, peer: PeerId, epoch: u64, reason: String) {
        self.leases.record_rejection(peer, epoch, reason.clone());
        self.last_input_reject = Some((peer, epoch as u32, reason));
    }

    fn clear_rejection(&mut self) {
        self.leases.clear_rejection();
        self.last_input_reject = None;
    }

    fn clear_entry_edge(&mut self) {
        self.entry_edge = None;
        self.entry_edge_armed = false;
        // Any lease/release/handoff change invalidates a pending retarget
        // request on the target side. The held bridge reply must be answered
        // non-ok; dropping it would leave KWin latched on an accepted edge.
        self.target_handoff
            .reject("entry edge or lease state changed");
    }

    fn refresh_runtime_status(&self) {
        let presence = match self.network_presence {
            NetworkPresence::Active => "active",
            NetworkPresence::Away => "away",
            NetworkPresence::Left => "left",
            NetworkPresence::Closed => "closed",
        };
        let session = match self.session.platform_session {
            PlatformSession::Allowed => "allowed",
            PlatformSession::Locked => "locked",
            PlatformSession::Inactive => "inactive",
            PlatformSession::Unknown => "unknown",
            PlatformSession::Blocked => "blocked",
        };
        let now = Self::now_ms();
        let outbound = self.leases.outbound().map(|lease| LeaseView {
            target: hex(&lease.target.0),
            source: hex(&self.local.0),
            epoch: lease.epoch,
            state: Some(
                match lease.state {
                    OutboundState::Provisional => "provisional",
                    OutboundState::Active => "active",
                }
                .to_owned(),
            ),
            remaining_ms: lease.expires_at_ms.saturating_sub(now),
            policy: "local_priority".to_owned(),
        });
        let inbound = self.leases.inbound().map(|lease| LeaseView {
            target: hex(&self.local.0),
            source: hex(&lease.source.0),
            epoch: lease.epoch,
            state: Some("active".to_owned()),
            remaining_ms: lease.expires_at_ms.saturating_sub(now),
            policy: "local_priority".to_owned(),
        });
        // Compatibility projection: the single lease older readers expect.
        let lease = outbound.clone().or_else(|| inbound.clone());
        let reject = self
            .last_input_reject
            .as_ref()
            .map(|(peer, epoch, reason)| RejectView {
                peer: hex(&peer.0),
                epoch: *epoch,
                reason: reason.clone(),
            });
        let (unlock_grace, unlock_grace_expires_in_ms) = match self.session.unlock_continuity {
            UnlockContinuity::Normal => ("none", None),
            UnlockContinuity::Grace { expires_at_ms, .. } => {
                ("grace", Some(expires_at_ms.saturating_sub(now)))
            }
            UnlockContinuity::Expired => ("expired", None),
        };
        if let Ok(mut status) = self.shared_status.lock() {
            status.presence = presence.to_owned();
            status.capture = if self.session.capture_intent == CaptureIntent::On {
                "on"
            } else {
                "off"
            }
            .to_owned();
            status.capture_effective = self.local_capture;
            status.session = session.to_owned();
            status.lease = lease;
            status.outbound = outbound;
            status.inbound = inbound;
            status.reject = reject;
            status.remote_lock_allowed = self.session.remote_lock_allowed;
            status.lock_grant = self.session.remote_lock_allowed;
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

    async fn reject_input(&mut self, peer: PeerId, epoch: u32, seq: u32, reason: RejectReason) {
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
        self.record_rejection(peer, u64::from(epoch), reason);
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

    /// Stop using the current target. The target clears its inbound lease;
    /// this node returns to local input immediately.
    async fn stop_outbound(&mut self) {
        self.abort_handoff("outbound stopped", false).await;
        self.target_handoff.reject("outbound stopped");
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
        }
        self.pending_input_ack = None;
        self.entry_edge_armed = false;
        self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        self.sync_focus_projection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
    }

    /// Release every lease that touches this node. Used by emergency
    /// recovery, shutdown, and network teardown. This is a direct release,
    /// never a global focus takeover broadcast.
    async fn release_all_leases(&mut self, reason: RejectReason) {
        self.abort_handoff("leases cleared", false).await;
        self.cancel_pending_lease("leases cleared").await;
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
        }
        if let Some(lease) = self.leases.clear_inbound() {
            self.mesh
                .send(
                    lease.source,
                    MeshMessage::InputRejected {
                        source: hex(&lease.source.0),
                        epoch: lease.epoch as u32,
                        seq: 0,
                        reason: format!("{reason:?}"),
                    },
                )
                .await;
        }
        self.pending_input_ack = None;
        self.clear_entry_edge();
        self.sync_focus_projection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
    }

    async fn cancel_pending_lease(&mut self, message: &str) {
        if let Some(pending) = self.pending_lease.take() {
            self.leases.clear_outbound_if(pending.target, pending.epoch);
            self.sync_focus_projection();
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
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
        self.entry_edge_armed = false;
        self.pending_lease = None;
        let acked = self.leases.activate_outbound(
            pending.target,
            pending.epoch,
            Self::now_ms(),
            LEASE_TTL_MS,
        );
        if acked.is_none() {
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
            let _ = pending.reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "lease ack no longer matches the pending claim",
            ));
            return;
        }
        self.clear_rejection();
        self.sync_focus_projection();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        match pending.side {
            Some(side) => tracing::info!(
                elapsed_us = elapsed.as_micros() as u64,
                side = side.as_str(),
                "edge switch completed"
            ),
            None => tracing::info!(
                elapsed_us = elapsed.as_micros() as u64,
                target = %hex(&pending.target.0),
                "manual target switch completed"
            ),
        }
        let _ = pending.reply.send(Reply::ok("focus moved", None));
    }

    async fn return_to_source(
        &mut self,
        target: PeerId,
        side: Side,
        reply: oneshot::Sender<Reply>,
    ) {
        let Some(lease) = self.leases.inbound() else {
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
        self.leases.clear_inbound_if(target, lease.epoch);
        self.clear_entry_edge();
        // A compositor can report the same crossing twice. The entry-edge
        // arming rule is the real authority; this short guard only absorbs the
        // duplicate report that would otherwise claim the source again.
        self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        self.clear_rejection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.sync_focus_projection();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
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

    /// True when the latest pointer activity was injected by the session
    /// source rather than produced by a local device.
    fn remote_pointer_attributed(&self) -> bool {
        let Some(remote) = self.last_remote_pointer_at else {
            return false;
        };
        remote_pointer_attributed(
            remote.elapsed(),
            self.last_local_pointer_at.map(|local| local.elapsed()),
        )
    }

    /// Global workspace position of the pointer on `output`, plus whether the
    /// topology is aligned enough for the target to place the entry precisely.
    fn edge_geometry(&self, output: u16, along: u16) -> (i32, i32, bool) {
        let (node_x, node_y, aligned) = {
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
        (
            node_x + source_output.0 + local_x,
            node_y + source_output.1 + local_y,
            aligned,
        )
    }

    /// A target asks the source to move the session to the neighbouring node
    /// on this edge. The target never claims that neighbour itself.
    #[allow(clippy::too_many_arguments)]
    async fn request_target_handoff(
        &mut self,
        reply: oneshot::Sender<Reply>,
        lease: InboundLease,
        target: PeerId,
        target_output: u16,
        output: u16,
        side: Side,
        along: u16,
    ) {
        if self.settings.focus_lock {
            let _ = reply.send(Reply::coded(
                ReplyCode::FocusLocked,
                "this machine is blocked from edge handoff",
            ));
            return;
        }
        if !self.session.session_enabled(self.network_presence) {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is suspended",
            ));
            return;
        }
        if limina_node::input_state::edge_allowed(
            self.network_presence,
            self.session.capture_intent,
            InputOrigin::RemoteRelay,
        )
        .is_err()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "edge relays are suspended",
            ));
            return;
        }
        // Without a healthy local monitor this node cannot prove that the
        // edge was remote rather than local physical input. Cross-machine
        // handoff stays off; a local edge still works.
        if !self.local_monitor_available {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "local input monitor is unavailable",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        if lease.is_expired(now_ms) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "inbound lease expired",
            ));
            return;
        }
        // Best-effort attribution: an `Edge` report alone cannot prove the
        // pointer is remote-injected. Without recent injection this is a local
        // edge and must never retarget the source.
        if !self.remote_pointer_attributed() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge was not attributed to remote input",
            ));
            return;
        }
        if self.target_handoff.is_pending() {
            // The first request is still waiting for the source. Answer this
            // duplicate non-ok (keeping KWin armed) and leave the original
            // reply outstanding.
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "a handoff request is already pending",
            ));
            return;
        }
        self.handoff_id = self.handoff_id.wrapping_add(1);
        let handoff_id = self.handoff_id;
        let (global_x, global_y, aligned) = self.edge_geometry(output, along);
        let pending = TargetHandoff {
            next: target,
            epoch: lease.epoch,
            handoff_id,
            deadline_ms: now_ms.saturating_add(HANDOFF_PENDING_TTL_MS),
        };
        if let Err(reply) = self.target_handoff.begin(pending, reply) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "a handoff request is already pending",
            ));
            return;
        }
        self.mesh
            .send(
                lease.source,
                MeshMessage::LeaseHandoff {
                    owner: hex(&lease.source.0),
                    from: hex(&self.local.0),
                    to: hex(&target.0),
                    epoch: lease.epoch,
                    handoff_id,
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
            owner = %hex(&lease.source.0),
            next = %hex(&target.0),
            epoch = lease.epoch,
            handoff_id,
            side = side.as_str(),
            "edge handoff requested from the session source; reply held until the source resolves it"
        );
    }

    async fn send_handoff_reject(
        &mut self,
        from: PeerId,
        to: PeerId,
        epoch: u64,
        handoff_id: u64,
        reason: &str,
    ) {
        self.mesh
            .send(
                from,
                MeshMessage::LeaseHandoffReject {
                    owner: hex(&self.local.0),
                    from: hex(&from.0),
                    to: hex(&to.0),
                    epoch,
                    handoff_id,
                    reason: reason.to_owned(),
                },
            )
            .await;
    }

    /// Source side: the current target asked to move the session. The request
    /// is authenticated against the current outbound lease before any state
    /// changes; the old target keeps the lease until the candidate acks.
    #[allow(clippy::too_many_arguments)]
    async fn on_lease_handoff(
        &mut self,
        peer: PeerId,
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        side: Option<String>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        let (Some(owner), Some(from), Some(to)) =
            (parse_peer(&owner), parse_peer(&from), parse_peer(&to))
        else {
            return;
        };
        // Transport authentication: only the current target may speak for it.
        if peer != from || owner != self.local {
            return;
        }
        if let Some(pending) = self.handoff {
            if pending.handoff_id == handoff_id
                && pending.from == from
                && pending.next == to
                && pending.from_epoch == epoch
            {
                // The target retried the same request; the claim is in flight.
                return;
            }
            self.send_handoff_reject(from, to, epoch, handoff_id, "HandoffBusy")
                .await;
            return;
        }
        // A resolved request must never be claimed again, even if its reject
        // or release was lost and the target retried the same id.
        if handoff_already_resolved(self.last_resolved_handoff, from, epoch, handoff_id) {
            self.send_handoff_reject(from, to, epoch, handoff_id, "HandoffResolved")
                .await;
            return;
        }
        if let Err(reason) = validate_handoff_request(
            self.local,
            owner,
            from,
            to,
            epoch,
            self.connected.contains(&to),
            self.outbound_active(),
        ) {
            self.last_resolved_handoff = Some((from, epoch, handoff_id));
            self.send_handoff_reject(from, to, epoch, handoff_id, &format!("{reason:?}"))
                .await;
            return;
        }
        let next_epoch = next_generation(self.generation.max(epoch));
        self.pending_input_ack = None;
        self.handoff_buffer.clear();
        self.shortcut_filter.reset();
        self.handoff = Some(PendingHandoff {
            from,
            from_epoch: epoch,
            next: to,
            next_epoch,
            handoff_id,
            deadline: Instant::now() + HANDOFF_ACK_TIMEOUT,
        });
        self.mesh
            .send(
                to,
                MeshMessage::LeaseClaim {
                    target: hex(&to.0),
                    source: hex(&self.local.0),
                    epoch: next_epoch,
                    side,
                    along,
                    to_output,
                    global_x,
                    global_y,
                    aligned,
                },
            )
            .await;
        tracing::info!(
            from = %hex(&from.0),
            next = %hex(&to.0),
            from_epoch = epoch,
            next_epoch,
            handoff_id,
            "handoff accepted; claiming the next target while holding the old one"
        );
    }

    /// Target side: the source declined the retarget. Clear the matching
    /// request and keep the inbound session.
    #[allow(clippy::too_many_arguments)]
    async fn on_handoff_reject(
        &mut self,
        peer: PeerId,
        owner: String,
        from: String,
        to: String,
        epoch: u64,
        handoff_id: u64,
        reason: String,
    ) {
        let (Some(owner), Some(from), Some(to)) =
            (parse_peer(&owner), parse_peer(&from), parse_peer(&to))
        else {
            return;
        };
        let Some(pending) = self.target_handoff.pending() else {
            return;
        };
        // The reject must come from the source that holds this inbound lease,
        // not merely from any peer naming itself the owner.
        let known_owner = self
            .leases
            .inbound()
            .is_some_and(|lease| lease.source == owner && lease.epoch == pending.epoch);
        if !known_owner
            || !pending.matches_reject(peer, owner, self.local, from, to, epoch, handoff_id)
        {
            return;
        }
        self.target_handoff.reject(&reason);
        tracing::warn!(
            owner = %hex(&peer.0),
            candidate = %hex(&to.0),
            handoff_id,
            %reason,
            "source declined the edge handoff; keeping the inbound lease"
        );
    }

    /// Source side: the candidate acknowledged. Atomically move the outbound
    /// lease to it, release the old target, and replay buffered input.
    async fn commit_handoff(&mut self, handoff: PendingHandoff) {
        self.last_resolved_handoff = Some((handoff.from, handoff.from_epoch, handoff.handoff_id));
        match self.leases.replace_outbound(
            handoff.next,
            handoff.next_epoch,
            Self::now_ms(),
            LEASE_TTL_MS,
        ) {
            Ok((lease, previous)) => {
                self.mesh
                    .send(
                        handoff.from,
                        MeshMessage::LeaseRelease {
                            target: hex(&handoff.from.0),
                            source: hex(&self.local.0),
                            epoch: previous.epoch,
                        },
                    )
                    .await;
                self.pending_input_ack = None;
                self.entry_edge_armed = false;
                self.target_handoff.reject("handoff committed");
                self.warp_pending = false;
                self.deferred_pointer.clear();
                self.early_pointer.clear();
                self.shortcut_filter.reset();
                self.clear_rejection();
                self.sync_focus_projection();
                let desired = self.session.capture_desired(self.focus, self.local);
                self.apply_capture(desired).await;
                self.flush_handoff_buffer_to(lease.target, lease.epoch)
                    .await;
                tracing::info!(
                    from = %hex(&handoff.from.0),
                    next = %hex(&handoff.next.0),
                    epoch = lease.epoch,
                    handoff_id = handoff.handoff_id,
                    "input session retargeted"
                );
            }
            Err(reason) => {
                // The old lease vanished while waiting. Tell the old target
                // that the retarget failed before any release clears its
                // inbound lease, otherwise it could accept the held KWin edge
                // even though this source stays local. Then release the
                // candidate and return local; a ghost target must never stay
                // claimed.
                self.send_handoff_reject(
                    handoff.from,
                    handoff.next,
                    handoff.from_epoch,
                    handoff.handoff_id,
                    "handoff acked but the old session was gone",
                )
                .await;
                self.mesh
                    .send(
                        handoff.next,
                        MeshMessage::LeaseRelease {
                            target: hex(&handoff.next.0),
                            source: hex(&self.local.0),
                            epoch: handoff.next_epoch,
                        },
                    )
                    .await;
                self.handoff_buffer.clear();
                self.pending_input_ack = None;
                self.shortcut_filter.reset();
                self.stop_outbound().await;
                tracing::warn!(
                    from = %hex(&handoff.from.0),
                    next = %hex(&handoff.next.0),
                    ?reason,
                    "handoff acked but the old session was gone; staying local"
                );
            }
        }
    }

    /// Abandon a pending retarget. The candidate is always released (even if
    /// its ack was lost) and the old target is told the request failed so it
    /// can clear its pending marker. `flush_to_old` replays buffered physical
    /// input to the old session; teardown paths discard it.
    async fn abort_handoff(&mut self, reason: &str, flush_to_old: bool) {
        let Some(handoff) = self.handoff.take() else {
            if !flush_to_old {
                self.handoff_buffer.clear();
            }
            return;
        };
        self.last_resolved_handoff = Some((handoff.from, handoff.from_epoch, handoff.handoff_id));
        self.mesh
            .send(
                handoff.next,
                MeshMessage::LeaseRelease {
                    target: hex(&handoff.next.0),
                    source: hex(&self.local.0),
                    epoch: handoff.next_epoch,
                },
            )
            .await;
        self.send_handoff_reject(
            handoff.from,
            handoff.next,
            handoff.from_epoch,
            handoff.handoff_id,
            reason,
        )
        .await;
        self.pending_input_ack = None;
        self.shortcut_filter.reset();
        let old_usable = self.leases.outbound().is_some_and(|lease| {
            lease.target == handoff.from
                && lease.epoch == handoff.from_epoch
                && !lease.is_expired(Self::now_ms())
                && self.connected.contains(&handoff.from)
        });
        if flush_to_old && old_usable {
            self.flush_handoff_buffer_to(handoff.from, handoff.from_epoch)
                .await;
        } else {
            self.handoff_buffer.clear();
        }
        tracing::warn!(
            from = %hex(&handoff.from.0),
            next = %hex(&handoff.next.0),
            handoff_id = handoff.handoff_id,
            %reason,
            "input handoff aborted; keeping the previous target"
        );
    }

    /// Replay physical input buffered during a handoff. Batches end on frame
    /// boundaries and stay within the receiver's 512-event limit.
    async fn flush_handoff_buffer_to(&mut self, target: PeerId, epoch: u64) {
        let buffered = std::mem::take(&mut self.handoff_buffer);
        if buffered.is_empty() {
            return;
        }
        self.leases
            .refresh_outbound(target, epoch, Self::now_ms(), LEASE_TTL_MS);
        let mut batch = Vec::new();
        for event in buffered {
            let frame_end = event.kind == 0 && event.code == 0;
            batch.push(event);
            if frame_end || batch.len() >= 512 {
                self.send_handoff_batch(target, epoch, std::mem::take(&mut batch))
                    .await;
            }
        }
        if !batch.is_empty() {
            self.send_handoff_batch(target, epoch, batch).await;
        }
    }

    async fn send_handoff_batch(&mut self, target: PeerId, epoch: u64, events: Vec<InputEvent>) {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        self.note_outbound_input(target, epoch as u32, seq);
        if events
            .iter()
            .all(|event| event.kind == 0 || event.kind == 2)
        {
            self.mesh
                .send_pointer(
                    target,
                    InputBatch {
                        epoch: epoch as u32,
                        seq,
                        events,
                    },
                )
                .await;
        } else {
            self.mesh
                .send(
                    target,
                    MeshMessage::Input {
                        source: hex(&self.local.0),
                        epoch: epoch as u32,
                        seq,
                        events,
                    },
                )
                .await;
        }
    }

    /// Arm entry-edge suppression and warp the cursor to the edge the source
    /// left. The claim is the only routing authority; `Focus` is not needed.
    #[allow(clippy::too_many_arguments)]
    async fn begin_inbound_warp(
        &mut self,
        source: PeerId,
        side: Option<&str>,
        along: u16,
        to_output: u16,
        global_x: i32,
        global_y: i32,
        aligned: bool,
    ) {
        self.entry_edge = claim_entry_edge(side);
        self.entry_edge_armed = false;
        let Some(side) = side else {
            return;
        };
        let duplicate_warp = self.last_warp.as_ref().is_some_and(|(at, previous)| {
            previous == side && at.elapsed() < Duration::from_millis(40)
        });
        if duplicate_warp {
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
            return;
        }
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
                "right" => Some((8, (global_y - node_y - output.1).clamp(8, height - 9))),
                "left" => Some((
                    width - 9,
                    (global_y - node_y - output.1).clamp(8, height - 9),
                )),
                "top" => Some((
                    (global_x - node_x - output.0).clamp(8, width - 9),
                    height - 9,
                )),
                "bottom" => Some(((global_x - node_x - output.0).clamp(8, width - 9), 8)),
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
        tracing::debug!(peer = %hex(&source.0), side, "inbound warp queued");
    }

    async fn flush_early_pointer(&mut self, source: PeerId, epoch: u64) {
        let expected = epoch as u32;
        let mut early = Vec::new();
        let mut remaining = Vec::new();
        for (candidate, peer, at, events) in std::mem::take(&mut self.early_pointer) {
            if candidate == expected && peer == source {
                early.extend(events);
            } else {
                remaining.push((candidate, peer, at, events));
            }
        }
        self.early_pointer = remaining;
        if early.is_empty() {
            return;
        }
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

    fn buffer_early_pointer(&mut self, peer: PeerId, epoch: u32, events: Vec<InputEvent>) {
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
    }

    /// Injected pointer motion away from the entry edge arms the return edge.
    /// Without this, the warp itself or a stationary cursor would bounce the
    /// lease back on the first compositor edge report.
    fn observe_inbound_motion(&mut self, events: &[InputEvent]) {
        if self.entry_edge_armed {
            return;
        }
        let Some(edge) = self.entry_edge else {
            return;
        };
        if entry_motion_arms(edge, events) {
            self.entry_edge_armed = true;
        }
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
        if !self
            .session
            .inbound_allowed(self.network_presence, peer, Self::now_ms())
        {
            let reason =
                self.session
                    .inbound_reject_reason(self.network_presence, peer, Self::now_ms());
            self.record_rejection(peer, epoch, reason);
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
        let accepted =
            match self
                .leases
                .accept_claim(self.local, source, epoch, Self::now_ms(), LEASE_TTL_MS)
            {
                Ok(accepted) => accepted,
                Err(reason) => {
                    self.record_rejection(peer, epoch, reason);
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
            };
        if let Some(cancelled) = accepted.cancelled_outbound {
            if self.handoff.is_some() {
                self.abort_handoff("reciprocal claim cancelled the outbound", false)
                    .await;
            }
            let owns_pending = self.pending_lease.as_ref().is_some_and(|pending| {
                pending.target == cancelled.target && pending.epoch == cancelled.epoch
            });
            if owns_pending {
                self.cancel_pending_lease("reciprocal input lease").await;
            } else {
                self.mesh
                    .send(
                        cancelled.target,
                        MeshMessage::LeaseRelease {
                            target: hex(&cancelled.target.0),
                            source: hex(&self.local.0),
                            epoch: cancelled.epoch,
                        },
                    )
                    .await;
            }
            self.pending_input_ack = None;
            self.shortcut_filter.reset();
            self.sync_focus_projection();
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
            tracing::info!(
                peer = %hex(&peer.0),
                epoch,
                "reciprocal claim won by the smaller source; outbound released"
            );
        }
        self.session.note_remote_unlock_source(peer);
        self.clear_rejection();
        // A fresh inbound epoch replaces any outstanding retarget request.
        self.target_handoff
            .reject("a new inbound claim superseded the handoff request");
        self.begin_inbound_warp(
            peer,
            side.as_deref(),
            along,
            to_output,
            global_x,
            global_y,
            aligned,
        )
        .await;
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
        self.flush_early_pointer(peer, epoch).await;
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
        if let Some(handoff) = self
            .handoff
            .filter(|handoff| handoff.next == target && handoff.next_epoch == epoch)
        {
            self.handoff = None;
            self.commit_handoff(handoff).await;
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
        if pending.target != target || pending.epoch != epoch {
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
        if let Some(handoff) = self.handoff {
            if handoff.next == peer && handoff.next_epoch == epoch {
                self.abort_handoff("handoff candidate rejected", true).await;
                return;
            }
        }
        if self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target != peer || pending.epoch != epoch)
        {
            return;
        }
        let matching_pending = self
            .pending_lease
            .as_ref()
            .is_some_and(|pending| pending.target == peer && pending.epoch == epoch);
        let had_outbound = self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer && lease.epoch == epoch);
        if !matching_pending && !had_outbound {
            return;
        }
        if matching_pending {
            if let Some(pending) = self.pending_lease.take() {
                let _ = pending.reply.send(Reply::coded(
                    ReplyCode::CaptureSuspended,
                    format!("lease rejected: {reason}"),
                ));
            }
        }
        self.leases.clear_outbound_if(peer, epoch);
        self.pending_input_ack = None;
        self.record_rejection_text(peer, epoch, reason.clone());
        self.entry_edge_armed = false;
        self.sync_focus_projection();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        tracing::warn!(peer = %hex(&peer.0), epoch, %reason, "input lease rejected");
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

    async fn on_lease_release(&mut self, peer: PeerId, target: String, source: String, epoch: u64) {
        let Some(target) = parse_peer(&target) else {
            return;
        };
        let Some(source) = parse_peer(&source) else {
            return;
        };
        if target == self.local && source == peer {
            let Some(lease) = self.leases.clear_inbound_if(source, epoch) else {
                return;
            };
            // A release from the source is how a committed retarget reaches
            // this old target. Only now may the held edge reply be accepted;
            // every other inbound teardown answers it non-ok below.
            if self
                .target_handoff
                .pending()
                .is_some_and(|handoff| handoff.epoch == epoch)
            {
                self.target_handoff.resolve_accepted();
            }
            self.clear_entry_edge();
            self.clear_rejection();
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.sync_focus_projection();
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
            tracing::info!(peer = %hex(&lease.source.0), epoch, "inbound lease released by source");
            return;
        }
        if source == self.local && target == peer {
            if handoff_candidate_matches(
                self.handoff
                    .map(|handoff| (handoff.next, handoff.next_epoch)),
                peer,
                epoch,
            ) {
                // The candidate gave up its provisional claim before acking.
                // Do not wait for a late ack that would commit a dead target.
                self.abort_handoff("handoff candidate released the claim", true)
                    .await;
                return;
            }
            if self
                .handoff
                .is_some_and(|handoff| handoff.from == peer && handoff.from_epoch == epoch)
            {
                // The old target preempted or returned while a retarget was in
                // flight: drop the candidate and stay local.
                self.abort_handoff("target released the session", false)
                    .await;
            }
            let matching_pending = self
                .pending_lease
                .as_ref()
                .is_some_and(|pending| pending.target == peer && pending.epoch == epoch);
            if matching_pending {
                if let Some(pending) = self.pending_lease.take() {
                    let _ = pending.reply.send(Reply::coded(
                        ReplyCode::CaptureSuspended,
                        "target released the pending input lease",
                    ));
                }
            }
            let released = self.leases.clear_outbound_if(peer, epoch);
            if released.is_none() {
                return;
            }
            self.pending_input_ack = None;
            self.entry_edge_armed = false;
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
            self.sync_focus_projection();
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
            tracing::info!(peer = %hex(&peer.0), epoch, "outbound lease released by target");
        }
    }

    fn note_outbound_input(&mut self, peer: PeerId, epoch: u32, seq: u32) {
        if !self.settings.watchdog_enabled || !self.session.session_enabled(self.network_presence) {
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
        if parse_peer(&source) != Some(self.local) || parse_peer(&target) != Some(peer) {
            return;
        }
        let Some(lease) = self.outbound_active() else {
            return;
        };
        if lease.target != peer || lease.epoch != epoch {
            return;
        }
        self.leases
            .refresh_outbound(peer, epoch, Self::now_ms(), LEASE_TTL_MS);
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
        if self
            .leases
            .refresh_inbound(peer, epoch, Self::now_ms(), LEASE_TTL_MS)
            .is_some()
        {
            self.session.note_remote_unlock_source(peer);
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
        if !limina_node::input_state::rejection_targets_local(&source, self.local) {
            return;
        }
        if handoff_candidate_matches_wire(
            self.handoff
                .map(|handoff| (handoff.next, handoff.next_epoch)),
            peer,
            epoch,
        ) {
            // The candidate rejected input before (or instead of) acking.
            // Releasing it and returning to the old target is the only safe
            // outcome; a late ack must never commit it.
            self.abort_handoff("handoff candidate rejected input", true)
                .await;
            return;
        }
        let Some(lease) = self.outbound_active() else {
            return;
        };
        if lease.target != peer || !lease_epoch_matches_wire(lease.epoch, epoch) {
            return;
        }
        self.leases
            .record_rejection(peer, lease.epoch, reason.clone());
        self.last_input_reject = Some((peer, epoch, reason.clone()));
        tracing::warn!(
            peer = %hex(&peer.0),
            epoch,
            seq,
            %reason,
            "target rejected input; releasing the outbound lease and staying local"
        );
        self.stop_outbound().await;
    }

    async fn apply_capture(&mut self, desired: bool) {
        let enabled = self.session.session_enabled(self.network_presence);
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
        let now_ms = Self::now_ms();
        let focus_local = self.focus == self.local;
        let lease_active = self.leases.inbound().is_some();
        let emergency_outcome = self.emergency.as_mut().map(|router| {
            router.check(
                now,
                self.network_presence,
                self.session.platform_session,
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
        // A target that vanished must not keep the local grab closed. This is
        // a direct release; no global focus takeover is broadcast.
        let outbound_unreachable = self
            .outbound_active()
            .is_some_and(|lease| !self.connected.contains(&lease.target));
        if outbound_unreachable {
            if let Some(reason) = self.focus_watchdog.note_unreachable(now) {
                self.note_watchdog_action(reason);
            }
            tracing::warn!("outbound target is unreachable; returning local input");
            self.stop_outbound().await;
        }
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.pending_input_ack = None;
            if let Some(reason) = self.focus_watchdog.note_failure(now, "input ack timeout") {
                self.note_watchdog_action(reason);
            }
            tracing::warn!("input ack timed out; releasing the outbound lease");
            self.stop_outbound().await;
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
        if self.handoff.is_some_and(|handoff| now >= handoff.deadline) {
            self.abort_handoff("handoff ack timed out", true).await;
            if let Some(reason) = self
                .focus_watchdog
                .note_failure(now, "input handoff timeout")
            {
                self.note_watchdog_action(reason);
            }
        }
        if self
            .target_handoff
            .pending()
            .is_some_and(|handoff| handoff.is_expired(now_ms))
        {
            self.target_handoff
                .reject("source did not resolve the handoff request in time");
            tracing::warn!(
                "source did not resolve the edge handoff request; keeping the inbound lease"
            );
        }
        if self
            .leases
            .inbound()
            .is_some_and(|lease| lease.is_expired(now_ms))
        {
            self.leases.clear_inbound();
            self.clear_entry_edge();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            if let Some(reason) = self.focus_watchdog.note_lease_expired(now) {
                self.note_watchdog_action(reason);
            }
        }
        if self
            .leases
            .outbound()
            .is_some_and(|lease| lease.state == OutboundState::Active && lease.is_expired(now_ms))
        {
            if let Some(reason) = self.focus_watchdog.note_lease_expired(now) {
                self.note_watchdog_action(reason);
            }
            tracing::warn!("outbound lease expired; returning local input");
            self.stop_outbound().await;
        }
        if let Some(lease) = self.outbound_active() {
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
            } => {
                self.on_edge_command_inner(output, side, along, reply, true)
                    .await
            }
            Event::EdgeHandoffProbe {
                output,
                side,
                along,
                source,
                epoch,
                reply,
            } => {
                self.on_edge_handoff_probe(output, side, along, source, epoch, reply)
                    .await
            }
            Event::LocalMonitor { available } => {
                self.local_monitor_available = available;
                tracing::info!(available, "local input monitor health changed");
            }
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
            Event::Operate { target, reply } => self.on_operate(target, reply).await,
            Event::ReleaseTarget { reply } => self.on_release_target(reply).await,
        }
    }

    async fn on_local_activity(&mut self, key: bool) {
        if !key {
            // Pointer activity from a local device overrides remote-edge
            // attribution even when it does not preempt the inbound lease.
            self.last_local_pointer_at = Some(Instant::now());
        }
        self.session.recover_unlock_from_physical_input();
        // A local pointer frame that lands while a remote handoff is waiting
        // for its source is ambiguous: the compositor Edge may have come from
        // that local device. Cancel the handoff and take the target local
        // instead of retargeting the source to a screen the user did not aim
        // at. Normal local pointer behavior is unchanged outside this window.
        let pointer_cancels_handoff = !key && self.target_handoff.is_pending();
        if !key && !self.conflict_pointer_preempts && !pointer_cancels_handoff {
            return;
        }
        if self.leases.inbound().is_none() {
            return;
        }
        let Some(lease) = self
            .leases
            .revoke_inbound_for_local_input(Self::now_ms(), self.conflict_cooldown_ms)
        else {
            return;
        };
        self.clear_entry_edge();
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        self.sync_focus_projection();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        self.clear_rejection();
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
        self.session.recover_unlock_from_physical_input();
        let now = Instant::now();
        let focus_local = self.focus == self.local;
        let lease_active = self.leases.inbound().is_some();
        let outcome = self.emergency.as_mut().map(|router| {
            router.observe(
                event,
                now,
                self.network_presence,
                self.session.platform_session,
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
        if self.session.session_enabled(self.network_presence) && self.focus == self.local {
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
        // Suppress every edge on the target briefly: at a corner the
        // compositor may report the perpendicular edge first, so suppressing
        // only the side opposite the source is not enough. The entry-edge
        // arming rule then decides when a real return is allowed.
        if self.entry_edge.is_some() && warp_generation == self.generation as u32 {
            self.edge_suppressed_until = Some(Instant::now() + Duration::from_millis(80));
        }
    }

    async fn on_warp_completed(&mut self, warp_generation: u32) {
        if warp_generation != self.generation as u32 {
            return;
        }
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
        self.session.remote_lock_allowed = self.session.last_logind.is_some_and(|state| {
            remote_lock_input_allowed(&state, self.target_uid, settings.remote_unlock)
        });
        if let Ok(mut status) = self.shared_status.lock() {
            status.remote_unlock = settings.remote_unlock;
        }
        if !settings.remote_unlock {
            self.session.recover_unlock_from_explicit_command();
        }
        if !self.session.remote_lock_allowed && self.session.logind_lockdown {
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

    async fn on_edge_command_inner(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
        allow_dwell: bool,
    ) {
        if self.network_presence != NetworkPresence::Active {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is suspended",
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
        let now = Self::now_ms();
        // A node with an active inbound session never opens its own outbound.
        // It can only return to the session source or ask the source to move
        // the session to the neighbouring node on this edge.
        if let Some(lease) = self.leases.inbound() {
            if lease.is_expired(now) {
                self.leases.clear_inbound();
                self.clear_entry_edge();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.sync_focus_projection();
            } else {
                match target_edge_decision(
                    self.entry_edge,
                    self.entry_edge_armed,
                    side,
                    lease.source,
                    target,
                ) {
                    EdgeDecision::Suppressed => {
                        let _ = reply.send(Reply::coded(
                            ReplyCode::EntryEdgeSuppressed,
                            "entry edge is suppressed until the pointer leaves it",
                        ));
                    }
                    EdgeDecision::ReturnToSource => {
                        self.return_to_source(target, side, reply).await;
                    }
                    EdgeDecision::RequestHandoff => {
                        // Hold the reply while the same physical motion's
                        // LocalActivity reaches the daemon, then re-check the
                        // attribution, session, target, and connectivity.
                        // Replying accepted now would disarm KWin even if the
                        // crossing then turns out to be local.
                        let (source, epoch) = (lease.source, lease.epoch);
                        let tx = self.events_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(EDGE_ATTRIBUTION_HOLD).await;
                            let _ = tx
                                .send(Event::EdgeHandoffProbe {
                                    output,
                                    side,
                                    along,
                                    source,
                                    epoch,
                                    reply,
                                })
                                .await;
                        });
                    }
                }
                return;
            }
        }
        // Everything below is a local physical edge crossing. A released
        // target has no inbound lease any more, so its local edge must claim
        // a new target normally even if injected motion was recent.
        if limina_node::input_state::edge_allowed(
            self.network_presence,
            self.session.capture_intent,
            InputOrigin::LocalPhysical,
        )
        .is_err()
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is off for this edge origin",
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
        if !self.session.session_enabled(self.network_presence) {
            let _ = reply.send(Reply::coded(
                ReplyCode::CaptureSuspended,
                "capture is suspended",
            ));
            return;
        }
        if let Some(lease) = self.leases.outbound() {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::CaptureSuspended,
                    "this node is already operating another target",
                )
                .with_param("peer", hex(&lease.target.0)),
            );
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
        if let Err(reason) = self
            .leases
            .begin_outbound(target, epoch, Self::now_ms(), LEASE_TTL_MS)
        {
            let _ = reply.send(
                Reply::coded(
                    ReplyCode::CaptureSuspended,
                    format!("input lease unavailable: {reason:?}"),
                )
                .with_param("peer", hex(&target.0)),
            );
            return;
        }
        let pending = PendingLease {
            target,
            epoch,
            side: Some(side),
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

    /// Second phase of a target-side edge crossing. The initial handler only
    /// resolved the neighbour and scheduled this probe; nothing was accepted
    /// yet, so a local activity frame that raced the injected motion can
    /// still turn the crossing into a suppressed local edge.
    #[allow(clippy::too_many_arguments)]
    async fn on_edge_handoff_probe(
        &mut self,
        output: u16,
        side: Side,
        along: u16,
        source: PeerId,
        epoch: u64,
        reply: oneshot::Sender<Reply>,
    ) {
        if self.network_presence != NetworkPresence::Active
            || self
                .edge_suppressed_until
                .is_some_and(|until| Instant::now() < until)
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge crossing expired during the attribution hold",
            ));
            return;
        }
        let target = self
            .layout
            .lock()
            .expect("layout mutex")
            .resolve(output, side);
        let Some((target, target_output)) = target else {
            let _ = reply.send(Reply::coded(
                ReplyCode::NoPeerOnEdge,
                "no peer on that edge after the attribution hold",
            ));
            return;
        };
        if target == self.local || !self.connected.contains(&target) {
            let _ = reply.send(Reply::coded(
                ReplyCode::EdgePeerDisconnected,
                "edge peer is not connected after the attribution hold",
            ));
            return;
        }
        let now_ms = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
            ));
            return;
        };
        if lease.source != source || lease.epoch != epoch {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the inbound session changed during the attribution hold",
            ));
            return;
        }
        if lease.is_expired(now_ms)
            || target_edge_decision(
                self.entry_edge,
                self.entry_edge_armed,
                side,
                lease.source,
                target,
            ) != EdgeDecision::RequestHandoff
        {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "the edge is no longer a remote handoff",
            ));
            return;
        }
        // Re-read attribution after the hold; a local monitor frame from the
        // same physical motion must win over a stale injection timestamp.
        if !self.remote_pointer_attributed() {
            let _ = reply.send(Reply::coded(
                ReplyCode::EntryEdgeSuppressed,
                "edge was not attributed to remote input after the hold",
            ));
            return;
        }
        self.request_target_handoff(reply, lease, target, target_output, output, side, along)
            .await;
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
                    self.session.capture_intent = CaptureIntent::Off;
                    self.leases.clear_leases();
                    self.target_handoff.reject("network session changed");
                    self.clear_rejection();
                    self.clear_entry_edge();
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
        self.release_all_leases(RejectReason::Unreachable).await;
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
        self.network_presence = NetworkPresence::Left;
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.target_handoff.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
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
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.target_handoff.reject("network session changed");
        self.clear_rejection();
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
        self.release_all_leases(RejectReason::Unreachable).await;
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
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.target_handoff.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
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
        self.release_all_leases(RejectReason::Unreachable).await;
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
        self.session.capture_intent = CaptureIntent::Off;
        self.leases.clear_leases();
        self.target_handoff.reject("network session changed");
        self.clear_rejection();
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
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
        self.release_all_leases(RejectReason::Away).await;
        self.clear_rejection();
        self.network_presence = NetworkPresence::Away;
        self.local_capture = false;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        self.focus = self.local;
        self.clear_entry_edge();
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
        self.clear_rejection();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = self.session.capture_intent == CaptureIntent::On;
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
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.connected.clear();
        self.last_input.clear();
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
        self.session.forget_sleep();
        self.abort_handoff("capture suspended", true).await;
        self.cancel_pending_lease("capture suspended").await;
        if self.session.capture_intent == CaptureIntent::Off && !self.local_capture {
            let _ = reply.send(Reply::ok("capture already suspended", None));
            return;
        }
        self.session.capture_intent = CaptureIntent::Off;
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
        if let Some(refusal) = self.session.capture_on_refusal() {
            let _ = reply.send(session::capture_on_refusal_reply(refusal));
            return;
        }
        self.session.recover_unlock_from_explicit_command();
        self.session.forget_sleep();
        self.session.capture_intent = CaptureIntent::On;
        self.reset_emergency_gesture();
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = true;
        }
        let _ = reply.send(Reply::ok("capture resumed", None));
    }

    async fn on_shutdown(&mut self, reply: oneshot::Sender<Reply>) {
        self.release_all_leases(RejectReason::NotTarget).await;
        self.clear_rejection();
        self.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
        }
        send_helper(&self.helper, HelperCommand::Shutdown).await;
        let _ = reply.send(Reply::ok("limina stopped", None));
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.shutdown_requested = true;
    }

    async fn on_take_focus(&mut self, reply: oneshot::Sender<Reply>) {
        if self.session.logind_lockdown {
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
        self.session.recover_unlock_from_explicit_command();
        self.reclaim_local_focus().await;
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
            // Always stamp the first claim after a daemon start. Reconnect
            // never recreates a lease; a new crossing must claim again.
            self.generation = takeover_generation(self.generation);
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
            let desired = self.session.capture_desired(self.focus, self.local);
            self.apply_capture(desired).await;
        }
        let desired = self.session.capture_desired(self.focus, self.local);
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
        if self.handoff.is_some_and(|handoff| handoff.next == peer) {
            self.abort_handoff("handoff candidate disconnected", true)
                .await;
        }
        if self.handoff.is_some_and(|handoff| handoff.from == peer) {
            self.abort_handoff("target disconnected", false).await;
        }
        if self
            .target_handoff
            .pending()
            .is_some_and(|handoff| handoff.next == peer)
        {
            self.target_handoff.reject("handoff candidate disconnected");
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
        let lost_outbound = self
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == peer);
        if lost_outbound {
            if let Some(reason) = self.focus_watchdog.note_disconnected(Instant::now()) {
                self.note_watchdog_action(reason);
            }
            tracing::warn!(
                target = %hex(&peer.0),
                "outbound target disconnected; returning local input"
            );
            self.stop_outbound().await;
        }
        if self
            .leases
            .inbound()
            .is_some_and(|lease| lease.source == peer)
        {
            self.leases.clear_inbound();
            self.clear_entry_edge();
            self.shortcut_filter.reset();
            send_helper(&self.helper, HelperCommand::ReleaseAll).await;
            self.sync_focus_projection();
            tracing::info!(
                source = %hex(&peer.0),
                "inbound source disconnected; releasing injected state"
            );
        }
        if self
            .pending_input_ack
            .as_ref()
            .is_some_and(|pending| pending.peer == peer)
        {
            self.pending_input_ack = None;
        }
        self.last_input.remove(&peer);
        self.warp_pending = false;
        self.deferred_pointer.clear();
        self.early_pointer
            .retain(|(_, source, _, _)| *source != peer);
        refresh_network_status(
            &self.shared_status,
            &self.network_state,
            &self.peer_store,
            &self.connected,
        );
        let desired = self.session.capture_desired(self.focus, self.local);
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
        if !self
            .session
            .inbound_allowed(self.network_presence, peer, Self::now_ms())
        {
            let reason =
                self.session
                    .inbound_reject_reason(self.network_presence, peer, Self::now_ms());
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
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            self.buffer_early_pointer(peer, epoch, events);
            return;
        };
        if lease.source != peer {
            self.reject_input(
                peer,
                epoch,
                pointer_seq as u32,
                RejectReason::SourceMismatch,
            )
            .await;
            return;
        }
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, pointer_seq as u32, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch as u32 != epoch {
            // UDP can arrive before the reliable TCP claim that establishes
            // the new epoch. Hold it briefly instead of dropping the first
            // motion.
            self.buffer_early_pointer(peer, epoch, events);
            return;
        }
        self.last_remote_pointer_at = Some(Instant::now());
        let mut events = events;
        self.pointer_scaler.apply(&mut events);
        self.observe_inbound_motion(&events);
        self.leases
            .refresh_inbound(peer, lease.epoch, now, LEASE_TTL_MS);
        self.session.note_remote_unlock_source(peer);
        self.clear_rejection();
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&peer.0),
                    epoch: lease.epoch,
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
            MeshMessage::LeaseHandoff {
                owner,
                from,
                to,
                epoch,
                handoff_id,
                side,
                along,
                to_output,
                global_x,
                global_y,
                aligned,
            } => {
                self.on_lease_handoff(
                    peer, owner, from, to, epoch, handoff_id, side, along, to_output, global_x,
                    global_y, aligned,
                )
                .await
            }
            MeshMessage::LeaseHandoffReject {
                owner,
                from,
                to,
                epoch,
                handoff_id,
                reason,
            } => {
                self.on_handoff_reject(peer, owner, from, to, epoch, handoff_id, reason)
                    .await
            }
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
                owner, generation, ..
            } => {
                // Compatibility hint only. Routing, warp, and entry-edge
                // suppression all come from the per-target lease messages, so
                // an old Focus broadcast must never create or clear a lease.
                tracing::trace!(peer = %hex(&peer.0), %owner, generation, "ignoring focus hint");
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
        if !self
            .session
            .inbound_allowed(self.network_presence, source, Self::now_ms())
        {
            let reason =
                self.session
                    .inbound_reject_reason(self.network_presence, source, Self::now_ms());
            self.reject_input(peer, epoch, input_seq, reason).await;
            return;
        }
        if events.len() > 512 || !inbound_input_allowed(&events) {
            self.reject_input(peer, epoch, input_seq, RejectReason::InvalidInput)
                .await;
            return;
        }
        let now = Self::now_ms();
        let Some(lease) = self.leases.inbound() else {
            self.reject_input(peer, epoch, input_seq, RejectReason::NoLease)
                .await;
            return;
        };
        if lease.source != source {
            self.reject_input(peer, epoch, input_seq, RejectReason::SourceMismatch)
                .await;
            return;
        }
        if lease.is_expired(now) {
            self.reject_input(peer, epoch, input_seq, RejectReason::LeaseExpired)
                .await;
            return;
        }
        if lease.epoch as u32 != epoch {
            self.reject_input(peer, epoch, input_seq, RejectReason::NoLease)
                .await;
            return;
        }
        if events.iter().any(is_pointer_motion) {
            self.last_remote_pointer_at = Some(Instant::now());
        }
        self.observe_inbound_motion(&events);
        self.leases
            .refresh_inbound(source, lease.epoch, now, LEASE_TTL_MS);
        self.session.note_remote_unlock_source(source);
        self.clear_rejection();
        self.mesh
            .send(
                peer,
                MeshMessage::InputApplied {
                    target: hex(&self.local.0),
                    source: hex(&source.0),
                    epoch: lease.epoch,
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
        if away {
            if self
                .leases
                .outbound()
                .is_some_and(|lease| lease.target == target)
            {
                self.stop_outbound().await;
            }
            if self
                .leases
                .inbound()
                .is_some_and(|lease| lease.source == target)
            {
                self.leases.clear_inbound();
                self.clear_entry_edge();
                self.shortcut_filter.reset();
                send_helper(&self.helper, HelperCommand::ReleaseAll).await;
                self.sync_focus_projection();
            }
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
            .leases
            .outbound()
            .is_some_and(|lease| lease.target == left)
        {
            self.stop_outbound().await;
        }
        if self
            .leases
            .inbound()
            .is_some_and(|lease| lease.source == left)
        {
            self.leases.clear_inbound();
            self.clear_entry_edge();
            self.sync_focus_projection();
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
        let desired = self.session.capture_desired(self.focus, self.local);
        self.apply_capture(desired).await;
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
        self.release_all_leases(RejectReason::Unreachable).await;
        self.clear_rejection();
        self.network_presence = NetworkPresence::Closed;
        self.away_network = None;
        self.session.capture_intent = CaptureIntent::Off;
        if let Ok(mut status) = self.shared_status.lock() {
            status.enabled = false;
            status.pairing_error = Some(format!("network closed by {}", hex(&sender.0)));
        }
        self.shortcut_filter.reset();
        send_helper(&self.helper, HelperCommand::ReleaseAll).await;
        send_helper(&self.helper, HelperCommand::ReleaseLocal).await;
        self.local_capture = false;
        self.focus = self.local;
        self.clear_entry_edge();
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
        self.leases
            .cool_down(Self::now_ms(), self.conflict_cooldown_ms);
        self.release_all_leases(RejectReason::LocalInput).await;
        self.focus = self.local;
        self.clear_entry_edge();
        self.generation = takeover_generation(self.generation);
        self.pending_input_ack = None;
        self.clear_rejection();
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

    async fn on_input_event(&mut self, event: InputEvent) {
        if event.kind == 2 && self.pending_edge.is_some() {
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
        if self.handoff.is_some() {
            // Physical input during a retarget belongs to neither the old nor
            // the new target yet. Keep it ordered and bounded; the commit or
            // abort path replays it to whichever target wins.
            push_handoff_events(&mut self.handoff_buffer, events);
            return;
        }
        if !self.session.session_enabled(self.network_presence) {
            return;
        }
        if self.session.capture_intent != CaptureIntent::On {
            send_helper(
                &self.helper,
                HelperCommand::Apply(InputBatch {
                    epoch: self.generation as u32,
                    seq: self.seq,
                    events,
                }),
            )
            .await;
            return;
        }
        let outbound = self
            .outbound_active()
            .filter(|lease| self.connected.contains(&lease.target));
        if outbound.is_none() && self.outbound_active().is_some() {
            // The target vanished without a disconnect event. Never drop
            // physical input silently; return to local consumption.
            self.stop_outbound().await;
        }
        if let Some(lease) = outbound {
            let now = Instant::now();
            let lease_active = self.leases.inbound().is_some();
            let mut consumed = false;
            let mut reclaimed = false;
            if let Some(router) = self.emergency.as_mut() {
                for event in &events {
                    consumed |= router.consumes(event);
                    if router.observe(
                        *event,
                        now,
                        self.network_presence,
                        self.session.platform_session,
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
            self.leases
                .refresh_outbound(lease.target, lease.epoch, Self::now_ms(), LEASE_TTL_MS);
            self.note_outbound_input(lease.target, lease.epoch as u32, self.seq);
            if !events.is_empty()
                && events
                    .iter()
                    .all(|event| event.kind == 0 || event.kind == 2)
            {
                self.mesh
                    .send_pointer(
                        lease.target,
                        InputBatch {
                            epoch: lease.epoch as u32,
                            seq: self.seq,
                            events,
                        },
                    )
                    .await;
            } else {
                self.mesh
                    .send(
                        lease.target,
                        MeshMessage::Input {
                            source: hex(&self.local.0),
                            epoch: lease.epoch as u32,
                            seq: self.seq,
                            events,
                        },
                    )
                    .await;
            }
            return;
        }
        // Local physical input is never filtered by `blocked_shortcuts`; the
        // filter is applied only when remote events are injected.
        send_helper(
            &self.helper,
            HelperCommand::Apply(InputBatch {
                epoch: self.generation as u32,
                seq: self.seq,
                events,
            }),
        )
        .await;
    }
}

#[cfg(test)]
mod session_gate_runtime_tests {
    use limina_ipc::ReplyCode;
    use limina_node::input_state::{
        CaptureIntent, NetworkPresence, PlatformSession, RejectReason, UnlockContinuity,
        capture_desired, inbound_allowed_with_continuity,
    };
    use limina_node::session::{CaptureRefusal, SessionGate};
    use limina_proto::PeerId;

    const SOURCE: PeerId = PeerId([0xaa; 16]);

    #[test]
    fn gate_keeps_legacy_capture_and_inbound_decisions() {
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
        let continuities = [
            UnlockContinuity::Normal,
            UnlockContinuity::Grace {
                source: SOURCE,
                expires_at_ms: 500,
            },
            UnlockContinuity::Expired,
        ];
        for presence in presences {
            for platform_session in sessions {
                for remote_lock_allowed in [false, true] {
                    for unlock_continuity in continuities {
                        let gate = SessionGate {
                            platform_session,
                            remote_lock_allowed,
                            unlock_continuity,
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
                        let expected = inbound_allowed_with_continuity(
                            presence,
                            platform_session,
                            remote_lock_allowed,
                            unlock_continuity,
                            SOURCE,
                            100,
                        );
                        assert_eq!(
                            gate.inbound_allowed(presence, SOURCE, 100),
                            expected.is_ok()
                        );
                        assert_eq!(
                            gate.inbound_reject_reason(presence, SOURCE, 100),
                            expected.err().unwrap_or(RejectReason::NotTarget)
                        );
                    }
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
        assert!(!gate.inbound_allowed(NetworkPresence::Active, SOURCE, 0));
        assert_eq!(
            gate.inbound_reject_reason(NetworkPresence::Active, SOURCE, 0),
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

#[cfg(test)]
mod runtime_event_tests {
    use std::time::Duration;

    use super::*;

    struct FakeHelper {
        handle: HelperHandle,
        apply: mpsc::Receiver<HelperCommand>,
        critical: mpsc::UnboundedReceiver<HelperCommand>,
        warp: mpsc::Receiver<HelperCommand>,
    }

    fn fake_helper() -> FakeHelper {
        let (apply, apply_rx) = mpsc::channel(8);
        let (critical, critical_rx) = mpsc::unbounded_channel();
        let (warp, warp_rx) = mpsc::channel(4);
        FakeHelper {
            handle: HelperHandle {
                apply,
                critical,
                warp,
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
        let dir = tempfile::tempdir().expect("tempdir");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let identity = Arc::new(Identity::load_or_create(&config_dir).expect("identity"));
        let local = identity.peer_id();
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        let networks = NetworkStore::load(dir.path().join("networks.toml")).expect("network store");
        let network_state = Arc::new(Mutex::new(
            NetworkState::load(networks, local).expect("network state"),
        ));
        let layout_path = dir.path().join("layout.json");
        let layout = Arc::new(Mutex::new(load_layout(&layout_path)));
        let status = Arc::new(Mutex::new(Status::default()));
        let (events_tx, events_rx) = mpsc::channel(CONTROL_CHANNEL);
        let (mesh_tx, mesh_rx) = mpsc::channel(64);
        let mesh = start_mesh(
            identity.clone(),
            "test-node".to_owned(),
            "__inactive__".to_owned(),
            store.clone(),
            "127.0.0.1:0".parse().expect("listen address"),
            0,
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
            session_port: 0,
            task: Arc::new(Mutex::new(None)),
            events: events_tx.clone(),
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks: network_state.clone(),
            local_name: Arc::new(Mutex::new("test-node".to_owned())),
            connect_cancel: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: crate::pairing::PAIRING_CODE_TTL,
        });
        let (input_tx, input_rx) = mpsc::channel(16);
        let (clipboard_tx, _clipboard_rx) = broadcast::channel(16);
        let settings = LocalSettings::default();
        let mut watchdog = tokio::time::interval(Duration::from_secs(5));
        watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut focus_announce = tokio::time::interval(Duration::from_millis(200));
        focus_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut outputs_announce = tokio::time::interval(Duration::from_secs(5));
        outputs_announce.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let settings_path = dir.path().join("settings.toml");
        let focus_generation_path = dir.path().join("focus.generation");
        let runtime = Runtime {
            peer_store: store,
            layout,
            layout_path,
            local,
            name: "test-node".to_owned(),
            network_state,
            shared_status: status,
            identity,
            pairing,
            peer_outputs: HashMap::new(),
            mesh,
            helper,
            events_rx,
            mesh_rx,
            input_rx,
            _input_keepalive: input_tx,
            focus: local,
            generation: 1,
            focus_generation_path,
            focus_initialized: false,
            connected: HashSet::new(),
            seq: 0,
            pending: Vec::new(),
            last_input: HashMap::new(),
            watchdog,
            focus_announce,
            outputs_announce,
            edge_suppressed_until: None,
            entry_edge: None,
            entry_edge_armed: false,
            last_warp: None,
            warp_pending: false,
            deferred_pointer: Vec::new(),
            early_pointer: Vec::new(),
            emergency: None,
            focus_watchdog: FocusWatchdog::default(),
            watchdog_last_action: String::new(),
            network_presence: NetworkPresence::Left,
            away_network: None,
            session: SessionGate::default(),
            leases: LeaseBook::new(),
            last_input_reject: None,
            local_capture: false,
            target_uid: 0,
            seat: "seat-test".to_owned(),
            conflict_cooldown_ms: settings.conflict_cooldown_ms,
            conflict_pointer_preempts: settings.conflict_pointer_preempts,
            clipboard_enabled: false,
            clipboard_tx,
            clipboard_dedupe: ClipboardDedupe::default(),
            clipboard_active: HashMap::new(),
            shutdown_requested: false,
            shutdown: None,
            settings_path,
            settings,
            shortcut_filter: ShortcutFilter::new(Vec::new()),
            pointer_scaler: PointerScaler::default(),
            events_tx,
            pending_edge: None,
            pending_lease: None,
            last_input_applied: None,
            pending_input_ack: None,
            handoff: None,
            handoff_buffer: Vec::new(),
            target_handoff: TargetHandoffSlot::new(),
            last_resolved_handoff: None,
            handoff_id: 0,
            last_remote_pointer_at: None,
            last_local_pointer_at: None,
            local_monitor_available: false,
            edge_token: 0,
        };
        TestNode { runtime, _dir: dir }
    }

    fn allow_session(runtime: &mut Runtime) {
        runtime.session.platform_session = PlatformSession::Allowed;
        runtime.session.logind_lockdown = false;
        runtime.network_presence = NetworkPresence::Active;
    }

    fn manual_ready(runtime: &mut Runtime, target: PeerId) {
        allow_session(runtime);
        runtime
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        runtime.connected.insert(target);
        runtime.session.capture_intent = CaptureIntent::On;
    }

    async fn operate(runtime: &mut Runtime, target: PeerId) -> oneshot::Receiver<Reply> {
        let (reply, reply_rx) = oneshot::channel();
        runtime
            .on_control_event(Event::Operate {
                target: hex(&target.0),
                reply,
            })
            .await;
        reply_rx
    }

    async fn release_target(runtime: &mut Runtime) -> Reply {
        let (reply, reply_rx) = oneshot::channel();
        runtime
            .on_control_event(Event::ReleaseTarget { reply })
            .await;
        reply_rx.await.expect("release reply")
    }

    #[tokio::test]
    async fn manual_operate_rejects_bad_targets_and_unready_state() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let local = runtime.local;
        let target = PeerId([0xbb; 16]);

        let (reply_tx, reply_rx) = oneshot::channel();
        runtime
            .on_control_event(Event::Operate {
                target: "not-a-peer".to_owned(),
                reply: reply_tx,
            })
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
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("manual-network")
            .expect("active manual network");
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("offline target is rejected");
        assert_eq!(reply.code, Some(ReplyCode::EdgePeerDisconnected));

        runtime.connected.insert(target);
        runtime.settings.focus_lock = true;
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("focus lock is rejected");
        assert_eq!(reply.code, Some(ReplyCode::FocusLocked));
        runtime.settings.focus_lock = false;

        runtime.session.capture_intent = CaptureIntent::Off;
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("capture off is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is off");

        runtime.session.capture_intent = CaptureIntent::On;
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("blocked session is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is suspended");

        allow_session(runtime);
        let (dwell_tx, mut dwell_rx) = oneshot::channel();
        runtime.pending_edge = Some(PendingEdge {
            token: 9,
            output: 0,
            side: Side::Right,
            along: 500,
            reply: dwell_tx,
        });
        let mut reply_rx = operate(runtime, target).await;
        let reply = reply_rx.try_recv().expect("pending edge dwell is rejected");
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "edge dwell is pending");
        assert!(
            runtime.pending_edge.is_some(),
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
        runtime.leases.clear_inbound();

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
    async fn manual_operate_ack_activates_outbound_and_replies_once() {
        let mut node = test_node(None).await;
        let runtime = &mut node.runtime;
        let target = PeerId([0xcc; 16]);
        manual_ready(runtime, target);

        let reply_rx = operate(runtime, target).await;
        let pending = runtime.pending_lease.as_ref().expect("claim pending");
        let epoch = pending.epoch;
        assert_eq!(pending.side, None);
        assert_eq!(
            runtime.leases.outbound().map(|lease| lease.state),
            Some(OutboundState::Provisional)
        );
        assert_eq!(runtime.focus, runtime.local);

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
        assert_eq!(runtime.focus, target);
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
        assert_eq!(runtime.focus, runtime.local);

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
        assert_eq!(runtime.focus, runtime.local);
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
        runtime.pending_edge = Some(PendingEdge {
            token: 12,
            output: 0,
            side: Side::Left,
            along: 250,
            reply: dwell_tx,
        });
        let reply = release_target(runtime).await;
        assert!(reply.ok);
        assert_eq!(reply.message, "already local");
        assert!(
            runtime.pending_edge.is_none(),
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
        assert_eq!(runtime.focus, runtime.local);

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
            runtime.leases.inbound().is_some(),
            "manual release never clears an inbound lease"
        );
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
        node.runtime.session.capture_intent = CaptureIntent::On;
        node.runtime.local_capture = true;

        let (reply_tx, reply_rx) = oneshot::channel();
        node.runtime
            .on_control_event(Event::Capture {
                enabled: false,
                reply: reply_tx,
            })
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
        node.runtime
            .on_control_event(Event::Capture {
                enabled: false,
                reply: reply_tx,
            })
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
        node.runtime
            .on_control_event(Event::Capture {
                enabled: true,
                reply: reply_tx,
            })
            .await;
        let reply = reply_rx.await.expect("networkless capture reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::NoActiveNetwork));
        assert_eq!(reply.message, "no active network");

        node.runtime
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("test-network")
            .expect("active test network");
        let (reply_tx, reply_rx) = oneshot::channel();
        node.runtime
            .on_control_event(Event::Capture {
                enabled: true,
                reply: reply_tx,
            })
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

        node.runtime.session.platform_session = PlatformSession::Allowed;
        node.runtime.session.logind_lockdown = false;
        node.runtime.network_presence = NetworkPresence::Active;
        node.runtime.focus = PeerId([0x22; 16]);

        let (reply_tx, reply_rx) = oneshot::channel();
        node.runtime
            .on_control_event(Event::Capture {
                enabled: true,
                reply: reply_tx,
            })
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
        node.runtime
            .on_control_event(Event::Capture {
                enabled: true,
                reply: reply_tx,
            })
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
        node.runtime
            .on_control_event(Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                reply: reply_tx,
            })
            .await;
        let reply = reply_rx.await.expect("suspended edge reply");
        assert!(!reply.ok);
        assert_eq!(reply.code, Some(ReplyCode::CaptureSuspended));
        assert_eq!(reply.message, "capture is suspended");

        allow_session(&mut node.runtime);
        node.runtime
            .network_state
            .lock()
            .expect("network state mutex")
            .create_active("test-network")
            .expect("active test network");
        node.runtime
            .on_control_event(Event::OutputsReported {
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
            })
            .await;
        {
            let status = node.runtime.shared_status.lock().expect("status mutex");
            let local = hex(&node.runtime.local.0);
            let peer = status
                .peer_outputs
                .iter()
                .find(|peer| peer.peer_id == local)
                .expect("local output hint projected");
            assert_eq!(peer.revision, 5);
            assert_eq!(peer.outputs.len(), 1);
            assert_eq!(peer.outputs[0].width, 1280);
            assert!(status.layout.is_some(), "layout projected from topology");
        }

        // The output exists but no topology edge maps it, so the hint resolves
        // to the explicit "no peer on that edge" reply.
        let (reply_tx, reply_rx) = oneshot::channel();
        node.runtime
            .on_control_event(Event::Edge {
                output: 0,
                side: Side::Right,
                along: 500,
                reply: reply_tx,
            })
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
            warp: _warp,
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
            let inbound = status.inbound.as_ref().expect("inbound lease projected");
            assert_eq!(inbound.target, target);
            assert_eq!(inbound.source, source);
            assert_eq!(inbound.epoch, 7);
            assert_eq!(status.lease.as_ref().map(|lease| lease.epoch), Some(7));
        }
        assert!(
            critical.try_recv().is_err(),
            "a claim without a side does not warp"
        );

        node.runtime
            .on_lease_release(peer, target.clone(), source.clone(), 7)
            .await;
        assert!(matches!(critical.try_recv(), Ok(HelperCommand::ReleaseAll)));
        assert!(critical.try_recv().is_err());
        node.runtime.refresh_runtime_status();
        {
            let status = node.runtime.shared_status.lock().expect("status mutex");
            assert!(status.inbound.is_none());
            assert!(status.lease.is_none());
        }

        // A stale/duplicate release cannot release the helper again.
        node.runtime.on_lease_release(peer, target, source, 7).await;
        assert!(critical.try_recv().is_err());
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
        node.runtime.session.capture_intent = CaptureIntent::Off;
        node.runtime.generation = 7;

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
        node.runtime.session.capture_intent = CaptureIntent::On;
        node.runtime.on_input_event(rel_event(0, 3)).await;
        node.runtime.on_input_event(syn_event()).await;
        let Some(HelperCommand::Apply(batch)) = apply.try_recv().ok() else {
            panic!("capture-on without a target must forward locally");
        };
        assert_eq!(batch.seq, 2);

        // A session-disabled frame is dropped after the sequence advances.
        node.runtime.session.capture_intent = CaptureIntent::Off;
        node.runtime.session.platform_session = PlatformSession::Locked;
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
}
