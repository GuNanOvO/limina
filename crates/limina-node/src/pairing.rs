use crate::status_feed::StatusFeed;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use limina_config::{Identity, NEW_NETWORK_NAME, PeerRecord, PeerStore};
use limina_ipc::{PairingInfo, PairingTarget, Reply, ReplyCode, Status};
use limina_node::hex;
use limina_node::naming::{network_display_name, peer_display_name};
use limina_node::network::NetworkState;
use limina_pair::{
    PairTransportError, PairedPeer, PairingCode, PairingError, PairingIntent, PairingMetadata,
    pair_controlled_v2_with_finalize, pair_controller_v2_with_finalize,
};
use limina_proto::PeerId;
use limina_tls::fingerprint;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::audit::AuditLog;
use crate::consts::SESSION_PORT;
use crate::events::Event;
use crate::status_view::refresh_network_status;

pub(crate) fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        tracing::warn!("recovering a poisoned node mutex");
        poisoned.into_inner()
    })
}

const PAIRING_COOLDOWN: Duration = Duration::from_secs(10);
const INSTALL_RUNNING: u8 = 0;
const INSTALL_CANCELLED: u8 = 1;
const INSTALL_COMMITTED: u8 = 2;
pub(crate) const PAIRING_CODE_TTL: Duration = Duration::from_secs(120);
const MAX_PAIRING_MISMATCHES: u32 = 5;
const MAX_CONCURRENT_PAIRING_HANDSHAKES: usize = 2;
const MAX_PENDING_PAIRING_CONNECTIONS: usize = 32;
const PAIRING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Clients that connect but send no first frame are dropped quickly so they
/// cannot occupy a handshake permit for the whole code lifetime.
const PAIRING_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

fn cooldown_remaining_at(until: Option<Instant>, now: Instant) -> Option<u64> {
    let deadline = until?;
    if now >= deadline {
        return None;
    }
    Some((deadline - now).as_secs().max(1))
}

fn begin_cooldown(until: &Arc<Mutex<Option<Instant>>>) {
    if let Ok(mut until) = until.lock() {
        *until = Some(Instant::now() + PAIRING_COOLDOWN);
    }
}

fn clear_cooldown(until: &Arc<Mutex<Option<Instant>>>) {
    if let Ok(mut until) = until.lock() {
        *until = None;
    }
}

fn configured_pair_port(listen: &str) -> Option<u16> {
    listen
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|address| address.port())
        .filter(|port| *port != 0)
}

/// Stream wrapper that bounds only the first inbound pairing frame. The
/// controlled side writes its offer before its first read; a client that never
/// replies is dropped quickly instead of holding a handshake permit for the
/// full handshake timeout.
struct FirstReadTimeout {
    stream: TcpStream,
    first_read_done: bool,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

impl FirstReadTimeout {
    fn new(stream: TcpStream, deadline: tokio::time::Instant) -> Self {
        Self {
            stream,
            first_read_done: false,
            sleep: Box::pin(tokio::time::sleep_until(deadline)),
        }
    }
}

impl AsyncRead for FirstReadTimeout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.first_read_done {
            match Pin::new(&mut this.stream).poll_read(cx, buf) {
                Poll::Ready(result) => {
                    this.first_read_done = true;
                    return Poll::Ready(result);
                }
                Poll::Pending => {
                    if this.sleep.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "pairing first frame timed out",
                        )));
                    }
                    return Poll::Pending;
                }
            }
        }
        Pin::new(&mut this.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for FirstReadTimeout {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

fn pairing_expiry_secs(ttl: Duration) -> u64 {
    let seconds = ttl.as_secs();
    if ttl.subsec_nanos() == 0 {
        seconds
    } else {
        seconds.saturating_add(1)
    }
}

fn pairing_session_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(hex(&bytes))
}

async fn update_discovery_pairing(
    shared: Option<&Arc<Mutex<limina_discovery::Announcement>>>,
    active: bool,
    session_id: Option<String>,
    expires_in_secs: Option<u64>,
    pair_port: Option<u16>,
) {
    let Some(shared) = shared else {
        return;
    };
    let snapshot = {
        let Ok(mut announcement) = shared.lock() else {
            return;
        };
        let port = pair_port.unwrap_or(announcement.pair_port);
        if announcement.pairing_active == active
            && announcement.pairing_session_id == session_id
            && announcement.pairing_expires_in_secs == expires_in_secs
            && announcement.pair_port == port
        {
            return;
        }
        announcement.pairing_active = active;
        announcement.pairing_session_id = session_id;
        announcement.pairing_expires_in_secs = expires_in_secs;
        announcement.pair_port = port;
        announcement.clone()
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = limina_discovery::pulse_announcement(&snapshot).await;
        });
    }
}

pub(crate) struct PairingService {
    pub(crate) identity: Arc<Identity>,
    pub(crate) store: Arc<Mutex<PeerStore>>,
    pub(crate) status: Arc<StatusFeed>,
    pub(crate) local: PeerId,
    pub(crate) default_listen: String,
    pub(crate) session_port: u16,
    pub(crate) task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    pub(crate) events: mpsc::Sender<Event>,
    pub(crate) operation: Arc<tokio::sync::Mutex<()>>,
    pub(crate) networks: Arc<Mutex<NetworkState>>,
    pub(crate) local_name: Arc<Mutex<String>>,
    pub(crate) discovery_announcement: Option<Arc<Mutex<limina_discovery::Announcement>>>,
    pub(crate) connect_cancel: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    pub(crate) install_token: Arc<Mutex<Option<InstallToken>>>,
    pub(crate) cooldown_until: Arc<Mutex<Option<Instant>>>,
    pub(crate) code_ttl: Duration,
    pub(crate) audit: Option<Arc<AuditLog>>,
}

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn pairing_success_text(local_name: &str, peer_name: &str, cert: &[u8]) -> String {
    format!(
        "paired with {} ({}) as {}",
        peer_display_name(Some(peer_name)),
        limina_node::hex(&fingerprint(cert)),
        local_name
    )
}

fn clean_network_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return None;
    }
    Some(name.to_owned())
}

fn valid_network_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw != limina_config::INACTIVE_NETWORK
        && !raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NetworkPlan {
    network_id: String,
    network_name: String,
}

fn negotiate_network(
    local: &PairingMetadata,
    remote: &PairedPeer,
    session_id: &str,
) -> Result<NetworkPlan, String> {
    if !valid_network_id(session_id) {
        return Err("pairing session id cannot be used as a network id".to_owned());
    }
    let local_has = !local.network_id.is_empty();
    let remote_has = !remote.network_id.is_empty();
    if (local_has && !valid_network_id(&local.network_id))
        || (remote_has && !valid_network_id(&remote.network_id))
    {
        return Err("pairing metadata contains an invalid network id".to_owned());
    }
    let local_join = match &local.intent {
        PairingIntent::JoinActiveNetwork { network_id } => Some(network_id.as_str()),
        _ => None,
    };
    let remote_join = match &remote.intent {
        PairingIntent::JoinActiveNetwork { network_id } => Some(network_id.as_str()),
        _ => None,
    };
    let local_new = match &local.intent {
        PairingIntent::CreateNewNetwork { name } => Some(name.trim().to_owned()),
        _ => None,
    };
    let remote_new = match &remote.intent {
        PairingIntent::CreateNewNetwork { name } => Some(name.trim().to_owned()),
        _ => None,
    };
    if local_new.is_some() || remote_new.is_some() {
        if local_join.is_some() || remote_join.is_some() {
            return Err("pairing network intents conflict".to_owned());
        }
        let network_name = match (local_new, remote_new) {
            (Some(left), Some(right)) if left != right => {
                return Err("pairing network creation intents conflict".to_owned());
            }
            (Some(name), _) | (_, Some(name)) => {
                clean_network_name(&name).ok_or_else(|| "invalid new network name".to_owned())?
            }
            (None, None) => unreachable!(),
        };
        return Ok(NetworkPlan {
            network_id: session_id.to_owned(),
            network_name,
        });
    }
    if local_has != remote_has {
        let (id, name) = if local_has {
            (&local.network_id, &local.network_name)
        } else {
            (&remote.network_id, &remote.network_name)
        };
        if local_join.is_some_and(|join| join != id) || remote_join.is_some_and(|join| join != id) {
            return Err("pairing network intent conflicts with the existing network".to_owned());
        }
        return Ok(NetworkPlan {
            network_id: id.clone(),
            network_name: network_display_name(Some(name)),
        });
    }
    if !local_has && !remote_has {
        if local_join.is_some() || remote_join.is_some() {
            return Err("pairing network intent references an unavailable network".to_owned());
        }
        return Ok(NetworkPlan {
            network_id: session_id.to_owned(),
            network_name: NEW_NETWORK_NAME.to_owned(),
        });
    }
    if local.network_id == remote.network_id {
        if local_join.is_some_and(|join| join != local.network_id)
            || remote_join.is_some_and(|join| join != remote.network_id)
        {
            return Err("pairing network intent conflicts with the existing network".to_owned());
        }
        return Ok(NetworkPlan {
            network_id: local.network_id.clone(),
            network_name: network_display_name(Some(&local.network_name)),
        });
    }
    match (local_join, remote_join) {
        (Some(left), Some(right)) if left != right => {
            Err("pairing network intents conflict".to_owned())
        }
        (Some(target), _) | (_, Some(target)) => {
            let name = if target == local.network_id {
                &local.network_name
            } else if target == remote.network_id {
                &remote.network_name
            } else {
                return Err("pairing network intent targets an unknown network".to_owned());
            };
            Ok(NetworkPlan {
                network_id: target.to_owned(),
                network_name: network_display_name(Some(name)),
            })
        }
        (None, None) => Err(
            "devices are in different networks; choose an explicit join or new-network intent"
                .to_owned(),
        ),
    }
}

struct PairingInstall {
    peer_id: PeerId,
    cert: Vec<u8>,
    network_id: String,
    peer_name: String,
}

#[derive(Clone)]
pub(crate) struct InstallToken {
    state: Arc<AtomicU8>,
    finished: Arc<tokio::sync::watch::Sender<bool>>,
}

impl InstallToken {
    fn new() -> Self {
        let (finished, _) = tokio::sync::watch::channel(false);
        Self {
            state: Arc::new(AtomicU8::new(INSTALL_RUNNING)),
            finished: Arc::new(finished),
        }
    }

    fn try_commit(&self) -> bool {
        self.state
            .compare_exchange(
                INSTALL_RUNNING,
                INSTALL_COMMITTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                INSTALL_RUNNING,
                INSTALL_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn is_committed(&self) -> bool {
        self.state.load(Ordering::SeqCst) == INSTALL_COMMITTED
    }

    fn finish(&self) {
        self.finished.send_replace(true);
    }

    async fn wait_finished(&self) {
        let mut finished = self.finished.subscribe();
        let _ = finished.wait_for(|done| *done).await;
    }
}

struct InstallFinish(InstallToken);

impl Drop for InstallFinish {
    fn drop(&mut self) {
        self.0.finish();
    }
}

struct InstallContext {
    local: PeerId,
    local_name: String,
    networks: Arc<Mutex<NetworkState>>,
    store: Arc<Mutex<PeerStore>>,
    install_token: InstallToken,
}

struct ConnectRequest<'a> {
    address: &'a str,
    code: &'a str,
    name: Option<&'a str>,
    expected_peer_id: Option<PeerId>,
    expected_session_id: Option<&'a str>,
    target: &'a PairingTarget,
    install_token: InstallToken,
}

struct StartMetadata {
    metadata: PairingMetadata,
    info_network_id: Option<String>,
    info_network_name: Option<String>,
}

fn format_peer_address(ip: std::net::IpAddr, port: u16) -> String {
    std::net::SocketAddr::new(ip, port).to_string()
}

/// Reconstruct the real connected-peer set for status refreshes performed by
/// the pairing task. Status peers are already scoped to the active network and
/// carry the runtime's authoritative connected flags.
fn connected_peers(
    status: &Arc<StatusFeed>,
    networks: &Arc<Mutex<NetworkState>>,
    store: &Arc<Mutex<PeerStore>>,
) -> HashSet<PeerId> {
    let active = lock_recover(networks).active().map(ToOwned::to_owned);
    let Some(active) = active else {
        return HashSet::new();
    };
    let online: HashSet<String> = status
        .lock()
        .map(|status| {
            status
                .peers
                .iter()
                .filter(|peer| peer.connected)
                .map(|peer| peer.peer_id.clone())
                .collect()
        })
        .unwrap_or_default();
    lock_recover(store)
        .iter_network(&active)
        .filter(|record| online.contains(&hex(&record.peer_id.0)))
        .map(|record| record.peer_id)
        .collect()
}

fn install_pairing_blocking(
    context: &InstallContext,
    local_metadata: &PairingMetadata,
    remote: &PairedPeer,
    host: std::net::IpAddr,
    preferred_name: Option<&str>,
) -> Result<PairingInstall, (ReplyCode, String)> {
    let local = context.local;
    let local_name = &context.local_name;
    let plan = negotiate_network(local_metadata, remote, &remote.session_id)
        .map_err(|message| (ReplyCode::PairingFailed, message))?;
    let peer_name = preferred_name
        .and_then(limina_node::naming::normalize_name)
        .unwrap_or_else(|| peer_display_name(Some(&remote.device_name)));
    let port = if remote.session_port == 0 {
        SESSION_PORT
    } else {
        remote.session_port
    };
    let record = PeerRecord::new_with_cert(remote.peer_id, peer_name.clone(), remote.cert.clone())
        .and_then(|record| {
            record
                .with_address(format_peer_address(host, port))
                .map(|record| record.with_session_port(port))
                .and_then(|record| record.with_network(plan.network_id.clone()))
        })
        .map_err(|err| (ReplyCode::PeerStoreFailed, err.to_string()))?;

    let mut state = lock_recover(&context.networks);
    let mut peer_store = lock_recover(&context.store);
    let _config_lock = limina_config::lock_config_state(peer_store.path()).map_err(|err| {
        (
            ReplyCode::NetworkJoinFailed,
            format!("network join failed: {err}"),
        )
    })?;
    if state
        .store()
        .get(&plan.network_id)
        .is_some_and(|network| network.closed)
    {
        return Err((
            ReplyCode::NetworkJoinFailed,
            "network join failed: network is closed".to_owned(),
        ));
    }
    let existing_network = state.store().get(&plan.network_id).is_some();
    let state_before = state.clone();
    // Reload under the held config lock so rollback restores the actual
    // on-disk peer state rather than a stale in-memory snapshot.
    *peer_store = PeerStore::load(peer_store.path()).map_err(|err| {
        (
            ReplyCode::PeerStoreFailed,
            format!("peer record failed: {err}"),
        )
    })?;
    let previous_peer = peer_store.get_in(&plan.network_id, remote.peer_id).cloned();
    if !context.install_token.try_commit() {
        return Err((
            ReplyCode::PairingCancelled,
            "pairing cancelled before install commit".to_owned(),
        ));
    }
    let _install_finish = InstallFinish(context.install_token.clone());
    // Persist the peer before touching active-network state. A peer-store
    // failure must not leave the node switched into a network without the
    // pairing record.
    peer_store.upsert(record).map_err(|err| {
        (
            ReplyCode::PeerStoreFailed,
            format!("peer record failed: {err}"),
        )
    })?;
    let state_result: Result<(), Box<dyn std::error::Error>> = (|| {
        if existing_network {
            if state.active() != Some(plan.network_id.as_str()) {
                state.activate(&plan.network_id)?;
            }
        } else {
            let mut topology = limina_layout::Topology::empty(local, local_name);
            let _ = topology.upsert_node(remote.peer_id, &peer_name);
            state.join(
                &plan.network_id,
                &plan.network_name,
                topology.announcement(),
            )?;
            if state.active() != Some(plan.network_id.as_str()) {
                state.activate(&plan.network_id)?;
            }
        }
        let _ = state.add_member(remote.peer_id, &peer_name)?;
        let _ = state.place_new_member(remote.peer_id)?;
        Ok(())
    })();
    if let Err(err) = state_result {
        *state = state_before;
        if let Err(restore_err) = state.persist_store() {
            tracing::error!(%restore_err, "could not restore networks.toml after failed pairing");
        }
        let restored = if let Some(previous) = previous_peer {
            peer_store.upsert_reloading(previous)
        } else {
            peer_store
                .remove_in(&plan.network_id, remote.peer_id)
                .map(|_| ())
        };
        if let Err(restore_err) = restored {
            tracing::error!(%restore_err, "could not restore peers.toml after failed pairing");
        }
        return Err((
            ReplyCode::NetworkJoinFailed,
            format!("network join failed: {err}"),
        ));
    }
    Ok(PairingInstall {
        peer_id: remote.peer_id,
        cert: remote.cert.clone(),
        network_id: plan.network_id,
        peer_name,
    })
}

async fn install_pairing(
    context: InstallContext,
    local_metadata: PairingMetadata,
    remote: PairedPeer,
    host: std::net::IpAddr,
    preferred_name: Option<String>,
) -> Result<PairingInstall, (ReplyCode, String)> {
    match tokio::task::spawn_blocking(move || {
        install_pairing_blocking(
            &context,
            &local_metadata,
            &remote,
            host,
            preferred_name.as_deref(),
        )
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err((
            ReplyCode::NetworkJoinFailed,
            format!("network join failed: pairing persistence task failed: {err}"),
        )),
    }
}

/// The controlled handshake invokes its finalize callback synchronously before
/// sending the acceptance ack. Persist on the blocking pool and wait for its
/// result so a failed install still refuses the ack.
fn install_pairing_blocking_wait(
    context: InstallContext,
    local_metadata: PairingMetadata,
    remote: PairedPeer,
    host: std::net::IpAddr,
    preferred_name: Option<String>,
) -> Result<PairingInstall, (ReplyCode, String)> {
    let handle = tokio::runtime::Handle::try_current().map_err(|_| {
        (
            ReplyCode::NetworkJoinFailed,
            "network join failed: pairing persistence task failed".to_owned(),
        )
    })?;
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let task = tokio::task::spawn_blocking(move || {
        let result = install_pairing_blocking(
            &context,
            &local_metadata,
            &remote,
            host,
            preferred_name.as_deref(),
        );
        let _ = result_tx.send(result);
    });
    drop(task);
    let wait = || {
        result_rx.recv().unwrap_or_else(|_| {
            Err((
                ReplyCode::NetworkJoinFailed,
                "network join failed: pairing persistence task failed".to_owned(),
            ))
        })
    };
    if matches!(
        handle.runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread
    ) {
        tokio::task::block_in_place(wait)
    } else {
        wait()
    }
}

enum ConnectionOutcome {
    Success(PairingInstall),
    Mismatch,
    Malformed,
    Ignored,
}

fn is_malformed_pairing_error(err: &PairTransportError) -> bool {
    matches!(
        err,
        PairTransportError::Pair(
            PairingError::Crypto
                | PairingError::Protocol
                | PairingError::InvalidSession
                | PairingError::InvalidCertificate
                | PairingError::InvalidNetwork
                | PairingError::InvalidDeviceName
        ) | PairTransportError::Decode(_)
            | PairTransportError::TooLarge
    )
}

impl PairingService {
    fn refresh_discovery_announcement(&self) {
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        let local_name = lock_recover(&self.local_name).clone();
        let (network_id, network_name) = {
            let state = lock_recover(&self.networks);
            let network_id = state.active().map(ToOwned::to_owned);
            let network_name = network_id.as_ref().and_then(|id| {
                state
                    .store()
                    .get(id)
                    .map(|record| network_display_name(Some(&record.name)))
            });
            (network_id, network_name)
        };
        if let Ok(mut announcement) = shared.lock() {
            announcement.name = local_name;
            announcement.network_id = network_id;
            announcement.network_name = network_name;
        }
    }

    fn cooldown_remaining(&self) -> Option<u64> {
        let mut until = self.cooldown_until.lock().ok()?;
        let deadline = (*until)?;
        let now = Instant::now();
        let remaining = cooldown_remaining_at(Some(deadline), now);
        if remaining.is_none() {
            *until = None;
        }
        remaining
    }

    fn listener_active(&self) -> bool {
        let Ok(mut slot) = self.task.lock() else {
            return true;
        };
        if slot.as_ref().is_some_and(|task| task.is_finished()) {
            *slot = None;
        }
        slot.is_some()
    }

    async fn cancel_current_install(&self) {
        let token = self.install_token.lock().ok().and_then(|slot| slot.clone());
        if let Some(token) = token {
            let cancelled = token.cancel();
            if !cancelled && token.is_committed() {
                token.wait_finished().await;
            }
        }
    }

    async fn cancel_connect(&self) {
        self.cancel_current_install().await;
        let sender = self
            .connect_cancel
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
    }

    fn cooldown_reply(&self) -> Option<Reply> {
        self.cooldown_remaining().map(|seconds| {
            Reply::coded(
                ReplyCode::PairingCooldown,
                format!("pairing cooldown active for {seconds}s"),
            )
            .with_param("seconds", seconds.to_string())
        })
    }

    pub(crate) fn set_local_name(&self, name: &str) {
        if let Ok(mut local_name) = self.local_name.lock() {
            *local_name = name.to_owned();
        }
    }

    pub(crate) fn snapshot(&self) -> Option<Status> {
        self.status.lock().ok().map(|status| status.clone())
    }

    async fn abort(&self) {
        self.cancel_current_install().await;
        let task = self.task.lock().ok().and_then(|mut slot| slot.take());
        let had_task = task.is_some();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        if had_task && let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
        }
        update_discovery_pairing(
            self.discovery_announcement.as_ref(),
            false,
            None,
            None,
            configured_pair_port(&self.default_listen),
        )
        .await;
    }

    fn active_network_context(&self) -> (Option<String>, Option<String>) {
        let state = lock_recover(&self.networks);
        let id = state.active().map(ToOwned::to_owned);
        let name = id.as_ref().and_then(|id| {
            state
                .store()
                .get(id)
                .map(|record| network_display_name(Some(&record.name)))
        });
        (id, name)
    }

    fn local_metadata(
        &self,
        network_id: String,
        network_name: String,
        intent: PairingIntent,
    ) -> PairingMetadata {
        PairingMetadata {
            cert: self.identity.tls().cert_der().to_vec(),
            session_port: self.session_port,
            network_id,
            network_name,
            device_name: lock_recover(&self.local_name).clone(),
            intent,
        }
    }

    fn start_metadata(&self, target: &PairingTarget) -> Result<StartMetadata, (ReplyCode, String)> {
        let (active_id, active_name) = self.active_network_context();
        match target {
            PairingTarget::Auto => {
                let metadata = self.local_metadata(
                    active_id.clone().unwrap_or_default(),
                    active_name.clone().unwrap_or_default(),
                    PairingIntent::Auto,
                );
                let info_name = Some(active_name.unwrap_or_else(|| NEW_NETWORK_NAME.to_owned()));
                Ok(StartMetadata {
                    metadata,
                    info_network_id: active_id,
                    info_network_name: info_name,
                })
            }
            PairingTarget::JoinActiveNetwork { network_id } => {
                if !valid_network_id(network_id) {
                    return Err((
                        ReplyCode::NetworkSetupFailed,
                        "invalid network id".to_owned(),
                    ));
                }
                let state = lock_recover(&self.networks);
                let active_match = state.active() == Some(network_id.as_str());
                let name = state
                    .store()
                    .get(network_id)
                    .filter(|record| !record.closed)
                    .map(|record| network_display_name(Some(&record.name)));
                drop(state);
                let Some(name) = name.filter(|_| active_match) else {
                    return Err((
                        ReplyCode::NetworkNotActive,
                        format!("network {network_id} is not active"),
                    ));
                };
                let metadata = self.local_metadata(
                    network_id.clone(),
                    name.clone(),
                    PairingIntent::JoinActiveNetwork {
                        network_id: network_id.clone(),
                    },
                );
                Ok(StartMetadata {
                    metadata,
                    info_network_id: Some(network_id.clone()),
                    info_network_name: Some(name),
                })
            }
            PairingTarget::CreateNewNetwork { name } => {
                let clean = clean_network_name(name).ok_or_else(|| {
                    (
                        ReplyCode::NetworkSetupFailed,
                        "invalid network name".to_owned(),
                    )
                })?;
                let metadata = self.local_metadata(
                    active_id.unwrap_or_default(),
                    active_name.unwrap_or_default(),
                    PairingIntent::CreateNewNetwork {
                        name: clean.clone(),
                    },
                );
                Ok(StartMetadata {
                    metadata,
                    info_network_id: None,
                    info_network_name: Some(clean),
                })
            }
        }
    }

    fn connect_metadata(
        &self,
        target: &PairingTarget,
    ) -> Result<PairingMetadata, (ReplyCode, String)> {
        let (active_id, active_name) = self.active_network_context();
        let network_id = active_id.unwrap_or_default();
        let network_name = active_name.unwrap_or_default();
        match target {
            PairingTarget::Auto => {
                Ok(self.local_metadata(network_id, network_name, PairingIntent::Auto))
            }
            PairingTarget::JoinActiveNetwork {
                network_id: target_id,
            } => {
                if !valid_network_id(target_id) {
                    return Err((
                        ReplyCode::NetworkSetupFailed,
                        "invalid network id".to_owned(),
                    ));
                }
                Ok(self.local_metadata(
                    network_id,
                    network_name,
                    PairingIntent::JoinActiveNetwork {
                        network_id: target_id.clone(),
                    },
                ))
            }
            PairingTarget::CreateNewNetwork { name } => {
                let clean = clean_network_name(name).ok_or_else(|| {
                    (
                        ReplyCode::NetworkSetupFailed,
                        "invalid network name".to_owned(),
                    )
                })?;
                Ok(self.local_metadata(
                    network_id,
                    network_name,
                    PairingIntent::CreateNewNetwork { name: clean },
                ))
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn start(&self, listen: Option<&str>) -> Reply {
        self.start_with_target(listen, PairingTarget::Auto).await
    }

    pub(crate) async fn start_with_target(
        &self,
        listen: Option<&str>,
        target: PairingTarget,
    ) -> Reply {
        let _operation = self.operation.lock().await;
        self.abort().await;
        if self
            .connect_cancel
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false)
        {
            return Reply::coded(
                ReplyCode::PairingFailed,
                "another pairing operation is active",
            )
            .with_param("address", listen.unwrap_or(&self.default_listen));
        }
        if let Some(reply) = self.cooldown_reply() {
            return reply;
        }
        let address: std::net::SocketAddr = match (listen.unwrap_or(&self.default_listen)).parse() {
            Ok(address) => address,
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingInvalidAddress,
                    format!("invalid pairing address: {err}"),
                )
                .with_param("address", listen.unwrap_or(self.default_listen.as_str()));
            }
        };
        let (listener, actual) = match bind_pairing_listener(address).await {
            Ok((listener, actual)) => (listener, actual),
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingListenFailed,
                    format!("pairing listen failed: {err}"),
                )
                .with_param("address", address.to_string());
            }
        };
        let StartMetadata {
            metadata: local_metadata,
            info_network_id,
            info_network_name,
        } = match self.start_metadata(&target) {
            Ok(value) => value,
            Err((code, message)) => return Reply::coded(code, message),
        };
        self.refresh_discovery_announcement();
        let code = match PairingCode::generate() {
            Ok(code) => code,
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingCodeFailed,
                    format!("pairing code failed: {err}"),
                );
            }
        };
        let session_id = match pairing_session_id() {
            Some(session_id) => session_id,
            None => {
                return Reply::coded(
                    ReplyCode::PairingCodeFailed,
                    "pairing session randomness failed",
                );
            }
        };
        let expires_in_secs = pairing_expiry_secs(self.code_ttl);
        let info = PairingInfo {
            code: code.to_string(),
            address: actual.to_string(),
            network_id: info_network_id.clone(),
            network_name: info_network_name.clone(),
            expires_at_unix_ms: Some(
                unix_ms_now()
                    .saturating_add(self.code_ttl.as_millis().min(u128::from(u64::MAX)) as u64),
            ),
            source: None,
            single_use: true,
        };
        if let Some(id) = info_network_id.as_ref() {
            let _ = self
                .events
                .send(Event::NetworkPrepared { id: id.clone() })
                .await;
        }
        let connected = connected_peers(&self.status, &self.networks, &self.store);
        refresh_network_status(&self.status, &self.networks, &self.store, &connected);
        if let Ok(mut status) = self.status.lock() {
            status.pairing = Some(info.clone());
            status.pairing_active = true;
            status.pairing_error = None;
            status.pairing_result = None;
            status.pairing_peer_name = None;
            status.pairing_peer_fingerprint = None;
        }
        update_discovery_pairing(
            self.discovery_announcement.as_ref(),
            true,
            Some(session_id.clone()),
            Some(expires_in_secs),
            Some(actual.port()),
        )
        .await;
        let discovery_announcement_for_task = self.discovery_announcement.clone();
        let restore_pair_port = configured_pair_port(&self.default_listen);
        let store = self.store.clone();
        let status = self.status.clone();
        let events = self.events.clone();
        let networks = self.networks.clone();
        let local_name_for_task = lock_recover(&self.local_name).clone();
        let local_id = self.local;
        let cooldown_until = self.cooldown_until.clone();
        let task_slot = self.task.clone();
        let code_display = code.to_string();
        let audit = self.audit.clone();
        let code = Arc::new(code);
        let session_id = session_id.clone();
        let local_metadata = Arc::new(local_metadata);
        let code_ttl = self.code_ttl;
        let install_token = InstallToken::new();
        if let Ok(mut slot) = self.install_token.lock() {
            *slot = Some(install_token.clone());
        }
        let task = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + code_ttl;
            let mut mismatches = 0u32;
            let mut backoff_until: Option<tokio::time::Instant> = None;
            let permits = Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_PAIRING_HANDSHAKES,
            ));
            let pending_slots =
                Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PAIRING_CONNECTIONS));
            let attempt_gate = Arc::new(tokio::sync::Mutex::new(()));
            let gate_closed_until: Arc<Mutex<Option<tokio::time::Instant>>> =
                Arc::new(Mutex::new(None));
            let mut connections = tokio::task::JoinSet::new();
            let claimed = Arc::new(AtomicBool::new(false));
            let (outcome_tx, mut outcome_rx) = mpsc::channel::<(
                ConnectionOutcome,
                oneshot::Sender<()>,
            )>(MAX_CONCURRENT_PAIRING_HANDSHAKES);
            let mut pending_ack: Option<oneshot::Sender<()>> = None;
            let result = 'accept: loop {
                while connections.try_join_next().is_some() {}
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break Err("pairing code expired".to_owned());
                }
                if let Some(until) = backoff_until {
                    if now < until {
                        tokio::time::sleep_until(until).await;
                        backoff_until = None;
                        if let Ok(mut closed) = gate_closed_until.lock() {
                            *closed = None;
                        }
                        continue;
                    }
                    backoff_until = None;
                    if let Ok(mut closed) = gate_closed_until.lock() {
                        *closed = None;
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        break 'accept Err("pairing code expired".to_owned());
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, peer)) => {
                                // Bound accepted-but-not-started connections so a
                                // stalled burst cannot queue arbitrarily or
                                // exhaust the pairing code lifetime.
                                let Ok(pending_slot) = pending_slots.clone().try_acquire_owned()
                                else {
                                    tracing::debug!(
                                        target: "limina_node::pairing",
                                        "pairing pending connection limit reached; closing excess connection"
                                    );
                                    drop(stream);
                                    continue;
                                };
                                if let Ok(mut status) = status.lock()
                                    && let Some(info) = status.pairing.as_mut() {
                                        info.source = Some(peer.ip().to_string());
                                    }
                                let code = code.clone();
                                let session_id = session_id.clone();
                                let local_metadata = local_metadata.clone();
                                let local_name = local_name_for_task.clone();
                                let networks = networks.clone();
                                let store = store.clone();
                                let status = status.clone();
                                let claimed = claimed.clone();
                                let outcome_tx = outcome_tx.clone();
                                let permits = permits.clone();
                                let attempt_gate = attempt_gate.clone();
                                let gate_closed_until = gate_closed_until.clone();
                                let audit = audit.clone();
                                let install_token = install_token.clone();
                                connections.spawn(async move {
                                    let _pending_slot = pending_slot;
                                    let Ok(_permit) = tokio::time::timeout_at(
                                        deadline,
                                        permits.acquire_owned(),
                                    )
                                    .await
                                    else {
                                        return;
                                    };
                                    let Ok(_permit) = _permit else {
                                        return;
                                    };
                                    // Serialize password verification so a
                                    // concurrent burst cannot race the
                                    // mismatch counter or backoff. Neither the
                                    // gate wait nor the handshake may outlive
                                    // the pairing code deadline.
                                    let Ok(_attempt) =
                                        tokio::time::timeout_at(deadline, attempt_gate.lock()).await
                                    else {
                                        return;
                                    };
                                    if let Some(audit) = audit.as_ref()
                                        && let Err(err) = audit.pairing_start("inbound")
                                    {
                                        tracing::error!(%err, "security audit unavailable; closing pairing connection");
                                        return;
                                    }
                                    if let Some(until) = gate_closed_until
                                        .lock()
                                        .ok()
                                        .and_then(|closed| *closed)
                                        && until > tokio::time::Instant::now()
                                            && tokio::time::timeout_at(
                                                deadline,
                                                tokio::time::sleep_until(until),
                                            )
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    // Stalled clients that send no first frame
                                    // release the permit after a short bound
                                    // instead of holding it for 15 seconds.
                                    let first_frame_deadline = (tokio::time::Instant::now()
                                        + PAIRING_FIRST_FRAME_TIMEOUT)
                                        .min(deadline);
                                    let mut stream =
                                        FirstReadTimeout::new(stream, first_frame_deadline);
                                    let mut installed: Option<PairingInstall> = None;
                                    let mut install_error: Option<String> = None;
                                    let handshake_deadline = (tokio::time::Instant::now()
                                        + PAIRING_HANDSHAKE_TIMEOUT)
                                        .min(deadline);
                                    let handshake = tokio::time::timeout_at(
                                        handshake_deadline,
                                        pair_controlled_v2_with_finalize(
                                            &mut stream,
                                            code.as_ref(),
                                            &session_id,
                                            local_metadata.as_ref(),
                                            |paired| {
                                                if claimed.swap(true, Ordering::SeqCst) {
                                                    return Err(PairingError::Protocol);
                                                }
                                                let host = peer.ip();
                                                let context = InstallContext {
                                                    local: local_id,
                                                    local_name: local_name.clone(),
                                                    networks: networks.clone(),
                                                    store: store.clone(),
                                                    install_token: install_token.clone(),
                                                };
                                                match install_pairing_blocking_wait(
                                                    context,
                                                    local_metadata.as_ref().clone(),
                                                    paired.clone(),
                                                    host,
                                                    None,
                                                ) {
                                                    Ok(value) => {
                                                        installed = Some(value);
                                                        if let Some(value) = installed.as_ref()
                                                            && let Ok(mut status) = status.lock() {
                                                                status.pairing = None;
                                                                status.pairing_active = false;
                                                                status.pairing_error = None;
                                                                status.pairing_peer_name =
                                                                    Some(value.peer_name.clone());
                                                                status.pairing_peer_fingerprint = Some(
                                                                    limina_node::hex(&fingerprint(
                                                                        &value.cert,
                                                                    )),
                                                                );
                                                                status.pairing_result =
                                                                    Some(pairing_success_text(
                                                                        &local_name,
                                                                        &value.peer_name,
                                                                        &value.cert,
                                                                    ));
                                                            }
                                                        let connected = connected_peers(
                                                            &status, &networks, &store,
                                                        );
                                                        refresh_network_status(
                                                            &status, &networks, &store, &connected,
                                                        );
                                                        Ok(())
                                                    }
                                                    Err((_, err)) => {
                                                        claimed.store(false, Ordering::SeqCst);
                                                        install_error = Some(err);
                                                        Err(PairingError::Protocol)
                                                    }
                                                }
                                            },
                                        ),
                                    )
                                    .await;
                                    let outcome = match handshake {
                                        Ok(Ok(_paired)) => match installed {
                                            Some(installed) => ConnectionOutcome::Success(installed),
                                            None => {
                                                claimed.store(false, Ordering::SeqCst);
                                                ConnectionOutcome::Ignored
                                            }
                                        },
                                        Ok(Err(PairTransportError::Pair(PairingError::ConfirmMismatch))) => {
                                            ConnectionOutcome::Mismatch
                                        }
                                        Ok(Err(err)) => {
                                            if let Some(install_err) = install_error {
                                                tracing::warn!(target: "limina_node::pairing", %install_err, "pairing metadata or network rejected");
                                                if let Some(audit) = audit.as_ref()
                                                    && let Err(err) = audit.pairing(
                                                        "inbound",
                                                        "rejected",
                                                        None,
                                                        Some("metadata_rejected"),
                                                    )
                                                {
                                                    tracing::warn!(%err, "pairing audit write failed");
                                                }
                                                ConnectionOutcome::Ignored
                                            } else if is_malformed_pairing_error(&err) {
                                                tracing::warn!(target: "limina_node::pairing", %err, "malformed pairing frame counted toward throttle");
                                                ConnectionOutcome::Malformed
                                            } else {
                                                tracing::debug!(target: "limina_node::pairing", %err, "ignored unauthenticated pairing connection");
                                                ConnectionOutcome::Ignored
                                            }
                                        }
                                        Err(_) => ConnectionOutcome::Ignored,
                                    };
                                    if let Some(audit) = audit.as_ref() {
                                        let (result, peer, reason) = match &outcome {
                                            ConnectionOutcome::Success(installed) => (
                                                "success",
                                                Some(installed.peer_id),
                                                None,
                                            ),
                                            ConnectionOutcome::Mismatch => (
                                                "rejected",
                                                None,
                                                Some("confirm_mismatch"),
                                            ),
                                            ConnectionOutcome::Malformed => (
                                                "rejected",
                                                None,
                                                Some("malformed"),
                                            ),
                                            ConnectionOutcome::Ignored => ("ignored", None, None),
                                        };
                                        if result != "ignored"
                                            && let Err(err) =
                                                audit.pairing("inbound", result, peer, reason)
                                        {
                                            tracing::warn!(%err, "pairing audit write failed");
                                        }
                                    }
                                    let (ack_tx, ack_rx) = oneshot::channel();
                                    if outcome_tx.send((outcome, ack_tx)).await.is_ok() {
                                        let _ = ack_rx.await;
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(target: "limina_node::pairing", %err, "pairing accept failed");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                    Some((outcome, ack)) = outcome_rx.recv() => {
                        match outcome {
                            ConnectionOutcome::Success(installed) => {
                                pending_ack = Some(ack);
                                break 'accept Ok(installed);
                            }
                            ConnectionOutcome::Mismatch | ConnectionOutcome::Malformed => {
                                mismatches = mismatches.saturating_add(1);
                                if mismatches >= MAX_PAIRING_MISMATCHES {
                                    pending_ack = Some(ack);
                                    break 'accept Err(
                                        "pairing confirmation failed too many times".to_owned(),
                                    );
                                }
                                let until = tokio::time::Instant::now()
                                    + Duration::from_millis(50 * u64::from(mismatches));
                                backoff_until = Some(until);
                                if let Ok(mut closed) = gate_closed_until.lock() {
                                    *closed = Some(until);
                                }
                                let _ = ack.send(());
                            }
                            ConnectionOutcome::Ignored => {
                                let _ = ack.send(());
                            }
                        }
                    }
                }
            };
            match result {
                Ok(installed) => {
                    let text = pairing_success_text(
                        &local_name_for_task,
                        &installed.peer_name,
                        &installed.cert,
                    );
                    let fingerprint = limina_node::hex(&fingerprint(&installed.cert));
                    if let Ok(mut status) = status.lock() {
                        status.pairing = None;
                        status.pairing_active = false;
                        status.pairing_result = Some(text);
                        status.pairing_error = None;
                        status.pairing_peer_name = Some(installed.peer_name);
                        status.pairing_peer_fingerprint = Some(fingerprint);
                    }
                    clear_cooldown(&cooldown_until);
                    let connected = connected_peers(&status, &networks, &store);
                    refresh_network_status(&status, &networks, &store, &connected);
                    let _ = events
                        .send(Event::PeerPaired {
                            peer: installed.peer_id,
                            network: installed.network_id,
                            inviter: true,
                        })
                        .await;
                }
                Err(err) => {
                    if let Ok(mut status) = status.lock() {
                        status.pairing = None;
                        status.pairing_active = false;
                        status.pairing_error = Some(err);
                    }
                    begin_cooldown(&cooldown_until);
                }
            }
            if let Some(ack) = pending_ack.take() {
                let _ = ack.send(());
            }
            connections.abort_all();
            update_discovery_pairing(
                discovery_announcement_for_task.as_ref(),
                false,
                None,
                None,
                restore_pair_port,
            )
            .await;
            if let Ok(mut slot) = task_slot.lock() {
                *slot = None;
            }
            let _ = events.send(Event::PairDone).await;
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task);
        }
        Reply::ok(format!("pairing code {code_display}"), self.snapshot())
    }

    #[cfg(test)]
    pub(crate) async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
        self.connect_with_target(address, code, name, None, None, PairingTarget::Auto)
            .await
    }

    pub(crate) async fn connect_with_target(
        &self,
        address: &str,
        code: &str,
        name: Option<&str>,
        expected_peer_id: Option<PeerId>,
        expected_session_id: Option<&str>,
        target: PairingTarget,
    ) -> Reply {
        let _operation = self.operation.lock().await;
        if let Some(reply) = self.cooldown_reply() {
            return reply;
        }
        if self.listener_active() {
            return Reply::coded(
                ReplyCode::PairingFailed,
                "another pairing operation is active",
            )
            .with_param("address", address);
        }
        let install_token = InstallToken::new();
        if let Ok(mut slot) = self.install_token.lock() {
            *slot = Some(install_token.clone());
        }
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        {
            let Ok(mut slot) = self.connect_cancel.lock() else {
                if let Ok(mut slot) = self.install_token.lock() {
                    *slot = None;
                }
                return Reply::coded(ReplyCode::PairingFailed, "pairing state unavailable")
                    .with_param("address", address);
            };
            if slot.is_some() {
                if let Ok(mut slot) = self.install_token.lock() {
                    *slot = None;
                }
                return Reply::coded(
                    ReplyCode::PairingFailed,
                    "another pairing operation is active",
                )
                .with_param("address", address);
            }
            *slot = Some(cancel_tx);
        }
        let mut inner = Box::pin(self.connect_inner(ConnectRequest {
            address,
            code,
            name,
            expected_peer_id,
            expected_session_id,
            target: &target,
            install_token: install_token.clone(),
        }));
        let mut reply = None;
        let mut wait_committed = false;
        tokio::select! {
            outcome = &mut inner => reply = Some(outcome),
            _ = &mut cancel_rx => {
                if !install_token.cancel() && install_token.is_committed() {
                    wait_committed = true;
                }
            }
        }
        let result = if let Some(reply) = reply {
            reply
        } else if wait_committed {
            inner.await
        } else {
            Reply::coded(ReplyCode::PairingCancelled, "pairing cancelled")
        };
        if let Ok(mut slot) = self.connect_cancel.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.install_token.lock() {
            *slot = None;
        }
        if result.ok
            || result.code == Some(ReplyCode::PairingCancelled)
            || result.code == Some(ReplyCode::PairingFailed)
        {
            clear_cooldown(&self.cooldown_until);
        } else {
            begin_cooldown(&self.cooldown_until);
        }
        result
    }

    async fn connect_inner(&self, request: ConnectRequest<'_>) -> Reply {
        let ConnectRequest {
            address,
            code,
            name,
            expected_peer_id,
            expected_session_id,
            target,
            install_token,
        } = request;
        let local_name = lock_recover(&self.local_name).clone();
        let code = match PairingCode::new(code) {
            Ok(code) => code,
            Err(err) => return Reply::coded(ReplyCode::PairingCodeInvalid, err.to_string()),
        };
        let local_metadata = match self.connect_metadata(target) {
            Ok(metadata) => metadata,
            Err((code, message)) => return Reply::coded(code, message),
        };
        let mut stream = match tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect(address),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                return Reply::coded(
                    ReplyCode::PairingConnectFailed,
                    format!("connect failed: {err}"),
                )
                .with_param("address", address);
            }
            Err(_) => {
                return Reply::coded(
                    ReplyCode::PairingConnectTimeout,
                    "pairing connection timed out",
                )
                .with_param("address", address);
            }
        };
        let handshake = tokio::time::timeout(
            PAIRING_HANDSHAKE_TIMEOUT,
            pair_controller_v2_with_finalize(
                &mut stream,
                &code,
                expected_session_id,
                expected_peer_id,
                &local_metadata,
                |remote| {
                    let plan = negotiate_network(&local_metadata, remote, &remote.session_id)
                        .map_err(|_| PairingError::IntentConflict)?;
                    let state = lock_recover(&self.networks);
                    if state
                        .store()
                        .get(&plan.network_id)
                        .is_some_and(|network| network.closed)
                    {
                        return Err(PairingError::NetworkClosed);
                    }
                    Ok(())
                },
            ),
        )
        .await;
        match handshake {
            Ok(Ok(paired)) => {
                let host = match stream.peer_addr() {
                    Ok(peer) => peer.ip(),
                    Err(err) => {
                        return Reply::coded(
                            ReplyCode::PairingConnectFailed,
                            format!("connect failed: {err}"),
                        )
                        .with_param("address", address);
                    }
                };
                let paired_peer_id = paired.peer_id;
                let context = InstallContext {
                    local: self.local,
                    local_name: local_name.clone(),
                    networks: self.networks.clone(),
                    store: self.store.clone(),
                    install_token,
                };
                let installed = match install_pairing(
                    context,
                    local_metadata,
                    paired,
                    host,
                    name.map(ToOwned::to_owned),
                )
                .await
                {
                    Ok(installed) => installed,
                    Err((code, message)) => {
                        return Reply::coded(code, message)
                            .with_param("peer", hex(&paired_peer_id.0));
                    }
                };
                self.refresh_discovery_announcement();
                let connected = connected_peers(&self.status, &self.networks, &self.store);
                refresh_network_status(&self.status, &self.networks, &self.store, &connected);
                if let Ok(mut status) = self.status.lock() {
                    status.pairing_error = None;
                    status.pairing_peer_name = Some(installed.peer_name.clone());
                    status.pairing_peer_fingerprint =
                        Some(limina_node::hex(&fingerprint(&installed.cert)));
                    status.pairing_result = Some(pairing_success_text(
                        &local_name,
                        &installed.peer_name,
                        &installed.cert,
                    ));
                }
                let _ = self
                    .events
                    .send(Event::PeerPaired {
                        peer: paired_peer_id,
                        network: installed.network_id.clone(),
                        inviter: false,
                    })
                    .await;
                Reply::ok(
                    format!("joined network with peer {}", hex(&paired_peer_id.0)),
                    self.snapshot(),
                )
            }
            Ok(Err(err)) => {
                if matches!(&err, PairTransportError::Pair(PairingError::NetworkClosed)) {
                    Reply::coded(
                        ReplyCode::NetworkJoinFailed,
                        "network join failed: network is closed",
                    )
                    .with_param("address", address)
                } else {
                    Reply::coded(ReplyCode::PairingFailed, format!("pairing failed: {err}"))
                        .with_param("address", address)
                }
            }
            Err(_) => Reply::coded(
                ReplyCode::PairingHandshakeTimeout,
                "pairing handshake timed out",
            )
            .with_param("address", address),
        }
    }

    pub(crate) async fn cancel(&self) {
        self.cancel_connect().await;
        let _operation = self.operation.lock().await;
        self.abort().await;
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
        update_discovery_pairing(
            self.discovery_announcement.as_ref(),
            false,
            None,
            None,
            configured_pair_port(&self.default_listen),
        )
        .await;
    }

    /// Cancel a live invitation only when it belongs to the network being
    /// closed, left, or tombstoned. Outgoing pairing attempts are untouched.
    pub(crate) async fn cancel_for_network(&self, network: &str) {
        let matches = self.status.lock().ok().is_some_and(|status| {
            status
                .pairing
                .as_ref()
                .and_then(|info| info.network_id.as_deref())
                == Some(network)
        });
        if !matches {
            return;
        }
        let _operation = self.operation.lock().await;
        let still_matches = self.status.lock().ok().is_some_and(|status| {
            status
                .pairing
                .as_ref()
                .and_then(|info| info.network_id.as_deref())
                == Some(network)
        });
        if !still_matches {
            return;
        }
        self.abort().await;
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
        update_discovery_pairing(
            self.discovery_announcement.as_ref(),
            false,
            None,
            None,
            configured_pair_port(&self.default_listen),
        )
        .await;
    }
}

/// Bind the pairing listener with default-port fallback (`29382` ->
/// `29384..=29390` -> `:0`, skipping discovery `29383`). Explicit custom
/// ports never fall back. Windows reserves each candidate exclusively so
/// another local process cannot hijack it with `SO_REUSEADDR`.
async fn bind_pairing_listener(
    address: std::net::SocketAddr,
) -> std::io::Result<(TcpListener, std::net::SocketAddr)> {
    if address.port() != limina_mesh::DEFAULT_PAIR_PORT {
        let listener = bind_tcp_listener(address).await?;
        let actual = listener.local_addr()?;
        return Ok((listener, actual));
    }
    let mut last_unavailable = None;
    for port in limina_mesh::port_candidates(limina_mesh::DEFAULT_PAIR_PORT) {
        let candidate = std::net::SocketAddr::new(address.ip(), port);
        match bind_tcp_listener(candidate).await {
            Ok(listener) => {
                let actual = listener.local_addr()?;
                return Ok((listener, actual));
            }
            Err(err) if limina_mesh::is_port_unavailable(&err) => {
                last_unavailable = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    let fallback = std::net::SocketAddr::new(address.ip(), 0);
    match bind_tcp_listener(fallback).await {
        Ok(listener) => {
            let actual = listener.local_addr()?;
            Ok((listener, actual))
        }
        Err(err) => Err(last_unavailable.unwrap_or(err)),
    }
}

async fn bind_tcp_listener(address: std::net::SocketAddr) -> std::io::Result<TcpListener> {
    #[cfg(target_os = "windows")]
    {
        winsock::bind_tcp_listener(address)
    }
    #[cfg(not(target_os = "windows"))]
    {
        TcpListener::bind(address).await
    }
}

#[cfg(target_os = "windows")]
mod winsock {
    use std::io;
    use std::mem::size_of;
    use std::net::SocketAddr;
    use std::os::windows::io::AsRawSocket;

    use tokio::net::TcpListener;
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, setsockopt,
    };

    pub(super) fn bind_tcp_listener(address: SocketAddr) -> io::Result<TcpListener> {
        let domain = if address.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        };
        let socket = socket2::Socket::new(domain, socket2::Type::STREAM, None)?;
        let enabled: u32 = 1;
        // SAFETY: `socket` owns a live WinSock handle; `enabled` is four bytes
        // and `setsockopt` copies it synchronously.
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&enabled as *const u32).cast(),
                size_of::<u32>() as i32,
            )
        };
        if result == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        socket.set_nonblocking(true)?;
        socket.bind(&address.into())?;
        // `bind` alone leaves the Windows socket in the Bound state; without
        // `listen` the advertised mesh/pairing port refuses every connection.
        socket.listen(128)?;
        TcpListener::from_std(socket.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(network_id: &str, network_name: &str, intent: PairingIntent) -> PairingMetadata {
        PairingMetadata {
            cert: vec![1],
            session_port: 29381,
            network_id: network_id.to_owned(),
            network_name: network_name.to_owned(),
            device_name: "test".to_owned(),
            intent,
        }
    }

    fn paired(network_id: &str, network_name: &str, intent: PairingIntent) -> PairedPeer {
        PairedPeer {
            peer_id: PeerId([2; 16]),
            cert: vec![2],
            session_port: 29381,
            network_id: network_id.to_owned(),
            network_name: network_name.to_owned(),
            device_name: "peer".to_owned(),
            intent,
            session_id: "session".to_owned(),
        }
    }

    #[test]
    fn explicit_create_new_network_intent_wins_over_existing_membership() {
        let local = metadata(
            "existing",
            "Existing",
            PairingIntent::CreateNewNetwork {
                name: "New network".to_owned(),
            },
        );
        let remote = paired("", "", PairingIntent::Auto);
        let plan = negotiate_network(&local, &remote, "0123456789abcdef0123456789abcdef")
            .expect("new network plan");
        assert_eq!(plan.network_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(plan.network_name, "New network");
    }

    #[test]
    fn create_new_network_conflicts_with_join_intent() {
        let local = metadata(
            "existing",
            "Existing",
            PairingIntent::CreateNewNetwork {
                name: "New network".to_owned(),
            },
        );
        let remote = paired(
            "remote",
            "Remote",
            PairingIntent::JoinActiveNetwork {
                network_id: "remote".to_owned(),
            },
        );
        assert!(negotiate_network(&local, &remote, "session").is_err());
    }

    #[test]
    fn cooldown_is_bounded_and_recoverable() {
        let now = Instant::now();
        let until = now + PAIRING_COOLDOWN;
        assert_eq!(cooldown_remaining_at(Some(until), now), Some(10));
        assert_eq!(
            cooldown_remaining_at(Some(until), until + Duration::from_secs(1)),
            None
        );
        assert_eq!(cooldown_remaining_at(None, now), None);
    }

    #[test]
    fn success_text_contains_both_names_and_fingerprint() {
        let text = pairing_success_text("Desk", "Laptop", &[7; 32]);
        assert!(text.contains("Laptop"));
        assert!(text.contains("Desk"));
        let fingerprint = limina_node::hex(&fingerprint(&[7; 32]));
        assert!(text.contains(&fingerprint));
    }

    #[test]
    fn ipv6_pairing_address_is_bracketed() {
        assert_eq!(
            format_peer_address("::1".parse().expect("ipv6"), 7444),
            "[::1]:7444"
        );
    }

    #[test]
    fn malformed_pairing_frames_are_classified_for_throttle() {
        for err in [
            PairTransportError::Pair(PairingError::Crypto),
            PairTransportError::Pair(PairingError::Protocol),
            PairTransportError::TooLarge,
        ] {
            assert!(is_malformed_pairing_error(&err), "{err}");
        }
        assert!(!is_malformed_pairing_error(&PairTransportError::Closed));
        assert!(!is_malformed_pairing_error(&PairTransportError::Pair(
            PairingError::ConfirmMismatch
        )));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn pairing_listener_binds_on_windows() {
        let listener = bind_tcp_listener("127.0.0.1:0".parse().expect("address"))
            .await
            .expect("listener");
        assert_ne!(listener.local_addr().expect("local addr").port(), 0);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use limina_config::{Identity, NetworkStore, PeerStore};
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn service(dir: &Path) -> PairingService {
        let identity = Arc::new(Identity::load_or_create(dir).expect("identity"));
        let local = identity.peer_id();
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.join("peers.toml")).expect("peers"),
        ));
        let networks = Arc::new(Mutex::new(
            NetworkState::load(
                NetworkStore::load(dir.join("networks.toml")).expect("networks"),
                local,
            )
            .expect("network state"),
        ));
        let (events, _rx) = mpsc::channel(16);
        PairingService {
            identity,
            store,
            status: Arc::new(StatusFeed::new(Status::default())),
            local,
            default_listen: "127.0.0.1:0".to_owned(),
            session_port: 0,
            task: Arc::new(Mutex::new(None)),
            events,
            operation: Arc::new(tokio::sync::Mutex::new(())),
            networks,
            local_name: Arc::new(Mutex::new("Desk".to_owned())),
            discovery_announcement: None,
            connect_cancel: Arc::new(Mutex::new(None)),
            install_token: Arc::new(Mutex::new(None)),
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: PAIRING_CODE_TTL,
            audit: None,
        }
    }

    #[tokio::test]
    async fn code_expiry_clears_pairing_and_starts_cooldown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut service = service(dir.path()).await;
        service.code_ttl = Duration::from_millis(20);
        let reply = service.start(Some("127.0.0.1:0")).await;
        assert!(reply.ok);
        let info = reply
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .expect("pairing info");
        assert_eq!(info.network_name.as_deref(), Some(NEW_NETWORK_NAME));
        assert!(info.expires_at_unix_ms.is_some());
        assert!(info.single_use);
        assert!(info.source.is_none());
        tokio::time::sleep(Duration::from_millis(60)).await;
        let status = service.snapshot().expect("status");
        assert!(!status.pairing_active);
        assert!(
            status
                .pairing_error
                .as_deref()
                .is_some_and(|error| error.contains("expired"))
        );

        let second = service.start(Some("127.0.0.1:0")).await;
        assert_eq!(second.code, Some(ReplyCode::PairingCooldown));
    }

    #[tokio::test]
    async fn cancel_stops_a_connecting_controller_without_success() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("local addr");
        let held = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0u8; 4];
            let _ = stream.read_exact(&mut buffer).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let address = address.to_string();
        let (reply, _) = tokio::join!(service.connect(&address, "12345678", None), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            service.cancel().await;
        });
        held.abort();
        assert_eq!(reply.code, Some(ReplyCode::PairingCancelled));
        assert!(reply.message.contains("cancelled"));
        assert!(!service.snapshot().expect("status").pairing_active);
    }

    #[tokio::test]
    async fn start_waits_for_an_inflight_connect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = Arc::new(service(dir.path()).await);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address").to_string();
        let held = tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0u8; 4];
            let _ = stream.read_exact(&mut buffer).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let connecting = {
            let service = service.clone();
            let address = address.clone();
            tokio::spawn(async move { service.connect(&address, "12345678", None).await })
        };
        tokio::time::sleep(Duration::from_millis(80)).await;
        let starting = {
            let service = service.clone();
            tokio::spawn(async move { service.start(Some("127.0.0.1:0")).await })
        };
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !starting.is_finished(),
            "start must wait for the in-flight connect instead of interleaving"
        );
        service.cancel().await;
        held.abort();
        let connect_reply = connecting.await.expect("connect task");
        assert_eq!(connect_reply.code, Some(ReplyCode::PairingCancelled));
        let start_reply = tokio::time::timeout(Duration::from_secs(2), starting)
            .await
            .expect("start eventually runs")
            .expect("start task");
        assert!(start_reply.ok, "{start_reply:?}");
        service.cancel().await;
    }

    #[tokio::test]
    async fn pairing_refresh_preserves_connected_active_peers_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let peer_tls =
            limina_tls::TlsIdentity::from_ed25519_key([0x71; 32]).expect("peer tls identity");
        let (peer, _) = limina_tls::verify_self_signed_ed25519_cert(peer_tls.cert_der())
            .expect("peer identity");
        let peer_cert = peer_tls.cert_der().to_vec();
        let hidden_tls =
            limina_tls::TlsIdentity::from_ed25519_key([0x72; 32]).expect("hidden tls identity");
        let (hidden, _) = limina_tls::verify_self_signed_ed25519_cert(hidden_tls.cert_der())
            .expect("hidden identity");
        let hidden_cert = hidden_tls.cert_der().to_vec();
        let home = service
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("home")
            .expect("home");
        let office = "office-id".to_owned();
        service
            .networks
            .lock()
            .expect("network state mutex")
            .join(
                &office,
                "office",
                limina_layout::Topology::empty(service.local, "Desk").announcement(),
            )
            .expect("office");
        for (network, member, cert) in [
            (&home, peer, peer_cert.clone()),
            (&office, peer, peer_cert),
            (&office, hidden, hidden_cert),
        ] {
            service
                .store
                .lock()
                .expect("peer store mutex")
                .upsert(
                    PeerRecord::new_with_cert(member, "member", cert)
                        .expect("record")
                        .with_network(network.clone())
                        .expect("membership"),
                )
                .expect("store peer");
        }
        {
            let mut status = service.status.lock().expect("status");
            status.connected = true;
            status.peers = vec![limina_ipc::PeerView {
                peer_id: hex(&peer.0),
                name: "member".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }];
        }
        let started = service.start(Some("127.0.0.1:0")).await;
        assert!(started.ok, "{started:?}");
        let status = service.snapshot().expect("status");
        assert!(status.connected, "online active peer must stay online");
        assert_eq!(status.peers.len(), 1);
        assert!(status.peers[0].connected);
        let office_view = status
            .networks
            .iter()
            .find(|network| network.id == office)
            .expect("dormant network");
        assert!(
            office_view.members.iter().all(|member| !member.connected),
            "dormant network members must not leak or inherit online state"
        );
        assert!(
            status
                .peers
                .iter()
                .all(|member| member.peer_id != hex(&hidden.0)),
            "status.peers is scoped to the active network"
        );
        service.cancel().await;
    }

    #[tokio::test]
    async fn a_failed_connect_starts_a_recoverable_cooldown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let first = service.connect("127.0.0.1:29382", "bad-code", None).await;
        assert_eq!(first.code, Some(ReplyCode::PairingCodeInvalid));
        let second = service.connect("127.0.0.1:29382", "12345678", None).await;
        assert_eq!(second.code, Some(ReplyCode::PairingCooldown));
    }

    #[tokio::test]
    async fn old_invitation_to_tombstoned_network_is_rejected_without_pinning() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let network_id = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Home")
            .expect("active network");
        let start = inviter
            .start_with_target(
                Some("127.0.0.1:0"),
                PairingTarget::JoinActiveNetwork {
                    network_id: network_id.clone(),
                },
            )
            .await;
        assert!(start.ok, "{start:?}");
        let info = start
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .expect("pairing info");
        let code = info.code.clone();
        let address = info.address.clone();

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        {
            let local = joiner.local;
            let topology = limina_layout::Topology::empty(local, "Desk").announcement();
            let mut state = joiner.networks.lock().expect("network state mutex");
            state
                .join(&network_id, "Home", topology)
                .expect("seed stale network");
            state.close_network(&network_id, 2).expect("close network");
        }
        let reply = joiner.connect(&address, &code, None).await;
        assert!(!reply.ok, "{reply:?}");
        assert_eq!(reply.code, Some(ReplyCode::NetworkJoinFailed));
        assert!(
            !joiner
                .store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network_id, inviter.local),
            "a rejected invitation must not leave an orphan peer pin"
        );
        assert!(
            !inviter
                .store
                .lock()
                .expect("peer store mutex")
                .contains_in(&network_id, joiner.local),
            "the inviter must not commit when the controller rejects the target network"
        );
        {
            let state = joiner.networks.lock().expect("network state mutex");
            let record = state.store().get(&network_id).expect("tombstone");
            assert!(record.closed);
            assert_eq!(record.membership_epoch, 2);
        }
        inviter.cancel().await;
    }

    #[tokio::test]
    async fn closing_network_cancels_only_its_live_invitation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let network_id = service
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Office")
            .expect("active network");
        let start = service
            .start_with_target(
                Some("127.0.0.1:0"),
                PairingTarget::JoinActiveNetwork {
                    network_id: network_id.clone(),
                },
            )
            .await;
        assert!(start.ok, "{start:?}");
        let info_network_id = start
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .and_then(|info| info.network_id.clone())
            .expect("network id");
        assert_eq!(info_network_id, network_id);
        service.cancel_for_network("another-network").await;
        let status = service.snapshot().expect("status");
        assert!(status.pairing_active);
        assert!(status.pairing.is_some());
        service.cancel_for_network(&network_id).await;
        let status = service.snapshot().expect("status");
        assert!(!status.pairing_active);
        assert!(status.pairing.is_none());
    }

    #[tokio::test]
    async fn pairing_announcement_opens_and_clears_without_leaking_code() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut service = service(dir.path()).await;
        let shared = Arc::new(Mutex::new(
            limina_discovery::Announcement::node(service.local, "Desk", 29381)
                .with_pair_port(29382),
        ));
        service.discovery_announcement = Some(shared.clone());

        let start = service.start(Some("127.0.0.1:0")).await;
        assert!(start.ok, "{start:?}");
        let info = start
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .expect("pairing info");
        let actual_port = info
            .address
            .parse::<std::net::SocketAddr>()
            .expect("listener address")
            .port();
        let code = info.code.clone();
        let (active, session, expires, pair_port, name, network_id, network_name) = {
            let announcement = shared.lock().expect("announcement mutex");
            (
                announcement.pairing_active,
                announcement.pairing_session_id.clone(),
                announcement.pairing_expires_in_secs,
                announcement.pair_port,
                announcement.name.clone(),
                announcement.network_id.clone(),
                announcement.network_name.clone(),
            )
        };
        assert!(active);
        assert_eq!(pair_port, actual_port);
        assert_eq!(expires, Some(PAIRING_CODE_TTL.as_secs()));
        let session = session.expect("pairing session id");
        assert_eq!(session.len(), 32);
        assert!(session.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(session, code);
        assert_eq!(name, "Desk");
        assert!(
            service
                .networks
                .lock()
                .expect("network state mutex")
                .store()
                .is_empty(),
            "Auto display must not create an empty network in advance"
        );
        assert!(
            info.network_id.is_none(),
            "fresh Auto display has no network id yet"
        );
        assert!(info.network_name.is_some());
        assert!(network_id.is_none());
        assert!(network_name.is_none());

        let payload = serde_json::to_vec(&*shared.lock().expect("announcement mutex"))
            .expect("encode announcement");
        let text = String::from_utf8_lossy(&payload);
        assert!(
            !text.contains(&code),
            "announcement leaked the pairing code"
        );
        let digest = limina_node::hex(&Sha256::digest(code.as_bytes()));
        assert!(
            !text.contains(&digest) && !text.contains(&digest.to_ascii_uppercase()),
            "announcement leaked a digest of the pairing code"
        );

        service.cancel().await;
        let announcement = shared.lock().expect("announcement mutex").clone();
        assert!(!announcement.pairing_active);
        assert_eq!(announcement.pairing_session_id, None);
        assert_eq!(announcement.pairing_expires_in_secs, None);

        let next = service.start(Some("127.0.0.1:0")).await;
        assert!(next.ok, "{next:?}");
        let second = shared
            .lock()
            .expect("announcement mutex")
            .pairing_session_id
            .clone()
            .expect("second pairing session id");
        assert_ne!(
            session, second,
            "every displayed code needs a fresh public token"
        );
        service.cancel().await;
    }

    #[tokio::test]
    async fn pairing_announcement_clears_on_expiry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut service = service(dir.path()).await;
        service.code_ttl = Duration::from_millis(20);
        let shared = Arc::new(Mutex::new(limina_discovery::Announcement::node(
            service.local,
            "Desk",
            29381,
        )));
        service.discovery_announcement = Some(shared.clone());
        let start = service.start(Some("127.0.0.1:0")).await;
        assert!(start.ok, "{start:?}");
        assert!(shared.lock().expect("announcement mutex").pairing_active);
        tokio::time::sleep(Duration::from_millis(180)).await;
        let announcement = shared.lock().expect("announcement mutex").clone();
        assert!(!announcement.pairing_active);
        assert_eq!(announcement.pairing_session_id, None);
        assert_eq!(announcement.pairing_expires_in_secs, None);
    }

    async fn start_reply(service: &PairingService, target: PairingTarget) -> (String, String) {
        let reply = service.start_with_target(Some("127.0.0.1:0"), target).await;
        assert!(reply.ok, "{reply:?}");
        let info = reply
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .expect("pairing info");
        (info.address.clone(), info.code.clone())
    }

    #[tokio::test]
    async fn fresh_device_display_joins_existing_network_when_controller_enters() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let network_id = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Office")
            .expect("active network");
        let b_peer = PeerId([9; 16]);
        inviter
            .networks
            .lock()
            .expect("network state mutex")
            .add_member(b_peer, "B")
            .expect("seed B");
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let reply = joiner
            .connect_with_target(
                &address,
                &code,
                None,
                None,
                None,
                PairingTarget::JoinActiveNetwork {
                    network_id: network_id.clone(),
                },
            )
            .await;
        assert!(reply.ok, "{reply:?}");
        assert_eq!(
            joiner
                .networks
                .lock()
                .expect("network state mutex")
                .active(),
            Some(network_id.as_str())
        );
        assert!(
            joiner
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, inviter.local)
        );
        assert!(
            inviter
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, joiner.local)
        );
        let nodes: HashSet<PeerId> = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .topology()
            .expect("topology")
            .nodes()
            .iter()
            .map(|node| node.peer)
            .collect();
        assert!(nodes.contains(&inviter.local));
        assert!(nodes.contains(&b_peer));
        assert!(nodes.contains(&joiner.local));
    }

    #[tokio::test]
    async fn existing_network_display_still_admits_fresh_controller() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let network_id = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Office")
            .expect("active network");
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let reply = joiner.connect(&address, &code, None).await;
        assert!(reply.ok, "{reply:?}");
        assert_eq!(
            joiner
                .networks
                .lock()
                .expect("network state mutex")
                .active(),
            Some(network_id.as_str())
        );
        assert!(
            inviter
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, joiner.local)
        );
        assert!(
            joiner
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, inviter.local)
        );
    }

    #[tokio::test]
    async fn two_fresh_devices_co_create_shared_network() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let reply = joiner.connect(&address, &code, None).await;
        assert!(reply.ok, "{reply:?}");
        let inviter_network = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        let joiner_network = joiner
            .networks
            .lock()
            .expect("network state mutex")
            .active()
            .map(ToOwned::to_owned);
        assert_eq!(inviter_network, joiner_network);
        let network_id = inviter_network.expect("shared network");
        assert!(
            inviter
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, joiner.local)
        );
        assert!(
            joiner
                .store
                .lock()
                .expect("peer store")
                .contains_in(&network_id, inviter.local)
        );
        for service in [&inviter, &joiner] {
            let nodes: HashSet<PeerId> = service
                .networks
                .lock()
                .expect("network state mutex")
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .map(|node| node.peer)
                .collect();
            assert!(nodes.contains(&inviter.local));
            assert!(nodes.contains(&joiner.local));
        }
    }

    #[tokio::test]
    async fn mutually_removed_peers_can_repair_same_network_and_converge_topology() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let network_id = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Shared")
            .expect("active network");

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let target = PairingTarget::JoinActiveNetwork {
            network_id: network_id.clone(),
        };
        let (address, code) = start_reply(&inviter, target.clone()).await;
        let first = joiner
            .connect_with_target(&address, &code, None, None, None, target.clone())
            .await;
        assert!(first.ok, "initial pairing failed: {first:?}");

        // Simulate each side removing the other while they are not connected.
        inviter
            .networks
            .lock()
            .expect("network state mutex")
            .remove_member(joiner.local)
            .expect("remove joiner");
        inviter
            .store
            .lock()
            .expect("peer store")
            .remove_in(&network_id, joiner.local)
            .expect("remove joiner pin");
        joiner
            .networks
            .lock()
            .expect("network state mutex")
            .remove_member(inviter.local)
            .expect("remove inviter");
        joiner
            .store
            .lock()
            .expect("peer store")
            .remove_in(&network_id, inviter.local)
            .expect("remove inviter pin");

        let (address, code) = start_reply(&inviter, target.clone()).await;
        let repaired = joiner
            .connect_with_target(&address, &code, None, None, None, target)
            .await;
        assert!(repaired.ok, "re-pairing failed: {repaired:?}");
        for (service, peer) in [(&inviter, joiner.local), (&joiner, inviter.local)] {
            let state = service.networks.lock().expect("network state mutex");
            let nodes = state
                .topology()
                .expect("topology")
                .nodes()
                .iter()
                .map(|node| node.peer)
                .collect::<HashSet<_>>();
            assert!(
                nodes.contains(&peer),
                "topology did not converge for {peer:?}"
            );
            assert!(
                service
                    .store
                    .lock()
                    .expect("peer store")
                    .contains_in(&network_id, peer)
            );
        }
    }

    #[tokio::test]
    async fn cancelled_install_does_not_persist_peer_or_network() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let remote_dir = tempfile::tempdir().expect("remote tempdir");
        let remote_identity = Identity::load_or_create(remote_dir.path()).expect("identity");
        let local_metadata = service
            .connect_metadata(&PairingTarget::Auto)
            .expect("local metadata");
        let session_id = "0123456789abcdef0123456789abcdef".to_owned();
        let remote = PairedPeer {
            peer_id: remote_identity.peer_id(),
            cert: remote_identity.tls().cert_der().to_vec(),
            session_port: 29381,
            network_id: String::new(),
            network_name: String::new(),
            device_name: "laptop".to_owned(),
            intent: PairingIntent::Auto,
            session_id: session_id.clone(),
        };
        let token = InstallToken::new();
        assert!(token.cancel(), "test token starts running");
        let context = InstallContext {
            local: service.local,
            local_name: "Desk".to_owned(),
            networks: service.networks.clone(),
            store: service.store.clone(),
            install_token: token,
        };
        let result = install_pairing_blocking(
            &context,
            &local_metadata,
            &remote,
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            Some("Laptop"),
        );
        assert!(matches!(result, Err((ReplyCode::PairingCancelled, _))));
        assert!(
            service
                .store
                .lock()
                .expect("peer store")
                .get_in(&session_id, remote.peer_id)
                .is_none()
        );
        assert!(
            service
                .networks
                .lock()
                .expect("network state")
                .store()
                .get(&session_id)
                .is_none()
        );
    }

    #[tokio::test]
    async fn different_networks_follow_explicit_intent_and_reject_conflicts() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let inviter_network = inviter
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Office")
            .expect("active network");

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let joiner_network = joiner
            .networks
            .lock()
            .expect("network state mutex")
            .create_active("Home")
            .expect("active network");

        let (address, code) = start_reply(
            &inviter,
            PairingTarget::JoinActiveNetwork {
                network_id: inviter_network.clone(),
            },
        )
        .await;
        let conflict = joiner
            .connect_with_target(
                &address,
                &code,
                None,
                None,
                None,
                PairingTarget::JoinActiveNetwork {
                    network_id: joiner_network.clone(),
                },
            )
            .await;
        assert!(!conflict.ok, "{conflict:?}");
        assert_eq!(conflict.code, Some(ReplyCode::PairingFailed));
        assert!(
            !inviter
                .store
                .lock()
                .expect("peer store")
                .contains_in(&inviter_network, joiner.local)
        );
        assert!(
            !joiner
                .store
                .lock()
                .expect("peer store")
                .contains_in(&joiner_network, inviter.local)
        );
        inviter.cancel().await;

        let (address, code) = start_reply(
            &inviter,
            PairingTarget::JoinActiveNetwork {
                network_id: inviter_network.clone(),
            },
        )
        .await;
        let joined = joiner
            .connect_with_target(
                &address,
                &code,
                None,
                None,
                None,
                PairingTarget::JoinActiveNetwork {
                    network_id: inviter_network.clone(),
                },
            )
            .await;
        assert!(joined.ok, "{joined:?}");
        assert_eq!(
            joiner
                .networks
                .lock()
                .expect("network state mutex")
                .active(),
            Some(inviter_network.as_str())
        );
        {
            let state = joiner.networks.lock().expect("network state mutex");
            assert!(
                state.store().get(&joiner_network).is_some(),
                "the old network remains stored instead of being deleted"
            );
        }
        assert!(
            inviter
                .store
                .lock()
                .expect("peer store")
                .contains_in(&inviter_network, joiner.local)
        );
    }

    #[tokio::test]
    async fn stalled_pairing_burst_is_bounded_and_valid_pairing_still_completes() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let mut inviter = service(inviter_dir.path()).await;
        inviter.code_ttl = Duration::from_secs(8);
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        // Fill every accepted-but-not-started slot with clients that never
        // send a byte.
        let mut stalls = Vec::new();
        for _ in 0..MAX_PENDING_PAIRING_CONNECTIONS {
            stalls.push(TcpStream::connect(&address).await.expect("stall connect"));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(inviter.snapshot().expect("status").pairing_active);

        // The connection past the pending cap is closed at accept instead of
        // queued for the remainder of the pairing code lifetime.
        let mut excess = TcpStream::connect(&address).await.expect("excess connect");
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut byte))
            .await
            .expect("excess connection must be closed promptly");
        assert!(
            matches!(read, Ok(0)),
            "excess stalled connection was not closed at accept: {read:?}"
        );
        drop(excess);

        // Closing the stalled sockets releases their permits quickly, so a
        // legitimate controller still completes pairing within the TTL.
        drop(stalls);
        tokio::time::sleep(Duration::from_millis(800)).await;
        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let reply = joiner.connect(&address, &code, None).await;
        assert!(
            reply.ok,
            "valid pairing was starved by stalled connections: {:?} ({:?})",
            reply,
            inviter.snapshot().expect("status").pairing_error
        );
    }

    #[tokio::test]
    async fn empty_and_garbage_connections_do_not_consume_the_pairing_code() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        let mut probe = TcpStream::connect(&address).await.expect("probe connect");
        let mut header = [0u8; 4];
        probe.read_exact(&mut header).await.expect("offer header");
        let length = u32::from_be_bytes(header) as usize;
        assert!(length <= 256, "unauthenticated offer too large: {length}");
        let mut body = vec![0u8; length];
        probe.read_exact(&mut body).await.expect("offer body");
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("Desk"));
        assert!(!text.contains("Office"));
        let cert = inviter.identity.tls().cert_der();
        assert!(!body.windows(16).any(|window| window == &cert[..16]));
        drop(probe);

        let mut garbage = TcpStream::connect(&address).await.expect("garbage connect");
        garbage
            .write_all(b"not a pairing frame")
            .await
            .expect("garbage write");
        drop(garbage);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let status = inviter.snapshot().expect("status");
        assert!(status.pairing_active);
        assert!(status.pairing_error.is_none());

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let reply = joiner.connect(&address, &code, None).await;
        assert!(reply.ok, "valid pairing survives probes: {reply:?}");
    }

    #[tokio::test]
    async fn five_confirmation_mismatches_invalidate_code_and_start_cooldown() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;
        let wrong_code = if code == "00000000" {
            "00000001"
        } else {
            "00000000"
        };

        let client_dir = tempfile::tempdir().expect("client tempdir");
        let client = service(client_dir.path()).await;
        for attempt in 0..MAX_PAIRING_MISMATCHES {
            let reply = client.connect(&address, wrong_code, None).await;
            assert!(
                !reply.ok,
                "attempt {attempt} unexpectedly succeeded: {reply:?}"
            );
            assert_eq!(reply.code, Some(ReplyCode::PairingFailed));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while inviter.snapshot().expect("status").pairing_active && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let status = inviter.snapshot().expect("status");
        assert!(!status.pairing_active, "{status:?}");
        assert!(
            status
                .pairing_error
                .as_deref()
                .is_some_and(|error| error.contains("confirmation failed")),
            "{status:?}"
        );
        let next = inviter.start(Some("127.0.0.1:0")).await;
        assert_eq!(next.code, Some(ReplyCode::PairingCooldown));
    }

    #[tokio::test]
    async fn expected_peer_mismatch_is_rejected_without_pins_or_code_consumption() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;

        let client_dir = tempfile::tempdir().expect("client tempdir");
        let client = service(client_dir.path()).await;
        let reply = client
            .connect_with_target(
                &address,
                &code,
                None,
                Some(PeerId([0xee; 16])),
                None,
                PairingTarget::Auto,
            )
            .await;
        assert!(!reply.ok, "{reply:?}");
        assert_eq!(reply.code, Some(ReplyCode::PairingFailed));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let status = inviter.snapshot().expect("status");
        assert!(status.pairing_active, "{status:?}");
        assert_eq!(inviter.store.lock().expect("peer store").iter().count(), 0);
        assert_eq!(client.store.lock().expect("peer store").iter().count(), 0);

        let joiner_dir = tempfile::tempdir().expect("joiner tempdir");
        let joiner = service(joiner_dir.path()).await;
        let success = joiner.connect(&address, &code, None).await;
        assert!(success.ok, "{success:?}");
    }

    #[tokio::test]
    async fn twenty_concurrent_wrong_attempts_cannot_bypass_the_five_try_cap() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let (address, code) = start_reply(&inviter, PairingTarget::Auto).await;
        let wrong = if code == "00000000" {
            "00000001"
        } else {
            "00000000"
        };
        let attacker_dir = tempfile::tempdir().expect("attacker tempdir");
        let attacker_identity =
            Identity::load_or_create(attacker_dir.path()).expect("attacker identity");
        let metadata = PairingMetadata {
            cert: attacker_identity.tls().cert_der().to_vec(),
            session_port: 0,
            network_id: String::new(),
            network_name: String::new(),
            device_name: "attacker".to_owned(),
            intent: PairingIntent::Auto,
        };
        let wrong_code = PairingCode::new(wrong).expect("wrong code");
        let mut attacks = Vec::new();
        for _ in 0..20 {
            let address = address.clone();
            let wrong_code = wrong_code.clone();
            let metadata = metadata.clone();
            attacks.push(tokio::spawn(async move {
                let mut stream = match tokio::time::timeout(
                    Duration::from_secs(10),
                    TcpStream::connect(&address),
                )
                .await
                {
                    Ok(Ok(stream)) => stream,
                    _ => return false,
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(10),
                    pair_controller_v2_with_finalize(
                        &mut stream,
                        &wrong_code,
                        None,
                        None,
                        &metadata,
                        |_| Ok(()),
                    ),
                )
                .await;
                result.is_ok_and(|result| result.is_ok())
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while inviter.snapshot().expect("status").pairing_active && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let status = inviter.snapshot().expect("status");
        assert!(!status.pairing_active, "{status:?}");
        assert!(
            status
                .pairing_error
                .as_deref()
                .is_some_and(|error| error.contains("confirmation failed")),
            "{status:?}"
        );
        let mut successes = 0;
        for attack in attacks {
            if matches!(attack.await, Ok(true)) {
                successes += 1;
            }
        }
        assert_eq!(successes, 0, "wrong-code concurrent attempts must all fail");
        assert_eq!(inviter.store.lock().expect("peer store").iter().count(), 0);
        let next = inviter.start(Some("127.0.0.1:0")).await;
        assert_eq!(next.code, Some(ReplyCode::PairingCooldown));
    }
}
