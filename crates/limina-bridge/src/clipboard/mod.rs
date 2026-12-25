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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use limina_clipboard::cache;
use limina_clipboard::file_transfer::{
    LocalFileOffer, capture_files, plain_text_matches_file_names, plain_text_matches_files,
    receive_offer, serve_lane4_request,
};
use limina_clipboard::ipc_client::ClipboardClient;
use limina_clipboard::loop_guard::{ContentFingerprints, LoopGuard};
use limina_clipboard::pending;
use limina_clipboard::policy::{
    AnnounceMeta, ClipboardKind, build_announce, normalize_html_bytes,
    normalize_local_image_to_png, normalize_plain_bytes, representation_hash, rich_content_hash,
};
use limina_clipboard::sync_engine::{
    FocusTick, OfferContext, OfferTier, SyncActionKind, SyncEngine, local_holds_focus,
};
use limina_ipc::{ClipboardEvent, Status};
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
const TICK: Duration = Duration::from_millis(25);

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
            let runtime = match tokio::runtime::Builder::new_current_thread()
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
    started_at: Instant,
    notified: bool,
    notice: Option<notify::ProgressNotice>,
}

fn progress_notice_due(started_at: Instant, now: Instant, notified: bool) -> bool {
    !notified && now.saturating_duration_since(started_at) >= Duration::from_secs(1)
}

struct FetchDone {
    announce: ClipboardAnnounce,
    tier: OfferTier,
    generation: u64,
    result: Result<RemoteData, String>,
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

struct Worker {
    socket: PathBuf,
    main_tx: mpsc::Sender<MainEvent>,
    backend_tx: mpsc::Sender<BackendCommand>,
    connected: Option<Connected>,
    next_connect: Instant,
    prev_status: Option<Status>,
    status: Option<Status>,
    local_peer: Option<PeerId>,
    mode: ClipboardMode,
    enabled: bool,
    auto_file_mib: u32,
    max_file_mib: u32,
    sync: SyncEngine,
    guard: LoopGuard,
    local_seq: u64,
    local: Option<Arc<LocalSnapshot>>,
    active_files: Option<ActiveFileClipboard>,
    pending_announces: HashMap<PeerId, (u64, ClipboardAnnounce)>,
    pending_offer: Option<PendingOffer>,
    accepted_offers: HashMap<[u8; 16], ClipboardAnnounce>,
    stale_pending_checked: bool,
    cache_maintained: bool,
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
        active_files: None,
        pending_announces: HashMap::new(),
        pending_offer: None,
        accepted_offers: HashMap::new(),
        stale_pending_checked: false,
        cache_maintained: false,
        in_flight: HashMap::new(),
        latest_remote_seqs: HashMap::new(),
        local_generation: 0,
        backend_enabled: false,
        last_connect_error: None,
    };
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            Some(input) = backend_rx.recv() => {
                let _ = main_tx.send(MainEvent::Input(input)).await;
            }
            Some(event) = main_rx.recv() => {
                match event {
                    MainEvent::Fetch(done) => worker.on_fetch_done(*done).await,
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
                    MainEvent::Disconnected => worker.on_disconnected(),
                }
            }
        }
        worker.on_tick().await;
    }
}

impl Worker {
    fn on_disconnected(&mut self) {
        if let Some(connected) = self.connected.take() {
            connected.abort();
        }
        self.local = None;
        self.active_files = None;
        self.cancel_all_fetches();
        self.pending_announces.clear();
        self.pending_offer = None;
        self.accepted_offers.clear();
        self.stale_pending_checked = false;
        self.latest_remote_seqs.clear();
        self.backend_enabled = false;
        let _ = self.backend_tx.try_send(BackendCommand::SetEnabled(false));
        self.prev_status = None;
        self.status = None;
        self.local_peer = None;
        self.next_connect = Instant::now() + RECONNECT_DELAY;
    }

    fn cancel_all_fetches(&mut self) {
        let cache_root = cache::default_cache_root();
        for (offer_id, inflight) in self.in_flight.drain() {
            inflight.handle.abort();
            if inflight.tier == OfferTier::Files
                && let Some(root) = cache_root.as_deref()
            {
                let _ = cache::remove_offer_parts_in(root, &offer_id);
            }
        }
    }

    fn cancel_non_inline(&mut self) {
        let mut keep = Vec::new();
        let cache_root = cache::default_cache_root();
        for (offer_id, inflight) in self.in_flight.drain() {
            if inflight.tier == OfferTier::Inline {
                keep.push((offer_id, inflight));
            } else {
                inflight.handle.abort();
                if let Some(root) = cache_root.as_deref() {
                    let _ = cache::remove_offer_parts_in(root, &offer_id);
                }
            }
        }
        for (offer_id, inflight) in keep {
            self.in_flight.insert(offer_id, inflight);
        }
    }

    async fn on_status(&mut self, status: Status) {
        let now = Instant::now();
        let tick_value = self
            .sync
            .update_status(self.prev_status.as_ref(), &status, now);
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
        if let Some(pending) = self.pending_offer.as_mut() {
            match status_pending.as_ref() {
                Some(view) if view.offer_id == pending.announce.offer_id => {
                    pending.acknowledged = true;
                }
                Some(_) => self.pending_offer = None,
                None if pending.acknowledged => self.pending_offer = None,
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
        }
        if !self.enabled {
            self.local = None;
            self.active_files = None;
            self.cancel_all_fetches();
            self.pending_announces.clear();
            self.pending_offer = None;
            self.accepted_offers.clear();
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::remove_all_parts_in(&root);
            }
        }
        self.evaluate_pending().await;
    }

    async fn clear_pending_offer(&mut self) {
        if self.pending_offer.take().is_none() {
            return;
        }
        if let Some(client) = self.client() {
            let _ = client.pending_offer(None).await;
        }
    }

    async fn request_accept_offer(&mut self, offer_id: [u8; 16]) {
        if let Some(pending) = self.pending_offer.as_ref()
            && pending.announce.offer_id == offer_id
        {
            self.accepted_offers
                .insert(offer_id, pending.announce.clone());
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
        self.accepted_offers.remove(&offer_id);
        if let Some(client) = self.client() {
            let _ = client.decline_offer(Some(offer_id)).await;
        }
    }

    async fn on_offer_accepted(&mut self, offer_id: [u8; 16]) {
        let announce = self.accepted_offers.remove(&offer_id).or_else(|| {
            self.pending_offer
                .take()
                .filter(|pending| pending.announce.offer_id == offer_id)
                .map(|pending| pending.announce)
        });
        if self
            .pending_offer
            .as_ref()
            .is_some_and(|pending| pending.announce.offer_id == offer_id)
        {
            self.pending_offer = None;
        }
        let Some(announce) = announce else {
            return;
        };
        self.pending_announces.remove(&announce.origin);
        if !self.enabled || self.in_flight.contains_key(&offer_id) {
            return;
        }
        if let Some(client) = self.client() {
            self.spawn_fetch(client, announce, OfferTier::Files);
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
    }

    fn spawn_fetch(
        &mut self,
        client: ClipboardClient,
        announce: ClipboardAnnounce,
        tier: OfferTier,
    ) {
        let tx = self.main_tx.clone();
        let announce_for_task = announce.clone();
        let generation = self.local_generation;
        let origin = announce.origin;
        let offer_id = announce.offer_id;
        let handle = tokio::spawn(async move {
            let result = fetch_remote(&client, &announce_for_task).await;
            let _ = tx
                .send(MainEvent::Fetch(Box::new(FetchDone {
                    announce: announce_for_task,
                    tier,
                    generation,
                    result,
                })))
                .await;
        });
        self.in_flight.insert(
            offer_id,
            InFlightFetch {
                handle,
                tier,
                origin,
                started_at: Instant::now(),
                notified: false,
                notice: None,
            },
        );
    }

    async fn on_tick(&mut self) {
        let now = Instant::now();
        if self.connected.is_none() && now >= self.next_connect {
            self.next_connect = now + RECONNECT_DELAY;
            self.try_connect().await;
        }
        if let Some(status) = self.status.as_ref() {
            let polled = self.sync.poll(status, now);
            if polled == FocusTick::Cancelled {
                self.cancel_non_inline();
            }
        }
        if self.enabled {
            self.evaluate_pending().await;
        }
        let due: Vec<[u8; 16]> = self
            .in_flight
            .iter()
            .filter(|(_, inflight)| {
                inflight.tier == OfferTier::Files
                    && progress_notice_due(inflight.started_at, now, inflight.notified)
            })
            .map(|(offer_id, _)| *offer_id)
            .collect();
        for offer_id in due {
            if let Some(inflight) = self.in_flight.get_mut(&offer_id) {
                inflight.notified = true;
                let tx = self.main_tx.clone();
                inflight.notice = Some(notify::spawn(
                    "Receiving files".to_owned(),
                    "Limina is receiving clipboard files".to_owned(),
                    move || {
                        let _ = tx.try_send(MainEvent::CancelOffer(offer_id));
                    },
                ));
            }
        }
    }

    async fn on_cancel_offer(&mut self, offer_id: [u8; 16]) {
        let Some(inflight) = self.in_flight.remove(&offer_id) else {
            return;
        };
        inflight.handle.abort();
        self.pending_announces
            .retain(|_, (_, announce)| announce.offer_id != offer_id);
        if let Some(root) = cache::default_cache_root() {
            let _ = cache::remove_offer_parts_in(&root, &offer_id);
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

    async fn on_backend_input(&mut self, input: BackendInput) {
        match input {
            BackendInput::Sensitive => {
                self.active_files = None;
                self.local_generation = self.local_generation.wrapping_add(1);
                self.cancel_all_fetches();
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
            let Ok(png) = normalize_local_image_to_png(&mime, bytes) else {
                self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                    .await;
                return;
            };
            let Ok(fp) = ContentFingerprints::image_png(&png) else {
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
        self.cancel_all_fetches();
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
                    self.local = Some(snapshot);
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
                if self.pending_offer.as_ref().is_some_and(|pending| {
                    pending.announce.origin == announce.origin
                        && pending.announce.offer_id != announce.offer_id
                }) {
                    self.pending_offer = None;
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
                    .filter(|(_, inflight)| inflight.origin == announce.origin)
                    .map(|(offer_id, _)| *offer_id)
                    .collect();
                for offer_id in stale {
                    if let Some(inflight) = self.in_flight.remove(&offer_id) {
                        inflight.handle.abort();
                        if inflight.tier == OfferTier::Files
                            && let Some(root) = cache::default_cache_root()
                        {
                            let _ = cache::remove_offer_parts_in(&root, &offer_id);
                        }
                    }
                }
                self.pending_announces
                    .insert(announce.origin, (announce.seq, announce));
                self.evaluate_pending().await;
            }
            ClipboardEvent::RemoteRevoke { revoke } => {
                let mut matched = false;
                if self.pending_offer.as_ref().is_some_and(|pending| {
                    pending.announce.origin == revoke.origin
                        && pending.announce.offer_id == revoke.offer_id
                }) {
                    self.pending_offer = None;
                    matched = true;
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
                ..
            } => self.spawn_serve(transfer_id, offer_id, lane, meta_cbor),
            ClipboardEvent::OfferAccepted { offer_id } => self.on_offer_accepted(offer_id).await,
            ClipboardEvent::OfferDeclined { offer_id } => self.on_offer_declined(offer_id).await,
            ClipboardEvent::TransferCancelled { .. } => {}
            ClipboardEvent::Shutdown => self.on_disconnected(),
        }
    }

    fn spawn_serve(&self, transfer_id: [u8; 16], offer_id: [u8; 16], lane: u8, meta_cbor: Vec<u8>) {
        if lane != 3 && lane != 4 {
            return;
        }
        let Some(client) = self.client() else {
            return;
        };
        let snapshot = self.local.clone();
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
                    serve_lane4_request(&client, transfer_id, &meta_cbor, local, false).await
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
                continue;
            }
            let context = OfferContext {
                now: Instant::now(),
                status: &status,
                connected_peers,
                mode: self.mode,
                auto_file_mib: self.auto_file_mib,
            };
            let Some(action) = self
                .sync
                .consider_offer(&announce, &context, &self.guard, None)
            else {
                continue;
            };
            if action.kind == SyncActionKind::Confirm {
                let Some(view) = pending::view_for_announce(&announce, &status) else {
                    continue;
                };
                self.pending_announces.remove(&announce.origin);
                self.pending_offer = None;
                if let Ok(reply) = client.pending_offer(Some(view.clone())).await {
                    if !reply.ok {
                        eprintln!(
                            "limina-bridge: pending clipboard offer rejected: {}",
                            reply.message
                        );
                        continue;
                    }
                    let tx = self.main_tx.clone();
                    let offer_id = announce.offer_id;
                    let accept_tx = tx.clone();
                    let decline_tx = tx;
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
                    self.accepted_offers.remove(&announce.offer_id);
                    self.stale_pending_checked = true;
                    self.pending_offer = Some(PendingOffer {
                        announce,
                        _notice: Some(notice),
                        acknowledged: false,
                    });
                }
                continue;
            }
            if action.kind != SyncActionKind::Fetch {
                continue;
            }
            self.pending_announces.remove(&announce.origin);
            if self.in_flight.contains_key(&announce.offer_id) {
                continue;
            }
            if action.tier != OfferTier::Inline && !local_holds_focus(&status) {
                continue;
            }
            self.spawn_fetch(client.clone(), announce, action.tier);
        }
        self.pending_announces
            .retain(|_, (_, announce)| !self.sync.consumed().contains(announce.offer_id));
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
        let Ok(offer) = capture_files(offer_id, &paths, max_bytes) else {
            self.active_files = None;
            self.withdraw_local(ClipboardRevokeReason::PolicyChanged)
                .await;
            self.guard.demote_active(now);
            return;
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
        self.cancel_all_fetches();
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
                    self.local = Some(snapshot);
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
        if self.in_flight.remove(&done.announce.offer_id).is_none() {
            return;
        }
        if !self.enabled || done.generation != self.local_generation {
            return;
        }
        if self
            .latest_remote_seqs
            .get(&done.announce.origin)
            .is_some_and(|seq| done.announce.seq < *seq)
        {
            return;
        }
        let data = match done.result {
            Ok(data) => data,
            Err(err) => {
                if done.tier == OfferTier::Files {
                    if let Some(root) = cache::default_cache_root() {
                        let _ = cache::remove_offer_parts_in(&root, &done.announce.offer_id);
                    }
                    notify::notify_ready("File receive failed".to_owned(), err.clone());
                }
                eprintln!("limina-bridge: remote clipboard fetch failed: {err}");
                return;
            }
        };
        if done.tier != OfferTier::Inline && !self.status.as_ref().is_some_and(local_holds_focus) {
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
            ContentFingerprints::image_png(png.as_slice())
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
        if done.tier == OfferTier::Files {
            if let Some(root) = cache::default_cache_root() {
                let _ = cache::enforce_quota(
                    &root,
                    cache::cache_quota_bytes(self.max_file_mib),
                    Some(&done.announce.offer_id),
                );
            }
            let body = done
                .announce
                .file_summary
                .map(|summary| {
                    format!(
                        "{} items, {}",
                        summary.entries,
                        pending::format_size(summary.total_bytes)
                    )
                })
                .unwrap_or_default();
            notify::notify_ready("Files ready to paste".to_owned(), body);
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
    }
}

async fn fetch_remote(
    client: &ClipboardClient,
    announce: &ClipboardAnnounce,
) -> Result<RemoteData, String> {
    if announce.has_image() {
        let bytes = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                IMAGE_PNG_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| err.to_string())?;
        let png = normalize_local_image_to_png(IMAGE_PNG_MIME, bytes.to_vec())
            .map_err(|err| err.to_owned())?;
        if png.len() as u64 != announce.total_bytes
            || representation_hash(&png) != announce.content_hash
        {
            return Err("remote image verification failed".to_owned());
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
            .map_err(|err| err.to_string())?;
        let plain_raw = client
            .fetch_lane3(
                announce.origin,
                announce.offer_id,
                TEXT_PLAIN_MIME,
                announce.total_bytes,
            )
            .await
            .map_err(|err| err.to_string())?;
        let html = normalize_html_bytes(&html_raw).map_err(|err| err.to_owned())?;
        let plain = normalize_plain_bytes(&plain_raw).map_err(|err| err.to_owned())?;
        if html.len().saturating_add(plain.len()) as u64 != announce.total_bytes
            || rich_content_hash(&html, &plain) != announce.content_hash
        {
            return Err("remote rich text verification failed".to_owned());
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
            .map_err(|err| err.to_string())?;
        let plain = normalize_plain_bytes(&raw).map_err(|err| err.to_owned())?;
        if plain.len() as u64 != announce.total_bytes
            || representation_hash(&plain) != announce.content_hash
        {
            return Err("remote text verification failed".to_owned());
        }
        Ok(RemoteData {
            html: None,
            plain: Some(Zeroizing::new(plain)),
            png: None,
            files: Vec::new(),
            files_fingerprint: None,
        })
    } else if announce.has_files() {
        let root = cache::default_cache_root().ok_or("clipboard cache root unavailable")?;
        let received = receive_offer(
            client,
            &root,
            announce.origin,
            announce.offer_id,
            announce.total_bytes,
            announce.total_bytes,
        )
        .await
        .map_err(|err| err.to_string())?;
        let entries: Vec<(String, u64)> = received
            .manifest
            .entries
            .iter()
            .filter(|entry| entry.entry_kind == lw::BulkEntryKind::File)
            .map(|entry| (entry.rel_path.clone(), entry.size))
            .collect();
        let fingerprint = ContentFingerprints::files(&entries).map_err(|err| err.to_owned())?;
        Ok(RemoteData {
            html: None,
            plain: None,
            png: None,
            files: received.paths,
            files_fingerprint: Some(fingerprint),
        })
    } else {
        Err("unsupported remote clipboard representation".to_owned())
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
    fn progress_notice_due_after_one_second_only() {
        let start = Instant::now();
        assert!(!progress_notice_due(
            start,
            start + Duration::from_millis(999),
            false
        ));
        assert!(progress_notice_due(
            start,
            start + Duration::from_secs(1),
            false
        ));
        assert!(!progress_notice_due(
            start,
            start + Duration::from_secs(2),
            true
        ));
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
}
