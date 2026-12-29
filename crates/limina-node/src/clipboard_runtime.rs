//! Node runtime adapters and gate helpers for clipboard coordination.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm
)]

use std::sync::Arc;

use limina_config::LocalSettings;
use limina_ipc::SettingsPatch;
use limina_ipc::{ClipboardPendingOfferView, ClipboardTransferView, Reply, Status};
use limina_mesh::MeshHandle;
use limina_node::hex;
use limina_node::input_state::{NetworkPresence, PlatformSession};
use limina_proto::{ClipboardAnnounce, ClipboardRevoke, ClipboardRevokeReason, PeerId};
use tokio::sync::{oneshot, watch};

use crate::bulk::{BulkCoordinator, ClipboardGateState};
use crate::clipboard::ClipboardCoordinator;
use crate::runtime::Runtime;
use crate::status_feed::StatusFeed;

pub(crate) async fn on_local_announce(
    runtime: &mut Runtime,
    announce: ClipboardAnnounce,
    reply: oneshot::Sender<Reply>,
) {
    let result = runtime.clipboard.on_local_announce(announce).await;
    let response = match result {
        Ok(()) => Reply::ok("clipboard announced", None),
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) async fn on_local_revoke(
    runtime: &mut Runtime,
    revoke: ClipboardRevoke,
    reply: oneshot::Sender<Reply>,
) {
    let result = runtime.clipboard.on_local_revoke(revoke).await;
    let response = match result {
        Ok(()) => Reply::ok("clipboard revoked", None),
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) fn on_pending_offer(
    runtime: &mut Runtime,
    pending: Option<ClipboardPendingOfferView>,
    reply: oneshot::Sender<Reply>,
) {
    let response = match runtime.clipboard.on_pending_offer(pending) {
        Ok(()) => Reply::ok("clipboard pending offer updated", None),
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) fn on_accept_offer(
    runtime: &mut Runtime,
    offer_id: Option<[u8; 16]>,
    reply: oneshot::Sender<Reply>,
) {
    let response = match runtime.clipboard.accept_offer(offer_id) {
        Ok(offer_id) => {
            Reply::ok("clipboard offer accepted", None).with_param("offer_id", hex(&offer_id))
        }
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) fn on_decline_offer(
    runtime: &mut Runtime,
    offer_id: Option<[u8; 16]>,
    reply: oneshot::Sender<Reply>,
) {
    let response = match runtime.clipboard.decline_offer(offer_id) {
        Ok(offer_id) => {
            Reply::ok("clipboard offer declined", None).with_param("offer_id", hex(&offer_id))
        }
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) fn on_transfer_progress(
    runtime: &mut Runtime,
    progress: Option<ClipboardTransferView>,
    reply: oneshot::Sender<Reply>,
) {
    let response = match runtime.clipboard.on_transfer_progress(progress) {
        Ok(()) => Reply::ok("clipboard transfer progress updated", None),
        Err(err) => Reply::error(err),
    };
    let _ = reply.send(response);
}

pub(crate) async fn on_mesh_announce(
    runtime: &mut Runtime,
    peer: PeerId,
    announce: ClipboardAnnounce,
) {
    if let Err(err) = runtime.clipboard.on_remote_announce(peer, announce).await {
        tracing::warn!(%err, "remote clipboard announcement rejected");
    }
}

pub(crate) async fn on_mesh_revoke(runtime: &mut Runtime, peer: PeerId, revoke: ClipboardRevoke) {
    if let Err(err) = runtime.clipboard.on_remote_revoke(peer, revoke).await {
        tracing::warn!(%err, "remote clipboard revocation rejected");
    }
}

pub(crate) async fn after_settings_change(runtime: &mut Runtime) {
    let settings = runtime.settings.clone();
    runtime.clipboard.apply_settings(&settings).await;
    enforce_clipboard_gate(runtime).await;
}

pub(crate) fn clipboard_gate_allowed(
    network_presence: NetworkPresence,
    platform_session: PlatformSession,
    logind_lockdown: bool,
    sleeping: bool,
) -> bool {
    network_presence == NetworkPresence::Active
        && platform_session == PlatformSession::Allowed
        && !logind_lockdown
        && !sleeping
}

pub(crate) fn clipboard_allowed(runtime: &Runtime) -> bool {
    clipboard_gate_allowed(
        runtime.network.network_presence,
        runtime.session_state.session.platform_session,
        runtime.session_state.session.logind_lockdown,
        runtime.session_state.session.sleeping(),
    )
}

pub(crate) async fn clear_clipboard_in_flight(runtime: &mut Runtime) {
    let reason = if !runtime.clipboard.enabled {
        ClipboardRevokeReason::Disabled
    } else if runtime.network.network_presence != NetworkPresence::Active {
        ClipboardRevokeReason::Disconnected
    } else {
        ClipboardRevokeReason::GateClosed
    };
    runtime.clipboard.close_for_gate(reason).await;
}

pub(crate) async fn enforce_clipboard_gate(runtime: &mut Runtime) {
    if !clipboard_allowed(runtime) {
        clear_clipboard_in_flight(runtime).await;
    } else {
        runtime.clipboard.open_gate();
    }
    crate::direct_send::enforce_gate(runtime).await;
}

pub(crate) async fn on_peer_disconnected(runtime: &mut Runtime, peer: PeerId) {
    runtime.clipboard.on_peer_disconnected(peer).await;
    crate::direct_send::on_peer_disconnected(runtime, peer).await;
}

pub(crate) async fn on_incoming_bulk(
    runtime: &mut Runtime,
    peer: PeerId,
    network: String,
    lane: u8,
    offer_id: [u8; 16],
    meta: Vec<u8>,
    stream: limina_mesh::BulkStream,
) {
    let active = runtime
        .network
        .network_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .active()
        .map(ToOwned::to_owned);
    if active.as_deref() != Some(network.as_str()) || !runtime.network.connected.contains(&peer) {
        tokio::spawn(async move {
            stream.abort(limina_mesh::CLOSE_GATE_CLOSED).await;
        });
        return;
    }
    crate::direct_send::enforce_gate(runtime).await;
    if runtime.clipboard.direct.is_outgoing_target(peer, offer_id) {
        let direct = runtime.clipboard.direct.clone();
        tokio::spawn(async move {
            direct
                .handle_incoming_stream(peer, lane, offer_id, meta, stream)
                .await;
        });
        return;
    }
    let clipboard_enabled = runtime.clipboard.enabled;
    let gate = runtime.clipboard.gate_receiver();
    let bulk = runtime.clipboard.bulk.clone();
    tokio::spawn(async move {
        crate::bulk::handle_incoming(
            crate::bulk::IncomingBulk {
                peer_id: peer,
                lane,
                offer_id,
                meta,
                stream,
            },
            clipboard_enabled,
            gate,
            &bulk,
        )
        .await;
    });
}

pub(crate) fn apply_initial_status(
    status: &mut Status,
    settings: &LocalSettings,
    no_clipboard: bool,
) {
    let mode = crate::clipboard::effective_mode(settings, no_clipboard);
    status.clipboard_mode = mode;
    status.clipboard_enabled = !mode.is_off();
    status.clipboard_auto_file_mib = settings.clipboard_auto_file_mib;
    status.clipboard_max_file_mib = settings.clipboard_max_file_mib;
    status.clipboard_hard_disabled = no_clipboard;
}

pub(crate) fn project_settings_status(status: &mut Status, settings: &LocalSettings) {
    status.clipboard_auto_file_mib = settings.clipboard_auto_file_mib;
    status.clipboard_max_file_mib = settings.clipboard_max_file_mib;
}

pub(crate) fn new_coordinator(
    settings: &LocalSettings,
    no_clipboard: bool,
    local: PeerId,
    status: Arc<StatusFeed>,
    mesh: Option<MeshHandle>,
    gate_tx: watch::Sender<ClipboardGateState>,
    bulk: Arc<BulkCoordinator>,
) -> ClipboardCoordinator {
    ClipboardCoordinator::new(
        settings.clipboard_mode,
        no_clipboard,
        local,
        status,
        mesh,
        gate_tx,
        bulk,
    )
}

pub(crate) fn apply_settings_patch(
    settings: &mut LocalSettings,
    patch: &SettingsPatch,
) -> Result<(), String> {
    if let Some(mode) = patch.clipboard_mode {
        settings.clipboard_mode = mode;
    }
    if let Some(auto) = patch.clipboard_auto_file_mib {
        if auto > limina_proto::CLIPBOARD_AUTO_FILE_MIB_MAX {
            return Err("clipboard_auto_file_mib must be <= 512".to_owned());
        }
        settings.clipboard_auto_file_mib = auto;
    }
    if let Some(max) = patch.clipboard_max_file_mib {
        if !(limina_proto::CLIPBOARD_MAX_FILE_MIB_MIN..=limina_proto::CLIPBOARD_MAX_FILE_MIB_LIMIT)
            .contains(&max)
        {
            return Err("clipboard_max_file_mib must be 16..=16384".to_owned());
        }
        settings.clipboard_max_file_mib = max;
    }
    if settings.clipboard_auto_file_mib > settings.clipboard_max_file_mib {
        return Err("clipboard_auto_file_mib must be <= clipboard_max_file_mib".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::ClipboardMode;

    #[test]
    fn settings_patch_applies_clipboard_limits_and_mode() {
        let mut settings = LocalSettings::default();
        let patch = SettingsPatch {
            clipboard_mode: Some(ClipboardMode::TextAndImage),
            clipboard_auto_file_mib: Some(64),
            clipboard_max_file_mib: Some(512),
            ..Default::default()
        };
        apply_settings_patch(&mut settings, &patch).expect("valid clipboard patch");
        assert_eq!(settings.clipboard_mode, ClipboardMode::TextAndImage);
        assert_eq!(settings.clipboard_auto_file_mib, 64);
        assert_eq!(settings.clipboard_max_file_mib, 512);

        let bad = SettingsPatch {
            clipboard_auto_file_mib: Some(1024),
            clipboard_max_file_mib: Some(128),
            ..Default::default()
        };
        assert!(apply_settings_patch(&mut settings, &bad).is_err());
    }
}
