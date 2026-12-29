//! Independent X11 clipboard backend using XFixes selection notifications.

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
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use limina_clipboard::cache;
use limina_clipboard::file_transfer::{
    FileListRejection, classify_file_paths, encode_gnome_copied_files, encode_uri_list,
};
use limina_clipboard::policy::{ClipboardClassification, classify_formats};
use limina_proto::{
    GNOME_COPIED_FILES_MIME, IMAGE_PNG_MIME, TEXT_HTML_MIME, TEXT_PLAIN_MIME, URI_LIST_MIME,
    is_sensitive_clipboard_mime,
};
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::{Interest, Mode, PostAction};
use tokio::sync::mpsc;
use x11rb::CURRENT_TIME;
use x11rb::NONE;
use x11rb::connection::Connection;
use x11rb::protocol::Event as X11Event;
use x11rb::protocol::xfixes::{
    self, ConnectionExt as _, SelectionEventMask, SelectionNotifyEvent as XfixesSelectionEvent,
};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use zeroize::Zeroizing;

use super::wayland::CommandSource;
use super::{BackendCommand, BackendInput, LocalCapture, RemotePayload, origin_bytes};

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type X11Result<T> = Result<T, String>;

const DEBOUNCE: Duration = Duration::from_millis(35);
const TARGET_TIMEOUT: Duration = Duration::from_millis(2000);
const INCR_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_TARGETS: usize = 512;
const MAX_TARGET_NAME: usize = 256;
const MAX_IMAGE_READ: usize = 64 * 1024 * 1024;
const MAX_FILE_LIST_READ: usize = 4 * 1024 * 1024;
const MAX_TEXT_READ: usize = 8 * 1024 * 1024;
const MAX_OUTBOUND_INCR: usize = 4;
const OUTBOUND_INCR_IDLE: Duration = Duration::from_secs(10);

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8_string: Atom,
    text_plain_utf8: Atom,
    text_plain: Atom,
    text_html_utf8: Atom,
    text_html: Atom,
    image_png: Atom,
    uri_list: Atom,
    gnome_copied_files: Atom,
    origin: Atom,
    capture_prop: Atom,
}

fn intern(connection: &RustConnection, name: &str) -> XResult<Atom> {
    Ok(connection
        .intern_atom(false, name.as_bytes())?
        .reply()?
        .atom)
}

impl Atoms {
    fn load(connection: &RustConnection, capture_prop: bool) -> XResult<Self> {
        Ok(Self {
            clipboard: intern(connection, "CLIPBOARD")?,
            targets: intern(connection, "TARGETS")?,
            timestamp: intern(connection, "TIMESTAMP")?,
            incr: intern(connection, "INCR")?,
            utf8_string: intern(connection, "UTF8_STRING")?,
            text_plain_utf8: intern(connection, TEXT_PLAIN_MIME)?,
            text_plain: intern(connection, "text/plain")?,
            text_html_utf8: intern(connection, TEXT_HTML_MIME)?,
            text_html: intern(connection, "text/html")?,
            image_png: intern(connection, IMAGE_PNG_MIME)?,
            uri_list: intern(connection, URI_LIST_MIME)?,
            gnome_copied_files: intern(connection, GNOME_COPIED_FILES_MIME)?,
            origin: intern(connection, limina_proto::LIMINA_ORIGIN_MIME)?,
            capture_prop: if capture_prop {
                intern(connection, "_LIMINA_CLIPBOARD_CAPTURE")?
            } else {
                Atom::from(0u32)
            },
        })
    }
}

#[derive(Clone, Copy)]
enum DataKind {
    Plain,
    Html,
    Png,
    UriList,
    GnomeFiles,
    Origin,
}

struct Published {
    plain: Option<Zeroizing<Vec<u8>>>,
    html: Option<Zeroizing<Vec<u8>>>,
    png: Option<Zeroizing<Vec<u8>>>,
    uri_list: Option<Zeroizing<Vec<u8>>>,
    gnome_files: Option<Zeroizing<Vec<u8>>>,
    origin: [u8; 24],
    selection_time: u32,
    targets: Vec<(Atom, DataKind)>,
}

impl Published {
    fn from_payload(atoms: &Atoms, payload: RemotePayload, selection_time: u32) -> Option<Self> {
        let origin = origin_bytes(payload.origin, payload.seq);
        let uri_list =
            (!payload.files.is_empty()).then(|| Zeroizing::new(encode_uri_list(&payload.files)));
        let gnome_files = (!payload.files.is_empty())
            .then(|| Zeroizing::new(encode_gnome_copied_files(&payload.files)));
        let mut targets = Vec::new();
        let mut push = |atom: Atom, kind: DataKind| {
            if !targets.iter().any(|(existing, _)| *existing == atom) {
                targets.push((atom, kind));
            }
        };
        if payload.plain.is_some() {
            push(atoms.text_plain_utf8, DataKind::Plain);
            push(atoms.utf8_string, DataKind::Plain);
            push(atoms.text_plain, DataKind::Plain);
        }
        if payload.html.is_some() {
            push(atoms.text_html_utf8, DataKind::Html);
            push(atoms.text_html, DataKind::Html);
        }
        if payload.png.is_some() {
            push(atoms.image_png, DataKind::Png);
        }
        if uri_list.is_some() {
            push(atoms.uri_list, DataKind::UriList);
            push(atoms.gnome_copied_files, DataKind::GnomeFiles);
        }
        push(atoms.origin, DataKind::Origin);
        if targets.is_empty() {
            return None;
        }
        Some(Self {
            plain: payload.plain,
            html: payload.html,
            png: payload.png,
            uri_list,
            gnome_files,
            origin,
            selection_time,
            targets,
        })
    }

    fn data(&self, kind: DataKind) -> &[u8] {
        match kind {
            DataKind::Plain => self.plain.as_deref().map(Vec::as_slice).unwrap_or(&[]),
            DataKind::Html => self.html.as_deref().map(Vec::as_slice).unwrap_or(&[]),
            DataKind::Png => self.png.as_deref().map(Vec::as_slice).unwrap_or(&[]),
            DataKind::UriList => self.uri_list.as_deref().map(Vec::as_slice).unwrap_or(&[]),
            DataKind::GnomeFiles => self
                .gnome_files
                .as_deref()
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            DataKind::Origin => &self.origin,
        }
    }
}

struct OutboundIncr {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Zeroizing<Vec<u8>>,
    offset: usize,
    chunk_size: usize,
    last_activity: Instant,
}

impl OutboundIncr {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        if self.offset >= self.data.len() {
            return None;
        }
        let end = self
            .offset
            .saturating_add(self.chunk_size)
            .min(self.data.len());
        let chunk = self.data.get(self.offset..end).map(|slice| slice.to_vec());
        self.offset = end;
        chunk
    }
}

struct PendingLocal {
    deadline: Instant,
    generation: u64,
}

struct CaptureResult {
    generation: u64,
    outcome: BackendInput,
}

struct X11State {
    connection: RustConnection,
    window: Window,
    atoms: Atoms,
    max_request_bytes: u32,
    input_tx: mpsc::Sender<BackendInput>,
    capture_tx: calloop::channel::Sender<CaptureResult>,
    server_time: u32,
    generation: u64,
    pending_local: Option<PendingLocal>,
    capture_in_flight: bool,
    published: Option<Published>,
    outbound: HashMap<(Window, Atom), OutboundIncr>,
    enabled: bool,
    fatal_error: Option<String>,
    stopped: bool,
}

pub(super) fn run(
    command_rx: &mut mpsc::Receiver<BackendCommand>,
    input_tx: mpsc::Sender<BackendInput>,
) -> Result<(), String> {
    let (connection, screen_num) =
        x11rb::connect(None).map_err(|err| format!("X11 connection failed: {err}"))?;
    connection
        .xfixes_query_version(5, 0)
        .map_err(|err| format!("XFixes query failed: {err}"))?
        .reply()
        .map_err(|err| format!("XFixes unavailable: {err}"))?;
    let root = connection
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| "missing X11 screen".to_owned())?
        .root;
    let atoms = Atoms::load(&connection, false).map_err(|err| err.to_string())?;
    let window = connection.generate_id().map_err(|err| err.to_string())?;
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|err| err.to_string())?;
    connection
        .xfixes_select_selection_input(
            window,
            atoms.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER,
        )
        .map_err(|err| err.to_string())?;
    connection.flush().map_err(|err| err.to_string())?;
    let max_request_bytes = u32::from(connection.setup().maximum_request_length)
        .saturating_mul(4)
        .max(4096);
    let x11_fd = connection
        .stream()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|err| format!("X11 connection fd clone failed: {err}"))?;
    let mut event_loop: calloop::EventLoop<X11State> =
        calloop::EventLoop::try_new().map_err(|err| format!("event loop failed: {err}"))?;
    let loop_handle = event_loop.handle();
    loop_handle
        .insert_source(
            Generic::new(x11_fd, Interest::READ, Mode::Level),
            |_, _, state| {
                state.drain_x11_events();
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| format!("X11 event source failed: {err}"))?;
    let (capture_tx, capture_channel) = calloop::channel::channel();
    let command_source = CommandSource::new(command_rx)?;
    let mut state = X11State {
        connection,
        window,
        atoms,
        max_request_bytes,
        input_tx,
        capture_tx,
        server_time: 1,
        generation: 0,
        pending_local: None,
        capture_in_flight: false,
        published: None,
        outbound: HashMap::new(),
        enabled: false,
        fatal_error: None,
        stopped: false,
    };
    loop_handle
        .insert_source(capture_channel, |event, &mut (), state| {
            if let calloop::channel::Event::Msg(result) = event {
                state.on_capture_result(result);
            }
        })
        .map_err(|err| format!("X11 capture channel failed: {err}"))?;
    loop_handle
        .insert_source(command_source, |command, &mut (), state| {
            state.on_command(command);
        })
        .map_err(|err| format!("X11 command channel failed: {err}"))?;
    eprintln!("limina-bridge: clipboard via X11 selection");
    loop {
        state.drain_x11_events();
        if state.stopped {
            return Ok(());
        }
        state.tick(Instant::now());
        if let Err(err) = state.connection.flush() {
            eprintln!("limina-bridge: X11 clipboard flush failed: {err}");
            return Ok(());
        }
        if let Some(err) = state.fatal_error.take() {
            return Err(err);
        }
        let now = Instant::now();
        let timeout = state
            .next_deadline(now)
            .map(|deadline| deadline.saturating_duration_since(now));
        if let Err(err) = event_loop.dispatch(timeout, &mut state) {
            return Err(format!("X11 event loop failed: {err}"));
        }
        if let Some(err) = state.fatal_error.take() {
            return Err(err);
        }
        if state.stopped {
            return Ok(());
        }
    }
}

impl X11State {
    fn drain_x11_events(&mut self) {
        loop {
            match self.connection.poll_for_event() {
                Ok(Some(event)) => self.on_event(event),
                Ok(None) => break,
                Err(err) => {
                    eprintln!("limina-bridge: X11 clipboard event error: {err}");
                    self.stopped = true;
                    break;
                }
            }
        }
    }

    fn on_command(&mut self, command: BackendCommand) {
        match command {
            BackendCommand::Publish(payload) => {
                if self.enabled
                    && let Err(err) = self.publish(payload)
                {
                    self.fatal_error = Some(err);
                }
            }
            BackendCommand::SetEnabled(enabled) => {
                self.enabled = enabled;
                if !enabled {
                    self.generation = self.generation.saturating_add(1);
                    self.pending_local = None;
                }
            }
        }
    }

    fn on_capture_result(&mut self, result: CaptureResult) {
        self.capture_in_flight = false;
        if result.generation == self.generation {
            let _ = self.input_tx.blocking_send(result.outcome);
        }
    }

    fn next_deadline(&self, _now: Instant) -> Option<Instant> {
        let pending_local = if self.capture_in_flight {
            None
        } else {
            self.pending_local.as_ref().map(|pending| pending.deadline)
        };
        let outbound = self
            .outbound
            .values()
            .map(|session| session.last_activity + OUTBOUND_INCR_IDLE)
            .min();
        match (pending_local, outbound) {
            (Some(pending), Some(outbound)) => Some(pending.min(outbound)),
            (pending, outbound) => pending.or(outbound),
        }
    }

    fn tick(&mut self, now: Instant) {
        if !self.capture_in_flight
            && self
                .pending_local
                .as_ref()
                .is_some_and(|pending| now >= pending.deadline)
        {
            let Some(pending) = self.pending_local.take() else {
                return;
            };
            let tx = self.capture_tx.clone();
            let generation = pending.generation;
            self.capture_in_flight = true;
            if thread::Builder::new()
                .name("limina-x11-capture".to_owned())
                .spawn(move || {
                    let outcome = capture_selection().unwrap_or(BackendInput::Ignored);
                    let _ = tx.send(CaptureResult {
                        generation,
                        outcome,
                    });
                })
                .is_err()
            {
                self.capture_in_flight = false;
            }
        }
        let expired: Vec<(Window, Atom)> = self
            .outbound
            .iter()
            .filter(|(_, session)| {
                now.saturating_duration_since(session.last_activity) >= OUTBOUND_INCR_IDLE
            })
            .map(|(key, _)| *key)
            .collect();
        for key in expired {
            self.outbound.remove(&key);
        }
    }

    fn on_event(&mut self, event: X11Event) {
        if let X11Event::XfixesSelectionNotify(selection) = &event {
            self.on_selection_change(*selection);
        }
        if let X11Event::SelectionRequest(request) = &event
            && let Err(err) = self.on_selection_request(*request)
        {
            eprintln!("limina-bridge: X11 selection request failed: {err}");
        }
        if let X11Event::PropertyNotify(notify) = &event {
            self.server_time = self.server_time.max(notify.time.max(1));
            if notify.state == Property::DELETE
                && let Err(err) = self.advance_outbound((notify.window, notify.atom))
            {
                eprintln!("limina-bridge: X11 INCR advance failed: {err}");
            }
        }
        if let X11Event::SelectionClear(clear) = &event
            && clear.selection == self.atoms.clipboard
            && clear.owner == self.window
        {
            self.published = None;
        }
    }

    fn on_selection_change(&mut self, event: XfixesSelectionEvent) {
        if event.window != self.window
            || event.selection != self.atoms.clipboard
            || event.subtype != xfixes::SelectionEvent::SET_SELECTION_OWNER
        {
            return;
        }
        self.server_time = self.server_time.max(event.timestamp.max(1));
        if event.owner == self.window {
            return;
        }
        self.published = None;
        if !self.enabled {
            self.generation = self.generation.saturating_add(1);
            self.pending_local = None;
            return;
        }
        if event.owner == NONE {
            self.generation = self.generation.saturating_add(1);
            self.pending_local = None;
            let _ = self.input_tx.blocking_send(BackendInput::Ignored);
            return;
        }
        if self.capture_in_flight {
            self.pending_local = Some(PendingLocal {
                deadline: Instant::now() + DEBOUNCE,
                generation: self.generation,
            });
            return;
        }
        self.generation = self.generation.saturating_add(1);
        self.pending_local = Some(PendingLocal {
            deadline: Instant::now() + DEBOUNCE,
            generation: self.generation,
        });
    }

    fn publish(&mut self, payload: RemotePayload) -> X11Result<()> {
        if !self.enabled {
            return Ok(());
        }
        self.generation = self.generation.saturating_add(1);
        self.pending_local = None;
        let selection_time = self.server_time.max(1);
        let Some(published) = Published::from_payload(&self.atoms, payload, selection_time) else {
            return Ok(());
        };
        let current_owner = self
            .connection
            .get_selection_owner(self.atoms.clipboard)
            .map_err(|err| err.to_string())?
            .reply()
            .map_err(|err| err.to_string())?
            .owner;
        self.published = Some(published);
        if current_owner != self.window {
            self.connection
                .set_selection_owner(self.window, self.atoms.clipboard, CURRENT_TIME)
                .map_err(|err| err.to_string())?;
        }
        self.connection.flush().map_err(|err| err.to_string())?;
        Ok(())
    }

    fn on_selection_request(&mut self, request: SelectionRequestEvent) -> X11Result<()> {
        if request.owner != self.window || request.selection != self.atoms.clipboard {
            return Ok(());
        }
        self.server_time = self.server_time.max(request.time.max(1));
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let Some(published) = self.published.as_ref() else {
            return self.send_notify(request.requestor, request.target, NONE, request.time);
        };
        if request.target == self.atoms.targets {
            let mut values = vec![self.atoms.targets, self.atoms.timestamp];
            values.extend(published.targets.iter().map(|(atom, _)| *atom));
            self.write_atoms(request.requestor, property, &values)?;
            return self.send_notify(request.requestor, request.target, property, request.time);
        }
        if request.target == self.atoms.timestamp {
            let value = published.selection_time.to_ne_bytes();
            self.connection
                .change_property(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    u32::from(AtomEnum::INTEGER),
                    32,
                    1,
                    &value,
                )
                .map_err(|err| err.to_string())?;
            return self.send_notify(request.requestor, request.target, property, request.time);
        }
        let Some((_, kind)) = published
            .targets
            .iter()
            .find(|(atom, _)| *atom == request.target)
            .copied()
        else {
            return self.send_notify(request.requestor, request.target, NONE, request.time);
        };
        let data = published.data(kind);
        if data.is_empty() {
            return self.send_notify(request.requestor, request.target, NONE, request.time);
        }
        let direct_limit =
            usize::try_from(self.max_request_bytes.saturating_sub(1024)).unwrap_or(0);
        if data.len() <= direct_limit {
            let length = u32::try_from(data.len()).map_err(|_| "property length overflow")?;
            self.connection
                .change_property(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    request.target,
                    8,
                    length,
                    data,
                )
                .map_err(|err| err.to_string())?;
            return self.send_notify(request.requestor, request.target, property, request.time);
        }
        if self.outbound.len() >= MAX_OUTBOUND_INCR {
            return self.send_notify(request.requestor, request.target, NONE, request.time);
        }
        let length = u32::try_from(data.len()).map_err(|_| "property length overflow")?;
        let chunk_size = usize::try_from(self.max_request_bytes.saturating_sub(1024))
            .unwrap_or(4096)
            .clamp(4096, 256 * 1024);
        self.connection
            .change_window_attributes(
                request.requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .map_err(|err| err.to_string())?;
        self.connection
            .change_property(
                PropMode::REPLACE,
                request.requestor,
                property,
                self.atoms.incr,
                32,
                1,
                &length.to_ne_bytes(),
            )
            .map_err(|err| err.to_string())?;
        self.outbound.insert(
            (request.requestor, property),
            OutboundIncr {
                requestor: request.requestor,
                property,
                target: request.target,
                data: Zeroizing::new(data.to_vec()),
                offset: 0,
                chunk_size,
                last_activity: Instant::now(),
            },
        );
        self.send_notify(request.requestor, request.target, property, request.time)
    }

    fn advance_outbound(&mut self, key: (Window, Atom)) -> X11Result<()> {
        let Some(session) = self.outbound.get_mut(&key) else {
            return Ok(());
        };
        session.last_activity = Instant::now();
        match session.next_chunk() {
            Some(chunk) => {
                let length = u32::try_from(chunk.len()).map_err(|_| "chunk too large")?;
                self.connection
                    .change_property(
                        PropMode::REPLACE,
                        session.requestor,
                        session.property,
                        session.target,
                        8,
                        length,
                        &chunk,
                    )
                    .map_err(|err| err.to_string())?;
            }
            None => {
                self.connection
                    .change_property(
                        PropMode::REPLACE,
                        session.requestor,
                        session.property,
                        session.target,
                        8,
                        0,
                        &[],
                    )
                    .map_err(|err| err.to_string())?;
                self.outbound.remove(&key);
            }
        }
        Ok(())
    }

    fn write_atoms(&self, window: Window, property: Atom, values: &[Atom]) -> X11Result<()> {
        let length = u32::try_from(values.len()).map_err(|_| "atom list too long")?;
        let mut bytes = Vec::with_capacity(values.len().saturating_mul(4));
        for value in values {
            let raw: u32 = *value;
            bytes.extend_from_slice(&raw.to_ne_bytes());
        }
        self.connection
            .change_property(
                PropMode::REPLACE,
                window,
                property,
                u32::from(AtomEnum::ATOM),
                32,
                length,
                &bytes,
            )
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    fn send_notify(
        &self,
        requestor: Window,
        target: Atom,
        property: Atom,
        time: u32,
    ) -> X11Result<()> {
        let event = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time,
            requestor,
            selection: self.atoms.clipboard,
            target,
            property,
        };
        self.connection
            .send_event(false, requestor, EventMask::NO_EVENT, event)
            .map_err(|err| err.to_string())?;
        self.connection.flush().map_err(|err| err.to_string())?;
        Ok(())
    }
}

fn text_fallback_capture(html: Option<Vec<u8>>, plain: Option<Vec<u8>>) -> BackendInput {
    match (html, plain) {
        (html, Some(plain)) => BackendInput::Local(LocalCapture {
            html,
            plain: Some(plain),
            image: None,
        }),
        _ => BackendInput::Ignored,
    }
}

fn capture_selection() -> Option<BackendInput> {
    let (connection, _screen) = x11rb::connect(None).ok()?;
    let atoms = Atoms::load(&connection, true).ok()?;
    let window = connection.generate_id().ok()?;
    connection
        .create_window(
            0,
            window,
            connection.setup().roots.first()?.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?;
    connection.flush().ok()?;
    let raw_targets = read_target(
        &connection,
        &atoms,
        window,
        atoms.targets,
        MAX_TARGETS.saturating_mul(4).max(4096),
    )
    .ok()?;
    let mut targets: Vec<(String, Atom)> = Vec::new();
    let (atom_chunks, _) = raw_targets.as_chunks::<4>();
    for &atom_bytes in atom_chunks.iter().take(MAX_TARGETS) {
        let atom = Atom::from(u32::from_ne_bytes(atom_bytes));
        let Ok(cookie) = connection.get_atom_name(atom) else {
            continue;
        };
        let Ok(reply) = cookie.reply() else {
            continue;
        };
        if reply.name.is_empty() || reply.name.len() > MAX_TARGET_NAME {
            continue;
        }
        let Ok(name) = String::from_utf8(reply.name) else {
            continue;
        };
        if is_sensitive_clipboard_mime(&name) {
            return Some(BackendInput::Sensitive);
        }
        if !targets
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
        {
            targets.push((name, atom));
        }
    }
    let names: Vec<String> = targets.iter().map(|(name, _)| name.clone()).collect();
    if names
        .iter()
        .any(|name| name.eq_ignore_ascii_case(limina_proto::LIMINA_ORIGIN_MIME))
    {
        return Some(BackendInput::Ignored);
    }
    let classification = classify_formats(&names, None);
    if classification == ClipboardClassification::Sensitive {
        return Some(BackendInput::Sensitive);
    }
    let outcome = match classification {
        ClipboardClassification::Image => {
            let Some((name, atom)) = find_target(
                &targets,
                &[IMAGE_PNG_MIME, "image/webp", "image/jpeg", "image/bmp"],
            ) else {
                return Some(BackendInput::Ignored);
            };
            match read_target(&connection, &atoms, window, atom, MAX_IMAGE_READ) {
                Ok(bytes) => BackendInput::Local(LocalCapture {
                    html: None,
                    plain: None,
                    image: Some((name, bytes)),
                }),
                Err(_) => BackendInput::Ignored,
            }
        }
        ClipboardClassification::RichText => {
            let Some((_, plain_atom)) =
                find_target(&targets, &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"])
            else {
                return Some(BackendInput::Ignored);
            };
            let html =
                find_target(&targets, &[TEXT_HTML_MIME, "text/html"]).and_then(|(_, atom)| {
                    read_target(&connection, &atoms, window, atom, MAX_TEXT_READ).ok()
                });
            match read_target(&connection, &atoms, window, plain_atom, MAX_TEXT_READ) {
                Ok(plain) => BackendInput::Local(LocalCapture {
                    html,
                    plain: Some(plain),
                    image: None,
                }),
                Err(_) => BackendInput::Ignored,
            }
        }
        ClipboardClassification::Text => {
            let Some((_, plain_atom)) =
                find_target(&targets, &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"])
            else {
                return Some(BackendInput::Ignored);
            };
            match read_target(&connection, &atoms, window, plain_atom, MAX_TEXT_READ) {
                Ok(plain) => BackendInput::Local(LocalCapture {
                    html: None,
                    plain: Some(plain),
                    image: None,
                }),
                Err(_) => BackendInput::Ignored,
            }
        }
        ClipboardClassification::Sensitive => BackendInput::Sensitive,
        ClipboardClassification::FilesCandidate => {
            let Some((mime, atom)) =
                find_target(&targets, &[GNOME_COPIED_FILES_MIME, URI_LIST_MIME])
            else {
                return Some(BackendInput::Ignored);
            };
            let decoded = match read_target(&connection, &atoms, window, atom, MAX_FILE_LIST_READ) {
                Ok(bytes) => {
                    let roots: Vec<PathBuf> = cache::default_cache_root().into_iter().collect();
                    classify_file_paths(&mime, &bytes, &roots)
                }
                Err(_) => Err(FileListRejection::NotFileList),
            };
            match decoded {
                Ok(paths) => BackendInput::LocalFiles(paths),
                Err(FileListRejection::Rejected) => BackendInput::Ignored,
                Err(FileListRejection::NotFileList) => {
                    let html = find_target(&targets, &[TEXT_HTML_MIME, "text/html"]).and_then(
                        |(_, atom)| {
                            read_target(&connection, &atoms, window, atom, MAX_TEXT_READ).ok()
                        },
                    );
                    let plain =
                        find_target(&targets, &[TEXT_PLAIN_MIME, "UTF8_STRING", "text/plain"])
                            .and_then(|(_, atom)| {
                                read_target(&connection, &atoms, window, atom, MAX_TEXT_READ).ok()
                            });
                    text_fallback_capture(html, plain)
                }
            }
        }
        ClipboardClassification::Ignored => BackendInput::Ignored,
    };
    Some(outcome)
}

fn find_target(targets: &[(String, Atom)], preferred: &[&str]) -> Option<(String, Atom)> {
    for wanted in preferred {
        if let Some((name, atom)) = targets
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
        {
            return Some((name.clone(), *atom));
        }
    }
    for wanted in preferred {
        let wanted_base = super::base_mime(wanted);
        if let Some((name, atom)) = targets
            .iter()
            .find(|(name, _)| super::base_mime(name) == wanted_base)
        {
            return Some((name.clone(), *atom));
        }
    }
    None
}

fn read_target(
    connection: &RustConnection,
    atoms: &Atoms,
    window: Window,
    target: Atom,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    connection
        .convert_selection(
            window,
            atoms.clipboard,
            target,
            atoms.capture_prop,
            CURRENT_TIME,
        )
        .map_err(|err| err.to_string())?;
    connection.flush().map_err(|err| err.to_string())?;
    let notify = wait_selection_notify(connection, window, atoms, target, TARGET_TIMEOUT)?;
    if notify.property == NONE {
        return Err("selection conversion refused".to_owned());
    }
    let long_length = u32::try_from(max_bytes / 4 + 1).unwrap_or(u32::MAX);
    let reply = connection
        .get_property(
            true,
            window,
            atoms.capture_prop,
            u32::from(AtomEnum::ANY),
            0,
            long_length,
        )
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?;
    if reply.type_ == atoms.incr {
        let deadline = Instant::now() + INCR_TIMEOUT;
        let mut out = Vec::new();
        loop {
            let mut new_value = false;
            while !new_value && Instant::now() < deadline {
                match connection.poll_for_event() {
                    Ok(Some(X11Event::PropertyNotify(notify)))
                        if notify.window == window
                            && notify.atom == atoms.capture_prop
                            && notify.state == Property::NEW_VALUE =>
                    {
                        new_value = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => thread::sleep(Duration::from_millis(2)),
                    Err(err) => return Err(err.to_string()),
                }
            }
            if !new_value {
                return Err("INCR read timed out".to_owned());
            }
            let reply = connection
                .get_property(
                    true,
                    window,
                    atoms.capture_prop,
                    u32::from(AtomEnum::ANY),
                    0,
                    long_length,
                )
                .map_err(|err| err.to_string())?
                .reply()
                .map_err(|err| err.to_string())?;
            if reply.format != 8 {
                return Err("INCR chunk has wrong format".to_owned());
            }
            if reply.value.is_empty() {
                break;
            }
            if out.len().saturating_add(reply.value.len()) > max_bytes {
                return Err("INCR selection exceeds limit".to_owned());
            }
            out.extend_from_slice(&reply.value);
        }
        if out.is_empty() {
            return Err("INCR selection is empty".to_owned());
        }
        Ok(out)
    } else {
        let expected_format = if target == atoms.targets { 32 } else { 8 };
        if reply.format != expected_format {
            return Err("selection property has wrong format".to_owned());
        }
        if reply.value.is_empty() || reply.value.len() > max_bytes {
            return Err("selection property is empty or too large".to_owned());
        }
        Ok(reply.value)
    }
}

fn wait_selection_notify(
    connection: &RustConnection,
    window: Window,
    atoms: &Atoms,
    target: Atom,
    timeout: Duration,
) -> Result<SelectionNotifyEvent, String> {
    let deadline = Instant::now() + timeout;
    loop {
        while let Ok(Some(event)) = connection.poll_for_event() {
            if let X11Event::SelectionNotify(notify) = event
                && notify.requestor == window
                && notify.selection == atoms.clipboard
                && notify.target == target
            {
                return Ok(notify);
            }
        }
        if Instant::now() >= deadline {
            return Err("selection request timed out".to_owned());
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(test)]
mod tests {
    use super::text_fallback_capture;
    use crate::clipboard::BackendInput;

    #[test]
    fn url_uri_candidate_falls_back_to_plain_text() {
        match text_fallback_capture(None, Some(b"https://example.com".to_vec())) {
            BackendInput::Local(capture) => {
                assert_eq!(
                    capture.plain.as_deref(),
                    Some(b"https://example.com".as_slice())
                );
            }
            BackendInput::LocalFiles(_) | BackendInput::Sensitive | BackendInput::Ignored => {
                panic!("expected plain text fallback")
            }
        }
        assert!(matches!(
            text_fallback_capture(Some(b"<a>x</a>".to_vec()), None),
            BackendInput::Ignored
        ));
    }
}
