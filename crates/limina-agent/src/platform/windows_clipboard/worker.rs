//! Async sync loop for the headless Windows clipboard worker.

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

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use limina_clipboard::cache;
use limina_clipboard::direct_export::ExportReport;
use limina_clipboard::direct_file::{
    DirectFileClient, DirectReceiveControl, default_direct_downloads_root,
    direct_offer_too_large_reason, max_bytes_for_mib, receive_and_export_direct_cancellable,
};
use limina_clipboard::file_transfer::{
    FileTransferProgress, LocalFileOffer, TransferRate, capture_files, is_file_path_list_text,
    plain_text_matches_file_names, plain_text_matches_files, progress_percent,
    receive_offer_with_progress, serve_lane4_request,
};
use limina_clipboard::ipc_client::ClipboardClient;
use limina_clipboard::loop_guard::{ContentFingerprints, LoopGuard};
use limina_clipboard::pending::{self, KnownConfirmOffers};
use limina_clipboard::policy::{
    AnnounceMeta, ClipboardKind, build_announce, normalize_html_bytes,
    normalize_local_image_to_png, normalize_plain_bytes, representation_hash, rich_content_hash,
};
use limina_clipboard::sync_engine::{
    FocusTick, OfferContext, OfferTier, SyncActionKind, SyncEngine, files_require_confirmation,
    local_holds_focus,
};
use limina_ipc::{
    ClipboardEvent, ClipboardTransferView, Command, DirectFileReceiveEvent, PendingDirectOffer,
    Status,
};
use limina_proto::wire as lw;
use limina_proto::{
    CLIPBOARD_HAS_HTML, CLIPBOARD_HAS_TEXT, CLIPBOARD_TEXT_MAX_BYTES, ClipboardAnnounce,
    ClipboardMode, ClipboardRevoke, ClipboardRevokeReason, IMAGE_PNG_MIME, PeerId, TEXT_HTML_MIME,
    TEXT_PLAIN_MIME, parse_peer_id_hex,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use super::notify;
use super::{BackendInput, LocalCapture, RemotePayload, UiCommand};

const WORKER_EVENT_CHANNEL: usize = 256;
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const PROGRESS_NOTICE_DELAY: Duration = Duration::from_secs(1);
const PENDING_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const DOWNGRADE_GUARD_WINDOW: Duration = Duration::from_secs(5);
const PASSIVE_PROMPT_DELAY: Duration = Duration::from_secs(5);
const COMPLETED_STATUS_HOLD: Duration = Duration::from_secs(5);
const FAILED_STATUS_HOLD: Duration = Duration::from_secs(15);
const CANCEL_SUPPRESS_WINDOW: Duration = Duration::from_secs(10);
const RECENT_FILE_OFFER_WINDOW: Duration = Duration::from_secs(5 * 60);
const RECENT_FILE_OFFERS: usize = 2;
const FETCH_RETRY_LIMIT: u8 = 2;

struct LocalSnapshot {
    announce: ClipboardAnnounce,
    text: Option<Zeroizing<Vec<u8>>>,
    html: Option<Zeroizing<Vec<u8>>>,
    png: Option<Zeroizing<Vec<u8>>>,
    files: Option<LocalFileOffer>,
}

impl LocalSnapshot {
    fn payload_for(&self, requested_mime: &str) -> Option<&[u8]> {
        let requested = base_mime(requested_mime);
        if requested == base_mime(TEXT_PLAIN_MIME) {
            self.text.as_deref().map(|bytes| bytes.as_slice())
        } else if requested == base_mime(TEXT_HTML_MIME) {
            self.html.as_deref().map(|bytes| bytes.as_slice())
        } else if requested == IMAGE_PNG_MIME {
            self.png.as_deref().map(|bytes| bytes.as_slice())
        } else {
            None
        }
    }
}

fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

enum MainEvent {
    Fetch(Box<FetchDone>),
    Progress {
        offer_id: [u8; 16],
        progress: FileTransferProgress,
    },
    DirectReceive {
        generation: u64,
        event: DirectFileReceiveEvent,
    },
    DirectDisconnected {
        generation: u64,
    },
    DirectProgress {
        generation: u64,
        offer_id: [u8; 16],
        progress: FileTransferProgress,
    },
    DirectDone {
        generation: u64,
        offer_id: [u8; 16],
        result: Result<ExportReport, String>,
    },
    DirectAccept([u8; 16]),
    DirectDecline([u8; 16]),
    DirectCancel([u8; 16]),
    DirectRespondFailed {
        generation: u64,
        offer_id: [u8; 16],
        message: String,
    },
    Clipboard(ClipboardEvent),
    Status(Box<Status>),
    CancelOffer([u8; 16]),
    AcceptOffer([u8; 16]),
    Disconnected,
}

struct PendingOffer {
    announce: ClipboardAnnounce,
    _notice: Option<notify::ProgressNotice>,
    acknowledged: bool,
}

struct DirectPending {
    _offer: PendingDirectOffer,
    _notice: Option<notify::ProgressNotice>,
}

struct DirectInFlight {
    handle: JoinHandle<()>,
    peer_name: String,
    entries: u32,
    downloads_root: PathBuf,
    transfer_id: Option<[u8; 16]>,
    percent: u8,
    bytes_per_second: Option<u64>,
    rate: TransferRate,
    notice: Option<notify::ProgressNotice>,
    cancel: Arc<AtomicBool>,
    export_phase: Arc<AtomicBool>,
}

struct Connected {
    client: ClipboardClient,
    clipboard_task: JoinHandle<()>,
    status_task: JoinHandle<()>,
}

impl Connected {
    fn abort(self) {
        self.clipboard_task.abort();
        self.status_task.abort();
    }
}

struct InFlightFetch {
    handle: JoinHandle<()>,
    tier: OfferTier,
    origin: PeerId,
    names: Vec<String>,
    started_at: Instant,
    transfer_id: Option<[u8; 16]>,
    percent: u8,
    bytes_per_second: Option<u64>,
    rate: TransferRate,
    last_progress_report: Option<Instant>,
    notice: Option<notify::ProgressNotice>,
}

#[derive(Debug)]
struct FetchFailure {
    message: String,
    retryable: bool,
}

impl FetchFailure {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

struct FetchDone {
    announce: ClipboardAnnounce,
    tier: OfferTier,
    generation: u64,
    result: Result<RemoteData, FetchFailure>,
}

struct RemoteData {
    html: Option<Zeroizing<Vec<u8>>>,
    plain: Option<Zeroizing<Vec<u8>>>,
    png: Option<Zeroizing<Vec<u8>>>,
    files: Vec<PathBuf>,
    files_fingerprint: Option<ContentFingerprints>,
}

struct ActiveFileClipboard {
    origin: PeerId,
    offer_id: Option<[u8; 16]>,
    files: Vec<PathBuf>,
}

fn direct_offer_timeout_event(offer_id: [u8; 16]) -> MainEvent {
    MainEvent::DirectDecline(offer_id)
}

fn direct_peer_label(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "Device".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn direct_offer_body(offer: &PendingDirectOffer) -> String {
    let counts = format!(
        "{} entries, {}",
        offer.entries,
        pending::format_size(offer.total_bytes)
    );
    let mut body = if offer.names.is_empty() {
        counts
    } else {
        format!("{}\n{counts}", offer.names.join(", "))
    };
    if offer.skipped_symlinks > 0 {
        body.push_str(&format!("\n{} symlinks skipped", offer.skipped_symlinks));
    }
    body
}

fn remote_plain_downgrades_active_files(
    active: Option<&ActiveFileClipboard>,
    data: &RemoteData,
) -> bool {
    if !data.files.is_empty() || data.png.is_some() || data.html.is_some() {
        return false;
    }
    let Some(text) = data
        .plain
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    active.is_some_and(|active| {
        plain_text_matches_files(text, &active.files)
            || plain_text_matches_file_names(text, &active.files)
    })
}

fn fetch_survives_focus_loss(tier: OfferTier) -> bool {
    matches!(tier, OfferTier::Inline | OfferTier::ConfirmedFiles)
}

fn fetch_survives_local_capture(tier: OfferTier) -> bool {
    matches!(tier, OfferTier::ConfirmedFiles)
}

fn fetch_requires_focus_to_publish(tier: OfferTier) -> bool {
    matches!(tier, OfferTier::FocusDwell | OfferTier::AutoFiles)
}

fn downgraded_path_protected(
    pending_recent: bool,
    has_file_fetch: bool,
    capture: &LocalCapture,
) -> bool {
    if !pending_recent && !has_file_fetch {
        return false;
    }
    if capture.image.is_some() || capture.html.is_some() {
        return false;
    }
    let Some(plain) = capture.plain.as_deref() else {
        return false;
    };
    std::str::from_utf8(plain).is_ok_and(is_file_path_list_text)
}

fn take_accepted_announce(
    accepted: &mut HashMap<[u8; 16], ClipboardAnnounce>,
    pending: &mut Option<PendingOffer>,
    known: &mut KnownConfirmOffers,
    offer_id: [u8; 16],
) -> Option<ClipboardAnnounce> {
    let mut announce = accepted.remove(&offer_id);
    if pending
        .as_ref()
        .is_some_and(|p| p.announce.offer_id == offer_id)
        && let Some(taken) = pending.take()
    {
        announce = Some(taken.announce);
    }
    if announce.is_none() {
        announce = known.remove(offer_id);
    } else {
        let _ = known.remove(offer_id);
    }
    announce
}

struct Worker {
    socket: PathBuf,
    main_tx: mpsc::Sender<MainEvent>,
    ui_tx: std::sync::mpsc::Sender<UiCommand>,
    connected: Option<Connected>,
    next_connect: Instant,
    direct_client: Option<DirectFileClient>,
    direct_task: Option<JoinHandle<()>>,
    direct_generation: u64,
    next_direct_connect: Instant,
    direct_pending: HashMap<[u8; 16], DirectPending>,
    direct_in_flight: HashMap<[u8; 16], DirectInFlight>,
    direct_cache_root: Option<PathBuf>,
    direct_downloads_root: Option<PathBuf>,
    prev_status: Option<Arc<Status>>,
    status: Option<Arc<Status>>,
    local_peer: Option<PeerId>,
    mode: ClipboardMode,
    enabled: bool,
    auto_file_mib: u32,
    max_file_mib: u32,
    sync: SyncEngine,
    guard: LoopGuard,
    local_seq: u64,
    local: Option<Arc<LocalSnapshot>>,
    recent_file_offers: VecDeque<(Instant, Arc<LocalSnapshot>)>,
    active_files: Option<ActiveFileClipboard>,
    pending_announces: HashMap<PeerId, (u64, ClipboardAnnounce)>,
    pending_offer: Option<PendingOffer>,
    prompted_confirm: Option<[u8; 16]>,
    downgrade_guard_until: Option<Instant>,
    confirm_registered_at: Option<([u8; 16], Instant)>,
    transfer_status_until: Option<([u8; 16], Instant)>,
    accepted_offers: HashMap<[u8; 16], ClipboardAnnounce>,
    known_confirm_offers: KnownConfirmOffers,
    transfer_progress_active: Option<[u8; 16]>,
    pending_offer_retry_after: Option<([u8; 16], Instant)>,
    last_pending_error: Option<String>,
    recently_cancelled: HashMap<[u8; 16], Instant>,
    cancelled_transfers: HashMap<[u8; 16], Instant>,
    transfer_offers: HashMap<[u8; 16], [u8; 16]>,
    retry_attempts: HashMap<[u8; 16], u8>,
    stale_pending_checked: bool,
    cache_maintained: bool,
    next_part_cleanup: Instant,
    in_flight: HashMap<[u8; 16], InFlightFetch>,
    latest_remote_seqs: HashMap<PeerId, u64>,
    local_generation: u64,
    ui_enabled: bool,
    stop: bool,
}

pub(super) async fn run(
    socket: PathBuf,
    ui_tx: std::sync::mpsc::Sender<UiCommand>,
    mut input_rx: mpsc::Receiver<BackendInput>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (main_tx, mut main_rx) = mpsc::channel::<MainEvent>(WORKER_EVENT_CHANNEL);
    let mut worker = Worker {
        socket,
        main_tx: main_tx.clone(),
        ui_tx,
        connected: None,
        next_connect: Instant::now(),
        direct_client: None,
        direct_task: None,
        direct_generation: 0,
        next_direct_connect: Instant::now(),
        direct_pending: HashMap::new(),
        direct_in_flight: HashMap::new(),
        direct_cache_root: None,
        direct_downloads_root: None,
        prev_status: None,
        status: None,
        local_peer: None,
        mode: ClipboardMode::Off,
        enabled: false,
        auto_file_mib: limina_proto::CLIPBOARD_AUTO_FILE_MIB_DEFAULT,
        max_file_mib: limina_proto::CLIPBOARD_MAX_FILE_MIB_DEFAULT,
        sync: SyncEngine::new(),
        guard: LoopGuard::new(),
        local_seq: 0,
        local: None,
        recent_file_offers: VecDeque::new(),
        active_files: None,
        pending_announces: HashMap::new(),
        pending_offer: None,
        prompted_confirm: None,
        downgrade_guard_until: None,
        confirm_registered_at: None,
        transfer_status_until: None,
        accepted_offers: HashMap::new(),
        known_confirm_offers: KnownConfirmOffers::new(),
        transfer_progress_active: None,
        pending_offer_retry_after: None,
        last_pending_error: None,
        recently_cancelled: HashMap::new(),
        cancelled_transfers: HashMap::new(),
        transfer_offers: HashMap::new(),
        retry_attempts: HashMap::new(),
        stale_pending_checked: false,
        cache_maintained: false,
        next_part_cleanup: Instant::now() + Duration::from_secs(60),
        in_flight: HashMap::new(),
        latest_remote_seqs: HashMap::new(),
        local_generation: 0,
        ui_enabled: false,
        stop: false,
    };
    while !worker.stop {
        let deadline = worker.next_deadline();
        tokio::select! {
            _ = wait_until(deadline) => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    worker.shutdown_direct();
                    break;
                }
            }
            Some(input) = input_rx.recv() => {
                worker.on_backend_input(input).await;
            }
            Some(event) = main_rx.recv() => {
                match event {
                    MainEvent::Fetch(done) => worker.on_fetch_done(*done).await,
                    MainEvent::Progress { offer_id, progress } => {
                        worker.on_progress(offer_id, progress).await
                    }
                    MainEvent::Clipboard(event) => worker.on_clipboard_event(event).await,
                    MainEvent::Status(status) => worker.on_status(*status).await,
                    MainEvent::CancelOffer(offer_id) => worker.on_cancel_offer(offer_id).await,
                    MainEvent::AcceptOffer(offer_id) => {
                        worker.request_accept_offer(offer_id).await
                    }
                    MainEvent::DirectReceive { generation, event } => {
                        worker.on_direct_event(generation, event).await
                    }
                    MainEvent::DirectDisconnected { generation } => {
                        worker.on_direct_disconnected(generation)
                    }
                    MainEvent::DirectProgress {
                        generation,
                        offer_id,
                        progress,
                    } => worker.on_direct_progress(generation, offer_id, progress),
                    MainEvent::DirectDone {
                        generation,
                        offer_id,
                        result,
                    } => worker.on_direct_done(generation, offer_id, result),
                    MainEvent::DirectAccept(offer_id) => worker.respond_direct(offer_id, true),
                    MainEvent::DirectDecline(offer_id) => worker.respond_direct(offer_id, false),
                    MainEvent::DirectCancel(offer_id) => worker.on_direct_cancel(offer_id),
                    MainEvent::DirectRespondFailed {
                        generation,
                        offer_id,
                        message,
                    } => worker.on_direct_respond_failed(generation, offer_id, message),
                    MainEvent::Disconnected => worker.on_disconnected(),
                }
            }
        }
        worker.on_tick().await;
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending::<()>().await,
    }
}

impl Worker {
    fn on_disconnected(&mut self) {
        if let Some(connected) = self.connected.take() {
            connected.abort();
        }
        self.local = None;
        self.recent_file_offers.clear();
        self.active_files = None;
        self.cancel_all_fetches();
        self.pending_announces.clear();
        self.pending_offer = None;
        self.prompted_confirm = None;
        self.downgrade_guard_until = None;
        self.confirm_registered_at = None;
        self.transfer_status_until = None;
        self.accepted_offers.clear();
        self.known_confirm_offers.clear();
        self.transfer_progress_active = None;
        self.pending_offer_retry_after = None;
        self.last_pending_error = None;
        self.recently_cancelled.clear();
        self.cancelled_transfers.clear();
        self.transfer_offers.clear();
        self.retry_attempts.clear();
        self.stale_pending_checked = false;
        self.latest_remote_seqs.clear();
        self.ui_enabled = false;
        let _ = self.ui_tx.send(UiCommand::SetEnabled(false));
        self.prev_status = None;
        self.status = None;
        self.sync = SyncEngine::new();
        self.local_peer = None;
        self.next_connect = Instant::now() + RECONNECT_DELAY;
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut deadline = self.next_part_cleanup;
        if self.connected.is_none() {
            deadline = deadline.min(self.next_connect);
        }
        if self.direct_task.is_none() {
            deadline = deadline.min(self.next_direct_connect);
        }
        if let Some((_, until)) = self.transfer_status_until {
            deadline = deadline.min(until);
        }
        if self.enabled
            && let Some((offer_id, until)) = self.pending_offer_retry_after
            && self
                .pending_announces
                .values()
                .any(|(_, announce)| announce.offer_id == offer_id)
            && !self.in_flight.contains_key(&offer_id)
            && !self.sync.consumed().contains(offer_id)
            && self.known_confirm_offers.get(&offer_id).is_none()
        {
            deadline = deadline.min(until);
        }
        if let Some((offer_id, registered_at)) = self.confirm_registered_at
            && self.prompted_confirm != Some(offer_id)
            && self.known_confirm_offers.get(&offer_id).is_some()
            && self
                .status
                .as_ref()
                .is_some_and(|status| local_holds_focus(status))
            && self
                .status
                .as_ref()
                .and_then(|status| status.clipboard_pending_offer.as_ref())
                .is_some_and(|pending| pending.offer_id == offer_id)
        {
            deadline = deadline.min(registered_at + PASSIVE_PROMPT_DELAY);
        }
        if self.status.is_some()
            && let Some(sync_deadline) = self.sync.next_deadline()
        {
            deadline = deadline.min(sync_deadline);
        }
        for inflight in self.in_flight.values() {
            if inflight.tier.is_files()
                && inflight.last_progress_report.is_none()
                && inflight.transfer_id.is_some()
            {
                let due = if inflight.tier == OfferTier::ConfirmedFiles {
                    inflight.started_at
                } else {
                    inflight.started_at + PROGRESS_NOTICE_DELAY
                };
                deadline = deadline.min(due);
            }
        }
        Some(deadline)
    }

    fn prune_cancelled(&mut self, now: Instant) {
        self.recently_cancelled
            .retain(|_, at| now.saturating_duration_since(*at) <= CANCEL_SUPPRESS_WINDOW);
        self.cancelled_transfers
            .retain(|_, at| now.saturating_duration_since(*at) <= CANCEL_SUPPRESS_WINDOW);
    }

    fn mark_cancelled(
        &mut self,
        offer_id: Option<[u8; 16]>,
        transfer_id: Option<[u8; 16]>,
        now: Instant,
    ) {
        self.prune_cancelled(now);
        if let Some(offer_id) = offer_id {
            self.recently_cancelled.insert(offer_id, now);
        }
        if let Some(transfer_id) = transfer_id {
            self.cancelled_transfers.insert(transfer_id, now);
        }
    }

    fn is_cancelled(
        &mut self,
        offer_id: [u8; 16],
        transfer_id: Option<[u8; 16]>,
        now: Instant,
    ) -> bool {
        self.prune_cancelled(now);
        self.recently_cancelled.contains_key(&offer_id)
            || transfer_id.is_some_and(|id| self.cancelled_transfers.contains_key(&id))
    }

    fn prune_recent_file_offers(&mut self, now: Instant) {
        self.recent_file_offers
            .retain(|(at, _)| now.saturating_duration_since(*at) <= RECENT_FILE_OFFER_WINDOW);
    }

    fn remember_file_offer(&mut self, previous: Option<Arc<LocalSnapshot>>, now: Instant) {
        self.prune_recent_file_offers(now);
        if let Some(previous) = previous
            && previous.announce.has_files()
        {
            self.recent_file_offers
                .retain(|(_, snapshot)| snapshot.announce.offer_id != previous.announce.offer_id);
            self.recent_file_offers.push_front((now, previous));
            self.recent_file_offers.truncate(RECENT_FILE_OFFERS);
        }
    }

    fn snapshot_for_offer(&self, offer_id: [u8; 16], now: Instant) -> Option<Arc<LocalSnapshot>> {
        if let Some(local) = self.local.as_ref()
            && local.announce.offer_id == offer_id
        {
            return Some(local.clone());
        }
        self.recent_file_offers
            .iter()
            .find(|(at, snapshot)| {
                snapshot.announce.offer_id == offer_id
                    && now.saturating_duration_since(*at) <= RECENT_FILE_OFFER_WINDOW
            })
            .map(|(_, snapshot)| snapshot.clone())
    }

    fn cancel_all_fetches(&mut self) {
        let cache_root = cache::default_cache_root();
        for (offer_id, inflight) in self.in_flight.drain() {
            inflight.handle.abort();
            if inflight.tier.is_files()
                && let Some(root) = cache_root.as_deref()
            {
                let _ = cache::remove_offer_parts_in(root, &offer_id);
            }
        }
    }

    fn cancel_non_inline(&mut self) {
        let cache_root = cache::default_cache_root();
        let mut kept = Vec::new();
        for (offer_id, inflight) in self.in_flight.drain() {
            if fetch_survives_focus_loss(inflight.tier) {
                kept.push((offer_id, inflight));
            } else {
                inflight.handle.abort();
                if inflight.tier.is_files()
                    && let Some(root) = cache_root.as_deref()
                {
                    let _ = cache::remove_offer_parts_in(root, &offer_id);
                }
            }
        }
        for (offer_id, inflight) in kept {
            self.in_flight.insert(offer_id, inflight);
        }
    }

    fn cancel_non_confirmed_fetches(&mut self) {
        let cache_root = cache::default_cache_root();
        let mut kept = Vec::new();
        for (offer_id, inflight) in self.in_flight.drain() {
            if fetch_survives_local_capture(inflight.tier) {
                kept.push((offer_id, inflight));
            } else {
                inflight.handle.abort();
                if inflight.tier.is_files()
                    && let Some(root) = cache_root.as_deref()
                {
                    let _ = cache::remove_offer_parts_in(root, &offer_id);
                }
            }
        }
        for (offer_id, inflight) in kept {
            self.in_flight.insert(offer_id, inflight);
        }
    }

    async fn report_inactive_progress_clear(&mut self) {
        if self.transfer_status_until.is_some() {
            return;
        }
        if self
            .transfer_progress_active
            .is_some_and(|offer_id| !self.in_flight.contains_key(&offer_id))
        {
            self.transfer_progress_active = None;
            if let Some(client) = self.client() {
                let _ = client.transfer_progress(None).await;
            }
        }
    }

    async fn clear_reported_progress(&mut self) {
        self.transfer_status_until = None;
        if self.transfer_progress_active.take().is_some()
            && let Some(client) = self.client()
        {
            let _ = client.transfer_progress(None).await;
        }
    }

    async fn clear_progress_status(&mut self, offer_id: [u8; 16]) {
        if self.transfer_progress_active == Some(offer_id) {
            self.transfer_progress_active = None;
            if let Some(client) = self.client() {
                let _ = client.transfer_progress(None).await;
            }
        }
    }

    async fn on_status(&mut self, status: Status) {
        let now = Instant::now();
        let status = Arc::new(status);
        let tick_value = self
            .sync
            .update_status(self.prev_status.as_deref(), status.as_ref(), now);
        self.prev_status = Some(status.clone());
        self.mode = status.clipboard_mode;
        self.enabled = status.clipboard_enabled && !status.clipboard_mode.is_off();
        self.auto_file_mib = status.clipboard_auto_file_mib;
        self.max_file_mib = status.clipboard_max_file_mib;
        if !self.cache_maintained {
            self.cache_maintained = true;
            let _ = cache::startup_maintenance(self.max_file_mib);
        }
        if !self.mode.allows_files()
            && self
                .local
                .as_ref()
                .is_some_and(|local| local.announce.has_files())
        {
            self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                .await;
            self.local = None;
        }
        if !self.mode.allows_files() {
            self.active_files = None;
            self.recent_file_offers.clear();
            self.known_confirm_offers.clear();
            self.pending_offer = None;
            self.pending_offer_retry_after = None;
            self.last_pending_error = None;
            self.cancel_all_fetches();
            self.clear_reported_progress().await;
        }
        if let Some(peer) = parse_peer_id_hex(&status.local_peer_id) {
            self.local_peer = Some(peer);
        }
        let connected_ids: std::collections::HashSet<PeerId> = status
            .peers
            .iter()
            .filter(|peer| peer.connected)
            .filter_map(|peer| parse_peer_id_hex(&peer.peer_id))
            .collect();
        self.latest_remote_seqs
            .retain(|peer, _| connected_ids.contains(peer));
        self.pending_announces
            .retain(|peer, _| connected_ids.contains(peer));
        let status_pending = status.clipboard_pending_offer.clone();
        self.status = Some(status);
        if self
            .status
            .as_ref()
            .is_some_and(|status| status.clipboard_transfer.is_some())
            && self.in_flight.is_empty()
            && self.transfer_progress_active.is_none()
            && self.transfer_status_until.is_none()
            && let Some(client) = self.client()
        {
            let _ = client.transfer_progress(None).await;
        }
        if let Some(pending) = self.pending_offer.as_mut() {
            match status_pending.as_ref() {
                Some(view) if view.offer_id == pending.announce.offer_id => {
                    pending.acknowledged = true;
                }
                Some(_) => {
                    let offer_id = pending.announce.offer_id;
                    self.pending_offer = None;
                    if self.prompted_confirm == Some(offer_id) {
                        self.prompted_confirm = None;
                    }
                    self.downgrade_guard_until = None;
                }
                None if pending.acknowledged => {
                    let offer_id = pending.announce.offer_id;
                    self.pending_offer = None;
                    if self.prompted_confirm == Some(offer_id) {
                        self.prompted_confirm = None;
                    }
                    self.downgrade_guard_until = None;
                }
                None => {}
            }
        }
        if self.pending_offer.is_none() && status_pending.is_some() && !self.stale_pending_checked {
            self.stale_pending_checked = true;
            if let Some(client) = self.client() {
                let _ = client.pending_offer(None).await;
            }
        }
        if self.ui_enabled != self.enabled {
            self.ui_enabled = self.enabled;
            let _ = self.ui_tx.send(UiCommand::SetEnabled(self.enabled));
        }
        if tick_value == FocusTick::Cancelled {
            self.cancel_non_inline();
            self.report_inactive_progress_clear().await;
        }
        if !self.enabled {
            self.local = None;
            self.recent_file_offers.clear();
            self.active_files = None;
            self.cancel_all_fetches();
            self.pending_announces.clear();
            self.pending_offer = None;
            self.prompted_confirm = None;
            self.downgrade_guard_until = None;
            self.confirm_registered_at = None;
            self.transfer_status_until = None;
            self.accepted_offers.clear();
            self.known_confirm_offers.clear();
            self.pending_offer_retry_after = None;
            self.last_pending_error = None;
            self.recently_cancelled.clear();
            self.cancelled_transfers.clear();
            self.transfer_offers.clear();
            self.retry_attempts.clear();
            self.clear_reported_progress().await;
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::remove_all_parts_in(&root);
            }
        }
        self.evaluate_pending().await;
    }

    async fn clear_pending_offer(&mut self) {
        let Some(pending) = self.pending_offer.take() else {
            return;
        };
        let offer_id = pending.announce.offer_id;
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if self.prompted_confirm == Some(offer_id) {
            self.prompted_confirm = None;
        }
        if self
            .confirm_registered_at
            .is_some_and(|(id, _)| id == offer_id)
        {
            self.confirm_registered_at = None;
        }
        self.downgrade_guard_until = None;
        if let Some(client) = self.client() {
            let _ = client.pending_offer(None).await;
        }
    }

    fn pending_offer_retry_due(&self, offer_id: [u8; 16], now: Instant) -> bool {
        match self.pending_offer_retry_after {
            Some((failed_id, retry_at)) if failed_id == offer_id => now >= retry_at,
            _ => true,
        }
    }

    fn record_pending_offer_failure(&mut self, offer_id: [u8; 16], message: String) {
        if self.last_pending_error.as_deref() != Some(message.as_str()) {
            tracing::warn!(message = %message, "pending clipboard offer failed");
        }
        self.last_pending_error = Some(message);
        self.pending_offer_retry_after = Some((offer_id, Instant::now() + PENDING_RETRY_INTERVAL));
    }

    fn clear_pending_offer_failure(&mut self) {
        self.pending_offer_retry_after = None;
        self.last_pending_error = None;
    }

    async fn request_accept_offer(&mut self, offer_id: [u8; 16]) {
        if let Some(pending) = self.pending_offer.as_ref()
            && pending.announce.offer_id == offer_id
        {
            self.accepted_offers
                .insert(offer_id, pending.announce.clone());
        } else if let Some(announce) = self.known_confirm_offers.get(&offer_id) {
            self.accepted_offers.insert(offer_id, announce.clone());
        }
        if let Some(client) = self.client() {
            match client.accept_offer(Some(offer_id)).await {
                Ok(reply) if reply.ok => {}
                Ok(reply) => {
                    tracing::warn!(message = %reply.message, "clipboard accept rejected");
                    self.accepted_offers.remove(&offer_id);
                    if self
                        .pending_offer
                        .as_ref()
                        .is_some_and(|pending| pending.announce.offer_id == offer_id)
                    {
                        self.pending_offer = None;
                    }
                }
                Err(err) => tracing::warn!(%err, "clipboard accept failed"),
            }
        }
    }

    async fn on_offer_accepted(&mut self, offer_id: [u8; 16]) {
        let announce = take_accepted_announce(
            &mut self.accepted_offers,
            &mut self.pending_offer,
            &mut self.known_confirm_offers,
            offer_id,
        );
        let Some(announce) = announce else {
            return;
        };
        self.pending_announces.remove(&announce.origin);
        if self.prompted_confirm == Some(offer_id) {
            self.prompted_confirm = None;
        }
        if self
            .confirm_registered_at
            .is_some_and(|(id, _)| id == offer_id)
        {
            self.confirm_registered_at = None;
        }
        self.downgrade_guard_until = None;
        if !self.enabled || self.in_flight.contains_key(&offer_id) {
            return;
        }
        self.sync.mark_consumed(offer_id);
        self.retry_attempts.remove(&offer_id);
        self.recently_cancelled.remove(&offer_id);
        self.clear_reported_progress().await;
        if let Some(client) = self.client() {
            let origin = announce.origin;
            let names = announce
                .file_summary
                .as_ref()
                .map(|summary| summary.preview_names.clone())
                .unwrap_or_default();
            let planned = self.spawn_fetch(client.clone(), announce, OfferTier::ConfirmedFiles);
            let _ = client
                .transfer_progress(Some(ClipboardTransferView {
                    transfer_id: planned,
                    peer_id: origin,
                    offer_id,
                    receiving: true,
                    percent: 0,
                    cancellable: true,
                    error: None,
                    completed: false,
                    bytes_per_second: None,
                    names,
                }))
                .await;
            self.transfer_progress_active = Some(offer_id);
        }
    }

    async fn on_offer_declined(&mut self, offer_id: [u8; 16]) {
        self.accepted_offers.remove(&offer_id);
        if self
            .pending_offer
            .as_ref()
            .is_some_and(|pending| pending.announce.offer_id == offer_id)
        {
            self.pending_offer = None;
        }
        self.known_confirm_offers.remove(offer_id);
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if self.prompted_confirm == Some(offer_id) {
            self.prompted_confirm = None;
        }
        self.downgrade_guard_until = None;
        if let Some(root) = cache::default_cache_root() {
            let _ = cache::remove_offer_parts_in(&root, &offer_id);
        }
        self.sync.mark_declined(offer_id);
    }

    fn spawn_fetch(
        &mut self,
        client: ClipboardClient,
        announce: ClipboardAnnounce,
        tier: OfferTier,
    ) -> [u8; 16] {
        let tx = self.main_tx.clone();
        let progress_tx = self.main_tx.clone();
        let announce_for_task = announce.clone();
        let generation = self.local_generation;
        let origin = announce.origin;
        let offer_id = announce.offer_id;
        let planned_transfer_id = new_offer_id().unwrap_or([1; 16]);
        let names = announce
            .file_summary
            .as_ref()
            .map(|summary| summary.preview_names.clone())
            .unwrap_or_default();
        let mut last_progress_at: Option<Instant> = None;
        let mut last_progress_key: Option<(u8, [u8; 16])> = None;
        let handle = tokio::spawn(async move {
            let result = fetch_remote(&client, &announce_for_task, |progress| {
                let now = Instant::now();
                let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
                let key = (percent, progress.transfer_id);
                let transfer_changed =
                    last_progress_key.is_some_and(|(_, previous)| previous != progress.transfer_id);
                let due = transfer_changed
                    || last_progress_at.is_none_or(|last| {
                        now.saturating_duration_since(last) >= PROGRESS_INTERVAL
                    })
                    || percent == 100;
                if due {
                    last_progress_at = Some(now);
                    last_progress_key = Some(key);
                    let _ = progress_tx.try_send(MainEvent::Progress { offer_id, progress });
                }
            })
            .await;
            let _ = tx
                .send(MainEvent::Fetch(Box::new(FetchDone {
                    announce: announce_for_task,
                    tier,
                    generation,
                    result,
                })))
                .await;
        });
        if self.transfer_offers.len() >= 64 {
            self.transfer_offers.clear();
        }
        self.transfer_offers.insert(planned_transfer_id, offer_id);
        self.in_flight.insert(
            offer_id,
            InFlightFetch {
                handle,
                tier,
                origin,
                names,
                started_at: Instant::now(),
                transfer_id: Some(planned_transfer_id),
                percent: 0,
                bytes_per_second: None,
                rate: TransferRate::default(),
                last_progress_report: None,
                notice: None,
            },
        );
        planned_transfer_id
    }

    fn ensure_progress_notice(&mut self, offer_id: [u8; 16]) {
        let Some(inflight) = self.in_flight.get(&offer_id) else {
            return;
        };
        let delay_elapsed = inflight.tier == OfferTier::ConfirmedFiles
            || inflight.started_at.elapsed() >= PROGRESS_NOTICE_DELAY;
        if !inflight.tier.is_files() || inflight.notice.is_some() || !delay_elapsed {
            return;
        }
        let cancel_tx = self.main_tx.clone();
        let notice = notify::spawn(
            "Receiving files",
            "Limina is receiving clipboard files",
            move || {
                let _ = cancel_tx.try_send(MainEvent::CancelOffer(offer_id));
            },
        );
        if let Some(inflight) = self.in_flight.get_mut(&offer_id) {
            notice.update(inflight.percent, inflight.bytes_per_second);
            inflight.notice = Some(notice);
        }
    }

    async fn on_progress(&mut self, offer_id: [u8; 16], progress: FileTransferProgress) {
        let now = Instant::now();
        let (percent, transfer_changed, bytes_per_second, ready_to_report) = {
            let Some(inflight) = self.in_flight.get_mut(&offer_id) else {
                return;
            };
            let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
            let transfer_changed = inflight.transfer_id != Some(progress.transfer_id);
            let bytes_per_second =
                inflight
                    .rate
                    .observe(progress.transfer_id, progress.completed_bytes, now);
            inflight.transfer_id = Some(progress.transfer_id);
            if self.transfer_offers.len() >= 64 {
                self.transfer_offers.clear();
            }
            self.transfer_offers.insert(progress.transfer_id, offer_id);
            inflight.percent = percent;
            inflight.bytes_per_second = bytes_per_second;
            let ready_to_report = inflight.tier == OfferTier::ConfirmedFiles
                || inflight.started_at.elapsed() >= PROGRESS_NOTICE_DELAY;
            (percent, transfer_changed, bytes_per_second, ready_to_report)
        };
        if !ready_to_report {
            return;
        }
        self.ensure_progress_notice(offer_id);
        let Some(inflight) = self.in_flight.get_mut(&offer_id) else {
            return;
        };
        if let Some(notice) = inflight.notice.as_ref() {
            notice.update(percent, bytes_per_second);
        }
        let due = transfer_changed
            || inflight
                .last_progress_report
                .is_none_or(|last| now.saturating_duration_since(last) >= PROGRESS_INTERVAL)
            || percent == 100;
        if !due {
            return;
        }
        inflight.last_progress_report = Some(now);
        let origin = inflight.origin;
        let names = inflight.names.clone();
        self.transfer_progress_active = Some(offer_id);
        if let Some(client) = self.client() {
            let _ = client
                .transfer_progress(Some(ClipboardTransferView {
                    transfer_id: progress.transfer_id,
                    peer_id: origin,
                    offer_id,
                    receiving: true,
                    percent,
                    cancellable: true,
                    error: None,
                    completed: false,
                    bytes_per_second,
                    names,
                }))
                .await;
        }
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        self.prune_recent_file_offers(now);
        self.prune_cancelled(now);
        if now >= self.next_part_cleanup {
            self.next_part_cleanup = now + Duration::from_secs(60);
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::cleanup_orphan_parts(&root, None, std::time::SystemTime::now());
            }
        }
        if self.connected.is_none() && now >= self.next_connect {
            self.next_connect = now + RECONNECT_DELAY;
            self.try_connect().await;
        }
        if self.direct_task.is_none() && now >= self.next_direct_connect {
            self.next_direct_connect = now + RECONNECT_DELAY;
            self.try_connect_direct().await;
        }
        if let Some(status) = self.status.as_ref() {
            let polled = self.sync.poll(status, now);
            if polled == FocusTick::Cancelled {
                self.cancel_non_inline();
                self.report_inactive_progress_clear().await;
            }
        }
        type DueProgress = ([u8; 16], [u8; 16], PeerId, u8, Option<u64>);
        let due: Vec<DueProgress> = self
            .in_flight
            .iter()
            .filter(|(_, inflight)| {
                inflight.tier.is_files()
                    && inflight.last_progress_report.is_none()
                    && (inflight.tier == OfferTier::ConfirmedFiles
                        || inflight.started_at.elapsed() >= PROGRESS_NOTICE_DELAY)
            })
            .filter_map(|(offer_id, inflight)| {
                inflight.transfer_id.map(|transfer_id| {
                    (
                        *offer_id,
                        transfer_id,
                        inflight.origin,
                        inflight.percent,
                        inflight.bytes_per_second,
                    )
                })
            })
            .collect();
        for (offer_id, transfer_id, origin, percent, bytes_per_second) in due {
            self.ensure_progress_notice(offer_id);
            if let Some(inflight) = self.in_flight.get_mut(&offer_id) {
                inflight.last_progress_report = Some(now);
            }
            self.transfer_progress_active = Some(offer_id);
            let names = self
                .in_flight
                .get(&offer_id)
                .map(|inflight| inflight.names.clone())
                .unwrap_or_default();
            if let Some(client) = self.client() {
                let _ = client
                    .transfer_progress(Some(ClipboardTransferView {
                        transfer_id,
                        peer_id: origin,
                        offer_id,
                        receiving: true,
                        percent,
                        cancellable: true,
                        error: None,
                        completed: false,
                        bytes_per_second,
                        names,
                    }))
                    .await;
            }
        }
        if let Some((offer_id, until)) = self.transfer_status_until
            && now >= until
        {
            self.transfer_status_until = None;
            if self.transfer_progress_active == Some(offer_id) {
                self.transfer_progress_active = None;
                if let Some(client) = self.client() {
                    let _ = client.transfer_progress(None).await;
                }
            }
        }
        if self.enabled {
            self.evaluate_pending().await;
        }
    }

    async fn cancel_transfer_by_id(&mut self, transfer_id: [u8; 16]) {
        let now = Instant::now();
        let offer_id = self
            .in_flight
            .iter()
            .find(|(_, inflight)| inflight.transfer_id == Some(transfer_id))
            .map(|(offer_id, _)| *offer_id)
            .or_else(|| self.transfer_offers.get(&transfer_id).copied());
        let Some(offer_id) = offer_id else {
            self.mark_cancelled(None, Some(transfer_id), now);
            return;
        };
        self.mark_cancelled(Some(offer_id), Some(transfer_id), now);
        if let Some(inflight) = self.in_flight.remove(&offer_id) {
            inflight.handle.abort();
        }
        self.known_confirm_offers.remove(offer_id);
        self.retry_attempts.remove(&offer_id);
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if let Some(root) = cache::default_cache_root() {
            let _ = cache::remove_offer_parts_in(&root, &offer_id);
        }
        if self
            .transfer_status_until
            .is_some_and(|(id, _)| id == offer_id)
        {
            self.transfer_status_until = None;
        }
        if self.transfer_progress_active == Some(offer_id) {
            self.transfer_progress_active = None;
            if let Some(client) = self.client() {
                let _ = client.transfer_progress(None).await;
            }
        }
    }

    async fn maybe_prompt_confirm(&mut self) {
        if !self.enabled {
            return;
        }
        let Some(status) = self.status.clone() else {
            return;
        };
        let Some(view) = status.clipboard_pending_offer.clone() else {
            return;
        };
        let passive_due = self
            .confirm_registered_at
            .is_some_and(|(id, at)| id == view.offer_id && at.elapsed() >= PASSIVE_PROMPT_DELAY);
        if !(self.sync.confirm_ready() || passive_due) || !local_holds_focus(&status) {
            return;
        }
        if self.prompted_confirm == Some(view.offer_id) {
            return;
        }
        let Some(announce) = self.known_confirm_offers.get(&view.offer_id).cloned() else {
            return;
        };
        if self.pending_offer.is_none() {
            self.pending_offer = Some(PendingOffer {
                announce,
                _notice: None,
                acknowledged: true,
            });
        }
        let tx = self.main_tx.clone();
        let title = format!("Files from {}", view.peer_name);
        let body = pending::notice_body(&view);
        let offer_id = view.offer_id;
        let notice = notify::spawn_offer(
            &title,
            &body,
            move || {
                let _ = tx.try_send(MainEvent::AcceptOffer(offer_id));
            },
            || {},
        );
        if let Some(pending) = self.pending_offer.as_mut() {
            pending._notice = Some(notice);
        }
        self.prompted_confirm = Some(view.offer_id);
    }

    async fn on_cancel_offer(&mut self, offer_id: [u8; 16]) {
        let Some(inflight) = self.in_flight.remove(&offer_id) else {
            return;
        };
        self.transfer_status_until = None;
        let transfer_id = inflight.transfer_id;
        self.mark_cancelled(Some(offer_id), transfer_id, Instant::now());
        inflight.handle.abort();
        drop(inflight);
        self.known_confirm_offers.remove(offer_id);
        self.retry_attempts.remove(&offer_id);
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if let Some(root) = cache::default_cache_root() {
            let _ = cache::remove_offer_parts_in(&root, &offer_id);
        }
        if let Some(client) = self.client() {
            if let Some(transfer_id) = transfer_id {
                let _ = client.cancel_transfer(transfer_id).await;
            }
            if self.transfer_progress_active == Some(offer_id) {
                self.transfer_progress_active = None;
                let _ = client.transfer_progress(None).await;
            }
        }
    }

    async fn try_connect(&mut self) {
        let socket = self.socket.clone();
        let result = tokio::time::timeout(Duration::from_millis(800), async move {
            let client = ClipboardClient::connect(&socket, env!("CARGO_PKG_VERSION"))
                .await
                .map_err(|err| err.to_string())?;
            let (initial, status_rx) = client
                .subscribe_status()
                .await
                .map_err(|err| err.to_string())?;
            Ok::<_, String>((client, initial, status_rx))
        })
        .await;
        let Ok(Ok((client, initial, status_rx))) = result else {
            return;
        };
        let clipboard_rx = client.subscribe();
        let clipboard_task = {
            let tx = self.main_tx.clone();
            let mut rx = clipboard_rx;
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            if tx.send(MainEvent::Clipboard(event)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => {
                            let _ = tx.send(MainEvent::Disconnected).await;
                            break;
                        }
                    }
                }
            })
        };
        let status_task = {
            let tx = self.main_tx.clone();
            let mut rx = status_rx;
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(status) => {
                            if tx.send(MainEvent::Status(Box::new(status))).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => {
                            let _ = tx.send(MainEvent::Disconnected).await;
                            break;
                        }
                    }
                }
            })
        };
        self.connected = Some(Connected {
            client,
            clipboard_task,
            status_task,
        });
        self.on_status(initial).await;
    }

    fn direct_cache_root(&self) -> Option<PathBuf> {
        self.direct_cache_root
            .clone()
            .or_else(cache::default_cache_root)
    }

    fn direct_downloads_root(&self) -> Option<PathBuf> {
        self.direct_downloads_root
            .clone()
            .or_else(default_direct_downloads_root)
    }

    async fn try_connect_direct(&mut self) {
        let socket = self.socket.clone();
        let client = DirectFileClient::connect(&socket, env!("CARGO_PKG_VERSION"));
        let result = tokio::time::timeout(Duration::from_millis(800), async {
            let stream = client
                .subscribe_receive()
                .await
                .map_err(|err| err.to_string())?;
            Ok::<_, String>(stream)
        })
        .await;
        let Ok(Ok(mut stream)) = result else {
            return;
        };
        self.direct_generation = self.direct_generation.wrapping_add(1);
        let generation = self.direct_generation;
        let tx = self.main_tx.clone();
        let task = tokio::spawn(async move {
            loop {
                match stream.next_event().await {
                    Ok(Some(event)) => {
                        if tx
                            .send(MainEvent::DirectReceive { generation, event })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = tx.send(MainEvent::DirectDisconnected { generation }).await;
                        break;
                    }
                }
            }
        });
        if let Some(old) = self.direct_task.take() {
            old.abort();
        }
        self.direct_client = Some(client);
        self.direct_task = Some(task);
    }

    fn on_direct_disconnected(&mut self, generation: u64) {
        if generation != self.direct_generation {
            return;
        }
        if let Some(task) = self.direct_task.take() {
            task.abort();
        }
        self.direct_client = None;
        self.direct_pending.clear();
        self.abort_all_direct_fetches();
        self.next_direct_connect = Instant::now() + RECONNECT_DELAY;
    }

    fn shutdown_direct(&mut self) {
        if let Some(task) = self.direct_task.take() {
            task.abort();
        }
        self.direct_client = None;
        self.direct_pending.clear();
        self.abort_all_direct_fetches();
    }

    fn abort_all_direct_fetches(&mut self) {
        let cache_root = self.direct_cache_root();
        let client = self.direct_client.clone();
        for (offer_id, inflight) in self.direct_in_flight.drain() {
            Self::cancel_direct_inflight(
                client.clone(),
                offer_id,
                inflight,
                cache_root.as_deref(),
                false,
            );
        }
    }

    fn cancel_direct_inflight(
        client: Option<DirectFileClient>,
        offer_id: [u8; 16],
        inflight: DirectInFlight,
        cache_root: Option<&Path>,
        send_cancel: bool,
    ) {
        inflight.cancel.store(true, Ordering::Release);
        let export_phase = inflight.export_phase.load(Ordering::Acquire);
        let transfer_id = inflight.transfer_id;
        if !export_phase {
            inflight.handle.abort();
            if let Some(root) = cache_root {
                let _ = cache::remove_offer_parts_in(root, &offer_id);
                let _ = cache::remove_offer_dir_in(root, &offer_id);
            }
        }
        drop(inflight);
        if send_cancel && let (Some(client), Some(transfer_id)) = (client, transfer_id) {
            tokio::spawn(async move {
                let _ = client
                    .send_command(&Command::CancelTransfer { transfer_id })
                    .await;
            });
        }
    }

    async fn on_direct_event(&mut self, generation: u64, event: DirectFileReceiveEvent) {
        if generation != self.direct_generation {
            return;
        }
        match event {
            DirectFileReceiveEvent::Offer { offer } => self.on_direct_offer(offer),
            DirectFileReceiveEvent::Revoke { offer_id } => {
                self.direct_pending.remove(&offer_id);
                self.on_direct_cancel(offer_id);
            }
            DirectFileReceiveEvent::DownloadGranted { offer } => {
                self.start_direct_download(generation, offer);
            }
            DirectFileReceiveEvent::Shutdown => self.on_direct_disconnected(generation),
        }
    }

    fn on_direct_offer(&mut self, offer: PendingDirectOffer) {
        let offer_id = offer.offer_id;
        if self.direct_in_flight.contains_key(&offer_id) {
            return;
        }
        if let Some(reason) = direct_offer_too_large_reason(offer.total_bytes, self.max_file_mib) {
            notify::spawn_direct_error("File receive failed", &reason);
            self.send_direct_response(offer_id, false, Some(reason));
            return;
        }
        let tx = self.main_tx.clone();
        let accept_tx = tx.clone();
        let decline_tx = tx;
        let title = format!("Files from {}", direct_peer_label(&offer.peer_name));
        let body = direct_offer_body(&offer);
        let notice = notify::spawn_direct_offer(
            &title,
            &body,
            move || {
                let _ = accept_tx.try_send(MainEvent::DirectAccept(offer_id));
            },
            move || {
                let _ = decline_tx.try_send(direct_offer_timeout_event(offer_id));
            },
        );
        self.direct_pending.insert(
            offer_id,
            DirectPending {
                _offer: offer,
                _notice: Some(notice),
            },
        );
    }

    fn respond_direct(&mut self, offer_id: [u8; 16], accepted: bool) {
        self.direct_pending.remove(&offer_id);
        self.send_direct_response(offer_id, accepted, None);
    }

    fn send_direct_response(&self, offer_id: [u8; 16], accepted: bool, reason: Option<String>) {
        let Some(client) = self.direct_client.clone() else {
            return;
        };
        let generation = self.direct_generation;
        let tx = self.main_tx.clone();
        tokio::spawn(async move {
            let failure = match client.respond_offer(offer_id, accepted, reason).await {
                Ok(reply) if reply.ok => None,
                Ok(reply) => Some(reply.message),
                Err(err) => Some(err.to_string()),
            };
            if let Some(message) = failure {
                let _ = tx
                    .send(MainEvent::DirectRespondFailed {
                        generation,
                        offer_id,
                        message,
                    })
                    .await;
            }
        });
    }

    fn on_direct_respond_failed(&mut self, generation: u64, offer_id: [u8; 16], message: String) {
        if generation != self.direct_generation {
            return;
        }
        notify::spawn_direct_error("Could not answer file offer", &message);
        if self.direct_pending.contains_key(&offer_id)
            || self.direct_in_flight.contains_key(&offer_id)
        {
            return;
        }
        let Some(offer) = self
            .status
            .as_ref()
            .and_then(|status| {
                status
                    .pending_direct_offers
                    .iter()
                    .find(|offer| offer.offer_id == offer_id)
            })
            .cloned()
        else {
            return;
        };
        if direct_offer_too_large_reason(offer.total_bytes, self.max_file_mib).is_none() {
            self.on_direct_offer(offer);
        }
    }

    fn start_direct_download(&mut self, generation: u64, offer: PendingDirectOffer) {
        let offer_id = offer.offer_id;
        self.direct_pending.remove(&offer_id);
        if self.direct_in_flight.contains_key(&offer_id) {
            return;
        }
        let Some(client) = self.direct_client.clone() else {
            notify::spawn_direct_error("File receive failed", "the file connection is unavailable");
            return;
        };
        let Some(downloads_root) = self.direct_downloads_root() else {
            notify::spawn_direct_error(
                "File receive failed",
                "the downloads folder is unavailable",
            );
            return;
        };
        let Some(cache_root) = self.direct_cache_root() else {
            notify::spawn_direct_error("File receive failed", "the receive cache is unavailable");
            return;
        };
        let max_bytes = max_bytes_for_mib(self.max_file_mib);
        if let Some(reason) = direct_offer_too_large_reason(offer.total_bytes, self.max_file_mib) {
            notify::spawn_direct_error("File receive failed", &reason);
            let _ = cache::remove_offer_parts_in(&cache_root, &offer_id);
            let _ = cache::remove_offer_dir_in(&cache_root, &offer_id);
            return;
        }
        let peer_name = direct_peer_label(&offer.peer_name);
        let entries = offer.entries;
        let tx = self.main_tx.clone();
        let progress_tx = self.main_tx.clone();
        let downloads_for_task = downloads_root.clone();
        let offer_for_task = offer;
        let cancel = Arc::new(AtomicBool::new(false));
        let export_phase = Arc::new(AtomicBool::new(false));
        let cancel_for_task = Arc::clone(&cancel);
        let export_phase_for_task = Arc::clone(&export_phase);
        let mut last_progress_at: Option<Instant> = None;
        let mut last_progress_key: Option<(u8, [u8; 16])> = None;
        let handle = tokio::spawn(async move {
            let result = receive_and_export_direct_cancellable(
                &client,
                &cache_root,
                &downloads_for_task,
                &offer_for_task,
                max_bytes,
                DirectReceiveControl {
                    cancel: cancel_for_task,
                    export_phase: export_phase_for_task,
                },
                |progress| {
                    let now = Instant::now();
                    let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
                    let key = (percent, progress.transfer_id);
                    let transfer_changed = last_progress_key
                        .is_some_and(|(_, previous)| previous != progress.transfer_id);
                    let due = transfer_changed
                        || last_progress_at.is_none_or(|last| {
                            now.saturating_duration_since(last) >= PROGRESS_INTERVAL
                        })
                        || percent == 100;
                    if due {
                        last_progress_at = Some(now);
                        last_progress_key = Some(key);
                        let _ = progress_tx.try_send(MainEvent::DirectProgress {
                            generation,
                            offer_id,
                            progress,
                        });
                    }
                },
            )
            .await;
            let _ = tx
                .send(MainEvent::DirectDone {
                    generation,
                    offer_id,
                    result,
                })
                .await;
        });
        self.direct_in_flight.insert(
            offer_id,
            DirectInFlight {
                handle,
                peer_name,
                entries,
                downloads_root,
                transfer_id: None,
                percent: 0,
                bytes_per_second: None,
                rate: TransferRate::default(),
                notice: None,
                cancel,
                export_phase,
            },
        );
    }

    fn on_direct_progress(
        &mut self,
        generation: u64,
        offer_id: [u8; 16],
        progress: FileTransferProgress,
    ) {
        if generation != self.direct_generation {
            return;
        }
        let now = Instant::now();
        let (percent, bytes_per_second, needs_notice, peer_name) = {
            let Some(inflight) = self.direct_in_flight.get_mut(&offer_id) else {
                return;
            };
            let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
            let bytes_per_second =
                inflight
                    .rate
                    .observe(progress.transfer_id, progress.completed_bytes, now);
            inflight.transfer_id = Some(progress.transfer_id);
            inflight.percent = percent;
            inflight.bytes_per_second = bytes_per_second;
            (
                percent,
                bytes_per_second,
                inflight.notice.is_none(),
                inflight.peer_name.clone(),
            )
        };
        if needs_notice {
            let cancel_tx = self.main_tx.clone();
            let notice = notify::spawn_direct(
                "Receiving files",
                &format!("Receiving files from {peer_name}"),
                move || {
                    let _ = cancel_tx.try_send(MainEvent::DirectCancel(offer_id));
                },
            );
            if let Some(inflight) = self.direct_in_flight.get_mut(&offer_id) {
                notice.update(percent, bytes_per_second);
                inflight.notice = Some(notice);
            }
        } else if let Some(inflight) = self.direct_in_flight.get_mut(&offer_id)
            && let Some(notice) = inflight.notice.as_ref()
        {
            notice.update(percent, bytes_per_second);
        }
    }

    fn on_direct_done(
        &mut self,
        generation: u64,
        offer_id: [u8; 16],
        result: Result<ExportReport, String>,
    ) {
        if generation != self.direct_generation {
            return;
        }
        let Some(inflight) = self.direct_in_flight.remove(&offer_id) else {
            return;
        };
        drop(inflight.notice);
        match result {
            Ok(report) => {
                let folder_name = inflight
                    .downloads_root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("Downloads");
                let body = format!(
                    "Saved {} entries ({}) to {folder_name}",
                    inflight.entries,
                    pending::format_size(report.total_bytes)
                );
                let folder = inflight.downloads_root;
                notify::spawn_saved("Files received", &body, move || {
                    if let Err(err) = crate::platform::diagnostics::open_path(&folder) {
                        tracing::warn!(%err, "open folder failed");
                    }
                });
            }
            Err(err) => notify::spawn_direct_error("File receive failed", &err),
        }
    }

    fn on_direct_cancel(&mut self, offer_id: [u8; 16]) {
        let Some(inflight) = self.direct_in_flight.remove(&offer_id) else {
            return;
        };
        let cache_root = self.direct_cache_root();
        let client = self.direct_client.clone();
        Self::cancel_direct_inflight(client, offer_id, inflight, cache_root.as_deref(), true);
    }

    async fn on_backend_input(&mut self, input: BackendInput) {
        match input {
            BackendInput::Sensitive => {
                self.active_files = None;
                self.local_generation = self.local_generation.wrapping_add(1);
                self.cancel_non_confirmed_fetches();
                self.report_inactive_progress_clear().await;
                self.on_local_sensitive().await;
            }
            BackendInput::Ignored => {
                self.active_files = None;
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                self.guard.demote_active(Instant::now());
            }
            BackendInput::Local(capture) => self.on_local_capture(capture).await,
            BackendInput::LocalFiles(paths) => self.on_local_files(paths).await,
        }
    }

    async fn withdraw_local(&mut self, reason: ClipboardRevokeReason) {
        let Some(previous) = self.local.take() else {
            return;
        };
        let Some(client) = self.client() else {
            return;
        };
        let revoke = ClipboardRevoke {
            offer_id: previous.announce.offer_id,
            origin: previous.announce.origin,
            reason,
        };
        if let Err(err) = client.revoke(revoke).await {
            tracing::warn!(%err, "clipboard revoke failed");
        }
    }

    fn client(&self) -> Option<ClipboardClient> {
        self.connected.as_ref().map(|conn| conn.client.clone())
    }

    async fn on_local_sensitive(&mut self) {
        self.active_files = None;
        self.guard.clear_active();
        self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
            .await;
    }

    fn file_downgrade_payload(&self, capture: &LocalCapture) -> Option<RemotePayload> {
        if capture.image.is_some() || capture.html.is_some() {
            return None;
        }
        let plain = capture.plain.as_deref()?;
        let text = std::str::from_utf8(plain).ok()?;
        let active = self.active_files.as_ref()?;
        if !plain_text_matches_files(text, &active.files)
            && !plain_text_matches_file_names(text, &active.files)
        {
            return None;
        }
        Some(RemotePayload {
            html: None,
            // Preserve the triggering text so clipboard managers do not treat the restore as a new change.
            plain: Some(Zeroizing::new(plain.to_vec())),
            png: None,
            files: active.files.clone(),
        })
    }

    async fn on_local_capture(&mut self, capture: LocalCapture) {
        if !self.enabled {
            return;
        }
        if let Some(payload) = self.file_downgrade_payload(&capture) {
            let _ = self.ui_tx.send(UiCommand::Publish(payload));
            return;
        }
        let pending_recent = self.pending_offer.is_some()
            && self
                .downgrade_guard_until
                .is_some_and(|until| Instant::now() < until);
        if downgraded_path_protected(
            pending_recent,
            self.in_flight
                .values()
                .any(|inflight| inflight.tier.is_files()),
            &capture,
        ) {
            tracing::info!(
                "ignoring downgraded file path while file clipboard is pending or transferring"
            );
            return;
        }
        let Some(origin) = self.local_peer else {
            return;
        };
        let now = Instant::now();
        type Built = (
            ClipboardKind,
            [u8; 32],
            u64,
            ContentFingerprints,
            Option<Zeroizing<Vec<u8>>>,
            Option<Zeroizing<Vec<u8>>>,
            Option<Zeroizing<Vec<u8>>>,
        );
        let LocalCapture {
            html: mut capture_html,
            plain: mut capture_plain,
            image: capture_image,
        } = capture;
        let built: Built = if let Some((mime, bytes)) = capture_image {
            let normalized = tokio::task::spawn_blocking(move || {
                let png = normalize_local_image_to_png(&mime, bytes)?;
                let fp = ContentFingerprints::image_png(&png)?;
                Ok::<_, &'static str>((png, fp))
            })
            .await;
            let Ok(Ok((png, fp))) = normalized else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let hash = representation_hash(&png);
            let len = png.len() as u64;
            (
                ClipboardKind::Image,
                hash,
                len,
                fp,
                None,
                None,
                Some(Zeroizing::new(png)),
            )
        } else if capture_html.is_some() && capture_plain.is_some() {
            let (Some(html_raw), Some(plain_raw)) = (capture_html.take(), capture_plain.take())
            else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let Ok(plain) = normalize_plain_bytes(&plain_raw) else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let Ok(plain_str) = std::str::from_utf8(&plain) else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let html = normalize_html_bytes(&html_raw).ok().filter(|bytes| {
                !bytes.is_empty()
                    && bytes.len().saturating_add(plain.len()) <= CLIPBOARD_TEXT_MAX_BYTES
            });
            if let Some(html) = html
                && let Ok(html_str) = std::str::from_utf8(&html)
            {
                let fp = ContentFingerprints::rich_text(html_str, plain_str);
                let hash = rich_content_hash(&html, &plain);
                let len = (html.len() + plain.len()) as u64;
                (
                    ClipboardKind::RichText,
                    hash,
                    len,
                    fp,
                    Some(Zeroizing::new(plain)),
                    Some(Zeroizing::new(html)),
                    None,
                )
            } else {
                let fp = ContentFingerprints::text(plain_str);
                let hash = representation_hash(&plain);
                let len = plain.len() as u64;
                (
                    ClipboardKind::Text,
                    hash,
                    len,
                    fp,
                    Some(Zeroizing::new(plain)),
                    None,
                    None,
                )
            }
        } else if let Some(plain_raw) = capture_plain.take() {
            let Ok(plain) = normalize_plain_bytes(&plain_raw) else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let Ok(plain_str) = std::str::from_utf8(&plain) else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let fp = ContentFingerprints::text(plain_str);
            let hash = representation_hash(&plain);
            let len = plain.len() as u64;
            (
                ClipboardKind::Text,
                hash,
                len,
                fp,
                Some(Zeroizing::new(plain)),
                None,
                None,
            )
        } else {
            self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                .await;
            self.guard.clear_active();
            return;
        };
        if !self.guard.observe_local(built.3, now) {
            return;
        }
        self.active_files = None;
        self.clear_pending_offer().await;
        self.local_generation = self.local_generation.wrapping_add(1);
        self.cancel_non_confirmed_fetches();
        self.report_inactive_progress_clear().await;
        let Ok(offer_id) = new_offer_id() else {
            return;
        };
        self.local_seq = self.local_seq.saturating_add(1).max(1);
        let Some(announce) = build_announce(AnnounceMeta {
            offer_id,
            origin,
            seq: self.local_seq,
            content_hash: built.1,
            kind: built.0,
            total_bytes: built.2,
            file_summary: None,
        }) else {
            self.guard.clear_active();
            return;
        };
        let snapshot = Arc::new(LocalSnapshot {
            announce: announce.clone(),
            text: built.4,
            html: built.5,
            png: built.6,
            files: None,
        });
        if let Some(client) = self.client() {
            match client.announce(announce).await {
                Ok(reply) if reply.ok => {
                    let previous = self.local.replace(snapshot);
                    self.remember_file_offer(previous, Instant::now());
                }
                Ok(reply) => {
                    tracing::warn!("local clipboard announce rejected: {}", reply.message);
                    self.guard.clear_active();
                }
                Err(err) => {
                    tracing::warn!(%err, "local clipboard announce failed");
                    self.guard.clear_active();
                }
            }
        }
    }

    async fn on_clipboard_event(&mut self, event: ClipboardEvent) {
        match event {
            ClipboardEvent::RemoteAnnounce { announce } => {
                if let Some(pending) = self.pending_offer.take_if(|pending| {
                    pending.announce.origin == announce.origin
                        && pending.announce.offer_id != announce.offer_id
                }) {
                    self.known_confirm_offers.remove(pending.announce.offer_id);
                    let _ = pending;
                }
                if !self.enabled || announce.visible_in_mode(self.mode).is_none() {
                    return;
                }
                if self
                    .latest_remote_seqs
                    .get(&announce.origin)
                    .is_some_and(|seq| *seq >= announce.seq)
                {
                    return;
                }
                self.latest_remote_seqs
                    .insert(announce.origin, announce.seq);
                let stale: Vec<[u8; 16]> = self
                    .in_flight
                    .iter()
                    .filter(|(_, inflight)| {
                        inflight.origin == announce.origin
                            && !fetch_survives_local_capture(inflight.tier)
                    })
                    .map(|(offer_id, _)| *offer_id)
                    .collect();
                for offer_id in stale {
                    if let Some(inflight) = self.in_flight.remove(&offer_id) {
                        inflight.handle.abort();
                        if inflight.tier.is_files()
                            && let Some(root) = cache::default_cache_root()
                        {
                            let _ = cache::remove_offer_parts_in(&root, &offer_id);
                        }
                    }
                }
                self.report_inactive_progress_clear().await;
                self.pending_announces
                    .insert(announce.origin, (announce.seq, announce));
                self.evaluate_pending().await;
            }
            ClipboardEvent::RemoteRevoke { revoke } => {
                let mut matched = false;
                if let Some(pending) = self.pending_offer.take_if(|pending| {
                    pending.announce.origin == revoke.origin
                        && pending.announce.offer_id == revoke.offer_id
                }) {
                    let _ = pending;
                    self.known_confirm_offers.remove(revoke.offer_id);
                    matched = true;
                }
                if self.known_confirm_offers.remove(revoke.offer_id).is_some() {
                    matched = true;
                }
                if self.prompted_confirm == Some(revoke.offer_id) {
                    self.prompted_confirm = None;
                    self.downgrade_guard_until = None;
                }
                if self
                    .accepted_offers
                    .get(&revoke.offer_id)
                    .is_some_and(|announce| announce.origin == revoke.origin)
                {
                    self.accepted_offers.remove(&revoke.offer_id);
                    matched = true;
                }
                if self
                    .pending_announces
                    .get(&revoke.origin)
                    .is_some_and(|(_, announce)| announce.offer_id == revoke.offer_id)
                {
                    self.pending_announces.remove(&revoke.origin);
                    matched = true;
                }
                if self
                    .in_flight
                    .get(&revoke.offer_id)
                    .is_some_and(|inflight| inflight.origin == revoke.origin)
                {
                    if let Some(inflight) = self.in_flight.remove(&revoke.offer_id) {
                        inflight.handle.abort();
                    }
                    matched = true;
                }
                if self.active_files.as_ref().is_some_and(|active| {
                    active.origin == revoke.origin && active.offer_id == Some(revoke.offer_id)
                }) {
                    self.active_files = None;
                }
                self.report_inactive_progress_clear().await;
                if matched {
                    self.latest_remote_seqs.remove(&revoke.origin);
                    if let Some(root) = cache::default_cache_root() {
                        let _ = cache::remove_offer_parts_in(&root, &revoke.offer_id);
                    }
                }
            }
            ClipboardEvent::BulkServeRequest {
                transfer_id,
                offer_id,
                lane,
                meta_cbor,
                lz4_allowed,
                ..
            } => self.spawn_serve(transfer_id, offer_id, lane, meta_cbor, lz4_allowed),
            ClipboardEvent::OfferAccepted { offer_id } => self.on_offer_accepted(offer_id).await,
            ClipboardEvent::OfferDeclined { offer_id } => self.on_offer_declined(offer_id).await,
            ClipboardEvent::TransferCancelled { transfer_id } => {
                self.cancel_transfer_by_id(transfer_id).await;
            }
            ClipboardEvent::Shutdown => {
                self.stop = true;
                self.on_disconnected();
            }
        }
    }

    fn spawn_serve(
        &self,
        transfer_id: [u8; 16],
        offer_id: [u8; 16],
        lane: u8,
        meta_cbor: Vec<u8>,
        lz4_allowed: bool,
    ) {
        if lane != 3 && lane != 4 {
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        let snapshot = self.snapshot_for_offer(offer_id, Instant::now());
        let enabled = self.enabled && !self.mode.is_off();
        let allow_files = self.mode.allows_files();
        if lane == 4 {
            tokio::spawn(async move {
                let header = lw::BulkFetchHeader::decode_meta(&meta_cbor);
                let local = (enabled && allow_files)
                    .then_some(snapshot.as_ref())
                    .flatten()
                    .and_then(|local| local.files.as_ref());
                let Some(local) = local else {
                    if let Ok(header) = header {
                        let (code, detail) = if !enabled || !allow_files {
                            (
                                lw::BulkRejectCode::PolicyDenied,
                                "clipboard sharing is disabled",
                            )
                        } else {
                            (
                                lw::BulkRejectCode::OfferExpired,
                                "local file offer is unavailable",
                            )
                        };
                        if let Ok(frame) = lw::encode_bulk_reply(
                            &lw::BulkFetchReply::Rejected {
                                code,
                                detail: detail.to_owned(),
                            },
                            &header,
                        ) && let Ok((_read, mut write)) =
                            client.open_lane4_serve(transfer_id, offer_id, 0).await
                        {
                            use tokio::io::AsyncWriteExt as _;
                            let _ = write.write_all(&frame).await;
                            let _ = write.flush().await;
                        }
                    }
                    return;
                };
                if let Err(err) =
                    serve_lane4_request(&client, transfer_id, &meta_cbor, local, lz4_allowed).await
                {
                    tracing::warn!(%err, "file clipboard serve failed");
                }
            });
            return;
        }
        tokio::spawn(async move {
            let Ok(header) = lw::ClipboardFetchHeader::decode_meta(&meta_cbor) else {
                return;
            };
            if header.offer_id != offer_id {
                return;
            }
            let payload = if !enabled {
                limina_clipboard::ipc_client::ServePayload::rejected(
                    lw::ClipboardRejectCode::PolicyDenied,
                    "clipboard sharing is disabled",
                )
            } else {
                match snapshot.as_ref() {
                    Some(local) if local.announce.offer_id == offer_id => {
                        match local.payload_for(&header.requested_mime) {
                            Some(bytes) => {
                                limina_clipboard::ipc_client::ServePayload::Ok(bytes.to_vec())
                            }
                            None => limina_clipboard::ipc_client::ServePayload::rejected(
                                lw::ClipboardRejectCode::FormatUnavailable,
                                "requested clipboard format is unavailable",
                            ),
                        }
                    }
                    _ => limina_clipboard::ipc_client::ServePayload::rejected(
                        lw::ClipboardRejectCode::OfferExpired,
                        "local clipboard offer is unavailable",
                    ),
                }
            };
            if let Err(err) = client
                .serve_lane3(transfer_id, offer_id, meta_cbor, payload)
                .await
            {
                tracing::warn!(%err, "clipboard serve failed");
            }
        });
    }

    async fn evaluate_pending(&mut self) {
        if !self.enabled {
            return;
        }
        let Some(status) = self.status.clone() else {
            return;
        };
        let Some(client) = self.client() else {
            return;
        };
        let connected_peers = status.peers.iter().filter(|peer| peer.connected).count();
        let max_file_bytes = u64::from(self.max_file_mib).saturating_mul(1024 * 1024);
        let candidates: Vec<ClipboardAnnounce> = self
            .pending_announces
            .values()
            .map(|(_, announce)| announce.clone())
            .collect();
        for announce in candidates {
            if announce.has_files() && announce.total_bytes > max_file_bytes {
                self.pending_announces.remove(&announce.origin);
                let message =
                    pending::file_too_large_message(announce.total_bytes, self.max_file_mib);
                tracing::warn!(%message, "clipboard file offer exceeds limit");
                notify::spawn_error("File too large", &message);
                let names = announce
                    .file_summary
                    .as_ref()
                    .map(|summary| summary.preview_names.clone())
                    .unwrap_or_default();
                let _ = client
                    .transfer_progress(Some(ClipboardTransferView {
                        transfer_id: [0; 16],
                        peer_id: announce.origin,
                        offer_id: announce.offer_id,
                        receiving: false,
                        percent: 0,
                        cancellable: false,
                        error: Some(message),
                        completed: false,
                        bytes_per_second: None,
                        names,
                    }))
                    .await;
                self.transfer_progress_active = Some(announce.offer_id);
                self.transfer_status_until =
                    Some((announce.offer_id, Instant::now() + FAILED_STATUS_HOLD));
                continue;
            }
            let context = OfferContext {
                now: Instant::now(),
                status: &status,
                connected_peers,
                mode: self.mode,
                auto_file_mib: self.auto_file_mib,
            };
            if announce.has_files() && files_require_confirmation(&announce, self.auto_file_mib) {
                if self.sync.consumed().contains(announce.offer_id)
                    || self.in_flight.contains_key(&announce.offer_id)
                {
                    continue;
                }
                if self.known_confirm_offers.get(&announce.offer_id).is_none() {
                    if !self.pending_offer_retry_due(announce.offer_id, Instant::now()) {
                        continue;
                    }
                    let Some(view) = pending::view_for_announce(&announce, &status) else {
                        continue;
                    };
                    match client.pending_offer(Some(view)).await {
                        Ok(reply) if reply.ok => self.clear_pending_offer_failure(),
                        Ok(reply) => {
                            self.record_pending_offer_failure(
                                announce.offer_id,
                                format!("pending clipboard offer rejected: {}", reply.message),
                            );
                            continue;
                        }
                        Err(err) => {
                            self.record_pending_offer_failure(
                                announce.offer_id,
                                format!("pending clipboard offer failed: {err}"),
                            );
                            continue;
                        }
                    }
                    self.pending_announces.remove(&announce.origin);
                    self.known_confirm_offers.insert(announce.clone());
                    self.accepted_offers.remove(&announce.offer_id);
                    self.prompted_confirm = None;
                    self.downgrade_guard_until = Some(Instant::now() + DOWNGRADE_GUARD_WINDOW);
                    self.confirm_registered_at = Some((announce.offer_id, Instant::now()));
                    self.stale_pending_checked = true;
                    self.pending_offer = Some(PendingOffer {
                        announce,
                        _notice: None,
                        acknowledged: false,
                    });
                }
                continue;
            }
            let Some(action) = self
                .sync
                .consider_offer(&announce, &context, &self.guard, None)
            else {
                continue;
            };
            if action.kind == SyncActionKind::Confirm {
                continue;
            }
            if action.kind != SyncActionKind::Fetch {
                continue;
            }
            if self.in_flight.contains_key(&announce.offer_id) {
                self.pending_announces.remove(&announce.origin);
                self.sync.mark_consumed(announce.offer_id);
                continue;
            }
            if action.tier != OfferTier::Inline && !local_holds_focus(&status) {
                continue;
            }
            self.pending_announces.remove(&announce.origin);
            self.sync.mark_consumed(announce.offer_id);
            self.spawn_fetch(client.clone(), announce, action.tier);
        }
        self.pending_announces
            .retain(|_, (_, announce)| !self.sync.consumed().contains(announce.offer_id));
        self.maybe_prompt_confirm().await;
    }

    async fn on_local_files(&mut self, paths: Vec<PathBuf>) {
        if !self.enabled || !self.mode.allows_files() {
            return;
        }
        let Some(origin) = self.local_peer else {
            return;
        };
        let now = Instant::now();
        let Ok(offer_id) = new_offer_id() else {
            return;
        };
        let max_bytes = u64::from(self.max_file_mib).saturating_mul(1024 * 1024);
        let capture_paths = paths.clone();
        let offer = match tokio::task::spawn_blocking(move || {
            capture_files(offer_id, &capture_paths, max_bytes)
        })
        .await
        {
            Ok(Ok(offer)) => Ok(offer),
            Ok(Err(err)) => Err(err),
            Err(_) => Err("file capture task failed".to_owned()),
        };
        let offer = match offer {
            Ok(offer) => offer,
            Err(err) => {
                tracing::warn!(%err, "local file capture skipped");
                self.active_files = None;
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                self.guard.demote_active(now);
                return;
            }
        };
        let summary = offer.summary();
        let entries: Vec<(String, u64)> = offer
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.entry_kind == lw::BulkEntryKind::File)
            .map(|entry| (entry.rel_path.clone(), entry.size))
            .collect();
        let Ok(fingerprint) = ContentFingerprints::files(&entries) else {
            return;
        };
        if !self.guard.observe_local(fingerprint, now) {
            return;
        }
        self.active_files = None;
        self.clear_pending_offer().await;
        self.local_generation = self.local_generation.wrapping_add(1);
        self.cancel_non_confirmed_fetches();
        self.report_inactive_progress_clear().await;
        self.local_seq = self.local_seq.saturating_add(1).max(1);
        let Some(announce) = build_announce(AnnounceMeta {
            offer_id,
            origin,
            seq: self.local_seq,
            content_hash: fingerprint.combined_hash,
            kind: ClipboardKind::Files,
            total_bytes: summary.total_bytes,
            file_summary: Some(summary),
        }) else {
            self.guard.clear_active();
            return;
        };
        let snapshot = Arc::new(LocalSnapshot {
            announce: announce.clone(),
            text: None,
            html: None,
            png: None,
            files: Some(offer),
        });
        if let Some(client) = self.client() {
            match client.announce(announce).await {
                Ok(reply) if reply.ok => {
                    let previous = self.local.replace(snapshot);
                    self.remember_file_offer(previous, Instant::now());
                    self.active_files = Some(ActiveFileClipboard {
                        origin,
                        offer_id: Some(offer_id),
                        files: paths,
                    });
                }
                Ok(reply) => {
                    tracing::warn!(message = %reply.message, "local file announce rejected");
                    self.guard.clear_active();
                }
                Err(err) => {
                    tracing::warn!(%err, "local file announce failed");
                    self.guard.clear_active();
                }
            }
        }
    }

    async fn on_fetch_done(&mut self, done: FetchDone) {
        let Some(inflight) = self.in_flight.remove(&done.announce.offer_id) else {
            return;
        };
        let last_transfer_id = inflight.transfer_id;
        if let Some(transfer_id) = last_transfer_id {
            if self.transfer_offers.len() >= 64 {
                self.transfer_offers.clear();
            }
            self.transfer_offers
                .insert(transfer_id, done.announce.offer_id);
        }
        let showed_progress = self.transfer_progress_active == Some(done.announce.offer_id);
        let tier = done.tier;
        drop(inflight);
        if self.is_cancelled(done.announce.offer_id, last_transfer_id, Instant::now()) {
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::remove_offer_parts_in(&root, &done.announce.offer_id);
            }
            self.retry_attempts.remove(&done.announce.offer_id);
            self.clear_progress_status(done.announce.offer_id).await;
            return;
        }
        if !self.enabled
            || (tier != OfferTier::ConfirmedFiles && done.generation != self.local_generation)
        {
            self.clear_progress_status(done.announce.offer_id).await;
            return;
        }
        if tier != OfferTier::ConfirmedFiles
            && self
                .latest_remote_seqs
                .get(&done.announce.origin)
                .is_some_and(|seq| done.announce.seq < *seq)
        {
            self.clear_progress_status(done.announce.offer_id).await;
            return;
        }
        let data = match done.result {
            Ok(data) => data,
            Err(err) => {
                let offer_id = done.announce.offer_id;
                if tier.is_files() {
                    if err.retryable {
                        let attempt = self.retry_attempts.get(&offer_id).copied().unwrap_or(0);
                        let may_retry = attempt < FETCH_RETRY_LIMIT
                            && (tier == OfferTier::ConfirmedFiles
                                || self
                                    .status
                                    .as_ref()
                                    .is_some_and(|status| local_holds_focus(status.as_ref())));
                        if may_retry {
                            self.retry_attempts.insert(offer_id, attempt + 1);
                            tracing::warn!(
                                message = %err.message,
                                attempt = attempt + 1,
                                limit = FETCH_RETRY_LIMIT,
                                "transient clipboard fetch failure"
                            );
                            if let Some(client) = self.client() {
                                self.spawn_fetch(client, done.announce, tier);
                                return;
                            }
                        }
                    }
                    if let Some(root) = cache::default_cache_root() {
                        let _ = cache::remove_offer_parts_in(&root, &offer_id);
                    }
                    self.retry_attempts.remove(&offer_id);
                    self.clear_progress_status(offer_id).await;
                    notify::spawn_ready("File receive failed", &err.message);
                    if let Some(client) = self.client() {
                        let names = done
                            .announce
                            .file_summary
                            .as_ref()
                            .map(|summary| summary.preview_names.clone())
                            .unwrap_or_default();
                        let _ = client
                            .transfer_progress(Some(ClipboardTransferView {
                                transfer_id: last_transfer_id.unwrap_or([0; 16]),
                                peer_id: done.announce.origin,
                                offer_id,
                                receiving: false,
                                percent: 0,
                                cancellable: false,
                                error: Some(err.message.clone()),
                                completed: false,
                                bytes_per_second: None,
                                names,
                            }))
                            .await;
                        self.transfer_progress_active = Some(offer_id);
                        self.transfer_status_until =
                            Some((offer_id, Instant::now() + FAILED_STATUS_HOLD));
                    }
                } else {
                    self.clear_progress_status(offer_id).await;
                }
                tracing::warn!(message = %err.message, "remote clipboard fetch failed");
                return;
            }
        };
        self.retry_attempts.remove(&done.announce.offer_id);
        self.clear_progress_status(done.announce.offer_id).await;
        let show_ready = tier == OfferTier::ConfirmedFiles || showed_progress;
        if fetch_requires_focus_to_publish(done.tier)
            && !self
                .status
                .as_ref()
                .is_some_and(|status| local_holds_focus(status.as_ref()))
        {
            return;
        }
        if remote_plain_downgrades_active_files(self.active_files.as_ref(), &data) {
            tracing::info!("ignoring remote text downgrade of active file clipboard");
            return;
        }
        let now = Instant::now();
        let fingerprint = if !data.files.is_empty() {
            match data.files_fingerprint {
                Some(fingerprint) => Ok(fingerprint),
                None => return,
            }
        } else if let Some(png) = data.png.as_ref() {
            let png = png.clone();
            tokio::task::spawn_blocking(move || ContentFingerprints::image_png(png.as_slice()))
                .await
                .unwrap_or(Err("image fingerprint task failed"))
        } else if let (Some(html), Some(plain)) = (data.html.as_ref(), data.plain.as_ref()) {
            match (std::str::from_utf8(html), std::str::from_utf8(plain)) {
                (Ok(html_str), Ok(plain_str)) => {
                    Ok(ContentFingerprints::rich_text(html_str, plain_str))
                }
                _ => return,
            }
        } else if let Some(plain) = data.plain.as_ref() {
            match std::str::from_utf8(plain) {
                Ok(plain_str) => Ok(ContentFingerprints::text(plain_str)),
                Err(_) => return,
            }
        } else {
            return;
        };
        let Ok(fingerprint) = fingerprint else {
            return;
        };
        if !self.guard.observe_remote(fingerprint, now) {
            return;
        }
        self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
            .await;
        if tier.is_files() {
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::enforce_quota(
                    &root,
                    cache::cache_quota_bytes(self.max_file_mib),
                    Some(&done.announce.offer_id),
                );
            }
            if show_ready {
                let body = done
                    .announce
                    .file_summary
                    .as_ref()
                    .map(|summary| {
                        let counts = format!(
                            "{} items, {}",
                            summary.entries,
                            pending::format_size(summary.total_bytes)
                        );
                        if summary.preview_names.is_empty() {
                            counts
                        } else {
                            format!("{}\n{counts}", summary.preview_names.join(", "))
                        }
                    })
                    .unwrap_or_default();
                notify::spawn_ready("Files ready to paste", &body);
            }
        }
        let payload = RemotePayload {
            html: data.html,
            plain: data.plain,
            png: data.png,
            files: data.files,
        };
        if payload.files.is_empty() {
            self.active_files = None;
        } else {
            self.active_files = Some(ActiveFileClipboard {
                origin: done.announce.origin,
                offer_id: Some(done.announce.offer_id),
                files: payload.files.clone(),
            });
        }
        let _ = self.ui_tx.send(UiCommand::Publish(payload));
        if tier.is_files()
            && show_ready
            && let Some(client) = self.client()
        {
            let names = done
                .announce
                .file_summary
                .as_ref()
                .map(|summary| summary.preview_names.clone())
                .unwrap_or_default();
            let _ = client
                .transfer_progress(Some(ClipboardTransferView {
                    transfer_id: last_transfer_id.unwrap_or([0; 16]),
                    peer_id: done.announce.origin,
                    offer_id: done.announce.offer_id,
                    receiving: false,
                    percent: 100,
                    cancellable: false,
                    error: None,
                    completed: true,
                    bytes_per_second: None,
                    names,
                }))
                .await;
            self.transfer_progress_active = Some(done.announce.offer_id);
            self.transfer_status_until = Some((
                done.announce.offer_id,
                Instant::now() + COMPLETED_STATUS_HOLD,
            ));
        }
    }
}

async fn fetch_remote<F>(
    client: &ClipboardClient,
    announce: &ClipboardAnnounce,
    on_progress: F,
) -> Result<RemoteData, FetchFailure>
where
    F: FnMut(FileTransferProgress),
{
    if announce.has_image() {
        let bytes = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                IMAGE_PNG_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| FetchFailure::fatal(err.to_string()))?;
        let png = tokio::task::spawn_blocking(move || {
            normalize_local_image_to_png(IMAGE_PNG_MIME, bytes.to_vec())
        })
        .await
        .map_err(|_| FetchFailure::fatal("image normalization task failed"))?
        .map_err(FetchFailure::fatal)?;
        if png.len() as u64 != announce.total_bytes
            || representation_hash(&png) != announce.content_hash
        {
            return Err(FetchFailure::fatal("remote image verification failed"));
        }
        Ok(RemoteData {
            html: None,
            plain: None,
            png: Some(Zeroizing::new(png)),
            files: Vec::new(),
            files_fingerprint: None,
        })
    } else if announce.kind_flags == (CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML) {
        let html_raw = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                TEXT_HTML_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| FetchFailure::fatal(err.to_string()))?;
        let plain_raw = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                TEXT_PLAIN_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| FetchFailure::fatal(err.to_string()))?;
        let html = normalize_html_bytes(&html_raw).map_err(FetchFailure::fatal)?;
        let plain = normalize_plain_bytes(&plain_raw).map_err(FetchFailure::fatal)?;
        if html.len().saturating_add(plain.len()) as u64 != announce.total_bytes
            || rich_content_hash(&html, &plain) != announce.content_hash
        {
            return Err(FetchFailure::fatal("remote rich text verification failed"));
        }
        Ok(RemoteData {
            html: Some(Zeroizing::new(html)),
            plain: Some(Zeroizing::new(plain)),
            png: None,
            files: Vec::new(),
            files_fingerprint: None,
        })
    } else if announce.kind_flags == CLIPBOARD_HAS_TEXT {
        let raw = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                TEXT_PLAIN_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| FetchFailure::fatal(err.to_string()))?;
        let plain = normalize_plain_bytes(&raw).map_err(FetchFailure::fatal)?;
        if plain.len() as u64 != announce.total_bytes
            || representation_hash(&plain) != announce.content_hash
        {
            return Err(FetchFailure::fatal("remote text verification failed"));
        }
        Ok(RemoteData {
            html: None,
            plain: Some(Zeroizing::new(plain)),
            png: None,
            files: Vec::new(),
            files_fingerprint: None,
        })
    } else if announce.has_files() {
        let root = cache::default_cache_root()
            .ok_or_else(|| FetchFailure::fatal("clipboard cache root unavailable"))?;
        let received = receive_offer_with_progress(
            client,
            &root,
            announce.origin,
            announce.offer_id,
            announce.total_bytes,
            announce.total_bytes,
            on_progress,
        )
        .await
        .map_err(|err| FetchFailure {
            retryable: err.is_retryable(),
            message: err.to_string(),
        })?;
        let entries: Vec<(String, u64)> = received
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.entry_kind == lw::BulkEntryKind::File)
            .map(|entry| (entry.rel_path.clone(), entry.size))
            .collect();
        let fingerprint = ContentFingerprints::files(&entries).map_err(FetchFailure::fatal)?;
        Ok(RemoteData {
            html: None,
            plain: None,
            png: None,
            files: received.paths,
            files_fingerprint: Some(fingerprint),
        })
    } else {
        Err(FetchFailure::fatal(
            "unsupported remote clipboard representation",
        ))
    }
}

fn new_offer_id() -> Result<[u8; 16], getrandom::Error> {
    for _ in 0..8 {
        let mut id = [0u8; 16];
        getrandom::getrandom(&mut id)?;
        if id != [0u8; 16] {
            return Ok(id);
        }
    }
    Ok([1u8; 16])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_tiers_distinguish_focus_and_capture_behavior() {
        assert!(fetch_survives_focus_loss(OfferTier::ConfirmedFiles));
        assert!(!fetch_survives_focus_loss(OfferTier::AutoFiles));
        assert!(fetch_survives_local_capture(OfferTier::ConfirmedFiles));
        assert!(!fetch_survives_local_capture(OfferTier::AutoFiles));
        assert!(!fetch_requires_focus_to_publish(OfferTier::ConfirmedFiles));
        assert!(fetch_requires_focus_to_publish(OfferTier::AutoFiles));
    }

    #[test]
    fn direct_offer_notification_copy_lists_entries_and_skipped_links() {
        assert_eq!(direct_peer_label("  Desk  "), "Desk");
        assert_eq!(direct_peer_label("   "), "Device");
        let offer = PendingDirectOffer {
            offer_id: [0xf1; 16],
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 2,
            total_bytes: 2048,
            skipped_symlinks: 1,
            names: vec!["a.txt".to_owned(), "b.txt".to_owned()],
        };
        let body = direct_offer_body(&offer);
        assert!(body.contains("a.txt, b.txt"));
        assert!(body.contains("2 entries"));
        assert!(body.contains("1 symlinks skipped"));
    }

    #[test]
    fn paths_are_recognized_as_downgraded_file_text() {
        assert!(downgraded_path_protected(
            true,
            false,
            &LocalCapture {
                html: None,
                plain: Some(b"file:///tmp/a.png".to_vec()),
                image: None,
            }
        ));
        assert!(!downgraded_path_protected(
            false,
            false,
            &LocalCapture {
                html: None,
                plain: Some(b"file:///tmp/a.png".to_vec()),
                image: None,
            }
        ));
    }
    #[test]
    fn direct_offer_timeout_is_a_decline_event() {
        assert!(matches!(
            direct_offer_timeout_event([0x44; 16]),
            MainEvent::DirectDecline(offer_id) if offer_id == [0x44; 16]
        ));
    }

    #[test]
    fn direct_offer_oversized_reason_uses_configured_limit() {
        assert_eq!(direct_offer_too_large_reason(1024, 1), None);
        let reason =
            direct_offer_too_large_reason(1024 * 1024 + 1, 1).expect("oversized offer reason");
        assert!(reason.contains("File is too large"));
    }
}
