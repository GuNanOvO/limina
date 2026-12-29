//! Wayland data-control clipboard backend using real in-memory payloads.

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
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll as TaskPoll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use limina_clipboard::cache;
use limina_clipboard::file_transfer::{
    FileListRejection, classify_file_paths, encode_gnome_copied_files, encode_uri_list,
};
use limina_clipboard::policy::{ClipboardClassification, classify_formats};
use limina_proto::{
    GNOME_COPIED_FILES_MIME, IMAGE_PNG_MIME, LIMINA_ORIGIN_MIME, TEXT_HTML_MIME, TEXT_PLAIN_MIME,
    URI_LIST_MIME,
};
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::reexports::calloop::{
    EventSource, Poll, PostAction, Readiness, Token, TokenFactory,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use tokio::sync::mpsc;
use wayland_client::event_created_child;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};
use zeroize::Zeroizing;

use super::{BackendCommand, BackendInput, LocalCapture, RemotePayload, origin_bytes};

type ExtManager = ext_data_control_manager_v1::ExtDataControlManagerV1;
type ExtDevice = ext_data_control_device_v1::ExtDataControlDeviceV1;
type ExtSource = ext_data_control_source_v1::ExtDataControlSourceV1;
type ExtOffer = ext_data_control_offer_v1::ExtDataControlOfferV1;
type WlrManager = zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
type WlrDevice = zwlr_data_control_device_v1::ZwlrDataControlDeviceV1;
type WlrSource = zwlr_data_control_source_v1::ZwlrDataControlSourceV1;
type WlrOffer = zwlr_data_control_offer_v1::ZwlrDataControlOfferV1;

const DEBOUNCE: Duration = Duration::from_millis(35);
const FILE_DEBOUNCE: Duration = Duration::from_millis(10);
const MAX_FILE_LIST_READ: usize = 4 * 1024 * 1024;
const MAX_OFFERS: usize = 32;
const MAX_MIMES: usize = 512;
const MAX_MIME_LEN: usize = 256;
const MAX_IMAGE_READ: usize = 64 * 1024 * 1024;
const MAX_TEXT_READ: usize = 8 * 1024 * 1024;
const PIPE_READ_TIMEOUT: Duration = Duration::from_secs(6);
const DIRECT_WRITE_LIMIT: usize = 16 * 1024;
const ECHO_WINDOW: Duration = Duration::from_millis(400);

#[derive(Clone)]
enum ManagerHandle {
    Ext(ExtManager),
    Wlr(WlrManager),
}

#[derive(Clone)]
enum DeviceHandle {
    Ext(ExtDevice),
    Wlr(WlrDevice),
}

enum SourceHandle {
    Ext(ExtSource),
    Wlr(WlrSource),
}

impl SourceHandle {
    fn id(&self) -> wayland_client::backend::ObjectId {
        match self {
            Self::Ext(source) => source.id(),
            Self::Wlr(source) => source.id(),
        }
    }

    fn offer(&self, mime: &str) {
        match self {
            Self::Ext(source) => source.offer(mime.to_owned()),
            Self::Wlr(source) => source.offer(mime.to_owned()),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

enum OfferHandle {
    Ext(ExtOffer),
    Wlr(WlrOffer),
}

impl OfferHandle {
    fn id(&self) -> wayland_client::backend::ObjectId {
        match self {
            Self::Ext(offer) => offer.id(),
            Self::Wlr(offer) => offer.id(),
        }
    }

    fn receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        match self {
            Self::Ext(offer) => offer.receive(mime.to_owned(), fd),
            Self::Wlr(offer) => offer.receive(mime.to_owned(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

impl DeviceHandle {
    fn set_selection(&self, source: &SourceHandle) {
        match (self, source) {
            (Self::Ext(device), SourceHandle::Ext(source)) => {
                device.set_selection(Some(source));
            }
            (Self::Wlr(device), SourceHandle::Wlr(source)) => {
                device.set_selection(Some(source));
            }
            _ => {}
        }
    }
}

impl ManagerHandle {
    fn create_source(&self, qh: &QueueHandle<WaylandState>) -> SourceHandle {
        match self {
            Self::Ext(manager) => SourceHandle::Ext(manager.create_data_source(qh, ())),
            Self::Wlr(manager) => SourceHandle::Wlr(manager.create_data_source(qh, ())),
        }
    }
}

struct PublishedPayload {
    plain: Option<Arc<Zeroizing<Vec<u8>>>>,
    html: Option<Arc<Zeroizing<Vec<u8>>>>,
    png: Option<Arc<Zeroizing<Vec<u8>>>>,
    uri_list: Option<Arc<Zeroizing<Vec<u8>>>>,
    gnome_files: Option<Arc<Zeroizing<Vec<u8>>>>,
}

struct RemoteSource {
    source: SourceHandle,
    payload: Arc<PublishedPayload>,
    origin: [u8; 24],
}

struct PendingLocal {
    offer: OfferHandle,
    mimes: Vec<String>,
    deadline: Instant,
    generation: u64,
}

struct CaptureResult {
    generation: u64,
    outcome: BackendInput,
}

struct PingWaker(calloop::ping::Ping);

impl Wake for PingWaker {
    fn wake(self: Arc<Self>) {
        self.0.ping();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.ping();
    }
}

/// Bridges the async backend command receiver into calloop without polling.
pub(super) struct CommandSource<'a> {
    receiver: &'a mut mpsc::Receiver<BackendCommand>,
    ping_source: calloop::ping::PingSource,
    ping: calloop::ping::Ping,
    waker: Waker,
    pending: VecDeque<BackendCommand>,
}

impl<'a> CommandSource<'a> {
    pub(super) fn new(receiver: &'a mut mpsc::Receiver<BackendCommand>) -> Result<Self, String> {
        let (ping, ping_source) =
            calloop::ping::make_ping().map_err(|err| format!("event loop wakeup failed: {err}"))?;
        let waker = Waker::from(Arc::new(PingWaker(ping.clone())));
        Ok(Self {
            receiver,
            ping_source,
            ping,
            waker,
            pending: VecDeque::new(),
        })
    }

    fn pump(&mut self) {
        let mut cx = Context::from_waker(&self.waker);
        while let TaskPoll::Ready(Some(command)) = self.receiver.poll_recv(&mut cx) {
            self.pending.push_back(command);
        }
    }
}

impl EventSource for CommandSource<'_> {
    type Event = BackendCommand;
    type Metadata = ();
    type Ret = ();
    type Error = Box<dyn std::error::Error + Send + Sync>;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        self.ping_source
            .process_events(readiness, token, |(), &mut ()| {})
            .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?;
        self.pump();
        while let Some(command) = self.pending.pop_front() {
            callback(command, &mut ());
        }
        Ok(PostAction::Continue)
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.ping_source.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.ping_source.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.ping_source.unregister(poll)
    }

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        self.pump();
        if !self.pending.is_empty() {
            self.ping.ping();
        }
        Ok(None)
    }
}

struct WaylandState {
    connection: Connection,
    qh: QueueHandle<WaylandState>,
    manager: ManagerHandle,
    device: DeviceHandle,
    input_tx: mpsc::Sender<BackendInput>,
    capture_tx: calloop::channel::Sender<CaptureResult>,
    offers: HashMap<wayland_client::backend::ObjectId, (OfferHandle, Vec<String>)>,
    offer_order: VecDeque<wayland_client::backend::ObjectId>,
    pending_local: Option<PendingLocal>,
    pending_clear: Option<Instant>,
    capture_offer: Option<OfferHandle>,
    capture_is_files: bool,
    generation: u64,
    remote: Option<RemoteSource>,
    self_echo_until: Option<Instant>,
    stopping: bool,
    enabled: bool,
}

pub(super) fn run(
    command_rx: &mut mpsc::Receiver<BackendCommand>,
    input_tx: mpsc::Sender<BackendInput>,
) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|err| format!("cannot connect to Wayland display: {err}"))?;
    let (globals, queue) = registry_queue_init::<WaylandState>(&connection)
        .map_err(|err| format!("Wayland registry failed: {err}"))?;
    let qh = queue.handle();
    let seat = globals
        .bind::<WlSeat, WaylandState, ()>(&qh, 1..=1, ())
        .map_err(|err| format!("wl_seat unavailable: {err}"))?;
    let manager = if let Ok(manager) = globals.bind::<ExtManager, WaylandState, ()>(&qh, 1..=1, ())
    {
        ManagerHandle::Ext(manager)
    } else if let Ok(manager) = globals.bind::<WlrManager, WaylandState, ()>(&qh, 1..=2, ()) {
        ManagerHandle::Wlr(manager)
    } else {
        return Err("no ext_data_control_manager_v1 or zwlr_data_control_manager_v1".to_owned());
    };
    let device = match &manager {
        ManagerHandle::Ext(manager) => DeviceHandle::Ext(manager.get_data_device(&seat, &qh, ())),
        ManagerHandle::Wlr(manager) => DeviceHandle::Wlr(manager.get_data_device(&seat, &qh, ())),
    };
    println!(
        "limina-bridge: clipboard via {}",
        match &manager {
            ManagerHandle::Ext(_) => "ext_data_control_manager_v1",
            ManagerHandle::Wlr(_) => "zwlr_data_control_manager_v1",
        }
    );
    let mut event_loop: calloop::EventLoop<WaylandState> =
        calloop::EventLoop::try_new().map_err(|err| format!("event loop failed: {err}"))?;
    let loop_handle = event_loop.handle();
    WaylandSource::new(connection.clone(), queue)
        .insert(loop_handle.clone())
        .map_err(|err| format!("Wayland source failed: {}", err.error))?;
    let (capture_tx, capture_channel) = calloop::channel::channel();
    let command_source = CommandSource::new(command_rx)?;
    let mut state = WaylandState {
        connection,
        qh,
        manager,
        device,
        input_tx,
        capture_tx,
        offers: HashMap::new(),
        offer_order: VecDeque::new(),
        pending_local: None,
        pending_clear: None,
        capture_offer: None,
        capture_is_files: false,
        generation: 0,
        remote: None,
        self_echo_until: None,
        stopping: false,
        enabled: false,
    };
    loop_handle
        .insert_source(capture_channel, |event, &mut (), state| {
            if let calloop::channel::Event::Msg(result) = event {
                state.on_capture_result(result);
            }
        })
        .map_err(|err| format!("Wayland capture channel failed: {err}"))?;
    loop_handle
        .insert_source(command_source, |command, &mut (), state| {
            state.on_command(command);
        })
        .map_err(|err| format!("Wayland command channel failed: {err}"))?;
    loop {
        state.tick(Instant::now());
        if state.stopping {
            return Ok(());
        }
        let now = Instant::now();
        let timeout = state
            .next_deadline(now)
            .map(|deadline| deadline.saturating_duration_since(now));
        if let Err(err) = event_loop.dispatch(timeout, &mut state) {
            return Err(format!("Wayland event loop failed: {err}"));
        }
        if state.stopping {
            return Ok(());
        }
        let _ = state.connection.flush();
    }
}

impl WaylandState {
    fn flush(&self) {
        let _ = self.connection.flush();
    }

    fn on_command(&mut self, command: BackendCommand) {
        match command {
            BackendCommand::Publish(payload) => {
                if self.enabled {
                    self.publish(payload);
                }
            }
            BackendCommand::SetEnabled(enabled) => {
                self.enabled = enabled;
                if !enabled {
                    self.generation = self.generation.saturating_add(1);
                    self.cancel_pending();
                }
            }
        }
    }

    fn next_deadline(&self, _now: Instant) -> Option<Instant> {
        let pending_local = if self.capture_offer.is_none() {
            self.pending_local.as_ref().map(|pending| pending.deadline)
        } else {
            None
        };
        match (self.pending_clear, pending_local) {
            (Some(clear), Some(local)) => Some(clear.min(local)),
            (clear, local) => clear.or(local),
        }
    }

    fn tick(&mut self, now: Instant) {
        if self.pending_clear.is_some_and(|deadline| now >= deadline) {
            self.pending_clear = None;
            self.drop_remote_source();
            let _ = self.input_tx.blocking_send(BackendInput::Ignored);
        }
        if self.capture_offer.is_none()
            && self
                .pending_local
                .as_ref()
                .is_some_and(|pending| now >= pending.deadline)
        {
            let Some(pending) = self.pending_local.take() else {
                return;
            };
            self.start_capture(pending);
        }
    }

    fn on_capture_result(&mut self, result: CaptureResult) {
        if result.generation == self.generation {
            if let Some(offer) = self.capture_offer.take() {
                offer.destroy();
            }
            self.capture_is_files = false;
            let _ = self.input_tx.blocking_send(result.outcome);
        }
    }

    fn on_data_offer(&mut self, offer: OfferHandle) {
        let id = offer.id();
        while self.offers.len() >= MAX_OFFERS {
            let Some(oldest) = self.offer_order.pop_front() else {
                break;
            };
            if let Some((old, _)) = self.offers.remove(&oldest) {
                old.destroy();
            }
        }
        self.offer_order.push_back(id.clone());
        self.offers.insert(id, (offer, Vec::new()));
    }

    fn on_offer_mime(&mut self, id: &wayland_client::backend::ObjectId, mime: &str) {
        let Some((_, mimes)) = self.offers.get_mut(id) else {
            return;
        };
        if mime.is_empty() || mime.len() > MAX_MIME_LEN || mimes.len() >= MAX_MIMES {
            return;
        }
        if !mimes.iter().any(|existing| existing == mime) {
            mimes.push(mime.to_owned());
        }
    }

    fn on_selection(&mut self, offer: Option<OfferHandle>) {
        if !self.enabled {
            if let Some(event_offer) = offer {
                let id = event_offer.id();
                if let Some((stored, _)) = self.offers.remove(&id) {
                    stored.destroy();
                } else {
                    event_offer.destroy();
                }
                self.offer_order.retain(|existing| existing != &id);
            }
            self.destroy_other_offers();
            self.cancel_pending();
            return;
        }
        let Some(event_offer) = offer else {
            if self.remote.is_some()
                && self
                    .self_echo_until
                    .is_some_and(|until| Instant::now() <= until)
            {
                return;
            }
            self.generation = self.generation.saturating_add(1);
            self.cancel_pending();
            self.pending_clear = Some(Instant::now() + DEBOUNCE);
            return;
        };
        self.pending_clear = None;
        let id = event_offer.id();
        let mimes = self
            .offers
            .remove(&id)
            .map(|(_, mimes)| mimes)
            .unwrap_or_default();
        self.offer_order.retain(|existing| existing != &id);
        self.destroy_other_offers();
        if mimes
            .iter()
            .any(|mime| mime.eq_ignore_ascii_case(LIMINA_ORIGIN_MIME))
        {
            event_offer.destroy();
            return;
        }
        if self.remote.is_some()
            && self
                .self_echo_until
                .is_some_and(|until| Instant::now() <= until)
            && mimes_match_remote(&mimes, &self.remote)
        {
            event_offer.destroy();
            return;
        }
        self.self_echo_until = None;
        let classification = classify_formats(&mimes, None);
        if self.capture_is_files
            && self.capture_offer.is_some()
            && classification != ClipboardClassification::Sensitive
        {
            self.drop_remote_source();
            if let Some(previous) = self.pending_local.replace(PendingLocal {
                offer: event_offer,
                mimes,
                deadline: Instant::now() + DEBOUNCE,
                generation: self.generation,
            }) {
                previous.offer.destroy();
            }
            return;
        }
        self.cancel_pending();
        self.drop_remote_source();
        self.generation = self.generation.saturating_add(1);
        let deadline = Instant::now()
            + if classification == ClipboardClassification::FilesCandidate {
                FILE_DEBOUNCE
            } else {
                DEBOUNCE
            };
        self.pending_local = Some(PendingLocal {
            offer: event_offer,
            mimes,
            deadline,
            generation: self.generation,
        });
    }

    fn on_primary_selection(&mut self, offer: Option<OfferHandle>) {
        if let Some(event_offer) = offer {
            let id = event_offer.id();
            if let Some((stored, _)) = self.offers.remove(&id) {
                stored.destroy();
            } else {
                event_offer.destroy();
            }
            self.offer_order.retain(|existing| existing != &id);
        }
    }

    fn destroy_other_offers(&mut self) {
        for (_, (offer, _)) in self.offers.drain() {
            offer.destroy();
        }
        self.offer_order.clear();
    }

    fn cancel_pending(&mut self) {
        self.pending_clear = None;
        if let Some(pending) = self.pending_local.take() {
            pending.offer.destroy();
        }
        if let Some(offer) = self.capture_offer.take() {
            offer.destroy();
        }
        self.capture_is_files = false;
        self.flush();
    }

    fn drop_remote_source(&mut self) {
        if let Some(remote) = self.remote.take() {
            remote.source.destroy();
            self.flush();
        }
        self.self_echo_until = None;
    }

    fn publish(&mut self, payload: RemotePayload) {
        if !self.enabled {
            return;
        }
        self.generation = self.generation.saturating_add(1);
        self.cancel_pending();
        let uri_list = (!payload.files.is_empty())
            .then(|| Arc::new(Zeroizing::new(encode_uri_list(&payload.files))));
        let gnome_files = (!payload.files.is_empty())
            .then(|| Arc::new(Zeroizing::new(encode_gnome_copied_files(&payload.files))));
        let published = Arc::new(PublishedPayload {
            plain: payload.plain.map(Arc::new),
            html: payload.html.map(Arc::new),
            png: payload.png.map(Arc::new),
            uri_list,
            gnome_files,
        });
        let origin = origin_bytes(payload.origin, payload.seq);
        let source = self.manager.create_source(&self.qh);
        let mut offered = Vec::new();
        let mut add = |mime: &str| {
            source.offer(mime);
            offered.push(mime.to_owned());
        };
        if published.plain.is_some() {
            add(TEXT_PLAIN_MIME);
            add("UTF8_STRING");
            add("text/plain");
        }
        if published.html.is_some() {
            add(TEXT_HTML_MIME);
            add("text/html");
        }
        if published.png.is_some() {
            add(IMAGE_PNG_MIME);
        }
        if published.uri_list.is_some() {
            add(URI_LIST_MIME);
            add(GNOME_COPIED_FILES_MIME);
        }
        add(LIMINA_ORIGIN_MIME);
        self.device.set_selection(&source);
        self.flush();
        self.self_echo_until = Some(Instant::now() + ECHO_WINDOW);
        if let Some(previous) = self.remote.replace(RemoteSource {
            source,
            payload: published,
            origin,
        }) {
            previous.source.destroy();
            self.flush();
        }
    }

    fn on_source_send(
        &mut self,
        source_id: &wayland_client::backend::ObjectId,
        mime: &str,
        fd: OwnedFd,
    ) {
        let Some(remote) = self.remote.as_ref() else {
            return;
        };
        if remote.source.id() != *source_id {
            return;
        }
        let base = mime
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime.eq_ignore_ascii_case(LIMINA_ORIGIN_MIME) {
            write_fd(fd, &remote.origin);
            return;
        }
        let bytes = if base == "text/plain" || base == "utf8_string" {
            remote.payload.plain.clone()
        } else if base == "text/html" {
            remote.payload.html.clone()
        } else if base == "image/png" {
            remote.payload.png.clone()
        } else if base == URI_LIST_MIME {
            remote.payload.uri_list.clone()
        } else if base == GNOME_COPIED_FILES_MIME {
            remote.payload.gnome_files.clone()
        } else {
            None
        };
        let Some(bytes) = bytes else {
            return;
        };
        if bytes.len() <= DIRECT_WRITE_LIMIT {
            write_fd(fd, bytes.as_slice());
        } else {
            let _ = thread::Builder::new()
                .name("limina-clipboard-pipe".to_owned())
                .spawn(move || write_fd(fd, bytes.as_slice()));
        }
    }

    fn start_capture(&mut self, pending: PendingLocal) {
        if !self.enabled {
            pending.offer.destroy();
            return;
        }
        let classification = classify_formats(&pending.mimes, None);
        if classification == ClipboardClassification::Sensitive {
            pending.offer.destroy();
            let _ = self.input_tx.blocking_send(BackendInput::Sensitive);
            self.flush();
            return;
        }
        let read_targets: Vec<(String, usize)> = match classification {
            ClipboardClassification::Image => {
                match find_mime(
                    &pending.mimes,
                    &[IMAGE_PNG_MIME, "image/webp", "image/jpeg", "image/bmp"],
                ) {
                    Some(mime) => vec![(mime, MAX_IMAGE_READ)],
                    None => {
                        pending.offer.destroy();
                        let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                        return;
                    }
                }
            }
            ClipboardClassification::RichText => {
                let html = find_mime(&pending.mimes, &[TEXT_HTML_MIME, "text/html"]);
                let plain = find_mime(
                    &pending.mimes,
                    &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"],
                );
                match (html, plain) {
                    (Some(html), Some(plain)) => {
                        vec![(html, MAX_TEXT_READ), (plain, MAX_TEXT_READ)]
                    }
                    (None, Some(plain)) => vec![(plain, MAX_TEXT_READ)],
                    _ => {
                        pending.offer.destroy();
                        let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                        return;
                    }
                }
            }
            ClipboardClassification::Text => {
                match find_mime(
                    &pending.mimes,
                    &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"],
                ) {
                    Some(plain) => vec![(plain, MAX_TEXT_READ)],
                    None => {
                        pending.offer.destroy();
                        let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                        return;
                    }
                }
            }
            ClipboardClassification::Sensitive => {
                pending.offer.destroy();
                let _ = self.input_tx.blocking_send(BackendInput::Sensitive);
                return;
            }
            ClipboardClassification::FilesCandidate => {
                let Some(mime) =
                    find_mime(&pending.mimes, &[GNOME_COPIED_FILES_MIME, URI_LIST_MIME])
                else {
                    pending.offer.destroy();
                    let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                    return;
                };
                let mut targets = vec![(mime, MAX_FILE_LIST_READ)];
                if let Some(plain) = find_mime(
                    &pending.mimes,
                    &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"],
                ) {
                    let html = find_mime(&pending.mimes, &[TEXT_HTML_MIME, "text/html"])
                        .map(|html| (html, MAX_TEXT_READ));
                    if let Some(html) = html {
                        targets.push(html);
                    }
                    targets.push((plain, MAX_TEXT_READ));
                }
                targets
            }
            ClipboardClassification::Ignored => {
                pending.offer.destroy();
                let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                return;
            }
        };
        let mut streams = Vec::new();
        for (mime, limit) in read_targets {
            let Ok((read_end, write_end)) = UnixStream::pair() else {
                pending.offer.destroy();
                let _ = self.input_tx.blocking_send(BackendInput::Ignored);
                return;
            };
            pending.offer.receive(&mime, write_end.as_fd());
            drop(write_end);
            streams.push((mime, limit, read_end));
        }
        self.flush();
        let generation = pending.generation;
        let tx = self.capture_tx.clone();
        if let Some(previous) = self.capture_offer.take() {
            previous.destroy();
        }
        self.capture_is_files = classification == ClipboardClassification::FilesCandidate;
        self.capture_offer = Some(pending.offer);
        let _ = thread::Builder::new()
            .name("limina-clipboard-capture".to_owned())
            .spawn(move || {
                let outcome = read_capture(&streams).unwrap_or(BackendInput::Ignored);
                let _ = tx.send(CaptureResult {
                    generation,
                    outcome,
                });
            });
    }
}

fn write_fd(fd: OwnedFd, data: &[u8]) {
    let mut file = File::from(fd);
    let buffer = zeroize::Zeroizing::new(data.to_vec());
    let _ = file.write_all(buffer.as_slice());
}

fn read_capture(streams: &[(String, usize, UnixStream)]) -> Option<BackendInput> {
    // Resolve a real file list before reading text/image probes: a successful
    // file list makes the remaining MIME reads redundant.
    for (mime, limit, stream) in streams {
        let base = super::base_mime(mime);
        if base != URI_LIST_MIME && base != GNOME_COPIED_FILES_MIME {
            continue;
        }
        let bytes = match read_pipe(stream, *limit) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("limina-bridge: clipboard read failed for {mime}: {err}");
                continue;
            }
        };
        let roots: Vec<PathBuf> = cache::default_cache_root().into_iter().collect();
        match classify_file_paths(mime, &bytes, &roots) {
            Ok(paths) => return Some(BackendInput::LocalFiles(paths)),
            Err(FileListRejection::Rejected) => return Some(BackendInput::Ignored),
            Err(FileListRejection::NotFileList) => break,
        }
    }
    let mut html = None;
    let mut plain = None;
    let mut image = None;
    for (mime, limit, stream) in streams {
        let base = super::base_mime(mime);
        if base == URI_LIST_MIME || base == GNOME_COPIED_FILES_MIME {
            continue;
        }
        let bytes = match read_pipe(stream, *limit) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("limina-bridge: clipboard read failed for {mime}: {err}");
                continue;
            }
        };
        if base == "image/png"
            || base == "image/webp"
            || base == "image/jpeg"
            || base == "image/bmp"
        {
            image = Some((mime.clone(), bytes));
        } else if base == "text/html" {
            html = Some(bytes);
        } else {
            plain = Some(bytes);
        }
    }
    if image.is_some() || html.is_some() || plain.is_some() {
        Some(BackendInput::Local(LocalCapture { html, plain, image }))
    } else {
        None
    }
}

fn read_pipe(stream: &UnixStream, limit: usize) -> Result<Vec<u8>, &'static str> {
    stream
        .set_read_timeout(Some(PIPE_READ_TIMEOUT))
        .map_err(|_| "failed to set read timeout")?;
    let mut out = Vec::new();
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        match (&*stream).read(buffer.as_mut_slice()) {
            Ok(0) => break,
            Ok(count) => {
                if out.len().saturating_add(count) > limit {
                    return Err("payload exceeds read limit");
                }
                let chunk = buffer.get(..count).ok_or("invalid read count")?;
                out.extend_from_slice(chunk);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err("pipe read timed out");
            }
            Err(_) => return Err("pipe read I/O error"),
        }
    }
    if out.is_empty() {
        return Err("empty payload");
    }
    Ok(out)
}

fn find_mime(mimes: &[String], preferred: &[&str]) -> Option<String> {
    for wanted in preferred {
        if let Some(found) = mimes.iter().find(|mime| mime.eq_ignore_ascii_case(wanted)) {
            return Some(found.clone());
        }
    }
    for wanted in preferred {
        let wanted_base = super::base_mime(wanted);
        if let Some(found) = mimes
            .iter()
            .find(|mime| super::base_mime(mime) == wanted_base)
        {
            return Some(found.clone());
        }
    }
    None
}

fn mimes_match_remote(mimes: &[String], remote: &Option<RemoteSource>) -> bool {
    let Some(remote) = remote.as_ref() else {
        return false;
    };
    let mut left: Vec<String> = mimes.iter().map(|mime| mime.to_ascii_lowercase()).collect();
    let offered = &remote.payload;
    let mut right = Vec::new();
    if offered.plain.is_some() {
        right.push(TEXT_PLAIN_MIME.to_owned());
        right.push("utf8_string".to_owned());
        right.push("text/plain".to_owned());
    }
    if offered.html.is_some() {
        right.push(TEXT_HTML_MIME.to_owned());
        right.push("text/html".to_owned());
    }
    if offered.png.is_some() {
        right.push(IMAGE_PNG_MIME.to_owned());
    }
    if offered.uri_list.is_some() {
        right.push(URI_LIST_MIME.to_owned());
        right.push(GNOME_COPIED_FILES_MIME.to_owned());
    }
    right.push(LIMINA_ORIGIN_MIME.to_owned());
    right.sort();
    left.sort();
    left == right
}

impl Dispatch<WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _state: &mut Self,
        _registry: &WlRegistry,
        _event: wayland_client::protocol::wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _seat: &WlSeat,
        _event: wayland_client::protocol::wl_seat::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtManager, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &ExtManager,
        _event: ext_data_control_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlrManager, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _manager: &WlrManager,
        _event: zwlr_data_control_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDevice, ()> for WaylandState {
    event_created_child!(WaylandState, ExtDevice, [
        0 => (ExtOffer, ())
    ]);

    fn event(
        state: &mut Self,
        _device: &ExtDevice,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(OfferHandle::Ext(id));
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(OfferHandle::Ext));
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                state.on_primary_selection(id.map(OfferHandle::Ext));
            }
            ext_data_control_device_v1::Event::Finished => state.stopping = true,
            _ => {}
        }
    }
}

impl Dispatch<WlrDevice, ()> for WaylandState {
    event_created_child!(WaylandState, WlrDevice, [
        0 => (WlrOffer, ())
    ]);

    fn event(
        state: &mut Self,
        _device: &WlrDevice,
        event: zwlr_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.on_data_offer(OfferHandle::Wlr(id));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(OfferHandle::Wlr));
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.on_primary_selection(id.map(OfferHandle::Wlr));
            }
            zwlr_data_control_device_v1::Event::Finished => state.stopping = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtOffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &ExtOffer,
        event: ext_data_control_offer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.on_offer_mime(&offer.id(), &mime_type);
        }
    }
}

impl Dispatch<WlrOffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &WlrOffer,
        event: zwlr_data_control_offer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.on_offer_mime(&offer.id(), &mime_type);
        }
    }
}

impl Dispatch<ExtSource, ()> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ExtSource,
        event: ext_data_control_source_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(&source.id(), &mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}

impl Dispatch<WlrSource, ()> for WaylandState {
    fn event(
        state: &mut Self,
        source: &WlrSource,
        event: zwlr_data_control_source_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(&source.id(), &mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}

impl WaylandState {
    fn on_source_cancelled(&mut self, source_id: &wayland_client::backend::ObjectId) {
        if self
            .remote
            .as_ref()
            .is_some_and(|remote| remote.source.id() == *source_id)
            && let Some(remote) = self.remote.take()
        {
            remote.source.destroy();
            self.flush();
            self.self_echo_until = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BackendInput, URI_LIST_MIME, find_mime, read_capture};
    use limina_proto::{TEXT_HTML_MIME, TEXT_PLAIN_MIME};
    use std::io::Write as _;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    fn capture_stream(mime: &str, bytes: &[u8]) -> (String, usize, UnixStream) {
        let (read_end, write_end) = UnixStream::pair().expect("socketpair");
        let fd: OwnedFd = write_end.into();
        let mut file = std::fs::File::from(fd);
        file.write_all(bytes).expect("write fixture");
        drop(file);
        (mime.to_owned(), 1024 * 1024, read_end)
    }

    #[test]
    fn non_file_uri_candidate_falls_back_to_plain_text() {
        let streams = vec![
            capture_stream(URI_LIST_MIME, b"https://example.com/path\r\n"),
            capture_stream(TEXT_PLAIN_MIME, b"https://example.com/path"),
        ];
        match read_capture(&streams) {
            Some(BackendInput::Local(capture)) => {
                assert_eq!(
                    capture.plain.as_deref(),
                    Some(b"https://example.com/path".as_slice())
                );
                assert!(capture.image.is_none());
            }
            _ => panic!("expected plain-text fallback"),
        }
    }

    #[test]
    fn local_file_uri_list_still_wins_over_plain_fallback() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("note.txt");
        std::fs::write(&file, b"x").expect("write");
        let uri = format!("file://{}\r\n", file.display());
        let streams = vec![
            capture_stream(URI_LIST_MIME, uri.as_bytes()),
            capture_stream(TEXT_PLAIN_MIME, uri.as_bytes()),
        ];
        match read_capture(&streams) {
            Some(BackendInput::LocalFiles(paths)) => assert_eq!(paths, vec![file]),
            _ => panic!("expected local file list"),
        }
    }

    #[test]
    fn find_mime_matches_parameterized_html_and_text_with_spaces() {
        let mimes = vec![
            "text/html; charset=utf-8".to_owned(),
            "text/plain; charset=utf-8".to_owned(),
        ];
        assert_eq!(
            find_mime(&mimes, &[TEXT_HTML_MIME, "text/html"]).as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            find_mime(&mimes, &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"]).as_deref(),
            Some("text/plain; charset=utf-8")
        );
    }
}
