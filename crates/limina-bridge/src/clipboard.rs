//! Opt-in Wayland clipboard backend for the bridge.
//! The module speaks `ext_data_control_manager_v1` when the compositor has it
//! and falls back to `zwlr_data_control_manager_v1`. It owns a dedicated
//! Wayland connection and event loop so the layer-shell edge loop keeps its
//! state untouched.
//! Local selections are captured as text, PNG images, or `text/uri-list`
//! files and streamed to the daemon as chunked [`ClipboardMessage`]s. Remote
//! transfers are assembled in memory, hash-verified, and only then published
//! as a local data-control source. Sensitive password-manager offers are
//! destroyed before any data is read. Remote file transfers are written below
//! `$XDG_RUNTIME_DIR/limina/clipboard/<transfer-id>/` with flat, sanitized
//! names.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use limina_ipc::{ClipboardEvent, Reply};
use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardFile, ClipboardKind,
    ClipboardMessage, ClipboardOffer, PeerId,
};
use rustix::fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open as open_nofollow};
use sha2::{Digest, Sha256};
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::reexports::calloop::channel::Event as ChannelEvent;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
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

type ExtManager = ext_data_control_manager_v1::ExtDataControlManagerV1;
type ExtDevice = ext_data_control_device_v1::ExtDataControlDeviceV1;
type ExtSource = ext_data_control_source_v1::ExtDataControlSourceV1;
type ExtOffer = ext_data_control_offer_v1::ExtDataControlOfferV1;
type WlrManager = zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
type WlrDevice = zwlr_data_control_device_v1::ZwlrDataControlDeviceV1;
type WlrSource = zwlr_data_control_source_v1::ZwlrDataControlSourceV1;
type WlrOffer = zwlr_data_control_offer_v1::ZwlrDataControlOfferV1;

const TEXT_MIMES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const IMAGE_MIME: &str = "image/png";
const URI_LIST_MIME: &str = "text/uri-list";

const MAX_MIMES: usize = 64;
const MAX_MIME_BYTES: usize = 128;
const MAX_PENDING_OFFERS: usize = 16;
const MAX_CLIPBOARD_FILES: usize = 64;
const MAX_PENDING_TRANSFERS: usize = 8;
const TRANSFER_TTL: Duration = Duration::from_secs(30);
const RECENT_CAPACITY: usize = 64;
const MAX_RECEIVED_DIRS: usize = 4;
const MAX_RECEIVED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CAPTURE_THREADS: usize = 4;
const MAX_SERVE_THREADS: usize = 8;

const REMOTE_QUEUE_CAPACITY: usize = 64;
const CAPTURE_QUEUE_CAPACITY: usize = 4;
const OUTBOUND_QUEUE_CAPACITY: usize = 1024;
const EVENT_TICK: Duration = Duration::from_millis(100);
const READ_POLL: Duration = Duration::from_millis(100);
const CAPTURE_READ_TTL: Duration = Duration::from_secs(5);
const SOURCE_WRITE_TTL: Duration = Duration::from_secs(10);
const DAEMON_POLL: Duration = Duration::from_millis(250);
const DAEMON_TIMEOUT: Duration = Duration::from_millis(500);
const SUBSCRIBE_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_CONTROL_LINE: usize = 8 * 1024;
const MAX_EVENT_LINE: usize = 1024 * 1024;
const MAX_URI_LINE: usize = 16 * 1024;
const SUBSCRIBE_FRAME: &[u8] = b"{\"cmd\":\"clipboard_subscribe\"}\n";

/// Handle to the opt-in clipboard worker.
/// The Wayland connection and both daemon control connections live on their
/// own threads. Dropping or stopping the handle shuts them down within roughly
/// one event-loop tick.
#[must_use = "the clipboard worker stops when the handle is dropped"]
pub struct Clipboard {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Clipboard {
    /// Start the clipboard worker. Wayland or protocol failures are logged
    /// once and leave the edge bridge running.
    pub fn spawn(socket: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = match thread::Builder::new()
            .name("limina-clipboard".to_owned())
            .spawn(move || run_worker(socket, worker_stop))
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                eprintln!("limina-bridge: clipboard thread failed to start: {err}");
                None
            }
        };
        Self { stop, worker }
    }

    /// Stop the worker and wait for its thread to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_worker(socket: PathBuf, stop: Arc<AtomicBool>) {
    if let Err(err) = run_worker_inner(&socket, &stop) {
        eprintln!("limina-bridge: clipboard unavailable: {err}");
    }
}

#[allow(clippy::too_many_lines)]
fn run_worker_inner(socket: &Path, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|err| format!("cannot connect to the Wayland display: {err}"))?;
    let (globals, queue) = registry_queue_init::<ClipboardState>(&connection)
        .map_err(|err| format!("Wayland registry failed: {err}"))?;
    let qh = queue.handle();

    let seat = globals
        .bind::<WlSeat, ClipboardState, ()>(&qh, 1..=1, ())
        .map_err(|err| format!("wl_seat unavailable: {err}"))?;
    let manager =
        if let Ok(manager) = globals.bind::<ExtManager, ClipboardState, ()>(&qh, 1..=1, ()) {
            ManagerHandle::Ext(manager)
        } else if let Ok(manager) = globals.bind::<WlrManager, ClipboardState, ()>(&qh, 1..=2, ()) {
            ManagerHandle::Wlr(manager)
        } else {
            return Err(
                "no ext_data_control_manager_v1 or zwlr_data_control_manager_v1 global".to_owned(),
            );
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

    let mut event_loop: calloop::EventLoop<ClipboardState> =
        calloop::EventLoop::try_new().map_err(|err| format!("event loop failed: {err}"))?;
    let loop_handle = event_loop.handle();

    let (remote_tx, remote_rx) =
        calloop::channel::sync_channel::<ClipboardMessage>(REMOTE_QUEUE_CAPACITY);
    let (capture_tx, capture_rx) =
        calloop::channel::sync_channel::<CaptureResult>(CAPTURE_QUEUE_CAPACITY);
    let (outbound_tx, outbound_rx) =
        mpsc::sync_channel::<ClipboardMessage>(OUTBOUND_QUEUE_CAPACITY);

    let writer = thread::Builder::new()
        .name("limina-clipboard-send".to_owned())
        .spawn({
            let socket = socket.to_owned();
            let stop = stop.clone();
            move || sender_loop(&socket, &outbound_rx, &stop)
        })
        .map_err(|err| format!("clipboard sender thread failed: {err}"))?;

    let subscriber = match thread::Builder::new()
        .name("limina-clipboard-subscribe".to_owned())
        .spawn({
            let socket = socket.to_owned();
            let stop = stop.clone();
            move || subscription_loop(&socket, &remote_tx, &stop)
        }) {
        Ok(handle) => handle,
        Err(err) => {
            stop.store(true, Ordering::SeqCst);
            drop(outbound_tx);
            let _ = writer.join();
            return Err(format!("clipboard subscriber thread failed: {err}"));
        }
    };

    let mut state = ClipboardState {
        stop: stop.clone(),
        stop_requested: false,
        qh,
        manager,
        device,
        published: None,
        pending_offers: HashMap::new(),
        epoch: 0,
        last_hash: HashLatch::default(),
        ignored: Recent::new(RECENT_CAPACITY),
        assembly: Assembler::default(),
        capture_tx,
        outbound: outbound_tx,
        runtime_root: clipboard_runtime_root(),
        capture_threads: Vec::new(),
        serve_threads: Vec::new(),
    };

    let setup = WaylandSource::new(connection, queue)
        .insert(loop_handle.clone())
        .map(|_| ())
        .map_err(|err| format!("Wayland event source failed: {}", err.error))
        .and_then(|()| {
            loop_handle
                .insert_source(
                    remote_rx,
                    |event, _, state: &mut ClipboardState| match event {
                        ChannelEvent::Msg(message) => state.on_remote(message),
                        ChannelEvent::Closed => state.stop_requested = true,
                    },
                )
                .map(|_| ())
                .map_err(|err| format!("clipboard event source failed: {}", err.error))
        })
        .and_then(|()| {
            loop_handle
                .insert_source(capture_rx, |event, _, state: &mut ClipboardState| {
                    if let ChannelEvent::Msg(result) = event {
                        state.on_captured(result);
                    }
                })
                .map(|_| ())
                .map_err(|err| format!("capture event source failed: {}", err.error))
        });

    if setup.is_ok() {
        while !state.stop_requested && !stop.load(Ordering::Relaxed) {
            if let Err(err) = event_loop.dispatch(Some(EVENT_TICK), &mut state) {
                eprintln!("limina-bridge: clipboard event loop stopped: {err}");
                break;
            }
            state.tick();
        }
    }

    state.shutdown();
    drop(state);
    drop(event_loop);
    let _ = subscriber.join();
    let _ = writer.join();
    setup
}

fn clipboard_runtime_root() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value).join("limina").join("clipboard"))
}

// ---------------------------------------------------------------------------
// MIME and offer policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfferTarget {
    Text,
    Image,
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OfferInspection {
    /// Password-manager hint present: never read this offer.
    Sensitive,
    /// No MIME we can transfer safely.
    Unsupported,
    Read {
        target: OfferTarget,
        mime: String,
    },
}

fn mime_base(mime: &str) -> &str {
    mime.split(';').next().unwrap_or_default().trim()
}

/// Match every `;`-separated parameter as well, so a password-manager hint
/// hidden after ordinary parameters is still treated as sensitive.
fn mime_is_sensitive(mime: &str) -> bool {
    mime.split(';')
        .any(limina_proto::is_sensitive_clipboard_mime)
}

fn offer_is_sensitive(offer: &ClipboardOffer) -> bool {
    mime_is_sensitive(&offer.mime) || offer.mimes.iter().any(|mime| mime_is_sensitive(mime))
}

fn is_text_mime(mime: &str) -> bool {
    let base = mime_base(mime);
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

fn find_mime<F>(mimes: &[String], predicate: F) -> Option<&String>
where
    F: Fn(&str) -> bool,
{
    mimes.iter().find(|mime| predicate(mime))
}

fn inspect_offer(mimes: &[String]) -> OfferInspection {
    if mimes.iter().any(|mime| mime_is_sensitive(mime)) {
        return OfferInspection::Sensitive;
    }
    // File managers advertise uri-list; preferring it keeps file copies as
    // files instead of degrading them to their URI text.
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case(URI_LIST_MIME)
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Files,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime.trim().eq_ignore_ascii_case(TEXT_MIMES[0])
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case("UTF8_STRING")
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case("text/plain")
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Text,
            mime: mime.clone(),
        };
    }
    if let Some(mime) = find_mime(mimes, |mime| {
        mime_base(mime).eq_ignore_ascii_case(IMAGE_MIME)
    }) {
        return OfferInspection::Read {
            target: OfferTarget::Image,
            mime: mime.clone(),
        };
    }
    OfferInspection::Unsupported
}

// ---------------------------------------------------------------------------
// Local payload encoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameError {
    Empty,
    TooLong,
    Separator,
    Nul,
    Traversal,
    Control,
}

impl fmt::Display for NameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "empty file name",
            Self::TooLong => "file name too long",
            Self::Separator => "file name contains a path separator",
            Self::Nul => "file name contains NUL",
            Self::Traversal => "file name is not a plain relative name",
            Self::Control => "file name contains control characters",
        })
    }
}

/// Flat, relative, separator-free names only. Inputs such as
/// `../../.ssh/authorized_keys`, `/etc/passwd`, `a\\b`, and names with NUL are
/// rejected before they can reach a path join.
fn sanitize_file_name(name: &str) -> Result<&str, NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.len() > 255 {
        return Err(NameError::TooLong);
    }
    if name.contains('\0') {
        return Err(NameError::Nul);
    }
    if name.contains('/') || name.contains('\\') {
        return Err(NameError::Separator);
    }
    if name.chars().any(char::is_control) {
        return Err(NameError::Control);
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(name),
        _ => Err(NameError::Traversal),
    }
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

fn truncate_name(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_owned();
    }
    let mut end = max;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

fn unique_file_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let (stem, extension) = split_extension(base);
    for index in 1u32.. {
        let suffix = format!("-{index}");
        let candidate = if suffix.len() + extension.len() >= 255 {
            // Pathological extension: retain the uniquifying suffix and
            // truncate the extension rather than cutting the suffix off.
            let extension = truncate_name(extension, 255 - suffix.len());
            format!("{suffix}{extension}")
        } else {
            let stem = truncate_name(stem, 255 - suffix.len() - extension.len());
            format!("{stem}{suffix}{extension}")
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded numeric suffix always finds a free name")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadError {
    TooLarge,
    TooManyFiles,
    EmptyFileList,
    Name(NameError),
    DuplicateName,
}

impl fmt::Display for PayloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("payload exceeds the clipboard size cap"),
            Self::TooManyFiles => formatter.write_str("clipboard file list exceeds the entry cap"),
            Self::EmptyFileList => formatter.write_str("file clipboard has no files"),
            Self::Name(err) => write!(formatter, "unsafe file name: {err}"),
            Self::DuplicateName => formatter.write_str("duplicate clipboard file name"),
        }
    }
}

/// Fully built local clipboard content, independent of the daemon and
/// Wayland. `data` is the concatenation of all file contents for `Files`.
#[derive(Debug, Clone)]
struct LocalPayload {
    kind: ClipboardKind,
    mime: &'static str,
    mimes: Vec<&'static str>,
    files: Vec<ClipboardFile>,
    data: Vec<u8>,
}

impl LocalPayload {
    fn text(data: Vec<u8>) -> Result<Self, PayloadError> {
        if data.len() > CLIPBOARD_MAX_BYTES {
            return Err(PayloadError::TooLarge);
        }
        Ok(Self {
            kind: ClipboardKind::Text,
            mime: TEXT_MIMES[0],
            mimes: TEXT_MIMES.to_vec(),
            files: Vec::new(),
            data,
        })
    }

    fn image(data: Vec<u8>) -> Result<Self, PayloadError> {
        if data.len() > CLIPBOARD_MAX_BYTES {
            return Err(PayloadError::TooLarge);
        }
        Ok(Self {
            kind: ClipboardKind::Image,
            mime: IMAGE_MIME,
            mimes: vec![IMAGE_MIME],
            files: Vec::new(),
            data,
        })
    }

    fn files(files: Vec<(String, Vec<u8>)>) -> Result<Self, PayloadError> {
        if files.is_empty() {
            return Err(PayloadError::EmptyFileList);
        }
        if files.len() > MAX_CLIPBOARD_FILES {
            return Err(PayloadError::TooManyFiles);
        }
        let mut names = HashSet::new();
        let mut entries = Vec::with_capacity(files.len());
        let mut data = Vec::new();
        for (name, bytes) in files {
            let name = sanitize_file_name(&name).map_err(PayloadError::Name)?;
            if !names.insert(name.to_owned()) {
                return Err(PayloadError::DuplicateName);
            }
            if data
                .len()
                .checked_add(bytes.len())
                .is_none_or(|total| total > CLIPBOARD_MAX_BYTES)
            {
                return Err(PayloadError::TooLarge);
            }
            data.extend_from_slice(&bytes);
            entries.push(ClipboardFile {
                name: name.to_owned(),
                size: bytes.len() as u64,
            });
        }
        Ok(Self {
            kind: ClipboardKind::Files,
            mime: URI_LIST_MIME,
            mimes: vec![URI_LIST_MIME],
            files: entries,
            data,
        })
    }

    fn sha256(&self) -> [u8; 32] {
        sha256(&self.data)
    }

    fn messages(&self, transfer_id: [u8; 16], origin: PeerId) -> Vec<ClipboardMessage> {
        let offer = ClipboardOffer {
            transfer_id,
            origin,
            kind: self.kind,
            mime: self.mime.to_owned(),
            mimes: self.mimes.iter().map(|mime| (*mime).to_owned()).collect(),
            total: self.data.len() as u32,
            sha256: self.sha256(),
            files: self.files.clone(),
        };
        let mut messages = Vec::with_capacity(self.data.len() / CLIPBOARD_CHUNK_BYTES + 2);
        messages.push(ClipboardMessage::Offer(offer));
        for (index, chunk) in self.data.chunks(CLIPBOARD_CHUNK_BYTES).enumerate() {
            messages.push(ClipboardMessage::Chunk(ClipboardChunk {
                transfer_id,
                offset: (index * CLIPBOARD_CHUNK_BYTES) as u32,
                data: chunk.to_vec(),
            }));
        }
        messages.push(ClipboardMessage::Complete { transfer_id });
        messages
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn random_transfer_id() -> Option<[u8; 16]> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).ok()?;
    Some(id)
}

// ---------------------------------------------------------------------------
// URI lists and local file capture
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UriListError {
    NotUtf8,
    BadScheme,
    RemoteHost,
    RelativePath,
    BadEscape,
    Nul,
    NotAbsolute,
    Fragment,
    LineTooLong,
}

impl fmt::Display for UriListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotUtf8 => "uri-list is not UTF-8",
            Self::BadScheme => "uri-list entry is not a file URI",
            Self::RemoteHost => "file URI names a remote host",
            Self::RelativePath => "file URI has no absolute path",
            Self::BadEscape => "file URI has an invalid percent escape",
            Self::Nul => "file URI contains NUL",
            Self::NotAbsolute => "file URI path is not absolute",
            Self::Fragment => "file URI has a query or fragment",
            Self::LineTooLong => "uri-list line is too long",
        })
    }
}

#[derive(Debug)]
enum LocalFileError {
    Uri(UriListError),
    NoFiles,
    TooManyFiles,
    TooLarge,
}

impl fmt::Display for LocalFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uri(err) => write!(formatter, "invalid uri-list: {err}"),
            Self::NoFiles => formatter.write_str("uri-list has no readable regular files"),
            Self::TooManyFiles => formatter.write_str("uri-list has too many files"),
            Self::TooLarge => formatter.write_str("uri-list files exceed the clipboard size cap"),
        }
    }
}

/// Parse `text/uri-list` lines into local paths. Comment, empty, and CRLF
/// lines are accepted; non-local, relative, and malformed URIs are rejected.
fn parse_uri_list(data: &[u8]) -> Result<Vec<PathBuf>, UriListError> {
    let text = std::str::from_utf8(data).map_err(|_| UriListError::NotUtf8)?;
    let mut paths = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.len() > MAX_URI_LINE {
            return Err(UriListError::LineTooLong);
        }
        paths.push(file_uri_to_path(line)?);
    }
    Ok(paths)
}

fn file_uri_to_path(line: &str) -> Result<PathBuf, UriListError> {
    let Some(prefix) = line.get(..7) else {
        return Err(UriListError::BadScheme);
    };
    if !prefix.eq_ignore_ascii_case("file://") {
        return Err(UriListError::BadScheme);
    }
    let rest = &line[7..];
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => return Err(UriListError::RelativePath),
    };
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(UriListError::RemoteHost);
    }
    if path.contains('#') || path.contains('?') {
        return Err(UriListError::Fragment);
    }
    let decoded = percent_decode(path)?;
    if decoded.contains(&0) {
        return Err(UriListError::Nul);
    }
    let text = String::from_utf8(decoded).map_err(|_| UriListError::NotUtf8)?;
    if !text.starts_with('/') {
        return Err(UriListError::NotAbsolute);
    }
    Ok(PathBuf::from(text))
}

fn percent_decode(input: &str) -> Result<Vec<u8>, UriListError> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(UriListError::BadEscape);
            }
            let high = hex_value(bytes[index + 1]).ok_or(UriListError::BadEscape)?;
            let low = hex_value(bytes[index + 2]).ok_or(UriListError::BadEscape)?;
            decoded.push(high * 16 + low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-encode an absolute path for a `text/uri-list` payload.
fn encode_uri_list(paths: &[PathBuf]) -> Result<Vec<u8>, FileWriteError> {
    if paths.is_empty() {
        return Err(FileWriteError::NoFiles);
    }
    let mut out = String::new();
    for path in paths {
        let text = path.to_str().ok_or(FileWriteError::NotUtf8)?;
        if !text.starts_with('/') {
            return Err(FileWriteError::NotAbsolute);
        }
        out.push_str("file://");
        for byte in text.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(byte as char);
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out.push_str("\r\n");
    }
    Ok(out.into_bytes())
}

#[derive(Debug)]
struct LocalFileData {
    name: String,
    data: Vec<u8>,
}

#[derive(Debug)]
struct LocalFiles {
    files: Vec<LocalFileData>,
    skipped: usize,
}

/// Read regular files named by a local uri-list.
/// Only absolute paths without `.`/`..` components are considered, the final
/// component is opened with `O_NOFOLLOW`, and non-regular entries are skipped.
/// The total content is capped at [`CLIPBOARD_MAX_BYTES`].
fn collect_local_files(uri_list: &[u8]) -> Result<LocalFiles, LocalFileError> {
    let paths = parse_uri_list(uri_list).map_err(LocalFileError::Uri)?;
    let mut used_names = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut files = Vec::new();
    let mut skipped = 0usize;
    let mut total = 0usize;

    for path in paths {
        if files.len() >= MAX_CLIPBOARD_FILES {
            return Err(LocalFileError::TooManyFiles);
        }
        if !path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        {
            skipped += 1;
            continue;
        }
        let Some(parent) = path.parent() else {
            skipped += 1;
            continue;
        };
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            skipped += 1;
            continue;
        };
        let canonical_parent = match fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // Resolve to a direct child of the canonical parent: the file cannot
        // escape through `..` or a symlinked final component.
        let candidate = canonical_parent.join(file_name);
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !metadata.file_type().is_file() {
            skipped += 1;
            continue;
        }
        if !seen_paths.insert(candidate.clone()) {
            skipped += 1;
            continue;
        }
        let sanitized = match sanitize_file_name(file_name) {
            Ok(name) => name.to_owned(),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let fd = match open_nofollow(
            &candidate,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let file = File::from(fd);
        let file_meta = match file.metadata() {
            Ok(metadata) => metadata,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !file_meta.is_file() {
            skipped += 1;
            continue;
        }
        let file_len = usize::try_from(file_meta.len()).map_err(|_| LocalFileError::TooLarge)?;
        let remaining = CLIPBOARD_MAX_BYTES - total;
        let limit = file_len.min(remaining);
        let mut data = Vec::new();
        match file.take(limit as u64 + 1).read_to_end(&mut data) {
            Ok(_) => {}
            Err(_) => {
                skipped += 1;
                continue;
            }
        }
        if data.len() > limit {
            if limit >= remaining {
                return Err(LocalFileError::TooLarge);
            }
            // The file changed while being read; skip it rather than send a
            // truncated copy.
            skipped += 1;
            continue;
        }
        total += data.len();
        files.push(LocalFileData {
            name: unique_file_name(&sanitized, &mut used_names),
            data,
        });
    }

    if files.is_empty() {
        return Err(LocalFileError::NoFiles);
    }
    Ok(LocalFiles { files, skipped })
}

// ---------------------------------------------------------------------------
// Remote transfer assembly
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssemblyError {
    InvalidOffer,
    Sensitive,
    Unsupported,
    Duplicate,
    Capacity,
    Expired,
    Unknown,
    BadOffset,
    TooLarge,
    Incomplete,
    HashMismatch,
}

impl fmt::Display for AssemblyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidOffer => "invalid clipboard offer",
            Self::Sensitive => "sensitive clipboard offer",
            Self::Unsupported => "unsupported clipboard offer",
            Self::Duplicate => "duplicate clipboard transfer id",
            Self::Capacity => "too many clipboard transfers",
            Self::Expired => "clipboard transfer expired",
            Self::Unknown => "unknown clipboard transfer",
            Self::BadOffset => "clipboard chunk offset out of order",
            Self::TooLarge => "clipboard payload exceeds the size cap",
            Self::Incomplete => "clipboard transfer ended early",
            Self::HashMismatch => "clipboard payload hash mismatch",
        })
    }
}

fn files_total(files: &[ClipboardFile]) -> Option<u64> {
    files
        .iter()
        .try_fold(0u64, |total, file| total.checked_add(file.size))
}

fn files_are_safe(files: &[ClipboardFile]) -> bool {
    files
        .iter()
        .all(|file| sanitize_file_name(&file.name).is_ok())
}

fn remote_offer_supported(offer: &ClipboardOffer) -> bool {
    match offer.kind {
        ClipboardKind::Text => is_text_mime(&offer.mime),
        ClipboardKind::Image => mime_base(&offer.mime).eq_ignore_ascii_case(IMAGE_MIME),
        ClipboardKind::Files => {
            mime_base(&offer.mime).eq_ignore_ascii_case(URI_LIST_MIME)
                && !offer.files.is_empty()
                && files_are_safe(&offer.files)
                && files_total(&offer.files) == Some(u64::from(offer.total))
        }
    }
}

#[derive(Debug)]
struct PendingTransfer {
    offer: ClipboardOffer,
    data: Vec<u8>,
    deadline: Instant,
}

#[derive(Debug)]
struct ReadyTransfer {
    offer: ClipboardOffer,
    data: Vec<u8>,
}

#[derive(Debug, Default)]
struct Assembler {
    transfers: HashMap<[u8; 16], PendingTransfer>,
}

impl Assembler {
    fn begin(&mut self, offer: ClipboardOffer, now: Instant) -> Result<(), AssemblyError> {
        if offer_is_sensitive(&offer) {
            return Err(AssemblyError::Sensitive);
        }
        if !ClipboardMessage::Offer(offer.clone()).validate() {
            return Err(AssemblyError::InvalidOffer);
        }
        if !remote_offer_supported(&offer) {
            return Err(AssemblyError::Unsupported);
        }
        if self.transfers.contains_key(&offer.transfer_id) {
            return Err(AssemblyError::Duplicate);
        }
        if self.transfers.len() >= MAX_PENDING_TRANSFERS {
            return Err(AssemblyError::Capacity);
        }
        self.transfers.insert(
            offer.transfer_id,
            PendingTransfer {
                offer,
                data: Vec::new(),
                deadline: now + TRANSFER_TTL,
            },
        );
        Ok(())
    }

    fn push(&mut self, chunk: ClipboardChunk, now: Instant) -> Result<(), AssemblyError> {
        let pending = self
            .transfers
            .get_mut(&chunk.transfer_id)
            .ok_or(AssemblyError::Unknown)?;
        if now > pending.deadline {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::Expired);
        }
        if chunk.data.is_empty() || chunk.data.len() > CLIPBOARD_CHUNK_BYTES {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::TooLarge);
        }
        if chunk.offset as usize != pending.data.len() {
            self.transfers.remove(&chunk.transfer_id);
            return Err(AssemblyError::BadOffset);
        }
        let next = pending
            .data
            .len()
            .checked_add(chunk.data.len())
            .filter(|next| *next <= pending.offer.total as usize)
            .filter(|next| *next <= CLIPBOARD_MAX_BYTES)
            .ok_or(AssemblyError::TooLarge)?;
        pending.data.reserve(next - pending.data.len());
        pending.data.extend_from_slice(&chunk.data);
        Ok(())
    }

    fn finish(
        &mut self,
        transfer_id: [u8; 16],
        now: Instant,
    ) -> Result<ReadyTransfer, AssemblyError> {
        let pending = self
            .transfers
            .remove(&transfer_id)
            .ok_or(AssemblyError::Unknown)?;
        if now > pending.deadline {
            return Err(AssemblyError::Expired);
        }
        if pending.data.len() != pending.offer.total as usize {
            return Err(AssemblyError::Incomplete);
        }
        if sha256(&pending.data) != pending.offer.sha256 {
            return Err(AssemblyError::HashMismatch);
        }
        Ok(ReadyTransfer {
            offer: pending.offer,
            data: pending.data,
        })
    }

    fn cancel(&mut self, transfer_id: [u8; 16]) {
        self.transfers.remove(&transfer_id);
    }

    fn expire(&mut self, now: Instant) -> Vec<[u8; 16]> {
        let expired: Vec<[u8; 16]> = self
            .transfers
            .iter()
            .filter(|(_, pending)| now > pending.deadline)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.transfers.remove(id);
        }
        expired
    }
}

/// Single-slot hash latch used for clipboard loop suppression.
#[derive(Debug, Default)]
struct HashLatch {
    last: Option<[u8; 32]>,
}

impl HashLatch {
    fn contains(&self, hash: [u8; 32]) -> bool {
        self.last == Some(hash)
    }

    fn mark(&mut self, hash: [u8; 32]) {
        self.last = Some(hash);
    }
}

/// Small bounded ring used to ignore recently applied transfer ids.
#[derive(Debug)]
struct Recent<T: Copy + PartialEq> {
    items: VecDeque<T>,
    capacity: usize,
}

impl<T: Copy + PartialEq> Recent<T> {
    fn new(capacity: usize) -> Self {
        Self {
            items: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn contains(&self, item: T) -> bool {
        self.items.iter().any(|seen| *seen == item)
    }

    fn mark(&mut self, item: T) {
        if self.contains(item) {
            return;
        }
        if self.items.len() >= self.capacity {
            self.items.pop_front();
        }
        self.items.push_back(item);
    }
}

// ---------------------------------------------------------------------------
// File materialization
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum FileWriteError {
    NoFiles,
    AlreadyExists,
    SizeMismatch,
    Name(NameError),
    NotUtf8,
    NotAbsolute,
    Io(io::Error),
}

impl fmt::Display for FileWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFiles => formatter.write_str("clipboard file transfer has no files"),
            Self::AlreadyExists => {
                formatter.write_str("clipboard transfer directory already exists")
            }
            Self::SizeMismatch => formatter.write_str("clipboard file sizes do not match payload"),
            Self::Name(err) => write!(formatter, "unsafe file name: {err}"),
            Self::NotUtf8 => formatter.write_str("clipboard path is not UTF-8"),
            Self::NotAbsolute => formatter.write_str("clipboard path is not absolute"),
            Self::Io(err) => write!(formatter, "clipboard file I/O failed: {err}"),
        }
    }
}

impl From<io::Error> for FileWriteError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

fn hex_id(id: [u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn file_slices<'a>(
    data: &'a [u8],
    files: &'a [ClipboardFile],
) -> Result<Vec<(&'a str, &'a [u8])>, FileWriteError> {
    let expected = files_total(files).ok_or(FileWriteError::SizeMismatch)?;
    if expected != data.len() as u64 {
        return Err(FileWriteError::SizeMismatch);
    }
    let mut offset = 0usize;
    let mut slices = Vec::with_capacity(files.len());
    for file in files {
        let size = usize::try_from(file.size).map_err(|_| FileWriteError::SizeMismatch)?;
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .ok_or(FileWriteError::SizeMismatch)?;
        slices.push((file.name.as_str(), &data[offset..end]));
        offset = end;
    }
    if offset != data.len() {
        return Err(FileWriteError::SizeMismatch);
    }
    Ok(slices)
}

/// Write a single flat file below `dir` without following an existing symlink.
fn write_private_file(dir: &Path, name: &str, data: &[u8]) -> Result<PathBuf, FileWriteError> {
    let name = sanitize_file_name(name).map_err(FileWriteError::Name)?;
    let path = dir.join(name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                FileWriteError::AlreadyExists
            } else {
                FileWriteError::Io(err)
            }
        })?;
    file.write_all(data)?;
    let permissions = fs::Permissions::from_mode(0o600);
    fs::set_permissions(&path, permissions)?;
    Ok(path)
}

/// Bound the runtime-directory cache. A paired peer can send many valid file
/// clips; keep only recent transfer directories and a total byte budget.
fn prune_received_dirs(root: &Path) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut total = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_dir() {
            continue;
        }
        let mut size = 0u64;
        if let Ok(children) = fs::read_dir(&path) {
            for child in children.flatten() {
                if let Ok(meta) = fs::symlink_metadata(child.path()) {
                    if meta.is_file() {
                        size = size.saturating_add(meta.len());
                    }
                }
            }
        }
        total = total.saturating_add(size);
        let modified = metadata
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        entries.push((modified, path, size));
    }
    entries.sort_by_key(|(modified, _, _)| *modified);
    let retain_floor = CLIPBOARD_MAX_BYTES as u64;
    for (_, path, size) in entries {
        let count = fs::read_dir(root)?.filter_map(Result::ok).count();
        if count < MAX_RECEIVED_DIRS && total <= MAX_RECEIVED_BYTES.saturating_sub(retain_floor) {
            break;
        }
        if fs::remove_dir_all(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    Ok(())
}

/// Materialize a verified remote file transfer under the runtime directory.
fn write_received_files(
    root: &Path,
    offer: &ClipboardOffer,
    data: &[u8],
) -> Result<Vec<PathBuf>, FileWriteError> {
    if offer.files.is_empty() {
        return Err(FileWriteError::NoFiles);
    }
    fs::create_dir_all(root)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let _ = prune_received_dirs(root);
    let dir = root.join(hex_id(offer.transfer_id));
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Err(FileWriteError::AlreadyExists);
        }
        Err(err) => return Err(FileWriteError::Io(err)),
    }
    let result = (|| {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let slices = file_slices(data, &offer.files)?;
        let mut paths = Vec::with_capacity(slices.len());
        for (name, bytes) in slices {
            paths.push(write_private_file(&dir, name, bytes)?);
        }
        Ok(paths)
    })();
    if result.is_err() {
        // A half-written transfer must never be published.
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

// ---------------------------------------------------------------------------
// Wayland data-control wrappers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum ManagerHandle {
    Ext(ExtManager),
    Wlr(WlrManager),
}

#[derive(Debug, Clone)]
enum DeviceHandle {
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

#[derive(Debug)]
struct PublishedSource {
    source: SourceHandle,
    mimes: Vec<String>,
    payload: Arc<Vec<u8>>,
}

struct CaptureResult {
    epoch: u64,
    hash: [u8; 32],
    messages: Vec<ClipboardMessage>,
}

struct ClipboardState {
    stop: Arc<AtomicBool>,
    stop_requested: bool,
    qh: QueueHandle<Self>,
    manager: ManagerHandle,
    device: DeviceHandle,
    published: Option<PublishedSource>,
    pending_offers: HashMap<wayland_client::backend::ObjectId, PendingOffer>,
    epoch: u64,
    /// Most recent locally sent or remotely applied payload hash. A single
    /// latch (like the daemon's) stops the immediate re-offer loop without
    /// suppressing a later, deliberate re-copy of older content.
    last_hash: HashLatch,
    ignored: Recent<[u8; 16]>,
    assembly: Assembler,
    capture_tx: calloop::channel::SyncSender<CaptureResult>,
    outbound: SyncSender<ClipboardMessage>,
    runtime_root: Option<PathBuf>,
    capture_threads: Vec<JoinHandle<()>>,
    serve_threads: Vec<JoinHandle<()>>,
}

impl ClipboardState {
    fn tick(&mut self) {
        let expired = self.assembly.expire(Instant::now());
        for id in expired {
            eprintln!("limina-bridge: clipboard transfer {} timed out", hex_id(id));
        }
        self.capture_threads.retain(|handle| !handle.is_finished());
        self.serve_threads.retain(|handle| !handle.is_finished());
        if self.stop.load(Ordering::Relaxed) {
            self.stop_requested = true;
        }
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.capture_threads.drain(..) {
            let _ = handle.join();
        }
        for handle in self.serve_threads.drain(..) {
            let _ = handle.join();
        }
    }

    fn on_data_offer(&mut self, id: wayland_client::backend::ObjectId) {
        if self.pending_offers.len() >= MAX_PENDING_OFFERS {
            // Refuse to grow without bound. Dropping the map makes any offer
            // that was not yet selected look unsupported, which is safe.
            self.pending_offers.clear();
        }
        self.pending_offers.insert(id, PendingOffer::default());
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
        let Some(offer) = offer else {
            return;
        };
        let pending = self.pending_offers.remove(&offer.id()).unwrap_or_default();
        if pending.sensitive || pending.overflow {
            offer.destroy();
            return;
        }
        match inspect_offer(&pending.mimes) {
            OfferInspection::Sensitive | OfferInspection::Unsupported => offer.destroy(),
            OfferInspection::Read { target, mime } => {
                self.receive_offer(&offer, target, &mime);
                offer.destroy();
            }
        }
    }

    fn on_primary_selection(&mut self, offer: Option<OfferHandle>) {
        if let Some(offer) = offer {
            self.pending_offers.remove(&offer.id());
            // Primary selections are never bridged; never read their data.
            offer.destroy();
        }
    }

    fn receive_offer(&mut self, offer: &OfferHandle, target: OfferTarget, mime: &str) {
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
        offer.receive(mime, write_end.as_fd());
        drop(write_end);

        let stop = self.stop.clone();
        let tx = self.capture_tx.clone();
        let epoch = self.epoch;
        self.capture_threads.retain(|handle| !handle.is_finished());
        if self.capture_threads.len() >= MAX_CAPTURE_THREADS {
            eprintln!("limina-bridge: clipboard capture thread limit reached; dropping offer");
            return;
        }
        let spawn = thread::Builder::new()
            .name("limina-clipboard-capture".to_owned())
            .spawn(move || capture_offer(read_end, target, epoch, stop, tx));
        match spawn {
            Ok(handle) => self.capture_threads.push(handle),
            Err(err) => eprintln!("limina-bridge: clipboard capture thread failed: {err}"),
        }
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

    fn on_captured(&mut self, capture: CaptureResult) {
        if capture.epoch != self.epoch || self.last_hash.contains(capture.hash) {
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
            self.last_hash.mark(capture.hash);
        }
    }

    fn on_remote(&mut self, message: ClipboardMessage) {
        let now = Instant::now();
        match message {
            ClipboardMessage::Offer(offer) => {
                if self.ignored.contains(offer.transfer_id) {
                    return;
                }
                if self.last_hash.contains(offer.sha256) {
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
                    Ok(ready) => self.apply_remote(ready),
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

    fn apply_remote(&mut self, ready: ReadyTransfer) {
        let ReadyTransfer { offer, data } = ready;
        if offer_is_sensitive(&offer)
            || !remote_offer_supported(&offer)
            || self.last_hash.contains(offer.sha256)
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
        self.last_hash.mark(offer.sha256);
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
            ext_data_control_device_v1::Event::DataOffer { id } => state.on_data_offer(id.id()),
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
            zwlr_data_control_device_v1::Event::DataOffer { id } => state.on_data_offer(id.id()),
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

// ---------------------------------------------------------------------------
// Daemon control connections
// ---------------------------------------------------------------------------

fn subscription_loop(
    socket: &Path,
    tx: &calloop::channel::SyncSender<ClipboardMessage>,
    stop: &AtomicBool,
) {
    let mut reported = false;
    while !stop.load(Ordering::Relaxed) {
        match subscribe_once(socket, tx, stop) {
            Ok(()) => reported = false,
            Err(err) => {
                if !reported {
                    eprintln!(
                        "limina-bridge: clipboard subscription failed: {err}; retrying in the background"
                    );
                    reported = true;
                }
            }
        }
        sleep_interruptible(stop, RECONNECT_DELAY);
    }
}

fn subscribe_once(
    socket: &Path,
    tx: &calloop::channel::SyncSender<ClipboardMessage>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(DAEMON_TIMEOUT))?;
    stream.set_read_timeout(Some(READ_POLL))?;
    stream.write_all(SUBSCRIBE_FRAME)?;

    let mut pending = Vec::new();
    let deadline = Instant::now() + SUBSCRIBE_ACK_TIMEOUT;
    let ack = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match read_control_line(&mut stream, &mut pending, MAX_CONTROL_LINE) {
            Ok(Some(line)) => break line,
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the subscription",
                ));
            }
            Err(err) if is_timeout(&err) => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "daemon did not acknowledge clipboard subscription",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    };
    let reply: Reply = serde_json::from_slice(&ack)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "daemon rejected clipboard subscription: {}",
            reply.message
        )));
    }

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match read_control_line(&mut stream, &mut pending, MAX_EVENT_LINE) {
            Ok(Some(line)) => {
                let event: ClipboardEvent = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if !event.message.validate() {
                    continue;
                }
                match tx.try_send(event.message) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            Ok(None) => return Ok(()),
            Err(err) if is_timeout(&err) => {}
            Err(err) => return Err(err),
        }
    }
}

fn sender_loop(socket: &Path, rx: &Receiver<ClipboardMessage>, stop: &AtomicBool) {
    let mut connection: Option<UnixStream> = None;
    let mut reported = false;
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(DAEMON_POLL) {
            Ok(message) => match send_local(&mut connection, socket, &message) {
                Ok(()) => {
                    reported = false;
                    if matches!(message, ClipboardMessage::Chunk(_)) {
                        // Clipboard shares the mesh control queue with key
                        // and button events. Pace chunks so a large paste
                        // cannot starve the realtime input path.
                        sleep_interruptible(stop, Duration::from_millis(1));
                    }
                }
                Err(err) => {
                    connection = None;
                    if !reported {
                        eprintln!(
                            "limina-bridge: clipboard send failed: {err}; dropping this update"
                        );
                        reported = true;
                    }
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn send_local(
    connection: &mut Option<UnixStream>,
    socket: &Path,
    message: &ClipboardMessage,
) -> io::Result<()> {
    if connection.is_none() {
        let stream = UnixStream::connect(socket)?;
        stream.set_write_timeout(Some(DAEMON_TIMEOUT))?;
        stream.set_read_timeout(Some(DAEMON_TIMEOUT))?;
        *connection = Some(stream);
    }
    let Some(stream) = connection.as_mut() else {
        return Err(io::Error::other("clipboard control connection missing"));
    };
    let frame = local_frame(message)?;
    stream.write_all(&frame)?;
    let mut pending = Vec::new();
    let deadline = Instant::now() + DAEMON_TIMEOUT;
    loop {
        match read_control_line(stream, &mut pending, MAX_CONTROL_LINE) {
            Ok(Some(line)) => {
                let reply: Reply = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if !reply.ok {
                    return Err(io::Error::other(format!(
                        "daemon rejected clipboard message: {}",
                        reply.message
                    )));
                }
                return Ok(());
            }
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the control connection",
                ));
            }
            Err(err) if is_timeout(&err) => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "daemon did not answer clipboard message",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Encode one `clipboard_local` command exactly as the daemon expects it.
fn local_frame(message: &ClipboardMessage) -> io::Result<Vec<u8>> {
    let payload = serde_json::json!({
        "cmd": "clipboard_local",
        "message": message,
    });
    crate::encode_frame(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn read_control_line(
    stream: &mut UnixStream,
    pending: &mut Vec<u8>,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    loop {
        if let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
            if position > max {
                pending.clear();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "clipboard control line too long",
                ));
            }
            let mut line: Vec<u8> = pending.drain(..=position).collect();
            line.pop();
            return Ok(Some(line));
        }
        if pending.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard control line too long",
            ));
        }
        let mut buffer = [0u8; 8192];
        match stream.read(&mut buffer) {
            Ok(0) => {
                if pending.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(pending)));
            }
            Ok(count) => pending.extend_from_slice(&buffer[..count]),
            Err(err) if is_interrupted(&err) => {}
            Err(err) => return Err(err),
        }
    }
}

fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn is_interrupted(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    fn text_offer(data: &[u8], id: [u8; 16]) -> (LocalPayload, Vec<ClipboardMessage>) {
        let payload = LocalPayload::text(data.to_vec()).expect("text payload");
        let messages = payload.messages(id, PeerId([0u8; 16]));
        (payload, messages)
    }

    fn offer_of(messages: &[ClipboardMessage]) -> ClipboardOffer {
        match &messages[0] {
            ClipboardMessage::Offer(offer) => offer.clone(),
            other => panic!("first message is not an offer: {other:?}"),
        }
    }

    fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
        encode_uri_list(paths).expect("paths encode")
    }

    #[test]
    fn sensitive_mime_variants_are_rejected() {
        for sensitive in [
            "X-KDE-PasswordManagerHint",
            " x-kde-passwordmanagerhint ",
            "X-KDE-PasswordManagerHint;charset=utf-8",
            "application/x-kde-passwordmanagerhint",
            "Application/X-Kde-PasswordManagerHint;version=1",
            "text/plain;x-kde-passwordmanagerhint",
        ] {
            let mimes = vec!["text/plain".to_owned(), sensitive.to_owned()];
            assert_eq!(
                inspect_offer(&mimes),
                OfferInspection::Sensitive,
                "mime {sensitive:?}"
            );
        }
        // Position in the offered list does not matter.
        let mimes = vec![
            "image/png".to_owned(),
            "text/plain".to_owned(),
            "x-kde-passwordmanagerhint;charset=utf-8".to_owned(),
        ];
        assert_eq!(inspect_offer(&mimes), OfferInspection::Sensitive);
    }

    #[test]
    fn ordinary_mimes_are_not_sensitive() {
        for mime in [
            "text/plain",
            "text/plain;charset=utf-8",
            "UTF8_STRING",
            "image/png",
            "text/uri-list",
            "x-kde-passwordmanagerhints",
        ] {
            assert!(!mime_is_sensitive(mime), "mime {mime:?}");
        }
        let offer = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([0; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/uri-list".to_owned(), "UTF8_STRING".to_owned()],
            total: 0,
            sha256: [0; 32],
            files: Vec::new(),
        };
        assert!(!offer_is_sensitive(&offer));
    }

    #[test]
    fn offer_inspection_prefers_files_then_text_then_image() {
        assert_eq!(
            inspect_offer(&[
                "text/plain".to_owned(),
                "text/uri-list".to_owned(),
                "image/png".to_owned(),
            ]),
            OfferInspection::Read {
                target: OfferTarget::Files,
                mime: "text/uri-list".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&["text/plain".to_owned(), "UTF8_STRING".to_owned()]),
            OfferInspection::Read {
                target: OfferTarget::Text,
                mime: "UTF8_STRING".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&[
                "text/plain;charset=iso-8859-1".to_owned(),
                "text/plain;charset=utf-8".to_owned(),
            ]),
            OfferInspection::Read {
                target: OfferTarget::Text,
                mime: "text/plain;charset=utf-8".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&["image/png".to_owned()]),
            OfferInspection::Read {
                target: OfferTarget::Image,
                mime: "image/png".to_owned(),
            }
        );
        assert_eq!(inspect_offer(&[]), OfferInspection::Unsupported);
        assert_eq!(
            inspect_offer(&["text/html".to_owned(), "application/pdf".to_owned()]),
            OfferInspection::Unsupported
        );
    }

    #[test]
    fn payload_chunks_respect_the_size_cap() {
        assert_eq!(
            LocalPayload::text(vec![0; CLIPBOARD_MAX_BYTES + 1]).unwrap_err(),
            PayloadError::TooLarge
        );
        assert_eq!(
            LocalPayload::image(vec![0; CLIPBOARD_MAX_BYTES + 1]).unwrap_err(),
            PayloadError::TooLarge
        );

        let id = [9u8; 16];
        let (payload, messages) = text_offer(&vec![0u8; CLIPBOARD_MAX_BYTES], id);
        let offer = offer_of(&messages);
        assert_eq!(offer.total as usize, CLIPBOARD_MAX_BYTES);
        assert_eq!(offer.sha256, payload.sha256());
        let mut expected_offset = 0usize;
        let mut chunks = 0usize;
        for message in &messages[1..messages.len() - 1] {
            match message {
                ClipboardMessage::Chunk(chunk) => {
                    assert_eq!(chunk.transfer_id, id);
                    assert_eq!(chunk.offset as usize, expected_offset);
                    assert!(!chunk.data.is_empty());
                    assert!(chunk.data.len() <= CLIPBOARD_CHUNK_BYTES);
                    expected_offset += chunk.data.len();
                    chunks += 1;
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
        assert_eq!(expected_offset, CLIPBOARD_MAX_BYTES);
        assert_eq!(chunks, CLIPBOARD_MAX_BYTES.div_ceil(CLIPBOARD_CHUNK_BYTES));
        assert!(matches!(
            messages.last(),
            Some(ClipboardMessage::Complete { .. })
        ));
        assert!(messages.iter().all(ClipboardMessage::validate));
    }

    #[test]
    fn empty_and_threshold_payloads_build_valid_messages() {
        let empty = LocalPayload::text(Vec::new()).expect("empty text");
        let messages = empty.messages([2; 16], PeerId([0; 16]));
        assert_eq!(messages.len(), 2);
        assert!(matches!(messages[0], ClipboardMessage::Offer(_)));
        assert!(matches!(messages[1], ClipboardMessage::Complete { .. }));
        assert!(messages.iter().all(ClipboardMessage::validate));

        let (_, messages) = text_offer(&vec![7u8; CLIPBOARD_CHUNK_BYTES], [3; 16]);
        assert_eq!(messages.len(), 3);
        assert!(
            matches!(&messages[1], ClipboardMessage::Chunk(chunk) if chunk.data.len() == CLIPBOARD_CHUNK_BYTES)
        );
    }

    #[test]
    fn file_payloads_sum_sizes_and_reject_unsafe_names() {
        let files = vec![
            ("alpha.txt".to_owned(), b"alpha".to_vec()),
            ("beta.txt".to_owned(), b"beta".to_vec()),
        ];
        let payload = LocalPayload::files(files).expect("files payload");
        assert_eq!(payload.data, b"alphabeta");
        assert_eq!(payload.files.len(), 2);
        let messages = payload.messages([4; 16], PeerId([0; 16]));
        let offer = offer_of(&messages);
        assert_eq!(offer.kind, ClipboardKind::Files);
        assert_eq!(offer.total, 9);
        assert_eq!(offer.files, payload.files);

        for name in [
            "../../.ssh/authorized_keys",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "..",
            ".",
            "",
            "nul\0byte",
            "line\nbreak",
        ] {
            let result = LocalPayload::files(vec![(name.to_owned(), vec![1])]);
            assert!(result.is_err(), "accepted unsafe name {name:?}");
        }
        assert_eq!(
            LocalPayload::files(Vec::new()).unwrap_err(),
            PayloadError::EmptyFileList
        );
        assert_eq!(
            LocalPayload::files(vec![
                ("same.txt".to_owned(), b"a".to_vec()),
                ("same.txt".to_owned(), b"b".to_vec()),
            ])
            .unwrap_err(),
            PayloadError::DuplicateName
        );
        assert_eq!(
            LocalPayload::files(vec![("huge".to_owned(), vec![0; CLIPBOARD_MAX_BYTES + 1])])
                .unwrap_err(),
            PayloadError::TooLarge
        );
        let too_many: Vec<(String, Vec<u8>)> = (0..MAX_CLIPBOARD_FILES + 1)
            .map(|index| (format!("file-{index}.txt"), Vec::new()))
            .collect();
        assert_eq!(
            LocalPayload::files(too_many).unwrap_err(),
            PayloadError::TooManyFiles
        );
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(sha256(b"one"), sha256(b"two"));
    }

    #[test]
    fn hash_latch_dedupes_only_the_latest_payload() {
        let mut latch = HashLatch::default();
        assert!(!latch.contains([1; 32]));
        latch.mark([1; 32]);
        assert!(latch.contains([1; 32]));
        latch.mark([2; 32]);
        assert!(latch.contains([2; 32]));
        // A deliberate later re-copy of older content is not suppressed.
        assert!(!latch.contains([1; 32]));
        // Transfer ids are deduped in a bounded window instead.
        let mut ids = Recent::new(2);
        ids.mark([1; 16]);
        ids.mark([2; 16]);
        ids.mark([3; 16]);
        assert!(!ids.contains([1; 16]));
        assert!(ids.contains([2; 16]));
        assert!(ids.contains([3; 16]));
    }

    #[test]
    fn local_frame_matches_the_daemon_command_schema() {
        use limina_ipc::Command;

        let payload = LocalPayload::text(b"wire format".to_vec()).expect("payload");
        let message = payload.messages([0x21; 16], PeerId([0; 16]))[0].clone();
        let frame = local_frame(&message).expect("frame");
        assert_eq!(frame.last(), Some(&b'\n'));
        let command: Command =
            serde_json::from_slice(&frame[..frame.len() - 1]).expect("daemon parses command");
        match command {
            Command::ClipboardLocal { message: decoded } => assert_eq!(decoded, message),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn control_line_preserves_partial_reads_across_timeouts() {
        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        reader
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        let mut pending = Vec::new();
        writer.write_all(b"{\"ok\":true").expect("partial write");
        let err = read_control_line(&mut reader, &mut pending, 1024).expect_err("times out");
        assert!(is_timeout(&err), "unexpected error: {err}");
        writer.write_all(b",\"message\":\"fine\"}\n").expect("rest");
        let line = read_control_line(&mut reader, &mut pending, 1024)
            .expect("line")
            .expect("not eof");
        assert_eq!(line, b"{\"ok\":true,\"message\":\"fine\"}");

        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        writer.write_all(b"partial").expect("partial write");
        drop(writer);
        let line = read_control_line(&mut reader, &mut pending, 1024)
            .expect("eof line")
            .expect("partial line at eof");
        assert_eq!(line, b"partial");

        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        writer.write_all(&[b'a'; 100]).expect("long line");
        writer.write_all(b"\n").expect("newline");
        let err = read_control_line(&mut reader, &mut pending, 10).expect_err("too long");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn file_name_sanitizer_accepts_plain_names_only() {
        for name in [
            "../../.ssh/authorized_keys",
            "/etc/passwd",
            "dir/file",
            "dir\\file",
            "..",
            ".",
            "",
            "nul\0byte",
            "tab\tname",
        ] {
            assert!(
                sanitize_file_name(name).is_err(),
                "accepted unsafe name {name:?}"
            );
        }
        for name in ["notes.txt", ".hidden", "a b.txt", "résumé.pdf", "..."] {
            assert_eq!(sanitize_file_name(name), Ok(name), "name {name:?}");
        }
        assert_eq!(
            sanitize_file_name(&"a".repeat(255)),
            Ok("a".repeat(255).as_str())
        );
        assert_eq!(
            sanitize_file_name(&"a".repeat(256)),
            Err(NameError::TooLong)
        );
    }

    #[test]
    fn unique_file_names_get_stable_suffixes() {
        let mut used = HashSet::new();
        assert_eq!(unique_file_name("a.txt", &mut used), "a.txt");
        assert_eq!(unique_file_name("a.txt", &mut used), "a-1.txt");
        assert_eq!(unique_file_name("a.txt", &mut used), "a-2.txt");
        assert_eq!(unique_file_name(".hidden", &mut used), ".hidden");
        assert_eq!(unique_file_name(".hidden", &mut used), ".hidden-1");
        let long = "x".repeat(254);
        let first = unique_file_name(&long, &mut used);
        let second = unique_file_name(&long, &mut used);
        assert_ne!(first, second);
        assert!(second.len() <= 255);

        // Three maximum-length names with the same base must terminate and
        // remain distinct (truncation must not swallow the numeric suffix).
        let mut used = HashSet::new();
        let base = format!("{}.dat", "y".repeat(250));
        let names: Vec<String> = (0..3).map(|_| unique_file_name(&base, &mut used)).collect();
        assert_eq!(names[0], base);
        assert_ne!(names[1], names[2]);
        assert!(names.iter().all(|name| name.len() <= 255));

        let mut used = HashSet::new();
        let long_extension = format!("a.{}", "e".repeat(253));
        let names: Vec<String> = (0..3)
            .map(|_| unique_file_name(&long_extension, &mut used))
            .collect();
        assert_eq!(names[0], long_extension);
        assert_ne!(names[1], names[2]);
        assert!(names.iter().all(|name| name.len() <= 255));
    }

    #[test]
    fn symlink_escape_is_rejected_for_written_files() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let secret = outside.path().join("secret");
        fs::write(&secret, b"original").expect("secret");
        symlink(&secret, root.path().join("evil")).expect("symlink");

        let result = write_private_file(root.path(), "evil", b"overwritten");
        assert!(
            matches!(result, Err(FileWriteError::AlreadyExists)),
            "symlink target was followed: {result:?}"
        );
        assert_eq!(fs::read(&secret).expect("secret intact"), b"original");

        let path = write_private_file(root.path(), "safe.txt", b"contents").expect("write");
        assert_eq!(fs::read(&path).expect("read back"), b"contents");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(write_private_file(root.path(), "../escape", b"x").is_err());
    }

    #[test]
    fn received_files_are_written_below_the_transfer_directory() {
        let root = tempfile::tempdir().expect("root");
        let payload = LocalPayload::files(vec![
            ("alpha.txt".to_owned(), b"alpha".to_vec()),
            ("beta.bin".to_owned(), vec![0, 1, 2, 3]),
        ])
        .expect("payload");
        let id = [0xabu8; 16];
        let offer = offer_of(&payload.messages(id, PeerId([0; 16])));

        let paths = write_received_files(root.path(), &offer, &payload.data).expect("write");
        assert_eq!(paths.len(), 2);
        assert_eq!(
            paths[0].parent(),
            Some(root.path().join(hex_id(id)).as_path())
        );
        assert_eq!(fs::read(&paths[0]).expect("read alpha"), b"alpha");
        assert_eq!(fs::read(&paths[1]).expect("read beta"), &[0, 1, 2, 3]);
        let dir_mode = fs::metadata(root.path().join(hex_id(id)))
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        // A second apply for the same transfer id must not overwrite.
        let result = write_received_files(root.path(), &offer, &payload.data);
        assert!(matches!(result, Err(FileWriteError::AlreadyExists)));
        assert_eq!(fs::read(&paths[0]).expect("read alpha"), b"alpha");
    }

    #[test]
    fn file_slices_require_contiguous_sizes() {
        let files = vec![
            ClipboardFile {
                name: "a".to_owned(),
                size: 2,
            },
            ClipboardFile {
                name: "b".to_owned(),
                size: 2,
            },
        ];
        assert_eq!(
            file_slices(b"abcd", &files).expect("slices"),
            vec![("a", &b"ab"[..]), ("b", &b"cd"[..])]
        );
        assert!(file_slices(b"abc", &files).is_err());
        let oversized = vec![
            ClipboardFile {
                name: "a".to_owned(),
                size: 2,
            },
            ClipboardFile {
                name: "b".to_owned(),
                size: u64::MAX,
            },
        ];
        assert!(file_slices(b"abcd", &oversized).is_err());
    }

    #[test]
    fn uri_list_parsing_accepts_local_files_and_rejects_remote_paths() {
        let parsed = parse_uri_list(
            b"file:///tmp/a.txt\r\n# comment\n\nfile://localhost/tmp/b.txt\nfile:///tmp/a%20b.txt\n",
        )
        .expect("uri-list parses");
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/tmp/a.txt"),
                PathBuf::from("/tmp/b.txt"),
                PathBuf::from("/tmp/a b.txt"),
            ]
        );
        assert!(parse_uri_list(b"").expect("empty list is fine").is_empty());

        for bad in [
            "http://example.com/a",
            "file://remotehost/tmp/a",
            "file://relative",
            "file:///tmp/%",
            "file:///tmp/%2",
            "file:///tmp/%2g",
            "file:///tmp/a%00b",
            "file:///tmp/a#fragment",
            "file:///tmp/a?query",
        ] {
            assert!(
                parse_uri_list(bad.as_bytes()).is_err(),
                "accepted bad uri {bad:?}"
            );
        }
        assert!(parse_uri_list(b"file:///tmp/\xff").is_err());
    }

    #[test]
    fn uri_list_encoding_round_trips_special_names() {
        let paths = vec![
            PathBuf::from("/tmp/a b.txt"),
            PathBuf::from("/tmp/résumé#1?.txt"),
            PathBuf::from("/tmp/percent%name"),
        ];
        let encoded = encode_uri_list(&paths).expect("encode");
        assert_eq!(parse_uri_list(&encoded).expect("decode"), paths);
        assert!(encode_uri_list(&[]).is_err());
        assert!(encode_uri_list(&[PathBuf::from("relative")]).is_err());
    }

    #[test]
    fn local_uri_list_reads_only_regular_files_without_traversal() {
        let dir = tempfile::tempdir().expect("dir");
        fs::write(dir.path().join("alpha.txt"), b"alpha").expect("alpha");
        fs::write(dir.path().join("beta.txt"), b"beta").expect("beta");
        fs::create_dir(dir.path().join("nested")).expect("nested");
        fs::write(dir.path().join("nested/gamma.txt"), b"gamma").expect("gamma");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("secret"), b"secret").expect("secret");
        symlink(outside.path().join("secret"), dir.path().join("link")).expect("symlink");

        let paths = vec![
            dir.path().join("alpha.txt"),
            dir.path().join("beta.txt"),
            dir.path().join("alpha.txt"),
            dir.path().join("link"),
            dir.path().join("nested"),
            dir.path().join("nested/../alpha.txt"),
            dir.path().join("missing.txt"),
            dir.path().join("nested/gamma.txt"),
        ];
        let local = collect_local_files(&uri_list(&paths)).expect("collect");
        let contents: Vec<(&str, &[u8])> = local
            .files
            .iter()
            .map(|file| (file.name.as_str(), file.data.as_slice()))
            .collect();
        assert_eq!(
            contents,
            vec![
                ("alpha.txt", &b"alpha"[..]),
                ("beta.txt", &b"beta"[..]),
                ("gamma.txt", &b"gamma"[..]),
            ]
        );
        assert!(local.skipped >= 5, "skipped {}", local.skipped);
    }

    #[test]
    fn local_uri_list_dedupes_colliding_basenames() {
        let dir = tempfile::tempdir().expect("dir");
        fs::create_dir(dir.path().join("one")).expect("one");
        fs::create_dir(dir.path().join("two")).expect("two");
        fs::write(dir.path().join("one/dup.txt"), b"one").expect("one file");
        fs::write(dir.path().join("two/dup.txt"), b"two").expect("two file");
        let paths = vec![
            dir.path().join("one/dup.txt"),
            dir.path().join("two/dup.txt"),
        ];
        let local = collect_local_files(&uri_list(&paths)).expect("collect");
        let names: Vec<&str> = local.files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, vec!["dup.txt", "dup-1.txt"]);
        assert_eq!(local.files[0].data, b"one");
        assert_eq!(local.files[1].data, b"two");
    }

    #[test]
    fn local_uri_list_enforces_the_total_cap() {
        let dir = tempfile::tempdir().expect("dir");
        let huge = dir.path().join("huge.bin");
        let file = File::create(&huge).expect("create");
        file.set_len((CLIPBOARD_MAX_BYTES + 1) as u64)
            .expect("sparse file");
        let result = collect_local_files(&uri_list(&[huge]));
        assert!(
            matches!(result, Err(LocalFileError::TooLarge)),
            "unexpected result: {result:?}"
        );
    }

    #[test]
    fn assembly_round_trips_verified_chunks() {
        let id = [5u8; 16];
        let payload = LocalPayload::text(b"hello clipboard".repeat(6_000)).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let mut assembler = Assembler::default();
        let now = Instant::now();
        assembler
            .begin(offer_of(&messages), now)
            .expect("begin transfer");
        for message in &messages[1..messages.len() - 1] {
            if let ClipboardMessage::Chunk(chunk) = message {
                assembler.push(chunk.clone(), now).expect("chunk");
            }
        }
        let ready = assembler.finish(id, now).expect("finish");
        assert_eq!(ready.data, payload.data);
        assert_eq!(ready.offer.sha256, payload.sha256());
    }

    #[test]
    fn assembly_rejects_tampered_payloads() {
        let id = [6u8; 16];
        let payload = LocalPayload::text(b"tamper me".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let mut assembler = Assembler::default();
        let now = Instant::now();
        assembler
            .begin(offer_of(&messages), now)
            .expect("begin transfer");
        if let ClipboardMessage::Chunk(mut chunk) = messages[1].clone() {
            chunk.data[0] ^= 0xff;
            assembler.push(chunk, now).expect("chunk");
        }
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::HashMismatch
        );
    }

    #[test]
    fn assembly_enforces_offsets_and_limits() {
        let id = [7u8; 16];
        let payload = LocalPayload::text(b"offset check".repeat(4_000)).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        let second = match &messages[2] {
            ClipboardMessage::Chunk(chunk) => chunk.clone(),
            other => panic!("expected chunk: {other:?}"),
        };
        assert_eq!(
            assembler.push(second, now).unwrap_err(),
            AssemblyError::BadOffset
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        let oversized = ClipboardChunk {
            transfer_id: id,
            offset: 0,
            data: vec![0; CLIPBOARD_CHUNK_BYTES + 1],
        };
        assert_eq!(
            assembler.push(oversized, now).unwrap_err(),
            AssemblyError::TooLarge
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::Incomplete
        );
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::Unknown
        );
        assert_eq!(
            assembler.finish([0xee; 16], now).unwrap_err(),
            AssemblyError::Unknown
        );
    }

    #[test]
    fn assembly_expires_idle_transfers() {
        let id = [8u8; 16];
        let payload = LocalPayload::text(b"timeout".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();
        let late = now + TRANSFER_TTL + Duration::from_millis(1);

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.finish(id, late).unwrap_err(),
            AssemblyError::Expired
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer, now).expect("begin");
        if let ClipboardMessage::Chunk(chunk) = messages[1].clone() {
            assert_eq!(
                assembler.push(chunk, late).unwrap_err(),
                AssemblyError::Expired
            );
        }

        let mut assembler = Assembler::default();
        assembler.begin(offer_of(&messages), now).expect("begin");
        assert_eq!(assembler.expire(now), Vec::<[u8; 16]>::new());
        assert_eq!(assembler.expire(late), vec![id]);
        assert!(assembler.finish(id, late).is_err());
    }

    #[test]
    fn assembly_rejects_invalid_sensitive_and_unsupported_offers() {
        let id = [9u8; 16];
        let payload = LocalPayload::text(b"offer policy".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();

        let mut sensitive = offer.clone();
        sensitive.mimes.push("x-kde-passwordmanagerhint".to_owned());
        assert_eq!(
            Assembler::default().begin(sensitive, now).unwrap_err(),
            AssemblyError::Sensitive
        );

        let mut unsupported = offer.clone();
        unsupported.mime = "text/html".to_owned();
        assert_eq!(
            Assembler::default().begin(unsupported, now).unwrap_err(),
            AssemblyError::Unsupported
        );

        let mut invalid = offer.clone();
        invalid.mime.clear();
        assert_eq!(
            Assembler::default().begin(invalid, now).unwrap_err(),
            AssemblyError::InvalidOffer
        );

        let mut oversized = offer.clone();
        oversized.total = (CLIPBOARD_MAX_BYTES + 1) as u32;
        assert_eq!(
            Assembler::default().begin(oversized, now).unwrap_err(),
            AssemblyError::InvalidOffer
        );

        let mut files_mismatch = offer.clone();
        files_mismatch.kind = ClipboardKind::Files;
        files_mismatch.mime = URI_LIST_MIME.to_owned();
        files_mismatch.mimes = vec![URI_LIST_MIME.to_owned()];
        files_mismatch.files = vec![ClipboardFile {
            name: "a.txt".to_owned(),
            size: 99,
        }];
        assert_eq!(
            Assembler::default().begin(files_mismatch, now).unwrap_err(),
            AssemblyError::Unsupported
        );
    }

    #[test]
    fn assembly_enforces_duplicate_and_capacity_limits() {
        let payload = LocalPayload::text(b"capacity".to_vec()).expect("payload");
        let now = Instant::now();
        let mut assembler = Assembler::default();
        for index in 0..MAX_PENDING_TRANSFERS {
            let mut offer = offer_of(&payload.messages([index as u8; 16], PeerId([0; 16])));
            offer.sha256 = [index as u8; 32];
            assembler.begin(offer, now).expect("begin");
        }
        let mut extra = offer_of(&payload.messages([0x77; 16], PeerId([0; 16])));
        extra.sha256 = [0x77; 32];
        assert_eq!(
            assembler.begin(extra, now).unwrap_err(),
            AssemblyError::Capacity
        );

        let mut assembler = Assembler::default();
        let offer = offer_of(&payload.messages([0x11; 16], PeerId([0; 16])));
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.begin(offer, now).unwrap_err(),
            AssemblyError::Duplicate
        );
    }

    #[test]
    fn received_file_offer_requires_safe_names_and_exact_total() {
        let offer = ClipboardOffer {
            transfer_id: [0x12; 16],
            origin: PeerId([0; 16]),
            kind: ClipboardKind::Files,
            mime: URI_LIST_MIME.to_owned(),
            mimes: vec![URI_LIST_MIME.to_owned()],
            total: 4,
            sha256: sha256(b"data"),
            files: vec![ClipboardFile {
                name: "safe.txt".to_owned(),
                size: 4,
            }],
        };
        assert!(remote_offer_supported(&offer));

        let mut traversal = offer.clone();
        traversal.files[0].name = "../../.ssh/authorized_keys".to_owned();
        assert!(!remote_offer_supported(&traversal));

        let mut mismatch = offer.clone();
        mismatch.total = 5;
        assert!(!remote_offer_supported(&mismatch));

        let mut empty = offer;
        empty.files.clear();
        assert!(!remote_offer_supported(&empty));
    }

    #[test]
    fn received_transfer_directories_are_pruned() {
        let root = tempfile::tempdir().expect("tempdir");
        for index in 0..(MAX_RECEIVED_DIRS + 2) {
            let dir = root.path().join(format!("{index:032x}"));
            fs::create_dir(&dir).expect("dir");
            fs::write(dir.join("file.bin"), vec![7u8; 1024]).expect("file");
        }
        prune_received_dirs(root.path()).expect("prune");
        let count = fs::read_dir(root.path()).expect("read").count();
        assert!(count < MAX_RECEIVED_DIRS + 2, "old transfer dirs were kept");
    }
}
