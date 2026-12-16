//! Windows text-clipboard listener and writer owned by the normal-user agent.
//!
//! The helper never owns clipboard APIs; the agent connects to the node
//! control pipe for local/remote clipboard messages and uses a hidden window
//! on the interactive desktop for clipboard notifications.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use limina_ipc::{ClipboardEvent, Command, Reply};
use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardKind, ClipboardMessage,
    ClipboardOffer, PeerId,
};
use sha2::{Digest, Sha256};

#[cfg(windows)]
const CLIPBOARD_RETRY_ATTEMPTS: usize = 6;
#[cfg(windows)]
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(10);
#[cfg(windows)]
const CF_UNICODETEXT_FORMAT: u32 = 13;

const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const SUBSCRIBE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(windows)]
const CLIPBOARD_STATUS_POLL: Duration = Duration::from_secs(2);

/// Tracks clipboard sequence numbers produced by our own remote writes.
#[derive(Debug, Default)]
pub(crate) struct SequenceGate {
    suppressed: Option<u32>,
    last_seen: Option<u32>,
}

impl SequenceGate {
    pub(crate) fn suppress_next(&mut self, sequence: u32) {
        if sequence != 0 {
            self.suppressed = Some(sequence);
        }
    }

    pub(crate) fn should_emit(&mut self, sequence: u32) -> bool {
        if sequence == 0 {
            return false;
        }
        if self.suppressed == Some(sequence) {
            self.suppressed = None;
            self.last_seen = Some(sequence);
            return false;
        }
        self.suppressed = None;
        if self.last_seen == Some(sequence) {
            return false;
        }
        self.last_seen = Some(sequence);
        true
    }
}

#[cfg(windows)]
pub(crate) fn retry_bounded<T, E, F>(
    attempts: usize,
    delay: Duration,
    mut operation: F,
) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let attempts = attempts.max(1);
    let mut last = None;
    for attempt in 0..attempts {
        match operation() {
            Ok(value) => return Ok(value),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < attempts && !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.expect("bounded retry always executes at least one attempt"))
}

#[cfg(windows)]
pub(crate) fn encode_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub(crate) fn decode_utf16(units: &[u16]) -> Option<String> {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16(&units[..end]).ok()
}

fn clipboard_sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Bounded latest-wins slot for writes/events that may arrive while the
/// consumer is busy with a previous update.
#[derive(Debug, Default)]
struct LatestSlot {
    latest: Mutex<Option<String>>,
}

impl LatestSlot {
    fn replace(&self, text: String) {
        *self
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(text);
    }

    fn take(&self) -> Option<String> {
        self.latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

async fn next_local_event(rx: &mut tokio::sync::watch::Receiver<Option<String>>) -> Option<String> {
    loop {
        match rx.changed().await {
            Ok(()) => {
                if let Some(text) = rx.borrow_and_update().clone() {
                    return Some(text);
                }
            }
            Err(_) => return None,
        }
    }
}

async fn with_timeout<T, F>(timeout: Duration, future: F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "clipboard control operation timed out",
        )),
    }
}

fn text_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

pub(crate) fn local_text_messages(
    text: &str,
    transfer_id: [u8; 16],
) -> Result<Vec<ClipboardMessage>, &'static str> {
    if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
        return Err("clipboard text is empty, contains NUL, or exceeds the size limit");
    }
    let bytes = text.as_bytes();
    let mut messages = Vec::with_capacity(bytes.len().div_ceil(CLIPBOARD_CHUNK_BYTES) + 2);
    messages.push(ClipboardMessage::Offer(ClipboardOffer {
        transfer_id,
        origin: PeerId([0; 16]),
        kind: ClipboardKind::Text,
        mime: "text/plain;charset=utf-8".to_owned(),
        mimes: vec![
            "text/plain;charset=utf-8".to_owned(),
            "UTF8_STRING".to_owned(),
            "text/plain".to_owned(),
        ],
        total: bytes.len() as u32,
        sha256: clipboard_sha256(bytes),
        files: Vec::new(),
    }));
    for (index, chunk) in bytes.chunks(CLIPBOARD_CHUNK_BYTES).enumerate() {
        messages.push(ClipboardMessage::Chunk(ClipboardChunk {
            transfer_id,
            offset: (index * CLIPBOARD_CHUNK_BYTES) as u32,
            data: chunk.to_vec(),
        }));
    }
    messages.push(ClipboardMessage::Complete { transfer_id });
    Ok(messages)
}

struct PendingText {
    offer: ClipboardOffer,
    data: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct ClipboardAssembler {
    pending: HashMap<[u8; 16], PendingText>,
}

impl ClipboardAssembler {
    pub(crate) fn observe(&mut self, message: ClipboardMessage) -> Option<String> {
        if !message.validate() {
            return None;
        }
        match message {
            ClipboardMessage::Offer(offer) => {
                if offer.kind != ClipboardKind::Text
                    || !text_mime(&offer.mime)
                    || offer.total == 0
                    || !offer.files.is_empty()
                    || limina_proto::clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    return None;
                }
                if self.pending.len() >= 8 {
                    if let Some(oldest) = self.pending.keys().next().copied() {
                        self.pending.remove(&oldest);
                    }
                }
                let transfer_id = offer.transfer_id;
                self.pending.insert(
                    transfer_id,
                    PendingText {
                        offer,
                        data: Vec::new(),
                    },
                );
                None
            }
            ClipboardMessage::Chunk(chunk) => {
                let pending = self.pending.get_mut(&chunk.transfer_id)?;
                let expected = pending.data.len();
                let next = expected.checked_add(chunk.data.len());
                if chunk.offset as usize != expected
                    || next.is_none_or(|next| {
                        next > pending.offer.total as usize || next > CLIPBOARD_MAX_BYTES
                    })
                {
                    self.pending.remove(&chunk.transfer_id);
                    return None;
                }
                pending.data.extend_from_slice(&chunk.data);
                None
            }
            ClipboardMessage::Complete { transfer_id } => {
                let pending = self.pending.remove(&transfer_id)?;
                if pending.data.len() != pending.offer.total as usize
                    || clipboard_sha256(&pending.data) != pending.offer.sha256
                {
                    return None;
                }
                let text = String::from_utf8(pending.data).ok()?;
                (!text.is_empty() && text.len() <= CLIPBOARD_MAX_BYTES && !text.contains('\0'))
                    .then_some(text)
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                self.pending.remove(&transfer_id);
                None
            }
        }
    }
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::thread::{self, JoinHandle};
    use tokio::sync::watch;

    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetMessageW, GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
        SetWindowLongPtrW, TranslateMessage, UnregisterClassW, WM_APP, WM_CLIPBOARDUPDATE,
        WM_CLOSE, WNDCLASSW, WS_EX_TOOLWINDOW,
    };

    const WM_APP_CLIPBOARD_WRITE: u32 = WM_APP + 2;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WorkerState {
        gate: Arc<Mutex<SequenceGate>>,
        events: watch::Sender<Option<String>>,
        writes: Arc<LatestSlot>,
    }

    fn exclusion_formats() -> io::Result<(u32, u32, u32)> {
        use std::sync::LazyLock;

        static FORMATS: LazyLock<(u32, u32, u32)> = LazyLock::new(|| {
            // SAFETY: the wide strings are NUL-terminated and live for each
            // synchronous RegisterClipboardFormatW call.
            unsafe {
                let exclude = wide("ExcludeClipboardContentFromMonitorProcessing");
                let history = wide("CanIncludeInClipboardHistory");
                let cloud = wide("CanUploadToCloudClipboard");
                (
                    RegisterClipboardFormatW(exclude.as_ptr()),
                    RegisterClipboardFormatW(history.as_ptr()),
                    RegisterClipboardFormatW(cloud.as_ptr()),
                )
            }
        });
        let formats = *FORMATS;
        if formats.0 == 0 || formats.1 == 0 || formats.2 == 0 {
            return Err(io::Error::other(
                "cannot register Windows clipboard exclusion formats",
            ));
        }
        Ok(formats)
    }

    fn read_clipboard_flag(handle: HGLOBAL) -> io::Result<u32> {
        // SAFETY: handle is a clipboard HGLOBAL protected by the open clipboard.
        let size = unsafe { GlobalSize(handle) };
        if size < std::mem::size_of::<u32>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard exclusion flag is too small",
            ));
        }
        // SAFETY: the handle was returned by GetClipboardData and remains valid
        // while the clipboard is open on this thread.
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut value = 0u32;
        // SAFETY: GlobalLock returned writable memory of at least four bytes;
        // the unlock is paired with the successful lock.
        unsafe {
            std::ptr::copy_nonoverlapping(pointer.cast::<u32>(), &mut value, 1);
            let _ = GlobalUnlock(handle);
        }
        Ok(value)
    }

    fn optional_clipboard_flag(format: u32) -> io::Result<Option<u32>> {
        // SAFETY: the caller holds the clipboard open on this thread and
        // `format` was returned by RegisterClipboardFormatW.
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            Ok(None)
        } else {
            read_clipboard_flag(handle).map(Some)
        }
    }

    fn clipboard_is_excluded() -> io::Result<bool> {
        let (exclude_format, history_format, cloud_format) = exclusion_formats()?;
        // SAFETY: the caller holds the clipboard open on this thread and the
        // exclusion format was registered by exclusion_formats.
        let marker_present = unsafe { IsClipboardFormatAvailable(exclude_format) } != 0;
        if marker_present {
            return Ok(true);
        }
        let history = optional_clipboard_flag(history_format)?;
        let cloud = optional_clipboard_flag(cloud_format)?;
        Ok(history == Some(0) || cloud == Some(0))
    }

    fn read_clipboard_text(hwnd: HWND) -> io::Result<Option<String>> {
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            // SAFETY: the hidden window belongs to this thread and is valid
            // for the lifetime of the clipboard worker.
            if unsafe { OpenClipboard(hwnd) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| -> io::Result<Option<String>> {
                if clipboard_is_excluded()? {
                    return Ok(None);
                }
                // SAFETY: the clipboard is open for this thread and the format
                // code is the documented CF_UNICODETEXT value.
                let handle: HGLOBAL = unsafe { GetClipboardData(CF_UNICODETEXT_FORMAT) };
                if handle.is_null() {
                    return Ok(None);
                }
                // SAFETY: the handle was returned by GetClipboardData; its
                // size bounds the read below.
                let size = unsafe { GlobalSize(handle) };
                if size == 0 {
                    return Ok(None);
                }
                if size > (CLIPBOARD_MAX_BYTES.saturating_add(1)).saturating_mul(2) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text exceeds the size limit",
                    ));
                }
                // SAFETY: `handle` is a valid movable global memory handle
                // protected by the open clipboard.
                let pointer = unsafe { GlobalLock(handle) };
                if pointer.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: GlobalLock returned a valid buffer for `size` bytes;
                // we copy a bounded u16 slice before unlocking.
                let units = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2) };
                let decoded = decode_utf16(units);
                // SAFETY: paired with the successful GlobalLock above.
                unsafe {
                    let _ = GlobalUnlock(handle);
                }
                let Some(text) = decoded else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text is not valid UTF-16",
                    ));
                };
                if text.len() > CLIPBOARD_MAX_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text exceeds the size limit",
                    ));
                }
                Ok(Some(text))
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            match result {
                Ok(value) if close_ok => Ok(value),
                Ok(_) => Err(close_error.unwrap_or_else(io::Error::last_os_error)),
                Err(err) => Err(err),
            }
        })
    }

    fn write_clipboard_text(hwnd: HWND, gate: &Mutex<SequenceGate>, text: &str) -> io::Result<()> {
        if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard text is empty, contains NUL, or exceeds the size limit",
            ));
        }
        let units = encode_utf16(text);
        let bytes = units
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "clipboard text too large")
            })?;
        let mut guard = gate.lock().unwrap_or_else(|poison| poison.into_inner());
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let pointer = unsafe { GlobalLock(handle) };
            if pointer.is_null() {
                let error = io::Error::last_os_error();
                unsafe {
                    let _ = GlobalFree(handle);
                }
                return Err(error);
            }
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
                let _ = GlobalUnlock(handle);
            }
            // SAFETY: the hidden window belongs to this thread and is valid
            // for the lifetime of the clipboard worker.
            if unsafe { OpenClipboard(hwnd) } == 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    let _ = GlobalFree(handle);
                }
                return Err(error);
            }
            let mut transferred = false;
            let result = (|| -> io::Result<()> {
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if unsafe { SetClipboardData(CF_UNICODETEXT_FORMAT, handle) }.is_null() {
                    return Err(io::Error::last_os_error());
                }
                transferred = true;
                Ok(())
            })();
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            if !transferred {
                unsafe {
                    let _ = GlobalFree(handle);
                }
            }
            result?;
            if let Some(err) = close_error {
                let sequence = unsafe { GetClipboardSequenceNumber() };
                guard.suppress_next(sequence);
                return Err(err);
            }
            Ok(())
        })?;
        let sequence = unsafe { GetClipboardSequenceNumber() };
        guard.suppress_next(sequence);
        Ok(())
    }

    fn handle_clipboard_update(hwnd: HWND, state: &mut WorkerState) {
        let mut gate = state
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if !gate.should_emit(sequence) {
            return;
        }
        drop(gate);
        match read_clipboard_text(hwnd) {
            Ok(Some(text)) if !text.is_empty() => {
                let _ = state.events.send_replace(Some(text));
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(%err, "Windows clipboard read failed"),
        }
    }

    fn handle_write_requests(hwnd: HWND, state: &mut WorkerState) {
        if let Some(text) = state.writes.take() {
            if let Err(err) = write_clipboard_text(hwnd, &state.gate, &text) {
                tracing::debug!(%err, "Windows clipboard write failed");
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CLIPBOARDUPDATE || message == WM_APP_CLIPBOARD_WRITE {
            let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WorkerState;
            if !state.is_null() {
                let state = unsafe { &mut *state };
                if message == WM_CLIPBOARDUPDATE {
                    handle_clipboard_update(hwnd, state);
                } else {
                    handle_write_requests(hwnd, state);
                }
            }
            return 0;
        }
        if message == WM_CLOSE {
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    fn run_worker(
        hwnd_slot: Arc<AtomicIsize>,
        gate: Arc<Mutex<SequenceGate>>,
        events: watch::Sender<Option<String>>,
        writes: Arc<LatestSlot>,
        ready: std::sync::mpsc::SyncSender<io::Result<()>>,
    ) {
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let class_name = wide("LiminaAgentClipboard");
        let title = wide("Limina clipboard listener");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class_name.as_ptr(),
            ..WNDCLASSW::default()
        };
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                module,
                null(),
            )
        };
        if hwnd.is_null() {
            let error = io::Error::last_os_error();
            unsafe {
                let _ = UnregisterClassW(class_name.as_ptr(), module);
            }
            let _ = ready.send(Err(error));
            return;
        }
        let state = Box::into_raw(Box::new(WorkerState {
            gate,
            events,
            writes,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        }
        if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
            let error = io::Error::last_os_error();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state));
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(class_name.as_ptr(), module);
            }
            let _ = ready.send(Err(error));
            return;
        }
        hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
        let _ = ready.send(Ok(()));

        let mut message = MSG::default();
        loop {
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        unsafe {
            let _ = RemoveClipboardFormatListener(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_name.as_ptr(), module);
            drop(Box::from_raw(state));
        }
    }

    pub(crate) struct WindowsClipboard {
        hwnd: Arc<AtomicIsize>,
        writes: Option<Arc<LatestSlot>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsClipboard {
        pub(crate) fn start() -> io::Result<(Self, watch::Receiver<Option<String>>)> {
            let (events_tx, events_rx) = watch::channel::<Option<String>>(None);
            let hwnd = Arc::new(AtomicIsize::new(0));
            let gate = Arc::new(Mutex::new(SequenceGate::default()));
            let writes = Arc::new(LatestSlot::default());
            let worker_writes = Arc::clone(&writes);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            let worker_hwnd = Arc::clone(&hwnd);
            let thread = match thread::Builder::new()
                .name("limina-clipboard".to_owned())
                .spawn(move || {
                    run_worker(worker_hwnd, gate, events_tx, worker_writes, ready_tx);
                }) {
                Ok(thread) => thread,
                Err(err) => return Err(io::Error::other(err)),
            };
            match ready_rx.recv() {
                Ok(Ok(())) => Ok((
                    Self {
                        hwnd,
                        writes: Some(writes),
                        thread: Some(thread),
                    },
                    events_rx,
                )),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(io::Error::other("clipboard listener failed to start"))
                }
            }
        }

        pub(crate) fn write_text(&self, text: &str) -> io::Result<()> {
            if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "clipboard text is empty, contains NUL, or exceeds the size limit",
                ));
            }
            let Some(writes) = self.writes.as_ref() else {
                return Err(io::Error::other("clipboard writer stopped"));
            };
            let hwnd = self.hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return Err(io::Error::other("clipboard listener unavailable"));
            }
            writes.replace(text.to_owned());
            if unsafe { PostMessageW(hwnd as HWND, WM_APP_CLIPBOARD_WRITE, 0, 0) } == 0 {
                let _ = writes.take();
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(crate) fn stop(&mut self) {
            self.writes.take();
            if let Some(thread) = self.thread.take() {
                let hwnd = self.hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                }
                let _ = thread.join();
            }
        }
    }

    impl Drop for WindowsClipboard {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(windows)]
pub(crate) use windows_backend::WindowsClipboard;

#[cfg(windows)]
async fn connect_control(socket: &Path) -> io::Result<limina_ipc::ControlClient> {
    super::windows::control::connect(socket)
        .await
        .map(|(client, _)| client)
}

#[cfg(not(windows))]
async fn connect_control(socket: &Path) -> io::Result<limina_ipc::ControlClient> {
    limina_ipc::connect(socket).await
}

async fn control_client(socket: &Path, timeout: Duration) -> io::Result<limina_ipc::ControlClient> {
    let mut client = with_timeout(timeout, connect_control(socket)).await?;
    let hello = with_timeout(timeout, client.handshake(env!("CARGO_PKG_VERSION"))).await?;
    if !hello.ok {
        return Err(io::Error::other(format!(
            "node rejected version handshake: {}",
            hello.message
        )));
    }
    Ok(client)
}

async fn query_clipboard_enabled(socket: &Path) -> io::Result<bool> {
    let mut client = control_client(socket, CONTROL_IO_TIMEOUT).await?;
    with_timeout(CONTROL_IO_TIMEOUT, client.write_json_line(&Command::Status)).await?;
    let mut line = String::new();
    let read = with_timeout(CONTROL_IO_TIMEOUT, client.read_line(&mut line)).await?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "node closed the clipboard status connection",
        ));
    }
    let reply: Reply = serde_json::from_str(line.trim_end())?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "node rejected clipboard status query: {}",
            reply.message
        )));
    }
    let status = reply.status.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "node status reply carried no status",
        )
    })?;
    Ok(status.clipboard_enabled)
}

async fn wait_until_clipboard_enabled(socket: &Path, poll: Duration) {
    let mut reported_disabled = false;
    loop {
        match query_clipboard_enabled(socket).await {
            Ok(true) => return,
            Ok(false) => {
                if !reported_disabled {
                    tracing::debug!(
                        "node clipboard sharing is disabled; not starting Windows clipboard listener"
                    );
                    reported_disabled = true;
                }
            }
            Err(err) => {
                tracing::debug!(%err, "Windows clipboard status query failed; retrying");
            }
        }
        tokio::time::sleep(poll).await;
    }
}

async fn send_local_messages(
    socket: &Path,
    messages: &[ClipboardMessage],
    timeout: Duration,
) -> io::Result<()> {
    let mut client = control_client(socket, timeout).await?;
    let mut line = String::new();
    for message in messages {
        with_timeout(
            timeout,
            client.write_json_line(&Command::ClipboardLocal {
                message: message.clone(),
            }),
        )
        .await?;
        line.clear();
        let read = with_timeout(timeout, client.read_line(&mut line)).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "node closed the clipboard control connection",
            ));
        }
        let reply: Reply = serde_json::from_str(line.trim_end())?;
        if !reply.ok {
            return Err(io::Error::other(format!(
                "node rejected local clipboard message: {}",
                reply.message
            )));
        }
    }
    Ok(())
}

#[cfg(windows)]
async fn send_local_text(socket: &Path, text: String) {
    let mut transfer_id = [0u8; 16];
    if getrandom::getrandom(&mut transfer_id).is_err() {
        tracing::debug!("Windows clipboard transfer id generation failed");
        return;
    }
    let Ok(messages) = local_text_messages(&text, transfer_id) else {
        return;
    };
    for attempt in 0..2 {
        match send_local_messages(socket, &messages, CONTROL_IO_TIMEOUT).await {
            Ok(()) => return,
            Err(err) if attempt == 0 => {
                tracing::debug!(%err, "Windows clipboard send failed; retrying");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(err) => tracing::debug!(%err, "Windows clipboard send failed"),
        }
    }
}

async fn subscribe_once(
    socket: &Path,
    remote_tx: &tokio::sync::mpsc::Sender<String>,
    io_timeout: Duration,
    event_timeout: Duration,
) -> io::Result<()> {
    let mut client = control_client(socket, io_timeout).await?;
    with_timeout(
        io_timeout,
        client.write_json_line(&Command::ClipboardSubscribe),
    )
    .await?;
    let mut line = String::new();
    let read = with_timeout(io_timeout, client.read_line(&mut line)).await?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "node closed the clipboard subscription",
        ));
    }
    let reply: Reply = serde_json::from_str(line.trim_end())?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "node rejected clipboard subscription: {}",
            reply.message
        )));
    }
    let mut assembler = ClipboardAssembler::default();
    loop {
        line.clear();
        let read = with_timeout(event_timeout, client.read_line(&mut line)).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "node closed the clipboard subscription",
            ));
        }
        let event: ClipboardEvent = serde_json::from_str(line.trim_end())?;
        if let Some(text) = assembler.observe(event.message) {
            if remote_tx.send(text).await.is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(windows)]
async fn subscription_loop(socket: PathBuf, remote_tx: tokio::sync::mpsc::Sender<String>) {
    loop {
        if let Err(err) = subscribe_once(
            &socket,
            &remote_tx,
            CONTROL_IO_TIMEOUT,
            SUBSCRIBE_IDLE_TIMEOUT,
        )
        .await
        {
            tracing::debug!(%err, "Windows clipboard subscription interrupted; reconnecting");
            if err.kind() != io::ErrorKind::TimedOut {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

#[cfg(windows)]
pub(crate) async fn run(socket: PathBuf) {
    wait_until_clipboard_enabled(&socket, CLIPBOARD_STATUS_POLL).await;
    let (clipboard, mut local_events) = loop {
        match WindowsClipboard::start() {
            Ok(value) => break value,
            Err(err) => {
                tracing::debug!(%err, "Windows clipboard listener failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let sender_socket = socket.clone();
    tokio::spawn(async move {
        while let Some(text) = next_local_event(&mut local_events).await {
            send_local_text(&sender_socket, text).await;
        }
    });
    let (remote_tx, mut remote_rx) = tokio::sync::mpsc::channel::<String>(8);
    tokio::spawn(subscription_loop(socket, remote_tx));
    while let Some(text) = remote_rx.recv().await {
        if let Err(err) = clipboard.write_text(&text) {
            tracing::debug!(%err, "Windows clipboard write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_gate_suppresses_remote_write_echo_and_duplicates() {
        let mut gate = SequenceGate::default();
        gate.suppress_next(42);
        assert!(!gate.should_emit(42));
        assert!(!gate.should_emit(42));
        assert!(gate.should_emit(43));
        assert!(!gate.should_emit(43));
        assert!(gate.should_emit(44));
    }

    #[test]
    fn local_text_messages_are_bounded_and_valid() {
        let text = "hello clipboard";
        let messages = local_text_messages(text, [7; 16]).expect("messages");
        assert!(matches!(messages.first(), Some(ClipboardMessage::Offer(_))));
        assert!(matches!(
            messages.last(),
            Some(ClipboardMessage::Complete { .. })
        ));
        assert!(messages.iter().all(ClipboardMessage::validate));
        assert!(local_text_messages("", [1; 16]).is_err());
        assert!(local_text_messages("a\0b", [1; 16]).is_err());
    }

    #[test]
    fn assembler_accepts_complete_text_and_rejects_bad_hash_or_order() {
        let messages = local_text_messages("clipboard text", [9; 16]).expect("messages");
        let mut assembler = ClipboardAssembler::default();
        let mut text = None;
        for message in messages.clone() {
            text = assembler.observe(message).or(text);
        }
        assert_eq!(text.as_deref(), Some("clipboard text"));

        let mut bad = ClipboardAssembler::default();
        let mut messages = messages;
        if let ClipboardMessage::Offer(offer) = &mut messages[0] {
            offer.sha256[0] ^= 1;
        }
        for message in messages {
            assert!(bad.observe(message).is_none());
        }
    }

    #[test]
    fn assembler_rejects_out_of_order_and_non_text_messages() {
        let messages = local_text_messages("hello", [3; 16]).expect("messages");
        let mut assembler = ClipboardAssembler::default();
        assert!(assembler.observe(messages[2].clone()).is_none());
        assert!(assembler.observe(messages[0].clone()).is_none());
        assert!(assembler.observe(messages[2].clone()).is_none());
    }

    #[test]
    fn latest_slot_coalesces_remote_writes_while_writer_is_busy() {
        let slot = LatestSlot::default();
        slot.replace("first".to_owned());
        assert_eq!(slot.take().as_deref(), Some("first"));
        slot.replace("second".to_owned());
        slot.replace("third".to_owned());
        assert_eq!(
            slot.take().as_deref(),
            Some("third"),
            "latest remote text must survive while the writer is busy"
        );
        assert_eq!(slot.take(), None);
    }

    #[tokio::test]
    async fn local_event_channel_coalesces_to_latest_text() {
        let (tx, mut rx) = tokio::sync::watch::channel::<Option<String>>(None);
        tx.send_replace(Some("first".to_owned()));
        tx.send_replace(Some("second".to_owned()));
        assert_eq!(next_local_event(&mut rx).await.as_deref(), Some("second"));
        tx.send_replace(Some("third".to_owned()));
        assert_eq!(next_local_event(&mut rx).await.as_deref(), Some("third"));
        drop(tx);
        assert_eq!(next_local_event(&mut rx).await, None);
    }

    #[tokio::test]
    async fn timeout_helper_bounds_a_stalled_exchange() {
        let started = std::time::Instant::now();
        let err = with_timeout(
            Duration::from_millis(20),
            std::future::pending::<io::Result<()>>(),
        )
        .await
        .expect_err("pending exchange must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_control_endpoint_times_out_send_local_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stalled.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });
        let messages = local_text_messages("hello", [7; 16]).expect("messages");
        let started = std::time::Instant::now();
        let err = send_local_messages(&path, &messages, Duration::from_millis(50))
            .await
            .expect_err("stalled node must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_subscription_event_stream_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("subscribe.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buffer = [0u8; 512];
            let _ = stream.read(&mut buffer).await.expect("read subscribe");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"clipboard subscribed\"}\n")
                .await
                .expect("write ack");
            stream.flush().await.expect("flush");
            std::future::pending::<()>().await;
        });
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let started = std::time::Instant::now();
        let err = subscribe_once(
            &path,
            &tx,
            Duration::from_millis(50),
            Duration::from_millis(50),
        )
        .await
        .expect_err("stalled event stream must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_query_reads_clipboard_enabled_flag() {
        for enabled in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("control.sock");
            let mut listener = limina_ipc::bind(&path).await.expect("bind");
            let server = tokio::spawn(async move {
                let mut connection = listener.accept().await.expect("accept");
                let mut line = String::new();
                let _ = connection.read_line(&mut line).await.expect("read hello");
                connection
                    .write_json_line(&limina_ipc::Reply::ok("hello", None))
                    .await
                    .expect("write hello");
                line.clear();
                let _ = connection.read_line(&mut line).await.expect("read status");
                let reply = limina_ipc::Reply::ok(
                    "status",
                    Some(limina_ipc::Status {
                        clipboard_enabled: enabled,
                        ..Default::default()
                    }),
                );
                connection
                    .write_json_line(&reply)
                    .await
                    .expect("write status");
            });
            assert_eq!(
                query_clipboard_enabled(&path).await.expect("query status"),
                enabled
            );
            server.await.expect("status server");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clipboard_gate_waits_until_status_reports_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("gate.sock");
        let mut listener = limina_ipc::bind(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            for enabled in [false, true] {
                let mut connection = listener.accept().await.expect("accept");
                let mut line = String::new();
                let _ = connection.read_line(&mut line).await.expect("read hello");
                connection
                    .write_json_line(&limina_ipc::Reply::ok("hello", None))
                    .await
                    .expect("write hello");
                line.clear();
                let _ = connection.read_line(&mut line).await.expect("read status");
                let reply = limina_ipc::Reply::ok(
                    "status",
                    Some(limina_ipc::Status {
                        clipboard_enabled: enabled,
                        ..Default::default()
                    }),
                );
                connection
                    .write_json_line(&reply)
                    .await
                    .expect("write status");
            }
        });
        let started = std::time::Instant::now();
        wait_until_clipboard_enabled(&path, Duration::from_millis(10)).await;
        assert!(
            started.elapsed() >= Duration::from_millis(10),
            "disabled status must delay starting the clipboard listener"
        );
        let served = tokio::time::timeout(Duration::from_secs(1), server).await;
        assert!(
            served.is_ok(),
            "gate must query again after a disabled status"
        );
        served
            .expect("gate server timeout")
            .expect("gate server task");
    }
}
