//! Linux desktop clipboard worker: real-value capture, sync, and publication.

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

mod notify;
mod wayland;
mod x11;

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
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

const BACKEND_CHANNEL: usize = 32;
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

pub(crate) enum BackendInput {
    Local(LocalCapture),
    LocalFiles(Vec<PathBuf>),
    Sensitive,
    Ignored,
}

pub(crate) struct LocalCapture {
    pub(crate) html: Option<Vec<u8>>,
    pub(crate) plain: Option<Vec<u8>>,
    pub(crate) image: Option<(String, Vec<u8>)>,
}

pub(crate) struct RemotePayload {
    pub(crate) origin: PeerId,
    pub(crate) seq: u64,
    pub(crate) html: Option<Zeroizing<Vec<u8>>>,
    pub(crate) plain: Option<Zeroizing<Vec<u8>>>,
    pub(crate) png: Option<Zeroizing<Vec<u8>>>,
    pub(crate) files: Vec<PathBuf>,
}

pub(crate) enum BackendCommand {
    Publish(RemotePayload),
    SetEnabled(bool),
}

pub(crate) fn start(socket: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("limina-clipboard".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    eprintln!("limina-bridge: clipboard runtime failed: {err}");
                    return;
                }
            };
            runtime.block_on(async move {
                let (backend_tx, backend_rx) = mpsc::channel(BACKEND_CHANNEL);
                let (input_tx, input_rx) = mpsc::channel(BACKEND_CHANNEL);
                let _backend = std::thread::Builder::new()
                    .name("limina-clipboard-backend".to_owned())
                    .spawn(move || backend_main(backend_rx, input_tx));
                run_worker(socket, backend_tx, input_rx).await;
            });
        });
}

fn backend_main(
    mut command_rx: mpsc::Receiver<BackendCommand>,
    input_tx: mpsc::Sender<BackendInput>,
) {
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && !std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value.eq_ignore_ascii_case("x11"))
    {
        match wayland::run(&mut command_rx, input_tx.clone()) {
            Ok(()) => return,
            Err(err) => eprintln!("limina-bridge: Wayland clipboard unavailable: {err}"),
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        if let Err(err) = x11::run(&mut command_rx, input_tx) {
            eprintln!("limina-bridge: X11 clipboard backend stopped: {err}");
        }
    } else {
        eprintln!("limina-bridge: no Wayland data-control or X11 clipboard backend available");
    }
}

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
    Input(BackendInput),
    Clipboard(ClipboardEvent),
    Status(Box<Status>),
    CancelOffer([u8; 16]),
    AcceptOffer([u8; 16]),
    DeclineOffer([u8; 16]),
    Disconnected,
}

struct PendingOffer {
    announce: ClipboardAnnounce,
    _notice: Option<notify::OfferNotice>,
    acknowledged: bool,
}

struct DirectPending {
    _offer: PendingDirectOffer,
    _notice: Option<notify::OfferNotice>,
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
    seq: u64,
    offer_id: Option<[u8; 16]>,
    files: Vec<PathBuf>,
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

fn file_downgrade_payload(
    active: Option<&ActiveFileClipboard>,
    capture: &LocalCapture,
) -> Option<RemotePayload> {
    if capture.image.is_some() || capture.html.is_some() {
        return None;
    }
    let plain = capture.plain.as_deref()?;
    let text = std::str::from_utf8(plain).ok()?;
    let active = active?;
    if !plain_text_matches_files(text, &active.files)
        && !plain_text_matches_file_names(text, &active.files)
    {
        return None;
    }
    Some(RemotePayload {
        origin: active.origin,
        seq: active.seq,
        html: None,
        // Preserve the triggering text so clipboard managers do not treat the restore as a new change.
        plain: Some(Zeroizing::new(plain.to_vec())),
        png: None,
        files: active.files.clone(),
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
    backend_tx: mpsc::Sender<BackendCommand>,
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
    last_direct_connect_error: Option<String>,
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
    backend_enabled: bool,
    last_connect_error: Option<String>,
}

async fn run_worker(
    socket: PathBuf,
    backend_tx: mpsc::Sender<BackendCommand>,
    mut backend_rx: mpsc::Receiver<BackendInput>,
) {
    let (main_tx, mut main_rx) = mpsc::channel::<MainEvent>(WORKER_EVENT_CHANNEL);
    let mut worker = Worker {
        socket,
        main_tx: main_tx.clone(),
        backend_tx,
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
        last_direct_connect_error: None,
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
        backend_enabled: false,
        last_connect_error: None,
    };
    loop {
        let deadline = worker.next_deadline();
        tokio::select! {
            _ = wait_until(deadline) => {}
            Some(input) = backend_rx.recv() => {
                let _ = main_tx.send(MainEvent::Input(input)).await;
            }
            Some(event) = main_rx.recv() => {
                match event {
                    MainEvent::Fetch(done) => worker.on_fetch_done(*done).await,
                    MainEvent::Progress { offer_id, progress } => {
                        worker.on_progress(offer_id, progress).await
                    }
                    MainEvent::Input(input) => worker.on_backend_input(input).await,
                    MainEvent::Clipboard(event) => worker.on_clipboard_event(event).await,
                    MainEvent::Status(status) => worker.on_status(*status).await,
                    MainEvent::CancelOffer(offer_id) => worker.on_cancel_offer(offer_id).await,
                    MainEvent::AcceptOffer(offer_id) => {
                        worker.request_accept_offer(offer_id).await
                    }
                    MainEvent::DeclineOffer(offer_id) => {
                        worker.request_decline_offer(offer_id).await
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
        self.backend_enabled = false;
        let _ = self.backend_tx.try_send(BackendCommand::SetEnabled(false));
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
        if self.backend_enabled != self.enabled {
            self.backend_enabled = self.enabled;
            let _ = self
                .backend_tx
                .send(BackendCommand::SetEnabled(self.enabled))
                .await;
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
            eprintln!("limina-bridge: pending clipboard offer failed: {message}");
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
                    eprintln!(
                        "limina-bridge: clipboard accept rejected: {}",
                        reply.message
                    );
                    self.accepted_offers.remove(&offer_id);
                    if self
                        .pending_offer
                        .as_ref()
                        .is_some_and(|pending| pending.announce.offer_id == offer_id)
                    {
                        self.pending_offer = None;
                    }
                }
                Err(err) => {
                    eprintln!("limina-bridge: clipboard accept failed: {err}");
                }
            }
        }
    }

    async fn request_decline_offer(&mut self, offer_id: [u8; 16]) {
        if self
            .pending_offer
            .as_ref()
            .is_some_and(|pending| pending.announce.offer_id == offer_id)
        {
            self.pending_offer = None;
        }
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if self.prompted_confirm == Some(offer_id) {
            self.prompted_confirm = None;
        }
        self.downgrade_guard_until = None;
        self.accepted_offers.remove(&offer_id);
        self.known_confirm_offers.remove(offer_id);
        if let Some(root) = cache::default_cache_root() {
            let _ = cache::remove_offer_parts_in(&root, &offer_id);
        }
        if let Some(client) = self.client() {
            let _ = client.decline_offer(Some(offer_id)).await;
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
            "Receiving files".to_owned(),
            "Limina is receiving clipboard files".to_owned(),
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
                announce: announce.clone(),
                _notice: None,
                acknowledged: true,
            });
        }
        let tx = self.main_tx.clone();
        let accept_tx = tx.clone();
        let decline_tx = tx;
        let offer_id = view.offer_id;
        let title = format!("Files from {}", view.peer_name);
        let body = pending::notice_body(&view);
        let notice = notify::spawn_offer(
            title,
            body,
            move || {
                let _ = accept_tx.try_send(MainEvent::AcceptOffer(offer_id));
            },
            move || {
                let _ = decline_tx.try_send(MainEvent::DeclineOffer(offer_id));
            },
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
        let result = match result {
            Ok(Ok(value)) => {
                self.last_connect_error = None;
                value
            }
            Ok(Err(err)) => {
                if self.last_connect_error.as_deref() != Some(err.as_str()) {
                    eprintln!("limina-bridge: clipboard control connect failed: {err}");
                    self.last_connect_error = Some(err);
                }
                return;
            }
            Err(_) => {
                let err = "control connect timed out".to_owned();
                if self.last_connect_error.as_deref() != Some(err.as_str()) {
                    eprintln!("limina-bridge: clipboard {err}");
                    self.last_connect_error = Some(err);
                }
                return;
            }
        };
        let (client, initial, status_rx) = result;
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
        let mut stream = match result {
            Ok(Ok(stream)) => {
                self.last_direct_connect_error = None;
                stream
            }
            Ok(Err(err)) => {
                if self.last_direct_connect_error.as_deref() != Some(err.as_str()) {
                    eprintln!("limina-bridge: direct file control connect failed: {err}");
                    self.last_direct_connect_error = Some(err);
                }
                return;
            }
            Err(_) => {
                let err = "direct file control connect timed out".to_owned();
                if self.last_direct_connect_error.as_deref() != Some(err.as_str()) {
                    eprintln!("limina-bridge: {err}");
                    self.last_direct_connect_error = Some(err);
                }
                return;
            }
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
            notify::notify_direct_error("File receive failed".to_owned(), reason.clone());
            self.send_direct_response(offer_id, false, Some(reason));
            return;
        }
        let tx = self.main_tx.clone();
        let accept_tx = tx.clone();
        let decline_tx = tx;
        let title = format!("Files from {}", direct_peer_label(&offer.peer_name));
        let body = direct_offer_body(&offer);
        let notice = notify::spawn_direct_offer(
            title,
            body,
            move || {
                let _ = accept_tx.try_send(MainEvent::DirectAccept(offer_id));
            },
            move || {
                let _ = decline_tx.try_send(MainEvent::DirectDecline(offer_id));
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
        notify::notify_direct_error("Could not answer file offer".to_owned(), message);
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
            notify::notify_direct_error(
                "File receive failed".to_owned(),
                "the file connection is unavailable".to_owned(),
            );
            return;
        };
        let Some(downloads_root) = self.direct_downloads_root() else {
            notify::notify_direct_error(
                "File receive failed".to_owned(),
                "the downloads folder is unavailable".to_owned(),
            );
            return;
        };
        let Some(cache_root) = self.direct_cache_root() else {
            notify::notify_direct_error(
                "File receive failed".to_owned(),
                "the receive cache is unavailable".to_owned(),
            );
            return;
        };
        let max_bytes = max_bytes_for_mib(self.max_file_mib);
        if let Some(reason) = direct_offer_too_large_reason(offer.total_bytes, self.max_file_mib) {
            notify::notify_direct_error("File receive failed".to_owned(), reason);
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
                "Receiving files".to_owned(),
                format!("Receiving files from {peer_name}"),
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
                notify::spawn_saved("Files received".to_owned(), body, inflight.downloads_root);
            }
            Err(err) => notify::notify_direct_error("File receive failed".to_owned(), err),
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
            eprintln!("limina-bridge: clipboard revoke failed: {err}");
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

    async fn on_local_capture(&mut self, capture: LocalCapture) {
        if !self.enabled {
            return;
        }
        if let Some(payload) = file_downgrade_payload(self.active_files.as_ref(), &capture) {
            eprintln!("limina-bridge: restoring file clipboard after text downgrade");
            let _ = self.backend_tx.send(BackendCommand::Publish(payload)).await;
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
            eprintln!(
                "limina-bridge: ignoring downgraded file path while file clipboard is pending or transferring"
            );
            return;
        }
        let Some(origin) = self.local_peer else {
            return;
        };
        let now = Instant::now();
        let LocalCapture {
            html: mut capture_html,
            plain: mut capture_plain,
            image: capture_image,
        } = capture;
        type Built = (
            ClipboardKind,
            [u8; 32],
            u64,
            ContentFingerprints,
            Option<Zeroizing<Vec<u8>>>,
            Option<Zeroizing<Vec<u8>>>,
            Option<Zeroizing<Vec<u8>>>,
        );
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
                    eprintln!(
                        "limina-bridge: local clipboard announce rejected: {}",
                        reply.message
                    );
                    self.guard.clear_active();
                }
                Err(err) => {
                    eprintln!("limina-bridge: local clipboard announce failed: {err}");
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
                }
                if matched {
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
            ClipboardEvent::Shutdown => self.on_disconnected(),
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
                if !enabled || !allow_files {
                    let header = lw::BulkFetchHeader::decode_meta(&meta_cbor);
                    if let Ok(header) = header {
                        let frame = lw::encode_bulk_reply(
                            &lw::BulkFetchReply::Rejected {
                                code: lw::BulkRejectCode::PolicyDenied,
                                detail: "clipboard sharing is disabled".to_owned(),
                            },
                            &header,
                        );
                        if let Ok(frame) = frame
                            && let Ok((_read, mut write)) =
                                client.open_lane4_serve(transfer_id, offer_id, 0).await
                        {
                            use tokio::io::AsyncWriteExt as _;
                            let _ = write.write_all(&frame).await;
                            let _ = write.flush().await;
                        }
                    }
                    return;
                }
                let Some(local) = snapshot.as_ref().and_then(|local| local.files.as_ref()) else {
                    let header = lw::BulkFetchHeader::decode_meta(&meta_cbor);
                    if let Ok(header) = header {
                        let frame = lw::encode_bulk_reply(
                            &lw::BulkFetchReply::Rejected {
                                code: lw::BulkRejectCode::OfferExpired,
                                detail: "local file offer is unavailable".to_owned(),
                            },
                            &header,
                        );
                        if let Ok(frame) = frame
                            && let Ok((_read, mut write)) =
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
                    eprintln!("limina-bridge: file clipboard serve failed: {err}");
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
                eprintln!("limina-bridge: clipboard serve failed: {err}");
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
        let candidates: Vec<ClipboardAnnounce> = self
            .pending_announces
            .values()
            .map(|(_, announce)| announce.clone())
            .collect();
        let max_file_bytes = u64::from(self.max_file_mib).saturating_mul(1024 * 1024);
        for announce in candidates {
            if announce.has_files() && announce.total_bytes > max_file_bytes {
                self.pending_announces.remove(&announce.origin);
                let message =
                    pending::file_too_large_message(announce.total_bytes, self.max_file_mib);
                eprintln!("limina-bridge: {message}");
                notify::notify_error("File too large".to_owned(), message.clone());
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
                eprintln!("limina-bridge: local file capture skipped: {err}");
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
                        seq: self.local_seq,
                        offer_id: Some(offer_id),
                        files: paths,
                    });
                }
                Ok(reply) => {
                    eprintln!(
                        "limina-bridge: local file announce rejected: {}",
                        reply.message
                    );
                    self.guard.clear_active();
                }
                Err(err) => {
                    eprintln!("limina-bridge: local file announce failed: {err}");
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
                            eprintln!(
                                "limina-bridge: transient clipboard fetch failure, retry {}/{}: {}",
                                attempt + 1,
                                FETCH_RETRY_LIMIT,
                                err.message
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
                    notify::notify_error("File receive failed".to_owned(), err.message.clone());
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
                eprintln!(
                    "limina-bridge: remote clipboard fetch failed: {}",
                    err.message
                );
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
            eprintln!("limina-bridge: ignoring remote text downgrade of active file clipboard");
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
                notify::notify_ready("Files ready to paste".to_owned(), body);
            }
        }
        let payload = RemotePayload {
            origin: done.announce.origin,
            seq: done.announce.seq,
            html: data.html,
            plain: data.plain,
            png: data.png,
            files: data.files,
        };
        if payload.files.is_empty() {
            self.active_files = None;
        } else {
            self.active_files = Some(ActiveFileClipboard {
                origin: payload.origin,
                seq: payload.seq,
                offer_id: Some(done.announce.offer_id),
                files: payload.files.clone(),
            });
        }
        let _ = self.backend_tx.send(BackendCommand::Publish(payload)).await;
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

pub(crate) fn origin_bytes(origin: PeerId, seq: u64) -> [u8; 24] {
    let mut bytes = [0u8; 24];
    if let Some(head) = bytes.get_mut(..16) {
        head.copy_from_slice(&origin.0);
    }
    if let Some(tail) = bytes.get_mut(16..) {
        tail.copy_from_slice(&seq.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::CLIPBOARD_HAS_IMAGE;

    #[test]
    fn origin_bytes_layout_is_origin_then_seq_le() {
        let origin = PeerId([0xab; 16]);
        let bytes = origin_bytes(origin, 0x0102_0304_0506_0708);
        assert_eq!(bytes.first(), Some(&0xab));
        assert_eq!(bytes.get(16), Some(&0x08));
        assert_eq!(bytes.last(), Some(&0x01));
    }

    #[test]
    fn local_snapshot_payload_selection_is_canonical() {
        let announce = ClipboardAnnounce {
            offer_id: [1; 16],
            origin: PeerId([2; 16]),
            seq: 1,
            content_hash: [3; 32],
            total_bytes: 4,
            kind_flags: CLIPBOARD_HAS_TEXT | CLIPBOARD_HAS_HTML | CLIPBOARD_HAS_IMAGE,
            formats: Vec::new(),
            file_summary: None,
        };
        let snapshot = LocalSnapshot {
            announce,
            text: Some(Zeroizing::new(b"plain".to_vec())),
            html: Some(Zeroizing::new(b"<b>rich</b>".to_vec())),
            png: Some(Zeroizing::new(vec![0x89, b'P', b'N', b'G'])),
            files: None,
        };
        assert_eq!(
            snapshot.payload_for("text/plain"),
            Some(b"plain".as_slice())
        );
        assert_eq!(
            snapshot.payload_for("text/html;charset=utf-8"),
            Some(b"<b>rich</b>".as_slice())
        );
        assert_eq!(
            snapshot.payload_for("image/png"),
            Some(&[0x89, b'P', b'N', b'G'][..])
        );
        assert!(snapshot.payload_for("image/jpeg").is_none());
    }
    #[test]
    fn downgraded_file_text_restores_original_file_payload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("sky.png");
        std::fs::write(&file, b"image").expect("write");
        let active = ActiveFileClipboard {
            origin: PeerId([7; 16]),
            seq: 42,
            offer_id: Some([9; 16]),
            files: vec![file],
        };
        let file = active.files.first().expect("file");
        let text = format!("file://{}\n", file.display());
        let capture = LocalCapture {
            html: None,
            plain: Some(text.as_bytes().to_vec()),
            image: None,
        };
        let payload = file_downgrade_payload(Some(&active), &capture).expect("restore");
        assert_eq!(payload.origin, active.origin);
        assert_eq!(payload.seq, active.seq);
        assert_eq!(payload.files, active.files);
        assert_eq!(
            payload.plain.as_ref().map(|bytes| bytes.as_slice()),
            Some(text.as_bytes())
        );
        let unrelated = LocalCapture {
            html: None,
            plain: Some(b"hello".to_vec()),
            image: None,
        };
        assert!(file_downgrade_payload(Some(&active), &unrelated).is_none());
        assert!(file_downgrade_payload(None, &capture).is_none());
    }

    #[test]
    fn remote_plain_downgrade_echo_matches_active_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("sky.png");
        std::fs::write(&file, b"image").expect("write");
        let active = ActiveFileClipboard {
            origin: PeerId([7; 16]),
            seq: 42,
            offer_id: Some([9; 16]),
            files: vec![file.clone()],
        };
        let uri = format!("file://{}", file.display()).into_bytes();
        let data = RemoteData {
            html: None,
            plain: Some(Zeroizing::new(uri)),
            png: None,
            files: Vec::new(),
            files_fingerprint: None,
        };
        assert!(remote_plain_downgrades_active_files(Some(&active), &data));
        let other_root = RemoteData {
            html: None,
            plain: Some(Zeroizing::new(b"file:///other/root/sky.png".to_vec())),
            png: None,
            files: Vec::new(),
            files_fingerprint: None,
        };
        assert!(remote_plain_downgrades_active_files(
            Some(&active),
            &other_root
        ));
        let unrelated = RemoteData {
            plain: Some(Zeroizing::new(b"hello".to_vec())),
            ..data
        };
        assert!(!remote_plain_downgrades_active_files(
            Some(&active),
            &unrelated
        ));
        assert!(!remote_plain_downgrades_active_files(None, &unrelated));
    }

    fn file_announce(offer_id: [u8; 16], total_bytes: u64) -> ClipboardAnnounce {
        ClipboardAnnounce {
            offer_id,
            origin: PeerId([0x22; 16]),
            seq: 1,
            content_hash: [0x33; 32],
            total_bytes,
            kind_flags: limina_proto::CLIPBOARD_HAS_FILES,
            formats: vec![limina_proto::URI_LIST_MIME.to_owned()],
            file_summary: Some(limina_proto::FileOfferSummary {
                entries: 1,
                total_bytes,
                skipped_symlinks: 0,
                preview_names: vec!["file.bin".to_owned()],
            }),
        }
    }

    fn test_worker(
        local_focus: bool,
    ) -> (
        Worker,
        mpsc::Receiver<BackendCommand>,
        mpsc::Receiver<MainEvent>,
    ) {
        let (main_tx, main_rx) = mpsc::channel(64);
        let (backend_tx, backend_rx) = mpsc::channel(64);
        let mut status = Status {
            local_peer_id: "11".repeat(16),
            clipboard_mode: ClipboardMode::All,
            clipboard_enabled: true,
            clipboard_auto_file_mib: 64,
            clipboard_max_file_mib: 2048,
            ..Status::default()
        };
        if !local_focus {
            status.outbound = Some(limina_ipc::LeaseView {
                target: "00".repeat(16),
                source: "22".repeat(16),
                epoch: 1,
                remaining_ms: 1000,
                policy: "local_priority".to_owned(),
                state: "active".to_owned(),
            });
        }
        let worker = Worker {
            socket: PathBuf::from("/tmp/limina-bridge-test.sock"),
            main_tx,
            backend_tx,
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
            last_direct_connect_error: None,
            prev_status: Some(Arc::new(status.clone())),
            status: Some(Arc::new(status)),
            local_peer: Some(PeerId([0x11; 16])),
            mode: ClipboardMode::All,
            enabled: true,
            auto_file_mib: 64,
            max_file_mib: 2048,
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
            cache_maintained: true,
            next_part_cleanup: Instant::now() + Duration::from_secs(60),
            in_flight: HashMap::new(),
            latest_remote_seqs: HashMap::new(),
            local_generation: 0,
            backend_enabled: true,
            last_connect_error: None,
        };
        (worker, backend_rx, main_rx)
    }

    fn dummy_fetch(tier: OfferTier, origin: PeerId) -> InFlightFetch {
        InFlightFetch {
            handle: tokio::spawn(async {}),
            tier,
            origin,
            names: Vec::new(),
            started_at: Instant::now(),
            transfer_id: None,
            percent: 0,
            bytes_per_second: None,
            rate: TransferRate::default(),
            last_progress_report: None,
            notice: None,
        }
    }

    #[tokio::test]
    async fn transfer_cancelled_event_aborts_quietly_and_clears_progress() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x31; 16], 100);
        let mut inflight = dummy_fetch(OfferTier::ConfirmedFiles, announce.origin);
        inflight.transfer_id = Some([0x32; 16]);
        worker.in_flight.insert(announce.offer_id, inflight);
        worker.transfer_progress_active = Some(announce.offer_id);
        worker.cancel_transfer_by_id([0x32; 16]).await;
        assert!(!worker.in_flight.contains_key(&announce.offer_id));
        assert!(worker.transfer_progress_active.is_none());
    }

    #[tokio::test]
    async fn expired_pending_guard_allows_local_path_text_capture() {
        let (mut worker, mut backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x33; 16], 200 * 1024 * 1024);
        worker.pending_offer = Some(PendingOffer {
            announce,
            _notice: None,
            acknowledged: false,
        });
        worker.downgrade_guard_until = Some(Instant::now() - Duration::from_secs(1));
        let generation = worker.local_generation;
        worker
            .on_local_capture(LocalCapture {
                html: None,
                plain: Some(b"/etc/hosts".to_vec()),
                image: None,
            })
            .await;
        assert!(worker.pending_offer.is_none());
        assert_eq!(worker.local_generation, generation.wrapping_add(1));
        assert!(backend_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn small_file_progress_waits_one_second_before_reporting() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x34; 16], 100);
        worker.in_flight.insert(
            announce.offer_id,
            dummy_fetch(OfferTier::AutoFiles, announce.origin),
        );
        worker
            .on_progress(
                announce.offer_id,
                FileTransferProgress {
                    transfer_id: [0x35; 16],
                    completed_bytes: 50,
                    total_bytes: 100,
                },
            )
            .await;
        assert!(worker.transfer_progress_active.is_none());
        assert!(
            worker
                .in_flight
                .get(&announce.offer_id)
                .is_some_and(|inflight| inflight.notice.is_none())
        );
    }

    #[tokio::test]
    async fn confirmed_file_progress_reports_without_startup_delay() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x36; 16], 100);
        worker.in_flight.insert(
            announce.offer_id,
            dummy_fetch(OfferTier::ConfirmedFiles, announce.origin),
        );
        worker
            .on_progress(
                announce.offer_id,
                FileTransferProgress {
                    transfer_id: [0x37; 16],
                    completed_bytes: 50,
                    total_bytes: 100,
                },
            )
            .await;
        assert_eq!(worker.transfer_progress_active, Some(announce.offer_id));
        assert!(
            worker
                .in_flight
                .get(&announce.offer_id)
                .is_some_and(|inflight| inflight.notice.is_some())
        );
    }

    #[tokio::test]
    async fn cancelled_offer_suppresses_following_retryable_failure() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x38; 16], 100);
        let transfer_id = [0x39; 16];
        let mut inflight = dummy_fetch(OfferTier::ConfirmedFiles, announce.origin);
        inflight.transfer_id = Some(transfer_id);
        worker.in_flight.insert(announce.offer_id, inflight);
        worker.cancel_transfer_by_id(transfer_id).await;
        assert!(worker.recently_cancelled.contains_key(&announce.offer_id));
        let mut inflight = dummy_fetch(OfferTier::ConfirmedFiles, announce.origin);
        inflight.transfer_id = Some(transfer_id);
        worker.in_flight.insert(announce.offer_id, inflight);
        worker
            .on_fetch_done(FetchDone {
                announce: announce.clone(),
                tier: OfferTier::ConfirmedFiles,
                generation: 0,
                result: Err(FetchFailure {
                    message: "unexpected eof".to_owned(),
                    retryable: true,
                }),
            })
            .await;
        assert!(!worker.retry_attempts.contains_key(&announce.offer_id));
        assert!(worker.transfer_progress_active.is_none());
        assert!(worker.transfer_status_until.is_none());
    }

    #[test]
    fn recent_file_offers_fall_back_and_expire() {
        let mut worker = test_worker(true).0;
        let first = file_announce([0x70; 16], 100);
        let second = file_announce([0x71; 16], 100);
        let third = file_announce([0x72; 16], 100);
        let snapshot = |announce: ClipboardAnnounce| {
            Arc::new(LocalSnapshot {
                announce,
                text: None,
                html: None,
                png: None,
                files: None,
            })
        };
        let now = Instant::now();
        worker.remember_file_offer(Some(snapshot(first.clone())), now);
        worker.remember_file_offer(Some(snapshot(second.clone())), now);
        worker.remember_file_offer(Some(snapshot(third.clone())), now);
        assert!(worker.snapshot_for_offer(first.offer_id, now).is_none());
        assert!(worker.snapshot_for_offer(second.offer_id, now).is_some());
        assert!(worker.snapshot_for_offer(third.offer_id, now).is_some());
        assert!(
            worker
                .snapshot_for_offer(
                    third.offer_id,
                    now + RECENT_FILE_OFFER_WINDOW + Duration::from_secs(1)
                )
                .is_none()
        );
    }

    #[tokio::test]
    async fn remote_announce_keeps_confirmed_file_transfer() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let origin = PeerId([0x22; 16]);
        let confirmed = [0x73; 16];
        let auto = [0x74; 16];
        worker
            .in_flight
            .insert(confirmed, dummy_fetch(OfferTier::ConfirmedFiles, origin));
        worker
            .in_flight
            .insert(auto, dummy_fetch(OfferTier::AutoFiles, origin));
        let mut next = file_announce([0x75; 16], 1024);
        next.seq = 2;
        next.formats = vec![limina_proto::FILES_MIME.to_owned()];
        worker
            .on_clipboard_event(ClipboardEvent::RemoteAnnounce { announce: next })
            .await;
        assert!(worker.in_flight.contains_key(&confirmed));
        assert!(!worker.in_flight.contains_key(&auto));
    }

    #[tokio::test]
    async fn pending_and_active_download_survive_downgraded_path_text() {
        let (mut worker, mut backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x41; 16], 200 * 1024 * 1024);
        worker.pending_offer = Some(PendingOffer {
            announce: announce.clone(),
            _notice: None,
            acknowledged: false,
        });
        worker.in_flight.insert(
            [0x42; 16],
            dummy_fetch(OfferTier::ConfirmedFiles, announce.origin),
        );
        worker
            .on_local_capture(LocalCapture {
                html: None,
                plain: Some(b"file:///tmp/screenshot.png\r\n".to_vec()),
                image: None,
            })
            .await;
        assert!(worker.pending_offer.is_some());
        assert!(worker.in_flight.contains_key(&[0x42; 16]));
        assert!(backend_rx.try_recv().is_err());
        assert!(downgraded_path_protected(
            true,
            false,
            &LocalCapture {
                html: None,
                plain: Some(b"file:///tmp/screenshot.png".to_vec()),
                image: None,
            }
        ));
        assert!(!downgraded_path_protected(
            false,
            false,
            &LocalCapture {
                html: None,
                plain: Some(b"file:///tmp/screenshot.png".to_vec()),
                image: None,
            }
        ));
        assert!(!downgraded_path_protected(
            true,
            false,
            &LocalCapture {
                html: None,
                plain: Some(b"ordinary text".to_vec()),
                image: None,
            }
        ));
    }

    #[tokio::test]
    async fn ordinary_local_capture_keeps_confirmed_download_and_clears_pending_offer() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x51; 16], 200 * 1024 * 1024);
        worker.pending_offer = Some(PendingOffer {
            announce: announce.clone(),
            _notice: None,
            acknowledged: false,
        });
        worker.in_flight.insert(
            [0x52; 16],
            dummy_fetch(OfferTier::ConfirmedFiles, announce.origin),
        );
        worker
            .on_local_capture(LocalCapture {
                html: None,
                plain: Some(b"fresh text".to_vec()),
                image: None,
            })
            .await;
        assert!(worker.pending_offer.is_none());
        assert!(worker.in_flight.contains_key(&[0x52; 16]));
    }

    #[tokio::test]
    async fn status_clear_then_offer_accepted_recovers_known_confirm_offer() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x61; 16], 200 * 1024 * 1024);
        worker.pending_offer = Some(PendingOffer {
            announce: announce.clone(),
            _notice: None,
            acknowledged: true,
        });
        worker.known_confirm_offers.insert(announce.clone());
        let mut status = worker.status.as_deref().cloned().expect("status");
        status.clipboard_pending_offer = None;
        worker.on_status(status).await;
        assert!(worker.pending_offer.is_none());
        assert!(worker.known_confirm_offers.get(&[0x61; 16]).is_some());
        worker.on_offer_accepted([0x61; 16]).await;
        assert!(worker.known_confirm_offers.get(&[0x61; 16]).is_none());
        assert!(worker.pending_offer.is_none());
        assert!(worker.sync.consumed().contains([0x61; 16]));
    }

    #[tokio::test]
    async fn focus_loss_cancels_auto_files_but_keeps_confirmed_files() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(false);
        let origin = PeerId([0x22; 16]);
        worker
            .in_flight
            .insert([0x71; 16], dummy_fetch(OfferTier::AutoFiles, origin));
        worker
            .in_flight
            .insert([0x72; 16], dummy_fetch(OfferTier::ConfirmedFiles, origin));
        worker.cancel_non_inline();
        assert!(!worker.in_flight.contains_key(&[0x71; 16]));
        assert!(worker.in_flight.contains_key(&[0x72; 16]));
        assert!(fetch_survives_focus_loss(OfferTier::ConfirmedFiles));
        assert!(fetch_survives_local_capture(OfferTier::ConfirmedFiles));
        assert!(!fetch_survives_local_capture(OfferTier::AutoFiles));
        assert!(!fetch_requires_focus_to_publish(OfferTier::ConfirmedFiles));
        assert!(fetch_requires_focus_to_publish(OfferTier::AutoFiles));
    }

    #[tokio::test]
    async fn confirmed_files_publish_even_after_focus_left_and_generation_changed() {
        let (mut worker, mut backend_rx, _main_rx) = test_worker(false);
        let announce = file_announce([0x81; 16], 4);
        worker.local_generation = 7;
        worker.in_flight.insert(
            announce.offer_id,
            dummy_fetch(OfferTier::ConfirmedFiles, announce.origin),
        );
        let entry = ("qemu.bin".to_owned(), 4u64);
        let fingerprints =
            ContentFingerprints::files(std::slice::from_ref(&entry)).expect("fingerprints");
        let path = PathBuf::from("/tmp/limina-confirmed-qemu.bin");
        worker
            .on_fetch_done(FetchDone {
                announce,
                tier: OfferTier::ConfirmedFiles,
                generation: 0,
                result: Ok(RemoteData {
                    html: None,
                    plain: None,
                    png: None,
                    files: vec![path.clone()],
                    files_fingerprint: Some(fingerprints),
                }),
            })
            .await;
        let active = worker.active_files.as_ref().expect("active files retained");
        assert_eq!(active.files, vec![path.clone()]);
        match backend_rx.try_recv().expect("published payload") {
            BackendCommand::Publish(payload) => {
                assert_eq!(payload.files, vec![path]);
                assert!(payload.plain.is_none());
            }
            BackendCommand::SetEnabled(_) => panic!("unexpected set-enabled command"),
        }
    }

    #[tokio::test]
    async fn transfer_progress_tracks_inflight_and_clears_on_completion() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0x91; 16], 100);
        let mut inflight = dummy_fetch(OfferTier::ConfirmedFiles, announce.origin);
        inflight.started_at = Instant::now() - Duration::from_secs(2);
        worker.in_flight.insert(announce.offer_id, inflight);
        worker
            .on_progress(
                announce.offer_id,
                FileTransferProgress {
                    transfer_id: [0x92; 16],
                    completed_bytes: 50,
                    total_bytes: 100,
                },
            )
            .await;
        let inflight = worker.in_flight.get(&announce.offer_id).expect("inflight");
        assert_eq!(inflight.percent, 50);
        assert_eq!(inflight.transfer_id, Some([0x92; 16]));
        assert_eq!(worker.transfer_progress_active, Some(announce.offer_id));
        worker
            .on_fetch_done(FetchDone {
                announce,
                tier: OfferTier::ConfirmedFiles,
                generation: 0,
                result: Err(FetchFailure::fatal("cancelled")),
            })
            .await;
        assert!(worker.transfer_progress_active.is_none());
        assert!(!worker.in_flight.contains_key(&[0x91; 16]));
    }
    #[tokio::test]
    async fn clearing_pending_offer_retains_known_accept() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0xa1; 16], 200 * 1024 * 1024);
        worker.pending_offer = Some(PendingOffer {
            announce: announce.clone(),
            _notice: None,
            acknowledged: true,
        });
        worker.known_confirm_offers.insert(announce);
        worker.clear_pending_offer().await;
        assert!(worker.pending_offer.is_none());
        assert!(worker.known_confirm_offers.get(&[0xa1; 16]).is_some());
        worker.on_offer_accepted([0xa1; 16]).await;
        assert!(worker.known_confirm_offers.get(&[0xa1; 16]).is_none());
        assert!(worker.sync.consumed().contains([0xa1; 16]));
    }

    #[tokio::test]
    async fn transfer_id_change_reports_progress_at_same_percent() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let announce = file_announce([0xb1; 16], 100);
        let mut inflight = dummy_fetch(OfferTier::ConfirmedFiles, announce.origin);
        inflight.started_at = Instant::now() - Duration::from_secs(2);
        worker.in_flight.insert(announce.offer_id, inflight);
        let before = Instant::now();
        let inflight = worker
            .in_flight
            .get_mut(&announce.offer_id)
            .expect("inflight");
        inflight.transfer_id = Some([1; 16]);
        inflight.percent = 5;
        inflight.last_progress_report = Some(before);
        worker
            .on_progress(
                announce.offer_id,
                FileTransferProgress {
                    transfer_id: [2; 16],
                    completed_bytes: 5,
                    total_bytes: 100,
                },
            )
            .await;
        let inflight = worker.in_flight.get(&announce.offer_id).expect("inflight");
        assert_eq!(inflight.transfer_id, Some([2; 16]));
        assert_ne!(inflight.last_progress_report, Some(before));
    }

    #[tokio::test]
    async fn pending_offer_failure_backoff_is_bounded_and_clears() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let offer_id = [0xc1; 16];
        let now = Instant::now();
        assert!(worker.pending_offer_retry_due(offer_id, now));
        worker.record_pending_offer_failure(offer_id, "busy".to_owned());
        assert!(!worker.pending_offer_retry_due(offer_id, now));
        assert_eq!(worker.last_pending_error.as_deref(), Some("busy"));
        assert!(worker.pending_offer_retry_due(offer_id, now + Duration::from_secs(2)));
        worker.clear_pending_offer_failure();
        assert!(worker.pending_offer_retry_due(offer_id, Instant::now()));
        assert!(worker.last_pending_error.is_none());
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

    #[tokio::test]
    async fn direct_events_keep_clipboard_state_untouched_when_clipboard_is_off() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let mut status = worker.status.as_deref().cloned().expect("status");
        status.clipboard_mode = ClipboardMode::Off;
        status.clipboard_enabled = false;
        worker.on_status(status).await;
        assert!(!worker.enabled);
        let clipboard_announce = file_announce([0xd1; 16], 128);
        let mut clipboard_inflight =
            dummy_fetch(OfferTier::ConfirmedFiles, clipboard_announce.origin);
        clipboard_inflight.transfer_id = Some([0xd2; 16]);
        worker
            .in_flight
            .insert(clipboard_announce.offer_id, clipboard_inflight);
        worker.pending_offer = Some(PendingOffer {
            announce: clipboard_announce.clone(),
            _notice: None,
            acknowledged: true,
        });
        worker
            .known_confirm_offers
            .insert(clipboard_announce.clone());
        worker.transfer_progress_active = Some(clipboard_announce.offer_id);

        let offer = PendingDirectOffer {
            offer_id: [0xe1; 16],
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 4,
            skipped_symlinks: 0,
            names: vec!["direct.txt".to_owned()],
        };
        worker.direct_generation = 1;
        worker
            .on_direct_event(
                1,
                DirectFileReceiveEvent::Offer {
                    offer: offer.clone(),
                },
            )
            .await;
        assert!(worker.direct_pending.contains_key(&offer.offer_id));
        assert!(worker.pending_offer.is_some());
        assert!(worker.in_flight.contains_key(&clipboard_announce.offer_id));
        assert_eq!(
            worker.transfer_progress_active,
            Some(clipboard_announce.offer_id)
        );
        assert!(
            worker
                .known_confirm_offers
                .get(&clipboard_announce.offer_id)
                .is_some()
        );

        worker
            .on_direct_event(
                1,
                DirectFileReceiveEvent::Revoke {
                    offer_id: offer.offer_id,
                },
            )
            .await;
        assert!(!worker.direct_pending.contains_key(&offer.offer_id));
        assert!(worker.pending_offer.is_some());
        assert!(worker.in_flight.contains_key(&clipboard_announce.offer_id));
        assert_eq!(
            worker.transfer_progress_active,
            Some(clipboard_announce.offer_id)
        );

        worker
            .on_direct_event(1, DirectFileReceiveEvent::Shutdown)
            .await;
        assert!(worker.direct_pending.is_empty());
        assert!(worker.direct_client.is_none());
        assert!(worker.pending_offer.is_some());
        assert!(worker.in_flight.contains_key(&clipboard_announce.offer_id));
        assert_eq!(
            worker.transfer_progress_active,
            Some(clipboard_announce.offer_id)
        );
    }

    #[tokio::test]
    async fn direct_download_export_is_independent_of_clipboard_state() {
        use limina_ipc::{BulkStreamRole, ControlConnection, Reply};
        use limina_proto::wire::{
            self as lw, BulkEntry, BulkEntryKind, BulkManifest, FileRangeChunk,
        };
        use tokio::io::AsyncWriteExt;

        async fn accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.expect("hello") > 0);
            assert!(matches!(
                serde_json::from_str::<limina_ipc::Command>(line.trim()),
                Ok(limina_ipc::Command::Hello { .. })
            ));
            connection
                .write_json_line(&Reply::ok("hello", None))
                .await
                .expect("hello reply");
            connection
        }
        async fn accept_fetch(
            listener: &mut limina_ipc::ControlListener,
        ) -> (lw::BulkFetchHeader, ControlConnection) {
            let mut connection = accept_hello(listener).await;
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.expect("command") > 0);
            let Some(limina_ipc::Command::OpenBulkStream {
                role:
                    BulkStreamRole::FetchFromPeer {
                        lane: 4, meta_cbor, ..
                    },
                ..
            }) = serde_json::from_str(line.trim()).ok()
            else {
                panic!("expected fetch bulk stream");
            };
            let header = lw::BulkFetchHeader::decode_meta(&meta_cbor).expect("header");
            connection
                .write_json_line(&Reply::ok("ready", None))
                .await
                .expect("bulk ready");
            (header, connection)
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("cache");
        let downloads_root = temp.path().join("Downloads").join("Limina");
        std::fs::create_dir_all(&downloads_root).expect("downloads");
        let offer_id = [0xe2; 16];
        let content = b"hello".to_vec();
        let manifest = BulkManifest {
            offer_id,
            entries: vec![BulkEntry {
                rel_path: "hello.txt".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 5,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let socket = temp.path().join("bridge-direct.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let server_manifest = manifest.clone();
        let server_content = content.clone();
        let server = tokio::spawn(async move {
            let (header, bulk) = accept_fetch(&mut listener).await;
            assert_eq!(header.mode, lw::BulkFetchMode::ManifestOnly);
            let encoded = lw::encode_manifest_only(&server_manifest, false).expect("manifest");
            let total_bytes = u64::from(encoded.uncompressed_len);
            let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, &header)
                .expect("reply");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            write.write_all(&reply).await.expect("reply");
            write.write_all(&encoded.bytes).await.expect("manifest");
            write.flush().await.expect("flush");

            let (header, bulk) = accept_fetch(&mut listener).await;
            let lw::BulkFetchMode::FileRange {
                file_index,
                start_offset,
            } = header.mode
            else {
                panic!("expected file range");
            };
            assert_eq!(file_index, 0);
            assert_eq!(start_offset, 0);
            let total_bytes = u64::try_from(server_content.len()).expect("len");
            let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, &header)
                .expect("reply");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            write.write_all(&reply).await.expect("reply");
            let digest = lw::blake3_digest(&server_content);
            let chunk = FileRangeChunk::from_data(&server_content, true, Some(digest), false)
                .expect("chunk");
            let bytes = lw::encode_file_range_chunk(&chunk).expect("chunk encode");
            write.write_all(&bytes).await.expect("chunk");
            write.flush().await.expect("flush");
        });

        let (mut worker, _backend_rx, mut main_rx) = test_worker(true);
        worker.direct_generation = 3;
        worker.direct_client = Some(DirectFileClient::connect(&socket, "test"));
        worker.direct_cache_root = Some(cache_root.clone());
        worker.direct_downloads_root = Some(downloads_root.clone());
        worker.max_file_mib = 1;
        let clipboard_announce = file_announce([0xd3; 16], 64);
        let clipboard_inflight = dummy_fetch(OfferTier::ConfirmedFiles, clipboard_announce.origin);
        worker
            .in_flight
            .insert(clipboard_announce.offer_id, clipboard_inflight);
        worker.pending_offer = Some(PendingOffer {
            announce: clipboard_announce.clone(),
            _notice: None,
            acknowledged: true,
        });
        worker.transfer_progress_active = Some(clipboard_announce.offer_id);

        let offer = PendingDirectOffer {
            offer_id,
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            names: vec!["hello.txt".to_owned()],
        };
        worker.start_direct_download(3, offer);
        assert!(worker.direct_in_flight.contains_key(&offer_id));
        let (generation, done_offer, result) =
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let event = main_rx.recv().await.expect("main event");
                    if let MainEvent::DirectDone {
                        generation,
                        offer_id,
                        result,
                    } = event
                    {
                        break (generation, offer_id, result);
                    }
                }
            })
            .await
            .expect("direct done event");
        server.await.expect("server task");
        assert_eq!(generation, 3);
        assert_eq!(done_offer, offer_id);
        let report = result.expect("export");
        assert_eq!(report.total_bytes, 5);
        assert_eq!(
            std::fs::read(downloads_root.join("hello.txt")).expect("exported"),
            content
        );
        assert!(!cache::offer_dir(&cache_root, &offer_id).exists());
        assert!(worker.pending_offer.is_some());
        assert!(worker.in_flight.contains_key(&clipboard_announce.offer_id));
        assert_eq!(
            worker.transfer_progress_active,
            Some(clipboard_announce.offer_id)
        );
        worker.on_direct_done(3, offer_id, Ok(report));
        assert!(worker.direct_in_flight.is_empty());
    }
    #[tokio::test]
    async fn direct_oversized_offer_declines_before_accept() {
        use limina_ipc::{Command, Reply};

        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("bridge-decline.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let offer_id = [0xe3; 16];
        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert!(connection.read_line(&mut line).await.expect("hello") > 0);
            assert!(matches!(
                serde_json::from_str::<Command>(line.trim()),
                Ok(Command::Hello { .. })
            ));
            connection
                .write_json_line(&Reply::ok("hello", None))
                .await
                .expect("hello reply");
            line.clear();
            assert!(connection.read_line(&mut line).await.expect("command") > 0);
            let Some(Command::RespondDirectFileOffer {
                offer_id: got,
                accepted,
                reason,
            }) = serde_json::from_str::<Command>(line.trim()).ok()
            else {
                panic!("expected respond direct offer");
            };
            assert_eq!(got, offer_id);
            assert!(
                !accepted,
                "oversized offer must be declined before acceptance"
            );
            assert!(
                reason
                    .as_deref()
                    .is_some_and(|text| text.contains("File is too large")),
                "missing oversize reason: {reason:?}"
            );
            connection
                .write_json_line(&Reply::ok("declined", None))
                .await
                .expect("decline reply");
        });
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        worker.max_file_mib = 1;
        worker.direct_generation = 4;
        worker.direct_client = Some(DirectFileClient::connect(&socket, "test"));
        let clipboard_offer = file_announce([0xd4; 16], 64);
        worker.pending_offer = Some(PendingOffer {
            announce: clipboard_offer.clone(),
            _notice: None,
            acknowledged: true,
        });
        let offer = PendingDirectOffer {
            offer_id,
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 2 * 1024 * 1024,
            skipped_symlinks: 0,
            names: vec!["big.bin".to_owned()],
        };
        worker.on_direct_offer(offer);
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server timeout")
            .expect("server task");
        assert!(!worker.direct_pending.contains_key(&offer_id));
        assert!(
            worker.pending_offer.is_some(),
            "clipboard state must stay untouched"
        );
    }

    #[tokio::test]
    async fn direct_response_failure_restores_pending_offer_from_status() {
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        let offer = PendingDirectOffer {
            offer_id: [0xe4; 16],
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 4,
            skipped_symlinks: 0,
            names: vec!["direct.txt".to_owned()],
        };
        let mut status = worker.status.as_deref().cloned().expect("status");
        status.pending_direct_offers = vec![offer.clone()];
        worker.status = Some(Arc::new(status));
        worker.direct_generation = 5;
        worker.direct_pending.clear();
        worker.on_direct_respond_failed(4, offer.offer_id, "stale".to_owned());
        assert!(
            worker.direct_pending.is_empty(),
            "stale generation must be ignored"
        );
        worker.on_direct_respond_failed(5, offer.offer_id, "busy".to_owned());
        assert!(
            worker.direct_pending.contains_key(&offer.offer_id),
            "pending offer must be restored when still present in status"
        );
    }

    #[tokio::test]
    async fn direct_cancel_does_not_delete_staging_during_export() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("cache");
        let downloads_root = temp.path().join("downloads");
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        worker.direct_cache_root = Some(cache_root.clone());
        worker.direct_downloads_root = Some(downloads_root.clone());
        let offer_id = [0xe5; 16];
        let staged = cache::offer_dir(&cache_root, &offer_id);
        std::fs::create_dir_all(&staged).expect("staged dir");
        std::fs::write(staged.join("part.bin"), b"part").expect("staged file");
        let cancel = Arc::new(AtomicBool::new(false));
        let export_phase = Arc::new(AtomicBool::new(true));
        worker.direct_in_flight.insert(
            offer_id,
            DirectInFlight {
                handle: tokio::spawn(async {
                    std::future::pending::<()>().await;
                }),
                peer_name: "Desk".to_owned(),
                entries: 1,
                downloads_root,
                transfer_id: Some([0x55; 16]),
                percent: 50,
                bytes_per_second: None,
                rate: TransferRate::default(),
                notice: None,
                cancel: Arc::clone(&cancel),
                export_phase: Arc::clone(&export_phase),
            },
        );
        worker.on_direct_cancel(offer_id);
        assert!(cancel.load(Ordering::Acquire));
        assert!(
            staged.exists(),
            "worker must not delete staging while blocking export may read it"
        );

        let offer_id = [0xe6; 16];
        let staged = cache::offer_dir(&cache_root, &offer_id);
        std::fs::create_dir_all(&staged).expect("staged dir");
        std::fs::write(staged.join("part.bin"), b"part").expect("staged file");
        let cancel = Arc::new(AtomicBool::new(false));
        let export_phase = Arc::new(AtomicBool::new(false));
        worker.direct_in_flight.insert(
            offer_id,
            DirectInFlight {
                handle: tokio::spawn(async {
                    std::future::pending::<()>().await;
                }),
                peer_name: "Desk".to_owned(),
                entries: 1,
                downloads_root: temp.path().join("downloads2"),
                transfer_id: None,
                percent: 0,
                bytes_per_second: None,
                rate: TransferRate::default(),
                notice: None,
                cancel: Arc::clone(&cancel),
                export_phase,
            },
        );
        worker.on_direct_cancel(offer_id);
        assert!(cancel.load(Ordering::Acquire));
        assert!(
            !staged.exists(),
            "non-export cancellation must clean staging"
        );
    }

    #[tokio::test]
    async fn direct_download_granted_oversized_cleans_staging_and_errors() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("cache");
        let downloads_root = temp.path().join("downloads");
        let (mut worker, _backend_rx, _main_rx) = test_worker(true);
        worker.max_file_mib = 1;
        worker.direct_generation = 7;
        worker.direct_client = Some(DirectFileClient::connect(
            &temp.path().join("unused.sock"),
            "test",
        ));
        worker.direct_cache_root = Some(cache_root.clone());
        worker.direct_downloads_root = Some(downloads_root);
        let offer_id = [0xe7; 16];
        let staged = cache::offer_dir(&cache_root, &offer_id);
        std::fs::create_dir_all(&staged).expect("staged dir");
        std::fs::write(staged.join("part.bin"), b"part").expect("staged file");
        let offer = PendingDirectOffer {
            offer_id,
            peer_id: PeerId([0x22; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 2 * 1024 * 1024,
            skipped_symlinks: 0,
            names: vec!["big.bin".to_owned()],
        };
        worker.start_direct_download(7, offer);
        assert!(!worker.direct_in_flight.contains_key(&offer_id));
        assert!(!staged.exists(), "oversized grant must clean staged data");
    }
}
