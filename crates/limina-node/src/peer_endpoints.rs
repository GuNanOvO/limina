//! Peer endpoint learning and connection-address persistence helpers.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use limina_config::{EndpointSource, PeerEndpoint, PeerStore};
use limina_proto::PeerId;

pub(crate) fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn connected_endpoint_address(
    remote_addr: SocketAddr,
    announced_port: u16,
    stored_port: u16,
    incoming: bool,
) -> Option<SocketAddr> {
    let port = if announced_port != 0 {
        announced_port
    } else if incoming {
        stored_port
    } else {
        remote_addr.port()
    };
    (port != 0).then(|| SocketAddr::new(remote_addr.ip(), port))
}

pub(crate) async fn persist_peer_endpoint(
    store: &Arc<Mutex<PeerStore>>,
    network: String,
    peer: PeerId,
    peer_name: Option<String>,
    announced_port: u16,
    address: Option<String>,
    last_rtt_ms: Option<u32>,
) -> Result<Option<bool>, String> {
    let store = Arc::clone(store);
    match tokio::task::spawn_blocking(move || {
        let mut store = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut record) = store.get_in(&network, peer).cloned() else {
            return Ok(None);
        };
        let mut changed = false;
        if let Some(name) = peer_name
            && record.name != name
        {
            record.name = name;
            changed = true;
        }
        if announced_port != 0 && record.session_port != announced_port {
            record.session_port = announced_port;
            changed = true;
        }
        if changed {
            store.upsert(record).map_err(|err| err.to_string())?;
        }
        if let Some(address) = address {
            let endpoint =
                PeerEndpoint::new(address, EndpointSource::Learned, unix_ms_now(), last_rtt_ms)
                    .map_err(|err| err.to_string())?;
            changed |= store
                .record_endpoint(&network, peer, endpoint)
                .map_err(|err| err.to_string())?;
        }
        Ok::<_, String>(Some(changed))
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(format!("peer endpoint persistence task failed: {err}")),
    }
}
