//! Clipboard availability gate and node-side offer/control coordinator.
//!
//! All new clipboard state lives here so the Runtime struct and method counts
//! stay fixed.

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

use std::collections::HashMap;
use std::sync::Arc;

use limina_config::LocalSettings;
use limina_ipc::{ClipboardEvent, ClipboardPendingOfferView, ClipboardTransferView, Status};
use limina_mesh::{CLOSE_POLICY_DENIED, CLOSE_USER_CANCELLED, MeshHandle, MeshMessage};
use limina_proto::{
    ClipboardAnnounce, ClipboardMode, ClipboardRevoke, ClipboardRevokeReason, PeerId,
};
use tokio::sync::{broadcast, watch};

use crate::bulk::{BulkCoordinator, ClipboardGateState};
use crate::status_feed::StatusFeed;

pub(crate) fn effective_mode(settings: &LocalSettings, hard_disabled: bool) -> ClipboardMode {
    if hard_disabled {
        ClipboardMode::Off
    } else {
        settings.clipboard_mode
    }
}

fn gate_close_code(reason: ClipboardRevokeReason) -> u32 {
    match reason {
        ClipboardRevokeReason::GateClosed => limina_mesh::CLOSE_GATE_CLOSED,
        ClipboardRevokeReason::Disabled
        | ClipboardRevokeReason::Disconnected
        | ClipboardRevokeReason::PolicyChanged => CLOSE_POLICY_DENIED,
    }
}

pub(crate) struct ClipboardCoordinator {
    pub(crate) mode: ClipboardMode,
    pub(crate) hard_disabled: bool,
    pub(crate) enabled: bool,
    pub(crate) bulk: Arc<BulkCoordinator>,
    pub(crate) direct: crate::direct_send::DirectSendCoordinator,
    gate: watch::Sender<ClipboardGateState>,
    gate_closed: bool,
    local: PeerId,
    mesh: Option<MeshHandle>,
    status: Arc<StatusFeed>,
    events: broadcast::Sender<ClipboardEvent>,
    local_announce: Option<ClipboardAnnounce>,
    local_seq: u64,
    remote_announces: HashMap<PeerId, ClipboardAnnounce>,
    last_remote_seq: HashMap<PeerId, u64>,
    pub(crate) pending_offer: Option<ClipboardPendingOfferView>,
    pub(crate) transfer: Option<ClipboardTransferView>,
}

impl ClipboardCoordinator {
    pub(crate) fn new(
        mode: ClipboardMode,
        hard_disabled: bool,
        local: PeerId,
        status: Arc<StatusFeed>,
        mesh: Option<MeshHandle>,
        gate: watch::Sender<ClipboardGateState>,
        bulk: Arc<BulkCoordinator>,
    ) -> Self {
        let mode = if hard_disabled {
            ClipboardMode::Off
        } else {
            mode
        };
        let gate_closed = !gate.borrow().open;
        let (events, _) = broadcast::channel(128);
        let direct = crate::direct_send::DirectSendCoordinator::new(
            local,
            mesh.clone(),
            status.clone(),
            bulk.clone(),
        );
        Self {
            mode,
            hard_disabled,
            enabled: !mode.is_off(),
            bulk,
            direct,
            gate,
            gate_closed,
            local,
            mesh,
            status,
            events,
            local_announce: None,
            local_seq: 0,
            remote_announces: HashMap::new(),
            last_remote_seq: HashMap::new(),
            pending_offer: None,
            transfer: None,
        }
    }

    pub(crate) fn events_sender(&self) -> broadcast::Sender<ClipboardEvent> {
        self.events.clone()
    }

    #[cfg(test)]
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ClipboardEvent> {
        self.events.subscribe()
    }

    pub(crate) fn gate_receiver(&self) -> watch::Receiver<ClipboardGateState> {
        self.gate.subscribe()
    }

    pub(crate) fn gate_open(&self) -> bool {
        !self.gate_closed && self.gate.borrow().open
    }

    pub(crate) fn offer_id_in_use(&self, offer_id: &[u8; 16]) -> bool {
        self.local_announce
            .as_ref()
            .is_some_and(|announce| announce.offer_id == *offer_id)
            || self
                .remote_announces
                .values()
                .any(|announce| announce.offer_id == *offer_id)
            || self
                .pending_offer
                .as_ref()
                .is_some_and(|pending| pending.offer_id == *offer_id)
            || self
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.offer_id == *offer_id)
    }

    fn emit(&self, event: ClipboardEvent) {
        let _ = self.events.send(event);
    }

    fn project_status(&self) {
        if let Ok(mut status) = self.status.lock() {
            status.clipboard_mode = self.mode;
            status.clipboard_enabled = self.enabled;
            status.clipboard_hard_disabled = self.hard_disabled;
            status.clipboard_pending_offer = self.pending_offer.clone();
            status.clipboard_transfer = self.transfer.clone();
            status.pending_direct_offers = self.direct.pending_views();
        }
        self.status.mark_dirty();
    }

    pub(crate) fn project_status_fields(&self, status: &mut Status, settings: &LocalSettings) {
        status.clipboard_mode = self.mode;
        status.clipboard_enabled = self.enabled;
        status.clipboard_hard_disabled = self.hard_disabled;
        status.clipboard_auto_file_mib = settings.clipboard_auto_file_mib;
        status.clipboard_max_file_mib = settings.clipboard_max_file_mib;
        status.clipboard_pending_offer = self.pending_offer.clone();
        status.clipboard_transfer = self.transfer.clone();
        status.pending_direct_offers = self.direct.pending_views();
    }

    fn clear_pending(&mut self) {
        if self.pending_offer.take().is_some() {
            self.project_status();
        }
    }

    async fn broadcast(&self, message: MeshMessage) {
        if let Some(mesh) = &self.mesh {
            mesh.broadcast(message).await;
        }
    }

    async fn revoke_local(&mut self, reason: ClipboardRevokeReason) {
        let Some(announce) = self.local_announce.take() else {
            return;
        };
        self.bulk
            .abort_offer(announce.offer_id, gate_close_code(reason));
        let revoke = ClipboardRevoke {
            offer_id: announce.offer_id,
            origin: self.local,
            reason,
        };
        if revoke.validate() {
            self.broadcast(MeshMessage::ClipboardRevoke { revoke })
                .await;
        }
    }

    pub(crate) async fn apply_settings(&mut self, settings: &LocalSettings) {
        let mode = if self.hard_disabled {
            ClipboardMode::Off
        } else {
            settings.clipboard_mode
        };
        if mode != self.mode {
            self.set_mode(mode, self.hard_disabled).await;
        }
    }

    pub(crate) async fn set_mode(&mut self, mode: ClipboardMode, hard_disabled: bool) {
        let mode = if hard_disabled {
            ClipboardMode::Off
        } else {
            mode
        };
        let was_enabled = self.enabled;
        self.mode = mode;
        self.hard_disabled = hard_disabled;
        self.enabled = !mode.is_off();
        if !self.enabled {
            if self.gate_open() || was_enabled {
                self.close_for_gate(ClipboardRevokeReason::Disabled).await;
            }
            self.clear_pending();
            self.transfer = None;
            self.remote_announces.clear();
        } else if !mode.allows_files() {
            if self
                .local_announce
                .as_ref()
                .is_some_and(|announce| announce.has_files())
            {
                self.revoke_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
            }
            let peers: Vec<PeerId> = self
                .remote_announces
                .iter()
                .filter(|(_, announce)| announce.has_files())
                .map(|(peer, _)| *peer)
                .collect();
            for peer in peers {
                if let Some(previous) = self.remote_announces.remove(&peer) {
                    self.bulk
                        .abort_peer_offer(peer, previous.offer_id, CLOSE_USER_CANCELLED);
                    if self
                        .pending_offer
                        .as_ref()
                        .is_some_and(|pending| pending.offer_id == previous.offer_id)
                    {
                        self.pending_offer = None;
                    }
                }
            }
            if self.transfer.as_ref().is_some_and(|transfer| {
                self.remote_announces
                    .values()
                    .all(|announce| announce.offer_id != transfer.offer_id)
            }) {
                self.transfer = None;
            }
            self.clear_pending();
        }
        self.project_status();
    }

    pub(crate) async fn close_for_gate(&mut self, reason: ClipboardRevokeReason) {
        let was_open = !self.gate_closed;
        self.gate_closed = true;
        if was_open {
            self.gate.send_modify(ClipboardGateState::close);
        }
        self.bulk.abort_all(gate_close_code(reason));
        self.revoke_local(reason).await;
        self.clear_pending();
        let transfer_cleared = self.transfer.take().is_some();
        if was_open || transfer_cleared {
            self.project_status();
        }
    }

    pub(crate) fn open_gate(&mut self) {
        if !self.enabled {
            return;
        }
        let state_open = self.gate.borrow().open;
        if self.gate_closed || !state_open {
            self.gate_closed = false;
            if !state_open {
                self.gate.send_modify(ClipboardGateState::open);
            }
            for announce in self.remote_announces.values() {
                if let Some(visible) = announce.visible_in_mode(self.mode) {
                    self.emit(ClipboardEvent::RemoteAnnounce { announce: visible });
                }
            }
        }
    }

    pub(crate) async fn on_local_announce(
        &mut self,
        mut announce: ClipboardAnnounce,
    ) -> Result<(), &'static str> {
        if !self.enabled {
            return Err("clipboard sharing is disabled");
        }
        if !self.gate_open() {
            return Err("clipboard gate is closed");
        }
        if !announce.validate() {
            return Err("invalid clipboard announcement");
        }
        if self.direct.is_known_offer_id(&announce.offer_id) {
            return Err("clipboard offer id conflicts with a direct file offer");
        }
        if announce.has_files() && !self.mode.allows_files() {
            return Err("clipboard files are disabled");
        }
        if announce.origin != self.local {
            return Err("announcement origin is not local");
        }
        if announce.seq <= self.local_seq
            && self
                .local_announce
                .as_ref()
                .is_some_and(|current| current.offer_id == announce.offer_id)
        {
            return Ok(());
        }
        let next_seq = self.local_seq.saturating_add(1).max(announce.seq);
        announce.seq = next_seq;
        self.local_seq = next_seq;
        let _ = self.local_announce.replace(announce.clone());
        self.broadcast(MeshMessage::ClipboardAnnounce { announce })
            .await;
        Ok(())
    }

    pub(crate) async fn on_local_revoke(
        &mut self,
        revoke: ClipboardRevoke,
    ) -> Result<(), &'static str> {
        if !revoke.validate() {
            return Err("invalid clipboard revocation");
        }
        if revoke.origin != self.local {
            return Err("revocation origin is not local");
        }
        let Some(current) = self.local_announce.as_ref() else {
            return Ok(());
        };
        if current.offer_id != revoke.offer_id {
            return Ok(());
        }
        self.local_announce = None;
        self.bulk.abort_offer(revoke.offer_id, CLOSE_USER_CANCELLED);
        self.broadcast(MeshMessage::ClipboardRevoke { revoke })
            .await;
        Ok(())
    }

    pub(crate) async fn on_peer_disconnected(&mut self, peer: PeerId) {
        self.last_remote_seq.remove(&peer);
        let Some(previous) = self.remote_announces.remove(&peer) else {
            return;
        };
        self.bulk
            .abort_peer_offer(peer, previous.offer_id, CLOSE_USER_CANCELLED);
        if self
            .pending_offer
            .as_ref()
            .is_some_and(|pending| pending.offer_id == previous.offer_id)
        {
            self.pending_offer = None;
        }
        if self.transfer.as_ref().is_some_and(|transfer| {
            transfer.peer_id == peer && transfer.offer_id == previous.offer_id
        }) {
            self.transfer = None;
        }
        self.project_status();
        self.emit(ClipboardEvent::RemoteRevoke {
            revoke: ClipboardRevoke {
                offer_id: previous.offer_id,
                origin: peer,
                reason: ClipboardRevokeReason::Disconnected,
            },
        });
    }

    pub(crate) async fn on_remote_announce(
        &mut self,
        peer: PeerId,
        announce: ClipboardAnnounce,
    ) -> Result<(), &'static str> {
        if !announce.validate() || announce.origin != peer {
            return Err("invalid remote clipboard announcement");
        }
        if self.direct.is_known_offer_id(&announce.offer_id) {
            return Err("clipboard offer id conflicts with a direct file offer");
        }
        if let Some(&last_seq) = self.last_remote_seq.get(&peer)
            && announce.seq <= last_seq
        {
            tracing::debug!(
                peer = ?peer,
                seq = announce.seq,
                last_seq,
                "dropping stale remote clipboard announcement"
            );
            return Ok(());
        }
        self.last_remote_seq.insert(peer, announce.seq);
        if !self.enabled {
            return Ok(());
        }
        let Some(announce) = announce.visible_in_mode(self.mode) else {
            if let Some(previous) = self.remote_announces.remove(&peer) {
                self.bulk
                    .abort_peer_offer(peer, previous.offer_id, CLOSE_USER_CANCELLED);
                if self
                    .pending_offer
                    .as_ref()
                    .is_some_and(|pending| pending.offer_id == previous.offer_id)
                {
                    self.pending_offer = None;
                    self.project_status();
                }
            }
            return Ok(());
        };
        let duplicate = self
            .remote_announces
            .get(&peer)
            .is_some_and(|current| current == &announce);
        if let Some(previous) = self.remote_announces.insert(peer, announce.clone())
            && previous.offer_id != announce.offer_id
            && self
                .pending_offer
                .as_ref()
                .is_some_and(|pending| pending.offer_id == previous.offer_id)
        {
            self.pending_offer = None;
            self.project_status();
        }
        if self.gate_open() && !duplicate {
            self.emit(ClipboardEvent::RemoteAnnounce { announce });
        }
        Ok(())
    }

    pub(crate) async fn on_remote_revoke(
        &mut self,
        peer: PeerId,
        revoke: ClipboardRevoke,
    ) -> Result<(), &'static str> {
        if !revoke.validate() || revoke.origin != peer {
            return Err("invalid remote clipboard revocation");
        }
        let Some(current) = self.remote_announces.get(&peer) else {
            return Ok(());
        };
        if current.offer_id != revoke.offer_id {
            return Ok(());
        }
        self.remote_announces.remove(&peer);
        self.bulk
            .abort_peer_offer(peer, revoke.offer_id, CLOSE_POLICY_DENIED);
        if self
            .pending_offer
            .as_ref()
            .is_some_and(|pending| pending.peer_id == peer && pending.offer_id == revoke.offer_id)
        {
            self.pending_offer = None;
        }
        if self.transfer.as_ref().is_some_and(|transfer| {
            transfer.peer_id == peer && transfer.offer_id == revoke.offer_id
        }) {
            self.transfer = None;
        }
        self.project_status();
        self.emit(ClipboardEvent::RemoteRevoke { revoke });
        Ok(())
    }

    pub(crate) fn on_pending_offer(
        &mut self,
        pending: Option<ClipboardPendingOfferView>,
    ) -> Result<(), &'static str> {
        if let Some(view) = &pending
            && (view.offer_id == [0u8; 16]
                || view.entries == 0
                || view.total_bytes
                    > u64::from(limina_proto::CLIPBOARD_MAX_FILE_MIB_LIMIT) * 1024 * 1024
                || view.names.len() > limina_proto::FILE_OFFER_PREVIEW_NAMES_MAX
                || view.names.len() > view.entries as usize
                || view.names.iter().any(|name| {
                    name.trim().is_empty()
                        || name.len() > limina_proto::FILE_OFFER_PREVIEW_NAME_MAX_BYTES
                        || name.chars().any(char::is_control)
                }))
        {
            return Err("invalid pending clipboard offer");
        }
        if let Some(view) = &pending
            && self.direct.is_known_offer_id(&view.offer_id)
        {
            return Err("clipboard offer id conflicts with a direct file offer");
        }
        if pending.is_some() && (!self.enabled || !self.gate_open() || !self.mode.allows_files()) {
            return Err("clipboard files are unavailable");
        }
        self.pending_offer = pending;
        self.project_status();
        Ok(())
    }

    pub(crate) fn accept_offer(
        &mut self,
        offer_id: Option<[u8; 16]>,
    ) -> Result<[u8; 16], &'static str> {
        let pending = self
            .pending_offer
            .take()
            .ok_or("no pending clipboard offer")?;
        if let Some(requested) = offer_id
            && requested != pending.offer_id
        {
            self.pending_offer = Some(pending);
            return Err("pending clipboard offer does not match");
        }
        let offer_id = pending.offer_id;
        self.emit(ClipboardEvent::OfferAccepted { offer_id });
        self.project_status();
        Ok(offer_id)
    }

    pub(crate) fn decline_offer(
        &mut self,
        offer_id: Option<[u8; 16]>,
    ) -> Result<[u8; 16], &'static str> {
        let pending = self
            .pending_offer
            .take()
            .ok_or("no pending clipboard offer")?;
        if let Some(requested) = offer_id
            && requested != pending.offer_id
        {
            self.pending_offer = Some(pending);
            return Err("pending clipboard offer does not match");
        }
        self.project_status();
        let offer_id = pending.offer_id;
        self.emit(ClipboardEvent::OfferDeclined { offer_id });
        Ok(offer_id)
    }

    pub(crate) fn on_transfer_progress(
        &mut self,
        progress: Option<ClipboardTransferView>,
    ) -> Result<(), &'static str> {
        if let Some(view) = &progress
            && view.percent > 100
        {
            return Err("invalid clipboard transfer percent");
        }
        self.transfer = progress;
        self.project_status();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_announce(offer_id: [u8; 16], seq: u64) -> ClipboardAnnounce {
        ClipboardAnnounce {
            offer_id,
            origin: PeerId([1; 16]),
            seq,
            content_hash: [9; 32],
            total_bytes: 5,
            kind_flags: limina_proto::CLIPBOARD_HAS_TEXT,
            formats: vec![limina_proto::TEXT_PLAIN_MIME.to_owned()],
            file_summary: None,
        }
    }

    fn coordinator(
        mode: ClipboardMode,
        hard: bool,
    ) -> (
        ClipboardCoordinator,
        watch::Receiver<ClipboardGateState>,
        broadcast::Receiver<ClipboardEvent>,
    ) {
        let status = Arc::new(StatusFeed::new(limina_ipc::Status::default()));
        let (gate_tx, gate_rx) = watch::channel(ClipboardGateState::closed());
        let coordinator = ClipboardCoordinator::new(
            mode,
            hard,
            PeerId([1; 16]),
            status,
            None,
            gate_tx,
            Arc::new(BulkCoordinator::new(None)),
        );
        let events = coordinator.subscribe();
        (coordinator, gate_rx, events)
    }

    #[tokio::test]
    async fn gate_transitions_advance_epoch_abort_bulk_and_clear_offers() {
        let (mut c, gate_rx, _) = coordinator(ClipboardMode::All, false);
        assert!(!gate_rx.borrow().open);
        c.open_gate();
        assert!(gate_rx.borrow().open);
        c.on_local_announce(sample_announce([1; 16], 1))
            .await
            .expect("local announce");
        assert!(c.local_announce.is_some());
        c.close_for_gate(ClipboardRevokeReason::GateClosed).await;
        assert!(!gate_rx.borrow().open);
        assert_eq!(gate_rx.borrow().epoch, 1);
        assert!(c.local_announce.is_none());
        c.open_gate();
        assert!(gate_rx.borrow().open);
        assert_eq!(gate_rx.borrow().epoch, 1);
    }

    #[tokio::test]
    async fn stale_remote_announces_and_disabled_mode_are_ignored() {
        let (mut c, _, mut events) = coordinator(ClipboardMode::All, false);
        c.open_gate();
        let peer = PeerId([2; 16]);
        let mut announce = sample_announce([3; 16], 2);
        announce.origin = peer;
        c.on_remote_announce(peer, announce.clone())
            .await
            .expect("first");
        assert!(matches!(
            events.try_recv().expect("event"),
            ClipboardEvent::RemoteAnnounce { .. }
        ));
        let mut stale = announce.clone();
        stale.seq = 1;
        c.on_remote_announce(peer, stale)
            .await
            .expect("stale ignored");
        assert!(events.try_recv().is_err());

        let (mut c, _, _) = coordinator(ClipboardMode::Off, false);
        c.open_gate();
        let mut announce = sample_announce([4; 16], 1);
        announce.origin = peer;
        c.on_remote_announce(peer, announce)
            .await
            .expect("ignored off");
        assert!(c.remote_announces.is_empty());
    }

    #[tokio::test]
    async fn pending_accept_decline_and_progress_project_status() {
        let (mut c, _, mut events) = coordinator(ClipboardMode::All, false);
        c.open_gate();
        let view = ClipboardPendingOfferView {
            offer_id: [7; 16],
            peer_id: PeerId([2; 16]),
            peer_name: "desk".to_owned(),
            entries: 2,
            total_bytes: 4096,
            skipped_symlinks: 0,
            names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
        };
        c.on_pending_offer(Some(view.clone())).expect("pending");
        assert_eq!(c.accept_offer(None), Ok([7; 16]));
        assert!(matches!(
            events.try_recv().expect("accepted event"),
            ClipboardEvent::OfferAccepted { offer_id } if offer_id == [7; 16]
        ));
        c.on_pending_offer(Some(view)).expect("pending again");
        assert_eq!(c.decline_offer(Some([7; 16])), Ok([7; 16]));
        assert!(matches!(
            events.try_recv().expect("declined event"),
            ClipboardEvent::OfferDeclined { offer_id } if offer_id == [7; 16]
        ));
        c.on_transfer_progress(Some(ClipboardTransferView {
            transfer_id: [8; 16],
            peer_id: PeerId([2; 16]),
            offer_id: [7; 16],
            receiving: true,
            percent: 50,
            cancellable: true,
            error: None,
            completed: false,
            bytes_per_second: Some(8 * 1024 * 1024),
            names: vec!["first.bin".to_owned(), "second.bin".to_owned()],
        }))
        .expect("progress");
        assert!(
            c.status
                .lock()
                .expect("status")
                .clipboard_transfer
                .is_some()
        );
        c.on_transfer_progress(None).expect("progress cleared");
        assert!(
            c.status
                .lock()
                .expect("status")
                .clipboard_transfer
                .is_none()
        );
    }

    #[tokio::test]
    async fn disabling_mode_revokes_local_and_closes_gate() {
        let (mut c, gate_rx, _) = coordinator(ClipboardMode::All, false);
        c.open_gate();
        c.on_local_announce(sample_announce([1; 16], 1))
            .await
            .expect("announce");
        c.set_mode(ClipboardMode::Off, false).await;
        assert!(!c.enabled);
        assert!(!gate_rx.borrow().open);
        assert!(c.local_announce.is_none());
        assert_eq!(
            c.status.lock().expect("status").clipboard_mode,
            ClipboardMode::Off
        );
    }

    #[test]
    fn effective_mode_applies_hard_disable() {
        let settings = LocalSettings::default();
        assert_eq!(effective_mode(&settings, false), ClipboardMode::All);
        assert_eq!(effective_mode(&settings, true), ClipboardMode::Off);
    }

    #[tokio::test]
    async fn restarted_worker_local_seq_stays_monotonic() {
        let (mut c, _, _) = coordinator(ClipboardMode::All, false);
        c.open_gate();
        c.on_local_announce(sample_announce([1; 16], 5))
            .await
            .expect("first announce");
        assert_eq!(c.local_seq, 5);
        c.on_local_announce(sample_announce([2; 16], 1))
            .await
            .expect("restarted worker announce");
        assert_eq!(c.local_seq, 6);
        assert_eq!(
            c.local_announce.as_ref().map(|announce| announce.seq),
            Some(6)
        );
    }

    #[tokio::test]
    async fn clipboard_offers_cannot_collide_with_direct_offer_ids() {
        use limina_proto::{DirectFileOffer, FileOfferSummary};

        let (mut c, _, _) = coordinator(ClipboardMode::All, false);
        c.open_gate();
        let peer = PeerId([2; 16]);
        let direct_id = [0x55; 16];
        let direct_offer = DirectFileOffer {
            offer_id: direct_id,
            origin: peer,
            file_summary: FileOfferSummary {
                entries: 1,
                total_bytes: 5,
                skipped_symlinks: 0,
                preview_names: vec!["a.bin".to_owned()],
            },
        };
        c.direct
            .handle_offer(peer, direct_offer.clone(), "peer".to_owned(), true, false)
            .await;
        assert!(c.direct.offer_id_in_use(&direct_id));
        assert!(
            c.on_local_announce(sample_announce(direct_id, 1))
                .await
                .is_err()
        );
        assert!(c.local_announce.is_none());
        let mut remote = sample_announce(direct_id, 1);
        remote.origin = peer;
        assert!(c.on_remote_announce(peer, remote).await.is_err());
        assert!(c.remote_announces.is_empty());
        let pending = ClipboardPendingOfferView {
            offer_id: direct_id,
            peer_id: peer,
            peer_name: "peer".to_owned(),
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            names: Vec::new(),
        };
        assert!(c.on_pending_offer(Some(pending)).is_err());
        assert!(c.pending_offer.is_none());

        let clipboard_id = [0x56; 16];
        c.on_local_announce(sample_announce(clipboard_id, 1))
            .await
            .expect("clipboard announce");
        assert!(c.offer_id_in_use(&clipboard_id));
        c.direct.take_sent();
        c.direct
            .handle_offer(
                peer,
                DirectFileOffer {
                    offer_id: clipboard_id,
                    ..direct_offer
                },
                "peer".to_owned(),
                true,
                c.offer_id_in_use(&clipboard_id),
            )
            .await;
        assert!(
            c.direct
                .pending_views()
                .iter()
                .all(|offer| offer.offer_id != clipboard_id)
        );
        assert!(c.direct.take_sent().iter().any(|(target, message)| {
            *target == peer
                && matches!(
                    message,
                    limina_mesh::MeshMessage::DirectFileDecision { decision }
                        if decision.offer_id == clipboard_id && !decision.accepted
                )
        }));
    }
}
