use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, NEW_NETWORK_NAME, PeerRecord, PeerStore};
use limina_ipc::{PairingInfo, Reply, ReplyCode, Status};
use limina_node::hex;
use limina_node::naming::{network_display_name, peer_display_name};
use limina_node::network::NetworkState;
use limina_pair::{
    PairingCode, pair_controlled_with_network_device_name,
    pair_controller_with_port_network_device_name,
};
use limina_proto::PeerId;
use limina_tls::fingerprint;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::consts::SESSION_PORT;
use crate::events::Event;
use crate::status_view::{refresh_network_status, refresh_peer_views};

const PAIRING_COOLDOWN: Duration = Duration::from_secs(10);
pub(crate) const PAIRING_CODE_TTL: Duration = Duration::from_secs(120);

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
    let _ = limina_discovery::pulse_announcement(&snapshot).await;
}

pub(crate) struct PairingService {
    pub(crate) identity: Arc<Identity>,
    pub(crate) store: Arc<Mutex<PeerStore>>,
    pub(crate) status: Arc<Mutex<Status>>,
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
    pub(crate) cooldown_until: Arc<Mutex<Option<Instant>>>,
    pub(crate) code_ttl: Duration,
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

impl PairingService {
    fn refresh_discovery_announcement(&self) {
        let Some(shared) = self.discovery_announcement.as_ref() else {
            return;
        };
        let local_name = self.local_name.lock().expect("local name mutex").clone();
        let (network_id, network_name) = {
            let state = self.networks.lock().expect("network state mutex");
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

    async fn cancel_connect(&self) {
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

    pub(crate) async fn start(&self, listen: Option<&str>) -> Reply {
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
        let listener = match bind_tcp_listener(address).await {
            Ok(listener) => listener,
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingListenFailed,
                    format!("pairing listen failed: {err}"),
                )
                .with_param("address", address.to_string());
            }
        };
        let actual = match listener.local_addr() {
            Ok(actual) => actual,
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingAddressFailed,
                    format!("pairing address failed: {err}"),
                )
                .with_param("address", address.to_string());
            }
        };
        let (network_id, network_name) = {
            let mut networks = self.networks.lock().expect("network state mutex");
            let id = match networks.ensure_active(NEW_NETWORK_NAME) {
                Ok(id) => id,
                Err(err) => {
                    return Reply::coded(
                        ReplyCode::NetworkSetupFailed,
                        format!("network setup failed: {err}"),
                    )
                    .with_param("network", NEW_NETWORK_NAME);
                }
            };
            let name = networks
                .store()
                .get(&id)
                .map(|network| network_display_name(Some(&network.name)))
                .unwrap_or_else(|| NEW_NETWORK_NAME.to_owned());
            (id, name)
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
            network_id: Some(network_id.clone()),
            network_name: Some(network_name.clone()),
            expires_at_unix_ms: Some(
                unix_ms_now()
                    .saturating_add(self.code_ttl.as_millis().min(u128::from(u64::MAX)) as u64),
            ),
            source: None,
            single_use: true,
        };
        let _ = self
            .events
            .send(Event::NetworkPrepared {
                id: network_id.clone(),
            })
            .await;
        refresh_network_status(&self.status, &self.networks, &self.store, &HashSet::new());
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
            Some(session_id),
            Some(expires_in_secs),
            Some(actual.port()),
        )
        .await;
        let discovery_announcement_for_task = self.discovery_announcement.clone();
        let restore_pair_port = configured_pair_port(&self.default_listen);
        let identity = self.identity.clone();
        let store = self.store.clone();
        let status = self.status.clone();
        let events = self.events.clone();
        let session_port = self.session_port;
        let networks = self.networks.clone();
        let network_id_for_task = network_id.clone();
        let network_name_for_task = network_name.clone();
        let local_name_for_task = self.local_name.lock().expect("local name mutex").clone();
        let cooldown_until = self.cooldown_until.clone();
        let task_slot = self.task.clone();
        let code_display = code.to_string();
        let code_ttl = self.code_ttl;
        let task = tokio::spawn(async move {
            let accepted = tokio::time::timeout(code_ttl, listener.accept()).await;
            let result: Result<(PeerId, String), String> = match accepted {
                Ok(Ok((mut stream, peer))) => {
                    #[cfg(target_os = "windows")]
                    {
                        use std::os::windows::io::AsRawSocket;
                        winsock::reset_on_close(stream.as_raw_socket());
                    }
                    if let Ok(mut status) = status.lock() {
                        if let Some(info) = status.pairing.as_mut() {
                            info.source = Some(peer.ip().to_string());
                        }
                    }
                    let cert = identity.tls().cert_der().to_vec();
                    let handshake = tokio::time::timeout(
                        Duration::from_secs(15),
                        pair_controlled_with_network_device_name(
                            &mut stream,
                            &code,
                            identity.peer_id(),
                            cert,
                            identity.public_key(),
                            session_port,
                            network_id_for_task.clone(),
                            network_name_for_task.clone(),
                            local_name_for_task.clone(),
                            |message| identity.sign(message),
                        ),
                    )
                    .await;
                    match handshake {
                        Ok(Ok(paired)) => {
                            let peer_name = peer_display_name(Some(&paired.device_name));
                            let record = PeerRecord::new_with_cert(
                                paired.peer_id,
                                peer_name.clone(),
                                None,
                                Some(paired.cert.clone()),
                            )
                            .and_then(|record| {
                                let port = if paired.session_port == 0 {
                                    SESSION_PORT
                                } else {
                                    paired.session_port
                                };
                                record
                                    .with_address(format!("{}:{port}", peer.ip()))
                                    .and_then(|record| {
                                        record.with_network(network_id_for_task.clone())
                                    })
                            });
                            match record {
                                Ok(record) => {
                                    let pinned: Result<(), String> = {
                                        let mut state =
                                            networks.lock().expect("network state mutex");
                                        let mut peer_store =
                                            store.lock().expect("peer store mutex");
                                        match limina_config::lock_config_state(peer_store.path()) {
                                            Err(err) => Err(err.to_string()),
                                            Ok(_config_lock) => {
                                                let open = state
                                                    .store()
                                                    .get(&network_id_for_task)
                                                    .is_some_and(|network| !network.closed);
                                                if !open {
                                                    Err("network is closed".to_owned())
                                                } else {
                                                    let result = peer_store
                                                        .upsert_reloading(record)
                                                        .map_err(|err| err.to_string());
                                                    if result.is_ok() {
                                                        refresh_peer_views(&status, &peer_store);
                                                    }
                                                    if result.is_ok()
                                                        && state.active()
                                                            == Some(network_id_for_task.as_str())
                                                    {
                                                        let _ = state
                                                            .add_member(paired.peer_id, &peer_name);
                                                        let _ =
                                                            state.place_new_member(paired.peer_id);
                                                    }
                                                    result
                                                }
                                            }
                                        }
                                    };
                                    match pinned {
                                        Ok(()) => {
                                            let _ = events
                                                .send(Event::PeerPaired {
                                                    peer: paired.peer_id,
                                                    network: network_id_for_task.clone(),
                                                    inviter: true,
                                                })
                                                .await;
                                            let fingerprint =
                                                limina_node::hex(&fingerprint(&paired.cert));
                                            let text = pairing_success_text(
                                                &local_name_for_task,
                                                &peer_name,
                                                &paired.cert,
                                            );
                                            if let Ok(mut status) = status.lock() {
                                                status.pairing_peer_name = Some(peer_name.clone());
                                                status.pairing_peer_fingerprint = Some(fingerprint);
                                            }
                                            Ok((paired.peer_id, text))
                                        }
                                        Err(err) => Err(err.to_string()),
                                    }
                                }
                                Err(err) => Err(err.to_string()),
                            }
                        }
                        Ok(Err(err)) => Err(err.to_string()),
                        Err(_) => Err("pairing handshake timed out".to_owned()),
                    }
                }
                Ok(Err(err)) => Err(format!("pairing accept failed: {err}")),
                Err(_) => Err("pairing code expired".to_owned()),
            };
            if let Ok(mut status) = status.lock() {
                status.pairing = None;
                status.pairing_active = false;
                match &result {
                    Ok((_, text)) => {
                        status.pairing_result = Some(text.clone());
                        status.pairing_error = None;
                    }
                    Err(err) => status.pairing_error = Some(err.clone()),
                }
            }
            match result {
                Ok(_) => clear_cooldown(&cooldown_until),
                Err(_) => begin_cooldown(&cooldown_until),
            }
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

    pub(crate) async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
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
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        {
            let Ok(mut slot) = self.connect_cancel.lock() else {
                return Reply::coded(ReplyCode::PairingFailed, "pairing state unavailable")
                    .with_param("address", address);
            };
            if slot.is_some() {
                return Reply::coded(
                    ReplyCode::PairingFailed,
                    "another pairing operation is active",
                )
                .with_param("address", address);
            }
            *slot = Some(cancel_tx);
        }
        let result = tokio::select! {
            reply = self.connect_inner(address, code, name) => reply,
            _ = &mut cancel_rx => Reply::coded(ReplyCode::PairingCancelled, "pairing cancelled"),
        };
        if let Ok(mut slot) = self.connect_cancel.lock() {
            *slot = None;
        }
        if result.ok || result.code == Some(ReplyCode::PairingCancelled) {
            clear_cooldown(&self.cooldown_until);
        } else {
            begin_cooldown(&self.cooldown_until);
        }
        result
    }

    async fn connect_inner(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
        let local_name = self.local_name.lock().expect("local name mutex").clone();
        let code = match PairingCode::new(code) {
            Ok(code) => code,
            Err(err) => return Reply::coded(ReplyCode::PairingCodeInvalid, err.to_string()),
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
        let cert = self.identity.tls().cert_der().to_vec();
        let handshake = tokio::time::timeout(
            Duration::from_secs(15),
            pair_controller_with_port_network_device_name(
                &mut stream,
                &code,
                self.identity.peer_id(),
                cert,
                self.identity.public_key(),
                self.session_port,
                local_name.clone(),
                |message| self.identity.sign(message),
            ),
        )
        .await;
        match handshake {
            Ok(Ok(paired)) => {
                let host = address
                    .rsplit_once(':')
                    .map(|(host, _)| host)
                    .unwrap_or(address);
                if paired.network_id == limina_config::INACTIVE_NETWORK {
                    return Reply::coded(
                        ReplyCode::PairingReservedNetwork,
                        "inviter supplied the reserved inactive network id",
                    )
                    .with_param("network", paired.network_id.as_str());
                }
                let network_id = if paired.network_id.is_empty() {
                    limina_config::LEGACY_NETWORK.to_owned()
                } else {
                    paired.network_id.clone()
                };
                let network_name = network_display_name(Some(&paired.network_name));
                let peer_name = name
                    .and_then(limina_node::naming::normalize_name)
                    .unwrap_or_else(|| peer_display_name(Some(&paired.device_name)));
                let record = PeerRecord::new_with_cert(
                    paired.peer_id,
                    peer_name.clone(),
                    None,
                    Some(paired.cert.clone()),
                )
                .and_then(|record| {
                    record
                        .with_address(format!(
                            "{host}:{}",
                            if paired.session_port == 0 {
                                SESSION_PORT
                            } else {
                                paired.session_port
                            }
                        ))
                        .and_then(|record| record.with_network(network_id.clone()))
                });
                match record {
                    Ok(record) => {
                        let installed: Result<(), (ReplyCode, String)> = {
                            let mut state = self.networks.lock().expect("network state mutex");
                            let mut peer_store = self.store.lock().expect("peer store mutex");
                            match limina_config::lock_config_state(peer_store.path()) {
                                Err(err) => Err((
                                    ReplyCode::NetworkJoinFailed,
                                    format!("network join failed: {err}"),
                                )),
                                Ok(_config_lock) => {
                                    if state
                                        .store()
                                        .get(&network_id)
                                        .is_some_and(|network| network.closed)
                                    {
                                        Err((
                                            ReplyCode::NetworkJoinFailed,
                                            "network join failed: network is closed".to_owned(),
                                        ))
                                    } else {
                                        let mut topology =
                                            limina_layout::Topology::empty(self.local, &local_name);
                                        let _ = topology.upsert_node(paired.peer_id, &peer_name);
                                        let already_pinned =
                                            peer_store.contains_in(&network_id, paired.peer_id);
                                        match peer_store.upsert_reloading(record) {
                                            Err(err) => Err((
                                                ReplyCode::PeerStoreFailed,
                                                format!("peer record failed: {err}"),
                                            )),
                                            Ok(()) => match state.join(
                                                &network_id,
                                                &network_name,
                                                topology.announcement(),
                                            ) {
                                                Ok(_) => Ok(()),
                                                Err(err) => {
                                                    if !already_pinned {
                                                        let _ = peer_store
                                                            .remove_in(&network_id, paired.peer_id);
                                                    }
                                                    Err((
                                                        ReplyCode::NetworkJoinFailed,
                                                        format!("network join failed: {err}"),
                                                    ))
                                                }
                                            },
                                        }
                                    }
                                }
                            }
                        };
                        if let Err((code, message)) = installed {
                            return Reply::coded(code, message)
                                .with_param("network", network_id.as_str());
                        }
                        self.refresh_discovery_announcement();
                        refresh_network_status(
                            &self.status,
                            &self.networks,
                            &self.store,
                            &HashSet::new(),
                        );
                        if let Ok(mut status) = self.status.lock() {
                            status.pairing_error = None;
                            status.pairing_peer_name = Some(peer_name.clone());
                            status.pairing_peer_fingerprint =
                                Some(limina_node::hex(&fingerprint(&paired.cert)));
                            status.pairing_result =
                                Some(pairing_success_text(&local_name, &peer_name, &paired.cert));
                        }
                        let _ = self
                            .events
                            .send(Event::PeerPaired {
                                peer: paired.peer_id,
                                network: network_id.clone(),
                                inviter: false,
                            })
                            .await;
                        Reply::ok(
                            format!("joined network with peer {}", hex(&paired.peer_id.0)),
                            self.snapshot(),
                        )
                    }
                    Err(err) => Reply::coded(ReplyCode::PeerStoreFailed, err.to_string())
                        .with_param("peer", hex(&paired.peer_id.0)),
                }
            }
            Ok(Err(err)) => {
                Reply::coded(ReplyCode::PairingFailed, format!("pairing failed: {err}"))
                    .with_param("address", address)
            }
            Err(_) => Reply::coded(
                ReplyCode::PairingHandshakeTimeout,
                "pairing handshake timed out",
            )
            .with_param("address", address),
        }
    }

    pub(crate) async fn cancel(&self) {
        let _operation = self.operation.lock().await;
        self.abort().await;
        self.cancel_connect().await;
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

/// Bind the pairing listener. Windows reserves the port exclusively so another
/// local process cannot hijack it with `SO_REUSEADDR`.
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
        LINGER, SO_EXCLUSIVEADDRUSE, SO_LINGER, SOCKET_ERROR, SOL_SOCKET, setsockopt,
    };

    /// See `limina_mesh::session`: a zero linger avoids leaving an accepted
    /// connection in `TIME_WAIT` while the exclusive pairing port is rebound.
    pub(super) fn reset_on_close(socket: std::os::windows::io::RawSocket) {
        let linger = LINGER {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: the socket belongs to the live accepted connection and the
        // linger structure is copied synchronously.
        let _ = unsafe {
            setsockopt(
                socket as usize,
                SOL_SOCKET,
                SO_LINGER,
                (&linger as *const LINGER).cast(),
                size_of::<LINGER>() as i32,
            )
        };
    }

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
    use tokio::io::AsyncReadExt;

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
            status: Arc::new(Mutex::new(Status::default())),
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
            cooldown_until: Arc::new(Mutex::new(None)),
            code_ttl: PAIRING_CODE_TTL,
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
    async fn a_failed_connect_starts_a_recoverable_cooldown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = service(dir.path()).await;
        let first = service.connect("127.0.0.1:7382", "bad-code", None).await;
        assert_eq!(first.code, Some(ReplyCode::PairingCodeInvalid));
        let second = service.connect("127.0.0.1:7382", "12345678", None).await;
        assert_eq!(second.code, Some(ReplyCode::PairingCooldown));
    }

    #[tokio::test]
    async fn old_invitation_to_tombstoned_network_is_rejected_without_pinning() {
        let inviter_dir = tempfile::tempdir().expect("inviter tempdir");
        let inviter = service(inviter_dir.path()).await;
        let start = inviter.start(Some("127.0.0.1:0")).await;
        assert!(start.ok, "{start:?}");
        let info = start
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .expect("pairing info");
        let network_id = info.network_id.clone().expect("network id");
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
        let start = service.start(Some("127.0.0.1:0")).await;
        assert!(start.ok, "{start:?}");
        let network_id = start
            .status
            .as_ref()
            .and_then(|status| status.pairing.as_ref())
            .and_then(|info| info.network_id.clone())
            .expect("network id");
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
            limina_discovery::Announcement::node(service.local, "Desk", 7381).with_pair_port(7382),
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
        assert!(network_id.is_some());
        assert!(network_name.is_some());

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
            7381,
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
}
