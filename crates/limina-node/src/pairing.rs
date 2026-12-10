use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_config::{Identity, PeerRecord, PeerStore};
use limina_ipc::{PairingInfo, Reply, ReplyCode, Status};
use limina_layout::Layout;
use limina_node::hex;
use limina_node::network::NetworkState;
use limina_pair::{PairingCode, pair_controlled_with_network, pair_controller_with_port_network};
use limina_proto::{LayoutEdge, OutputAnnounce, PeerId, Side};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::runtime::{
    Event, SESSION_PORT, persist_layout, refresh_network_status, refresh_peer_views, short_network,
};

pub(crate) struct PairingService {
    pub(crate) identity: Arc<Identity>,
    pub(crate) store: Arc<Mutex<PeerStore>>,
    pub(crate) status: Arc<Mutex<Status>>,
    pub(crate) layout: Arc<Mutex<Layout>>,
    pub(crate) layout_path: PathBuf,
    pub(crate) local: PeerId,
    pub(crate) default_listen: String,
    pub(crate) session_port: u16,
    pub(crate) task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    pub(crate) events: mpsc::Sender<Event>,
    pub(crate) operation: Arc<tokio::sync::Mutex<()>>,
    pub(crate) networks: Arc<Mutex<NetworkState>>,
    pub(crate) local_name: String,
}

fn apply_default_layout(
    layout: &Arc<Mutex<Layout>>,
    layout_path: &std::path::Path,
    status: &Arc<Mutex<Status>>,
    local: PeerId,
    peer: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    if !graph.edges().is_empty() {
        return;
    }
    let side = if local.0 < peer.0 {
        Side::Right
    } else {
        Side::Left
    };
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
    let edges = outputs
        .iter()
        .map(|output| LayoutEdge {
            from_output: output.id,
            side,
            to_peer: peer,
            to_output: 0,
        })
        .collect();
    if let Err(err) = graph.set(outputs, edges) {
        tracing::warn!(?err, "default layout rejected");
        return;
    }
    let announcement = graph.announcement();
    if let Err(err) = persist_layout(layout_path, &announcement) {
        tracing::warn!(%err, "default layout not persisted");
    }
    if let Ok(mut status) = status.lock() {
        status.layout_revision = Some(announcement.revision);
        status.layout = Some(announcement);
    }
}

impl PairingService {
    pub(crate) fn snapshot(&self) -> Option<Status> {
        self.status.lock().ok().map(|status| status.clone())
    }

    async fn abort(&self) {
        let task = self.task.lock().ok().and_then(|mut slot| slot.take());
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    pub(crate) async fn start(&self, listen: Option<&str>) -> Reply {
        let _operation = self.operation.lock().await;
        self.abort().await;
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
        let listener = match TcpListener::bind(address).await {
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
            let id = match networks.ensure_active(&self.local_name) {
                Ok(id) => id,
                Err(err) => {
                    return Reply::coded(
                        ReplyCode::NetworkSetupFailed,
                        format!("network setup failed: {err}"),
                    )
                    .with_param("network", self.local_name.as_str());
                }
            };
            let name = networks
                .store()
                .get(&id)
                .map(|network| network.name.clone())
                .unwrap_or_else(|| "Network".to_owned());
            (id, name)
        };
        let code = match PairingCode::generate() {
            Ok(code) => code,
            Err(err) => {
                return Reply::coded(
                    ReplyCode::PairingCodeFailed,
                    format!("pairing code failed: {err}"),
                );
            }
        };
        let info = PairingInfo {
            code: code.to_string(),
            address: actual.to_string(),
            network_id: Some(network_id.clone()),
            network_name: Some(network_name.clone()),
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
        }
        let identity = self.identity.clone();
        let store = self.store.clone();
        let status = self.status.clone();
        let layout = self.layout.clone();
        let layout_path = self.layout_path.clone();
        let local = self.local;
        let events = self.events.clone();
        let session_port = self.session_port;
        let networks = self.networks.clone();
        let network_id_for_task = network_id.clone();
        let network_name_for_task = network_name.clone();
        let code_display = code.to_string();
        let task = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_secs(120), listener.accept()).await;
            let result = match accepted {
                Ok(Ok((mut stream, peer))) => {
                    let cert = identity.tls().cert_der().to_vec();
                    let handshake = tokio::time::timeout(
                        Duration::from_secs(15),
                        pair_controlled_with_network(
                            &mut stream,
                            &code,
                            identity.peer_id(),
                            cert,
                            identity.public_key(),
                            session_port,
                            network_id_for_task.clone(),
                            network_name_for_task.clone(),
                            |message| identity.sign(message),
                        ),
                    )
                    .await;
                    match handshake {
                        Ok(Ok(paired)) => {
                            let record = PeerRecord::new_with_cert(
                                paired.peer_id,
                                "paired",
                                None,
                                Some(paired.cert),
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
                                    let pinned = {
                                        let mut store = store.lock().expect("peer store mutex");
                                        let result = store.upsert_reloading(record);
                                        if result.is_ok() {
                                            refresh_peer_views(&status, &store);
                                        }
                                        result
                                    };
                                    match pinned {
                                        Ok(()) => {
                                            {
                                                let mut state =
                                                    networks.lock().expect("network state mutex");
                                                if state.active()
                                                    == Some(network_id_for_task.as_str())
                                                {
                                                    let _ =
                                                        state.add_member(paired.peer_id, "paired");
                                                    let _ = state.place_new_member(paired.peer_id);
                                                }
                                            }
                                            apply_default_layout(
                                                &layout,
                                                &layout_path,
                                                &status,
                                                local,
                                                paired.peer_id,
                                            );
                                            let _ = events
                                                .send(Event::PeerPaired {
                                                    peer: paired.peer_id,
                                                    network: network_id_for_task.clone(),
                                                    inviter: true,
                                                })
                                                .await;
                                            Ok(paired.peer_id)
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
                    Ok(peer) => {
                        status.pairing_result = Some(format!("paired peer {}", hex(&peer.0)));
                        status.pairing_error = None;
                    }
                    Err(err) => status.pairing_error = Some(err.clone()),
                }
            }
            let _ = events.send(Event::PairDone).await;
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task);
        }
        Reply::ok(format!("pairing code {code_display}"), self.snapshot())
    }

    pub(crate) async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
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
            pair_controller_with_port_network(
                &mut stream,
                &code,
                self.identity.peer_id(),
                cert,
                self.identity.public_key(),
                self.session_port,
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
                let network_name = if paired.network_name.is_empty() {
                    format!("Network {}", short_network(&network_id))
                } else {
                    paired.network_name.clone()
                };
                let record = PeerRecord::new_with_cert(
                    paired.peer_id,
                    name.unwrap_or("paired"),
                    None,
                    Some(paired.cert),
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
                        {
                            let mut store = self.store.lock().expect("peer store mutex");
                            if let Err(err) = store.upsert_reloading(record) {
                                return Reply::coded(
                                    ReplyCode::PeerStoreFailed,
                                    format!("peer record failed: {err}"),
                                )
                                .with_param("peer", hex(&paired.peer_id.0));
                            }
                        }
                        let joined_active = {
                            let mut state = self.networks.lock().expect("network state mutex");
                            let mut topology =
                                limina_layout::Topology::empty(self.local, &self.local_name);
                            let joined_name = name.unwrap_or("paired");
                            let _ = topology.upsert_node(paired.peer_id, joined_name);
                            match state.join(&network_id, &network_name, topology.announcement()) {
                                Ok(active) => active,
                                Err(err) => {
                                    return Reply::coded(
                                        ReplyCode::NetworkJoinFailed,
                                        format!("network join failed: {err}"),
                                    )
                                    .with_param("network", network_id.as_str());
                                }
                            }
                        };
                        refresh_network_status(
                            &self.status,
                            &self.networks,
                            &self.store,
                            &HashSet::new(),
                        );
                        if let Ok(mut status) = self.status.lock() {
                            status.pairing_error = None;
                            status.pairing_result = Some(format!(
                                "joined network {} with peer {}",
                                short_network(&network_id),
                                hex(&paired.peer_id.0)
                            ));
                        }
                        if joined_active {
                            apply_default_layout(
                                &self.layout,
                                &self.layout_path,
                                &self.status,
                                self.local,
                                paired.peer_id,
                            );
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
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
    }
}
