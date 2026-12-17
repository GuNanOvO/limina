//! Wayland data-control front end: one dedicated connection, the
//! `ext_data_control_manager_v1`/`zwlr_data_control_manager_v1` fallback,
//! selection capture, and local source serving. It owns its own event loop so
//! the layer-shell edge loop keeps its state untouched.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use limina_proto::{CLIPBOARD_MAX_BYTES, ClipboardKind, ClipboardMessage, PeerId};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use smithay_client_toolkit::reexports::calloop;
use wayland_client::event_created_child;
use wayland_client::globals::GlobalListContents;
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

use super::assembler::{
    Assembler, AssemblyError, HashLatch, RECENT_CAPACITY, ReadyTransfer, Recent, encode_uri_list,
    hex_id, remote_offer_supported, write_received_files,
};
use super::protocol::{
    IMAGE_MIME, LocalFileError, LocalPayload, OfferInspection, OfferTarget, PayloadError,
    TEXT_MIMES, URI_LIST_MIME, collect_local_files, inspect_offer, mime_is_sensitive,
    offer_is_sensitive, random_transfer_id,
};
use super::worker::{READ_POLL, is_interrupted, is_timeout};

pub(super) type ExtManager = ext_data_control_manager_v1::ExtDataControlManagerV1;
type ExtDevice = ext_data_control_device_v1::ExtDataControlDeviceV1;
type ExtSource = ext_data_control_source_v1::ExtDataControlSourceV1;
type ExtOffer = ext_data_control_offer_v1::ExtDataControlOfferV1;
pub(super) type WlrManager = zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
type WlrDevice = zwlr_data_control_device_v1::ZwlrDataControlDeviceV1;
type WlrSource = zwlr_data_control_source_v1::ZwlrDataControlSourceV1;
type WlrOffer = zwlr_data_control_offer_v1::ZwlrDataControlOfferV1;

const MAX_MIMES: usize = 64;
const MAX_MIME_BYTES: usize = 128;
const MAX_PENDING_OFFERS: usize = 16;
const MAX_CAPTURE_THREADS: usize = 4;
const MAX_SERVE_THREADS: usize = 8;
const CAPTURE_READ_TTL: Duration = Duration::from_secs(5);
const SOURCE_WRITE_TTL: Duration = Duration::from_secs(10);
const MAX_PENDING_CANCELS: usize = 32;

// Wayland data-control wrappers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) enum ManagerHandle {
    Ext(ExtManager),
    Wlr(WlrManager),
}

#[derive(Debug, Clone)]
pub(super) enum DeviceHandle {
    Ext(ExtDevice),
    Wlr(WlrDevice),
}

#[derive(Debug, Clone)]
enum SourceHandle {
    Ext(ExtSource),
    Wlr(WlrSource),
}

#[derive(Debug, Clone)]
enum OfferHandle {
    Ext(ExtOffer),
    Wlr(WlrOffer),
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

trait OfferOps {
    fn offer_receive(&self, mime: &str, fd: BorrowedFd<'_>);
    fn offer_destroy(&self);
}

impl OfferOps for OfferHandle {
    fn offer_receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        OfferHandle::receive(self, mime, fd);
    }

    fn offer_destroy(&self) {
        OfferHandle::destroy(self);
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
            // The manager and source families always match; mismatches are
            // unreachable and intentionally ignored.
            _ => {}
        }
    }
}

impl ManagerHandle {
    fn create_source(&self, qh: &QueueHandle<ClipboardState>) -> SourceHandle {
        match self {
            Self::Ext(manager) => SourceHandle::Ext(manager.create_data_source(qh, ())),
            Self::Wlr(manager) => SourceHandle::Wlr(manager.create_data_source(qh, ())),
        }
    }
}

#[derive(Debug, Default)]
struct PendingOffer {
    mimes: Vec<String>,
    sensitive: bool,
    overflow: bool,
}

/// Bounded map of advertised offers waiting for their selection event. Every
/// displaced, evicted, or unselected handle is explicitly destroyed so the
/// compositor does not accumulate leaked data-control offer objects.
#[derive(Debug)]
struct PendingOfferTable<K, H> {
    limit: usize,
    entries: HashMap<K, (H, PendingOffer)>,
    order: VecDeque<K>,
}

impl<K: Eq + std::hash::Hash + Clone, H: OfferOps> PendingOfferTable<K, H> {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut PendingOffer> {
        self.entries.get_mut(key).map(|(_, pending)| pending)
    }

    fn insert(&mut self, key: K, offer: H, pending: PendingOffer) {
        if let Some((previous, _)) = self.entries.remove(&key) {
            previous.offer_destroy();
            self.order.retain(|existing| existing != &key);
        }
        while self.entries.len() >= self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest) {
                evicted.offer_destroy();
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, (offer, pending));
    }

    fn remove(&mut self, key: &K) -> Option<(H, PendingOffer)> {
        let removed = self.entries.remove(key);
        if removed.is_some() {
            self.order.retain(|existing| existing != key);
        }
        removed
    }

    fn clear_and_destroy(&mut self) {
        for (_, (offer, _)) in self.entries.drain() {
            offer.offer_destroy();
        }
        self.order.clear();
    }
}

#[derive(Debug)]
struct PublishedSource {
    source: SourceHandle,
    mimes: Vec<String>,
    payload: Arc<Vec<u8>>,
}

pub(super) struct CaptureResult {
    epoch: u64,
    hash: [u8; 32],
    messages: Vec<ClipboardMessage>,
}

pub(super) struct ClipboardState {
    stop: Arc<AtomicBool>,
    pub(super) stop_requested: bool,
    qh: QueueHandle<Self>,
    manager: ManagerHandle,
    device: DeviceHandle,
    published: Option<PublishedSource>,
    pending_offers: PendingOfferTable<wayland_client::backend::ObjectId, OfferHandle>,
    epoch: u64,
    /// Recently sent or applied payload hashes. A bounded TTL window (like the
    /// daemon's) stops delayed re-offer echoes without suppressing a later,
    /// deliberate re-copy after the window expires.
    last_hash: HashLatch,
    ignored: Recent<[u8; 16]>,
    assembly: Assembler,
    pending_cancels: VecDeque<ClipboardMessage>,
    capture_tx: calloop::channel::SyncSender<CaptureResult>,
    outbound: SyncSender<ClipboardMessage>,
    runtime_root: Option<PathBuf>,
    capture_threads: Vec<JoinHandle<()>>,
    serve_threads: Vec<JoinHandle<()>>,
}

impl ClipboardState {
    /// Build the clipboard state around a live connection and its channels.
    pub(super) fn new(
        stop: Arc<AtomicBool>,
        qh: QueueHandle<Self>,
        manager: ManagerHandle,
        device: DeviceHandle,
        capture_tx: calloop::channel::SyncSender<CaptureResult>,
        outbound: SyncSender<ClipboardMessage>,
        runtime_root: Option<PathBuf>,
    ) -> Self {
        Self {
            stop,
            stop_requested: false,
            qh,
            manager,
            device,
            published: None,
            pending_offers: PendingOfferTable::new(MAX_PENDING_OFFERS),
            epoch: 0,
            last_hash: HashLatch::default(),
            ignored: Recent::new(RECENT_CAPACITY),
            assembly: Assembler::default(),
            pending_cancels: VecDeque::new(),
            capture_tx,
            outbound,
            runtime_root,
            capture_threads: Vec::new(),
            serve_threads: Vec::new(),
        }
    }

    pub(super) fn tick(&mut self) {
        cancel_expired_assemblies(
            &mut self.assembly,
            &self.outbound,
            &mut self.pending_cancels,
            Instant::now(),
        );
        self.capture_threads.retain(|handle| !handle.is_finished());
        self.serve_threads.retain(|handle| !handle.is_finished());
        if self.stop.load(Ordering::Relaxed) {
            self.stop_requested = true;
        }
    }

    pub(super) fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.pending_offers.clear_and_destroy();
        for handle in self.capture_threads.drain(..) {
            let _ = handle.join();
        }
        for handle in self.serve_threads.drain(..) {
            let _ = handle.join();
        }
    }

    fn on_data_offer(&mut self, offer: OfferHandle) {
        let id = offer.id();
        self.pending_offers
            .insert(id, offer, PendingOffer::default());
    }

    fn on_offer_mime(&mut self, id: &wayland_client::backend::ObjectId, mime: &str) {
        let Some(pending) = self.pending_offers.get_mut(id) else {
            return;
        };
        if mime_is_sensitive(mime) {
            pending.sensitive = true;
            return;
        }
        if pending.mimes.len() >= MAX_MIMES || mime.len() > MAX_MIME_BYTES {
            pending.overflow = true;
            return;
        }
        pending.mimes.push(mime.to_owned());
    }

    fn on_selection(&mut self, offer: Option<OfferHandle>) {
        self.epoch = self.epoch.wrapping_add(1);
        let selected = match offer {
            Some(event_offer) => {
                let id = event_offer.id();
                match self.pending_offers.remove(&id) {
                    Some(entry) => Some(entry),
                    None => Some((event_offer, PendingOffer::default())),
                }
            }
            None => None,
        };
        // Any offer not chosen by this selection event is stale; destroy both
        // the unchosen objects and the selected object once it is done.
        self.pending_offers.clear_and_destroy();
        let Some((offer, pending)) = selected else {
            return;
        };
        if pending.sensitive || pending.overflow {
            offer.offer_destroy();
            return;
        }
        match inspect_offer(&pending.mimes) {
            OfferInspection::Sensitive | OfferInspection::Unsupported => offer.offer_destroy(),
            OfferInspection::Read { target, mime } => {
                self.receive_offer(&offer, target, &mime);
                offer.offer_destroy();
            }
        }
    }

    fn on_primary_selection(&mut self, offer: Option<OfferHandle>) {
        // Primary selections are never bridged; never read their data, but
        // still destroy both selected and pending offer objects.
        if let Some(event_offer) = offer {
            let id = event_offer.id();
            match self.pending_offers.remove(&id) {
                Some((stored, _)) => stored.offer_destroy(),
                None => event_offer.offer_destroy(),
            }
        }
        self.pending_offers.clear_and_destroy();
    }

    fn receive_offer(&mut self, offer: &OfferHandle, target: OfferTarget, mime: &str) {
        let epoch = self.epoch;
        receive_offer_with(
            offer,
            target,
            mime,
            &mut self.capture_threads,
            &self.capture_tx,
            &self.stop,
            epoch,
        );
    }

    fn on_source_send(
        &mut self,
        source: wayland_client::backend::ObjectId,
        mime: &str,
        fd: OwnedFd,
    ) {
        let Some(published) = self.published.as_ref() else {
            return;
        };
        if published.source.id() != source {
            return;
        }
        if !published
            .mimes
            .iter()
            .any(|offered| offered.eq_ignore_ascii_case(mime))
        {
            return;
        }
        let stop = self.stop.clone();
        let payload = published.payload.clone();
        self.serve_threads.retain(|handle| !handle.is_finished());
        if self.serve_threads.len() >= MAX_SERVE_THREADS {
            eprintln!("limina-bridge: clipboard serve thread limit reached; closing request");
            return;
        }
        let spawn = thread::Builder::new()
            .name("limina-clipboard-serve".to_owned())
            .spawn(move || serve_source(fd, &payload, &stop));
        match spawn {
            Ok(handle) => self.serve_threads.push(handle),
            Err(err) => eprintln!("limina-bridge: clipboard serve thread failed: {err}"),
        }
    }

    fn on_source_cancelled(&mut self, source: SourceHandle) {
        let Some(published) = self.published.as_ref() else {
            return;
        };
        if published.source.id() == source.id() {
            if let Some(published) = self.published.take() {
                published.source.destroy();
            }
        }
    }

    pub(super) fn on_captured(&mut self, capture: CaptureResult) {
        let now = Instant::now();
        if capture.epoch != self.epoch || self.last_hash.contains_at(capture.hash, now) {
            return;
        }
        let mut sent = true;
        for message in capture.messages {
            match self.outbound.try_send(message) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    eprintln!("limina-bridge: clipboard send queue full; dropping transfer");
                    sent = false;
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    sent = false;
                    break;
                }
            }
        }
        if sent {
            self.last_hash.mark_at(capture.hash, Instant::now());
        }
    }

    pub(super) fn on_remote(&mut self, message: ClipboardMessage) {
        let now = Instant::now();
        match message {
            ClipboardMessage::Offer(offer) => {
                if self.ignored.contains(offer.transfer_id) {
                    return;
                }
                if self.last_hash.contains_at(offer.sha256, now) {
                    self.ignored.mark(offer.transfer_id);
                    return;
                }
                if let Err(err) = self.assembly.begin(offer, now) {
                    eprintln!("limina-bridge: ignoring remote clipboard offer: {err}");
                }
            }
            ClipboardMessage::Chunk(chunk) => {
                let transfer_id = chunk.transfer_id;
                if self.ignored.contains(transfer_id) {
                    return;
                }
                if let Err(err) = self.assembly.push(chunk, now) {
                    if err != AssemblyError::Unknown && err != AssemblyError::Expired {
                        eprintln!("limina-bridge: dropping remote clipboard chunk: {err}");
                    }
                    self.assembly.cancel(transfer_id);
                }
            }
            ClipboardMessage::Complete { transfer_id } => {
                if self.ignored.contains(transfer_id) {
                    return;
                }
                match self.assembly.finish(transfer_id, now) {
                    Ok(ready) => self.apply_remote(ready, now),
                    Err(err) => {
                        eprintln!("limina-bridge: dropping remote clipboard transfer: {err}");
                    }
                }
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                self.assembly.cancel(transfer_id);
            }
        }
    }

    fn apply_remote(&mut self, ready: ReadyTransfer, now: Instant) {
        let ReadyTransfer { offer, data } = ready;
        if offer_is_sensitive(&offer)
            || !remote_offer_supported(&offer)
            || self.last_hash.contains_at(offer.sha256, now)
        {
            return;
        }
        let (mimes, payload) = match offer.kind {
            ClipboardKind::Text => {
                if std::str::from_utf8(&data).is_err() {
                    eprintln!("limina-bridge: dropping remote text clipboard that is not UTF-8");
                    return;
                }
                (TEXT_MIMES.to_vec(), data)
            }
            ClipboardKind::Image => (vec![IMAGE_MIME], data),
            ClipboardKind::Files => {
                let Some(root) = self.runtime_root.as_deref() else {
                    eprintln!(
                        "limina-bridge: cannot apply remote clipboard files without XDG_RUNTIME_DIR"
                    );
                    return;
                };
                let paths = match write_received_files(root, &offer, &data) {
                    Ok(paths) => paths,
                    Err(err) => {
                        eprintln!("limina-bridge: remote clipboard files rejected: {err}");
                        return;
                    }
                };
                let uri_list = match encode_uri_list(&paths) {
                    Ok(uri_list) => uri_list,
                    Err(err) => {
                        eprintln!("limina-bridge: remote clipboard paths rejected: {err}");
                        return;
                    }
                };
                (vec![URI_LIST_MIME], uri_list)
            }
        };
        self.publish(&mimes, payload);
        self.last_hash.mark_at(offer.sha256, now);
        // Never rebroadcast or re-apply this transfer, even if a peer repeats
        // the offer/chunks with the same id and a colliding hash.
        self.ignored.mark(offer.transfer_id);
    }

    fn publish(&mut self, mimes: &[&'static str], payload: Vec<u8>) {
        let source = self.manager.create_source(&self.qh);
        for mime in mimes {
            source.offer(mime);
        }
        self.device.set_selection(&source);
        if let Some(previous) = self.published.take() {
            previous.source.destroy();
        }
        self.published = Some(PublishedSource {
            source,
            mimes: mimes.iter().map(|mime| (*mime).to_owned()).collect(),
            payload: Arc::new(payload),
        });
    }
}

// ---------------------------------------------------------------------------
// Data-control dispatch
// ---------------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for ClipboardState {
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

impl Dispatch<WlSeat, ()> for ClipboardState {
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

impl Dispatch<ExtManager, ()> for ClipboardState {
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

impl Dispatch<WlrManager, ()> for ClipboardState {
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

impl Dispatch<ExtDevice, ()> for ClipboardState {
    event_created_child!(ClipboardState, ExtDevice, [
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
            ext_data_control_device_v1::Event::Finished => state.stop_requested = true,
            _ => {}
        }
    }
}

impl Dispatch<WlrDevice, ()> for ClipboardState {
    event_created_child!(ClipboardState, WlrDevice, [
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
            zwlr_data_control_device_v1::Event::Finished => state.stop_requested = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtOffer, ()> for ClipboardState {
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

impl Dispatch<WlrOffer, ()> for ClipboardState {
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

impl Dispatch<ExtSource, ()> for ClipboardState {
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
                state.on_source_send(source.id(), &mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(SourceHandle::Ext(source.clone()));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlrSource, ()> for ClipboardState {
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
                state.on_source_send(source.id(), &mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(SourceHandle::Wlr(source.clone()));
            }
            _ => {}
        }
    }
}

fn cancel_expired_assemblies(
    assembly: &mut Assembler,
    outbound: &SyncSender<ClipboardMessage>,
    pending: &mut VecDeque<ClipboardMessage>,
    now: Instant,
) {
    for transfer_id in assembly.expire(now) {
        eprintln!(
            "limina-bridge: clipboard transfer {} timed out",
            hex_id(transfer_id)
        );
        if pending.len() >= MAX_PENDING_CANCELS {
            if let Some(dropped) = pending.pop_front() {
                eprintln!(
                    "limina-bridge: pending clipboard cancel queue full; dropping oldest cancel for {}",
                    hex_id(dropped.transfer_id())
                );
            }
        }
        pending.push_back(ClipboardMessage::Cancel {
            transfer_id,
            reason: "clipboard transfer timed out".to_owned(),
        });
    }
    while let Some(cancel) = pending.front() {
        match outbound.try_send(cancel.clone()) {
            Ok(()) => {
                pending.pop_front();
            }
            Err(TrySendError::Full(_)) => break,
            Err(TrySendError::Disconnected(_)) => {
                pending.clear();
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Data transfer threads
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ReadError {
    Io(io::Error),
    TooLarge,
    Timeout,
    Cancelled,
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(formatter, "read failed: {err}"),
            Self::TooLarge => formatter.write_str("offered data exceeds the clipboard size cap"),
            Self::Timeout => formatter.write_str("offered data read timed out"),
            Self::Cancelled => formatter.write_str("shutdown requested"),
        }
    }
}

#[derive(Debug)]
enum CaptureError {
    Read(ReadError),
    InvalidUtf8,
    Files(LocalFileError),
    Payload(PayloadError),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(err) => err.fmt(formatter),
            Self::InvalidUtf8 => formatter.write_str("text clipboard is not UTF-8"),
            Self::Files(err) => err.fmt(formatter),
            Self::Payload(err) => err.fmt(formatter),
        }
    }
}

impl From<ReadError> for CaptureError {
    fn from(err: ReadError) -> Self {
        Self::Read(err)
    }
}

fn receive_offer_with<O: OfferOps>(
    offer: &O,
    target: OfferTarget,
    mime: &str,
    capture_threads: &mut Vec<JoinHandle<()>>,
    capture_tx: &calloop::channel::SyncSender<CaptureResult>,
    stop: &Arc<AtomicBool>,
    epoch: u64,
) {
    capture_threads.retain(|handle| !handle.is_finished());
    if capture_threads.len() >= MAX_CAPTURE_THREADS {
        eprintln!("limina-bridge: clipboard capture thread limit reached; dropping offer");
        return;
    }
    let (read_end, write_end) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("limina-bridge: clipboard pipe failed: {err}");
            return;
        }
    };
    if let Err(err) = read_end.set_read_timeout(Some(READ_POLL)) {
        eprintln!("limina-bridge: clipboard read timeout failed: {err}");
        return;
    }
    offer.offer_receive(mime, write_end.as_fd());
    drop(write_end);

    let stop = stop.clone();
    let tx = capture_tx.clone();
    let spawn = thread::Builder::new()
        .name("limina-clipboard-capture".to_owned())
        .spawn(move || capture_offer(read_end, target, epoch, stop, tx));
    match spawn {
        Ok(handle) => capture_threads.push(handle),
        Err(err) => eprintln!("limina-bridge: clipboard capture thread failed: {err}"),
    }
}

fn capture_offer(
    read_end: UnixStream,
    target: OfferTarget,
    epoch: u64,
    stop: Arc<AtomicBool>,
    tx: calloop::channel::SyncSender<CaptureResult>,
) {
    let result = read_offer_payload(read_end, &stop)
        .map_err(CaptureError::from)
        .and_then(|data| {
            let payload = match target {
                OfferTarget::Text => {
                    if std::str::from_utf8(&data).is_err() {
                        return Err(CaptureError::InvalidUtf8);
                    }
                    LocalPayload::text(data).map_err(CaptureError::Payload)?
                }
                OfferTarget::Image => LocalPayload::image(data).map_err(CaptureError::Payload)?,
                OfferTarget::Files => {
                    let local = collect_local_files(&data).map_err(CaptureError::Files)?;
                    if local.skipped > 0 {
                        eprintln!(
                            "limina-bridge: skipped {} unsafe clipboard file(s)",
                            local.skipped
                        );
                    }
                    let files = local
                        .files
                        .into_iter()
                        .map(|file| (file.name, file.data))
                        .collect();
                    LocalPayload::files(files).map_err(CaptureError::Payload)?
                }
            };
            Ok(payload)
        });
    match result {
        Ok(payload) => {
            let Some(transfer_id) = random_transfer_id() else {
                eprintln!("limina-bridge: clipboard random source failed");
                return;
            };
            let hash = payload.sha256();
            let messages = payload.messages(transfer_id, PeerId([0u8; 16]));
            let capture = CaptureResult {
                epoch,
                hash,
                messages,
            };
            match tx.try_send(capture) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    eprintln!("limina-bridge: clipboard capture queue full; dropping copy");
                }
                Err(TrySendError::Disconnected(_)) => {}
            }
        }
        Err(err) => eprintln!("limina-bridge: clipboard capture failed: {err}"),
    }
}

fn read_offer_payload(mut read_end: UnixStream, stop: &AtomicBool) -> Result<Vec<u8>, ReadError> {
    let deadline = Instant::now() + CAPTURE_READ_TTL;
    let mut data = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(ReadError::Cancelled);
        }
        if Instant::now() > deadline {
            return Err(ReadError::Timeout);
        }
        match read_end.read(&mut buffer) {
            Ok(0) => return Ok(data),
            Ok(count) => {
                if data.len() + count > CLIPBOARD_MAX_BYTES {
                    return Err(ReadError::TooLarge);
                }
                data.extend_from_slice(&buffer[..count]);
            }
            Err(err) if is_interrupted(&err) => {}
            Err(err) if is_timeout(&err) => {}
            Err(err) => return Err(ReadError::Io(err)),
        }
    }
}

fn serve_source(fd: OwnedFd, payload: &[u8], stop: &AtomicBool) {
    let file = File::from(fd);
    if let Err(err) = set_nonblocking(&file) {
        eprintln!("limina-bridge: clipboard source fd setup failed: {err}");
        return;
    }
    let deadline = Instant::now() + SOURCE_WRITE_TTL;
    let mut written = 0usize;
    while written < payload.len() {
        if stop.load(Ordering::Relaxed) || Instant::now() > deadline {
            return;
        }
        match (&file).write(&payload[written..]) {
            Ok(0) => return,
            Ok(count) => written += count,
            Err(err) if is_interrupted(&err) => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
}

fn set_nonblocking(fd: &File) -> io::Result<()> {
    let flags = fcntl_getfl(fd).map_err(io::Error::from)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{ClipboardKind, ClipboardOffer, PeerId};

    #[test]
    fn recopy_after_applied_remote_text_survives_echo_window() {
        let mut latch = HashLatch::default();
        let hash = [0x44; 32];
        let now = Instant::now();
        latch.mark_at(hash, now);
        assert!(latch.contains_at(hash, now), "immediate echo is suppressed");
        assert!(
            !latch.contains_at(
                hash,
                now + limina_proto::CLIPBOARD_ECHO_TTL + Duration::from_millis(1)
            ),
            "a deliberate recopy after the echo window must not be suppressed"
        );
    }

    #[test]
    fn hash_latch_suppresses_interleaved_delayed_echoes() {
        let mut latch = HashLatch::default();
        let text = [0x44; 32];
        let image = [0x55; 32];
        let now = Instant::now();
        latch.mark_at(text, now);
        latch.mark_at(image, now + Duration::from_millis(10));
        assert!(
            latch.contains_at(text, now + Duration::from_millis(20)),
            "delayed echo of earlier text must stay suppressed"
        );
        assert!(latch.contains_at(image, now + Duration::from_millis(20)));
        assert!(latch.contains_at(
            text,
            now + limina_proto::CLIPBOARD_ECHO_TTL - Duration::from_millis(1)
        ));
        assert!(
            !latch.contains_at(
                text,
                now + limina_proto::CLIPBOARD_ECHO_TTL + Duration::from_millis(1)
            ),
            "delayed echo must expire with the echo TTL"
        );
    }

    #[test]
    fn hash_latch_recent_hashes_are_bounded() {
        let mut latch = HashLatch::default();
        let now = Instant::now();
        let oldest = [1; 32];
        latch.mark_at(oldest, now);
        latch.mark_at([2; 32], now + Duration::from_millis(1));
        assert!(
            latch.contains_at(oldest, now + Duration::from_millis(2)),
            "a second hash must not displace the first"
        );
        for index in 0..17u8 {
            latch.mark_at(
                [10 + index; 32],
                now + Duration::from_millis(3 + u64::from(index)),
            );
        }
        assert!(
            !latch.contains_at(oldest, now + Duration::from_millis(30)),
            "oldest hash is evicted once the recent-hash cap is exceeded"
        );
    }

    struct MockOffer {
        id: u32,
        destroyed: Arc<std::sync::Mutex<Vec<u32>>>,
        received: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl OfferOps for MockOffer {
        fn offer_receive(&self, _mime: &str, _fd: BorrowedFd<'_>) {
            self.received.fetch_add(1, Ordering::Relaxed);
        }

        fn offer_destroy(&self) {
            self.destroyed
                .lock()
                .expect("destroyed mutex")
                .push(self.id);
        }
    }

    #[test]
    fn pending_offer_eviction_replacement_and_unselected_are_destroyed() {
        let destroyed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mock = |id| MockOffer {
            id,
            destroyed: destroyed.clone(),
            received: received.clone(),
        };
        let mut table: PendingOfferTable<u32, MockOffer> = PendingOfferTable::new(2);
        table.insert(1, mock(1), PendingOffer::default());
        table.insert(2, mock(2), PendingOffer::default());
        assert!(destroyed.lock().expect("mutex").is_empty());

        // Eviction at capacity explicitly destroys the oldest offer.
        table.insert(3, mock(3), PendingOffer::default());
        assert_eq!(*destroyed.lock().expect("mutex"), vec![1]);

        // Replacing an existing key destroys the replaced handle.
        table.insert(3, mock(30), PendingOffer::default());
        assert_eq!(*destroyed.lock().expect("mutex"), vec![1, 3]);

        // Unselected/leftover offers are explicitly destroyed too.
        table.clear_and_destroy();
        let mut all = destroyed.lock().expect("mutex").clone();
        all.sort_unstable();
        assert_eq!(all, vec![1, 2, 3, 30]);
        assert!(table.entries.is_empty());
        assert!(table.order.is_empty());
    }

    #[test]
    fn receive_offer_checks_thread_limit_before_calling_receive() {
        let destroyed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let offer = MockOffer {
            id: 7,
            destroyed,
            received: received.clone(),
        };
        let mut release = Vec::new();
        let mut threads = Vec::new();
        for _ in 0..MAX_CAPTURE_THREADS {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            release.push(tx);
            threads.push(std::thread::spawn(move || {
                let _ = rx.recv();
            }));
        }
        let (tx, _rx) = calloop::channel::sync_channel::<CaptureResult>(4);
        let stop = Arc::new(AtomicBool::new(false));
        receive_offer_with(
            &offer,
            OfferTarget::Text,
            "text/plain",
            &mut threads,
            &tx,
            &stop,
            1,
        );
        assert_eq!(
            received.load(Ordering::Relaxed),
            0,
            "offer.receive must not be called when capture threads are full"
        );
        assert_eq!(threads.len(), MAX_CAPTURE_THREADS);
        drop(release);
        for handle in threads {
            handle.join().expect("capture blocker");
        }
    }

    #[test]
    fn receive_offer_calls_receive_below_thread_limit() {
        let destroyed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let offer = MockOffer {
            id: 8,
            destroyed,
            received: received.clone(),
        };
        let mut threads = Vec::new();
        let (tx, _rx) = calloop::channel::sync_channel::<CaptureResult>(4);
        let stop = Arc::new(AtomicBool::new(false));
        receive_offer_with(
            &offer,
            OfferTarget::Text,
            "text/plain",
            &mut threads,
            &tx,
            &stop,
            1,
        );
        assert_eq!(received.load(Ordering::Relaxed), 1);
        for handle in threads {
            handle.join().expect("capture worker");
        }
    }

    #[test]
    fn assembly_timeout_sends_cancel_and_removes_the_transfer() {
        let id = [0x71; 16];
        let offer = ClipboardOffer {
            transfer_id: id,
            origin: PeerId([0x22; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 4,
            sha256: [0x33; 32],
            files: Vec::new(),
        };
        let now = Instant::now();
        let mut assembly = Assembler::default();
        assembly.begin(offer, now).expect("offer admitted");
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let mut pending = VecDeque::new();

        cancel_expired_assemblies(&mut assembly, &tx, &mut pending, now);
        assert!(rx.try_recv().is_err(), "live transfer must not cancel");

        cancel_expired_assemblies(
            &mut assembly,
            &tx,
            &mut pending,
            now + Duration::from_secs(31),
        );
        assert!(pending.is_empty());
        match rx.try_recv().expect("timeout cancel sent") {
            ClipboardMessage::Cancel {
                transfer_id,
                reason,
            } => {
                assert_eq!(transfer_id, id);
                assert!(reason.contains("timed out"), "reason was {reason:?}");
            }
            other => panic!("expected cancel, got {other:?}"),
        }
        assert_eq!(
            assembly.expire(now + Duration::from_secs(32)),
            Vec::<[u8; 16]>::new()
        );
    }

    #[test]
    fn expired_cancel_is_retried_when_outbound_queue_is_full() {
        let id = [0x72; 16];
        let now = Instant::now();
        let mut assembly = Assembler::default();
        assembly
            .begin(
                ClipboardOffer {
                    transfer_id: id,
                    origin: PeerId([0x23; 16]),
                    kind: ClipboardKind::Text,
                    mime: "text/plain".to_owned(),
                    mimes: vec!["text/plain".to_owned()],
                    total: 4,
                    sha256: [0x34; 32],
                    files: Vec::new(),
                },
                now,
            )
            .expect("offer admitted");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tx.try_send(ClipboardMessage::Offer(ClipboardOffer {
            transfer_id: [0x99; 16],
            origin: PeerId([0x24; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 1,
            sha256: [0x35; 32],
            files: Vec::new(),
        }))
        .expect("fill outbound queue");
        let mut pending = VecDeque::new();

        cancel_expired_assemblies(
            &mut assembly,
            &tx,
            &mut pending,
            now + Duration::from_secs(31),
        );
        assert_eq!(
            pending.len(),
            1,
            "cancel must be retained instead of dropped when the outbound queue is full"
        );
        let _ = rx.try_recv().expect("queued offer drained");
        cancel_expired_assemblies(
            &mut assembly,
            &tx,
            &mut pending,
            now + Duration::from_secs(32),
        );
        assert!(
            pending.is_empty(),
            "retried cancel must leave the pending queue"
        );
        match rx.try_recv().expect("retried cancel delivered") {
            ClipboardMessage::Cancel {
                transfer_id,
                reason,
            } => {
                assert_eq!(transfer_id, id);
                assert!(reason.contains("timed out"), "reason was {reason:?}");
            }
            other => panic!("expected cancel, got {other:?}"),
        }
    }
}
