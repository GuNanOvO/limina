//! Windows text-clipboard listener and writer.
//!
//! The listener owns a hidden message-only window so `WM_CLIPBOARDUPDATE`
//! notifications arrive on the helper's interactive desktop. Clipboard access
//! is retried a bounded number of times because another application may hold
//! the clipboard open briefly. Remote writes record the resulting clipboard
//! sequence number and suppress the matching update to avoid an echo loop.

#![allow(unsafe_code)]

#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(windows)]
const CLIPBOARD_TEXT_LIMIT: usize = limina_proto::CLIPBOARD_MAX_BYTES;
#[cfg(windows)]
const CLIPBOARD_RETRY_ATTEMPTS: usize = 6;
#[cfg(windows)]
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(10);
#[cfg(windows)]
const CF_UNICODETEXT_FORMAT: u32 = 13;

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

/// Run a clipboard operation with a fixed attempt bound and short backoff.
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

pub(crate) fn encode_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn decode_utf16(units: &[u16]) -> Option<String> {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16(&units[..end]).ok()
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::thread::{self, JoinHandle};
    use tokio::sync::mpsc;

    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardSequenceNumber, OpenClipboard, RemoveClipboardFormatListener, SetClipboardData,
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

    const WM_APP_CLIPBOARD_UPDATE: u32 = WM_APP + 1;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WorkerState {
        gate: Arc<Mutex<SequenceGate>>,
        events: mpsc::UnboundedSender<String>,
    }

    fn read_clipboard_text() -> io::Result<Option<String>> {
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            // SAFETY: a null owner requests the current-thread clipboard
            // without retaining a window handle.
            if unsafe { OpenClipboard(null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| -> io::Result<Option<String>> {
                // SAFETY: the clipboard is open for this thread and the
                // format code is the documented CF_UNICODETEXT value.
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
                if size > (CLIPBOARD_TEXT_LIMIT.saturating_add(1)).saturating_mul(2) {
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
                // SAFETY: GlobalLock returned a valid buffer for `size`
                // bytes; we copy a bounded u16 slice before unlocking.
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
                if text.len() > CLIPBOARD_TEXT_LIMIT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text exceeds the size limit",
                    ));
                }
                Ok(Some(text))
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            unsafe {
                let _ = CloseClipboard();
            }
            result
        })
    }

    fn write_clipboard_text(gate: &Mutex<SequenceGate>, text: &str) -> io::Result<()> {
        if text.len() > CLIPBOARD_TEXT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard text exceeds the size limit",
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
            // SAFETY: a null owner requests the current-thread clipboard.
            if unsafe { OpenClipboard(null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| -> io::Result<()> {
                // SAFETY: the clipboard is open for this thread.
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: allocate a movable global block of exactly the
                // UTF-16 buffer size; ownership transfers on success.
                let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
                if handle.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the freshly allocated handle is exclusively ours.
                let pointer = unsafe { GlobalLock(handle) };
                if pointer.is_null() {
                    let error = io::Error::last_os_error();
                    // SAFETY: the pointer was not handed to the clipboard.
                    unsafe {
                        let _ = GlobalFree(handle);
                    }
                    return Err(error);
                }
                // SAFETY: GlobalLock gave us `bytes` writable bytes and
                // `units` contains exactly the encoded UTF-16 data.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        units.as_ptr(),
                        pointer.cast::<u16>(),
                        units.len(),
                    );
                    let _ = GlobalUnlock(handle);
                }
                // SAFETY: the clipboard owns the global memory after a
                // successful SetClipboardData; on failure we free it.
                if unsafe { SetClipboardData(CF_UNICODETEXT_FORMAT, handle) }.is_null() {
                    let error = io::Error::last_os_error();
                    // SAFETY: SetClipboardData failed, so ownership stayed
                    // with this process.
                    unsafe {
                        let _ = GlobalFree(handle);
                    }
                    return Err(error);
                }
                Ok(())
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            unsafe {
                let _ = CloseClipboard();
            }
            result
        })?;
        // SAFETY: the clipboard sequence number is a side-effect-free query.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        guard.suppress_next(sequence);
        Ok(())
    }

    fn handle_clipboard_update(state: &WorkerState) {
        // SAFETY: sequence query has no preconditions.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        let mut gate = state
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !gate.should_emit(sequence) {
            return;
        }
        match read_clipboard_text() {
            Ok(Some(text)) if !text.is_empty() => {
                let _ = state.events.send(text);
            }
            Ok(_) => {}
            Err(err) => tracing::debug!(%err, "Windows clipboard read failed"),
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CLIPBOARDUPDATE || message == WM_APP_CLIPBOARD_UPDATE {
            // SAFETY: the pointer was installed by this window's creator and
            // remains alive until after DestroyWindow below.
            let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WorkerState;
            if !state.is_null() {
                // SAFETY: the state pointer is valid for this window's lifetime.
                let state = unsafe { &*state };
                handle_clipboard_update(state);
            }
            return 0;
        }
        if message == WM_CLOSE {
            // SAFETY: PostQuitMessage has no preconditions.
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        // SAFETY: default handling for all other messages.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    fn run_worker(
        hwnd_slot: Arc<AtomicIsize>,
        gate: Arc<Mutex<SequenceGate>>,
        events: mpsc::UnboundedSender<String>,
        ready: std::sync::mpsc::SyncSender<io::Result<()>>,
    ) {
        // SAFETY: requesting the current module handle has no preconditions.
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let class_name = wide("LiminaClipboardListener");
        let title = wide("Limina clipboard listener");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class_name.as_ptr(),
            ..WNDCLASSW::default()
        };
        // SAFETY: the class structure and its strings outlive registration.
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        // SAFETY: the class and title are valid NUL-terminated strings; the
        // hidden tool window is never shown and has no parent.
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
            // SAFETY: this thread registered the class above.
            unsafe {
                let _ = UnregisterClassW(class_name.as_ptr(), module);
            }
            let _ = ready.send(Err(error));
            return;
        }
        let state = Box::into_raw(Box::new(WorkerState { gate, events }));
        // SAFETY: `state` is a live Box pointer associated with the new window.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        }
        // SAFETY: the window belongs to this thread and is not yet published.
        if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: clean up the window, class, and Box allocated above on
            // this same thread before reporting failure.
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
            // SAFETY: `message` is a valid MSG for this thread's queue.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            // SAFETY: GetMessageW initialized `message`.
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        // SAFETY: remove the listener and destroy the window/class/state on
        // the same thread that created them.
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
        gate: Arc<Mutex<SequenceGate>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsClipboard {
        pub(crate) fn start() -> io::Result<(Self, mpsc::UnboundedReceiver<String>)> {
            let (events_tx, events_rx) = mpsc::unbounded_channel();
            let hwnd = Arc::new(AtomicIsize::new(0));
            let gate = Arc::new(Mutex::new(SequenceGate::default()));
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            let worker_hwnd = Arc::clone(&hwnd);
            let worker_gate = Arc::clone(&gate);
            let thread = thread::Builder::new()
                .name("limina-clipboard".to_owned())
                .spawn(move || run_worker(worker_hwnd, worker_gate, events_tx, ready_tx))
                .map_err(io::Error::other)?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok((
                    Self {
                        hwnd,
                        gate,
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
            write_clipboard_text(&self.gate, text)
        }

        pub(crate) fn stop(&mut self) {
            if let Some(thread) = self.thread.take() {
                let hwnd = self.hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    // SAFETY: the window belongs to the worker thread; posting
                    // WM_CLOSE wakes it and makes it unregister cleanly.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_gate_suppresses_remote_write_echo_and_duplicates() {
        let mut gate = SequenceGate::default();
        gate.suppress_next(42);
        assert!(!gate.should_emit(42));
        assert!(
            !gate.should_emit(42),
            "duplicate notification must be ignored"
        );
        assert!(gate.should_emit(43));
        assert!(!gate.should_emit(43));
        assert!(gate.should_emit(44));
    }

    #[test]
    fn retry_bounded_retries_transient_failures_and_stops_at_limit() {
        let mut attempts = 0;
        let value = retry_bounded(4, Duration::ZERO, || {
            attempts += 1;
            if attempts < 3 {
                Err("clipboard busy")
            } else {
                Ok("text")
            }
        })
        .expect("third attempt succeeds");
        assert_eq!(value, "text");
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let error = retry_bounded::<(), _, _>(3, Duration::ZERO, || {
            attempts += 1;
            Err("clipboard locked")
        })
        .expect_err("all attempts fail");
        assert_eq!(error, "clipboard locked");
        assert_eq!(attempts, 3);
    }

    #[test]
    fn clipboard_text_encodes_with_nul_and_decodes_bounded_utf16() {
        let units = encode_utf16("hello");
        assert_eq!(units, vec![104, 101, 108, 108, 111, 0]);
        assert_eq!(decode_utf16(&units).as_deref(), Some("hello"));
        assert_eq!(decode_utf16(&[104, 105, 0, 120]).as_deref(), Some("hi"));
        assert_eq!(decode_utf16(&[]).as_deref(), Some(""));
    }

    #[cfg(windows)]
    #[test]
    fn clipboard_listener_starts_and_stops_cleanly() {
        let (mut clipboard, _events) =
            WindowsClipboard::start().expect("start Windows clipboard listener");
        clipboard.stop();
    }
}
