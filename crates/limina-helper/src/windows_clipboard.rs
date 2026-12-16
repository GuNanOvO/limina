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

fn clipboard_exclusion_flags_exclude(
    marker_present: bool,
    history: Option<u32>,
    cloud: Option<u32>,
) -> bool {
    marker_present || history == Some(0) || cloud == Some(0)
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

    const WM_APP_CLIPBOARD_UPDATE: u32 = WM_APP + 1;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WorkerState {
        gate: Arc<Mutex<SequenceGate>>,
        events: mpsc::UnboundedSender<String>,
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

    /// Password managers mark Windows clipboard content as excluded from
    /// history/cloud monitoring. Respect those markers before reading text so
    /// excluded secrets never enter the mesh clipboard path.
    fn clipboard_is_excluded() -> io::Result<bool> {
        let (exclude_format, history_format, cloud_format) = exclusion_formats()?;
        // SAFETY: the caller holds the clipboard open on this thread and the
        // exclusion format was registered by exclusion_formats. Checking
        // availability also catches a marker published with a null handle.
        let marker_present = unsafe { IsClipboardFormatAvailable(exclude_format) } != 0;
        if marker_present {
            return Ok(clipboard_exclusion_flags_exclude(true, None, None));
        }
        let history = optional_clipboard_flag(history_format)?;
        let cloud = optional_clipboard_flag(cloud_format)?;
        Ok(clipboard_exclusion_flags_exclude(false, history, cloud))
    }

    fn read_clipboard_text() -> io::Result<Option<String>> {
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            // SAFETY: a null owner requests the current-thread clipboard
            // without retaining a window handle.
            if unsafe { OpenClipboard(null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| -> io::Result<Option<String>> {
                if clipboard_is_excluded()? {
                    return Ok(None);
                }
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

    fn write_clipboard_text(gate: &Mutex<SequenceGate>, text: &str) -> io::Result<()> {
        if text.is_empty() || text.len() > CLIPBOARD_TEXT_LIMIT || text.contains('\0') {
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
            // Prepare the complete global block before touching the current
            // clipboard so allocation failures cannot erase user content.
            // SAFETY: allocate a movable global block of exactly the UTF-16
            // buffer size; ownership stays with us until SetClipboardData.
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
            // SAFETY: GlobalLock gave us `bytes` writable bytes and `units`
            // contains exactly the encoded UTF-16 data.
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
                let _ = GlobalUnlock(handle);
            }
            // SAFETY: a null owner requests the current-thread clipboard.
            if unsafe { OpenClipboard(null_mut()) } == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: OpenClipboard failed, so the block was never handed
                // to the clipboard and is still exclusively ours.
                unsafe {
                    let _ = GlobalFree(handle);
                }
                return Err(error);
            }
            let mut transferred = false;
            let result = (|| -> io::Result<()> {
                // SAFETY: the clipboard is open for this thread.
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the clipboard owns the global memory after a
                // successful SetClipboardData; on failure we free it.
                if unsafe { SetClipboardData(CF_UNICODETEXT_FORMAT, handle) }.is_null() {
                    return Err(io::Error::last_os_error());
                }
                transferred = true;
                Ok(())
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            if !transferred {
                // SAFETY: SetClipboardData failed, so ownership stayed with us.
                unsafe {
                    let _ = GlobalFree(handle);
                }
            }
            result?;
            if let Some(err) = close_error {
                // Data was accepted before CloseClipboard failed; still
                // suppress its update so it cannot echo back into the mesh.
                // SAFETY: the clipboard sequence number query has no
                // preconditions.
                let sequence = unsafe { GetClipboardSequenceNumber() };
                guard.suppress_next(sequence);
                return Err(err);
            }
            Ok(())
        })?;
        // SAFETY: the clipboard sequence number is a side-effect-free query.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        guard.suppress_next(sequence);
        Ok(())
    }

    fn handle_clipboard_update(state: &WorkerState) {
        let mut gate = state
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Query the sequence while holding the gate so a concurrent remote
        // write cannot replace a suppression between the query and decision.
        // SAFETY: sequence query has no preconditions.
        let sequence = unsafe { GetClipboardSequenceNumber() };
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
        writer: Option<std::sync::mpsc::SyncSender<String>>,
        writer_thread: Option<JoinHandle<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsClipboard {
        pub(crate) fn start() -> io::Result<(Self, mpsc::UnboundedReceiver<String>)> {
            let (events_tx, events_rx) = mpsc::unbounded_channel();
            let hwnd = Arc::new(AtomicIsize::new(0));
            let gate = Arc::new(Mutex::new(SequenceGate::default()));
            let (write_tx, write_rx) = std::sync::mpsc::sync_channel::<String>(1);
            let writer_gate = Arc::clone(&gate);
            let writer_thread = thread::Builder::new()
                .name("limina-clipboard-writer".to_owned())
                .spawn(move || {
                    while let Ok(text) = write_rx.recv() {
                        if let Err(err) = write_clipboard_text(&writer_gate, &text) {
                            tracing::debug!(%err, "Windows clipboard write failed");
                        }
                    }
                })
                .map_err(io::Error::other)?;
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            let worker_hwnd = Arc::clone(&hwnd);
            let worker_gate = Arc::clone(&gate);
            let thread = match thread::Builder::new()
                .name("limina-clipboard".to_owned())
                .spawn(move || run_worker(worker_hwnd, worker_gate, events_tx, ready_tx))
            {
                Ok(thread) => thread,
                Err(err) => {
                    drop(write_tx);
                    let _ = writer_thread.join();
                    return Err(io::Error::other(err));
                }
            };
            match ready_rx.recv() {
                Ok(Ok(())) => Ok((
                    Self {
                        hwnd,
                        writer: Some(write_tx),
                        writer_thread: Some(writer_thread),
                        thread: Some(thread),
                    },
                    events_rx,
                )),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    drop(write_tx);
                    let _ = writer_thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    drop(write_tx);
                    let _ = writer_thread.join();
                    Err(io::Error::other("clipboard listener failed to start"))
                }
            }
        }

        pub(crate) fn write_text(&self, text: &str) -> io::Result<()> {
            if text.is_empty() || text.len() > CLIPBOARD_TEXT_LIMIT || text.contains('\0') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "clipboard text is empty, contains NUL, or exceeds the size limit",
                ));
            }
            let Some(writer) = self.writer.as_ref() else {
                return Err(io::Error::other("clipboard writer stopped"));
            };
            match writer.try_send(text.to_owned()) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(_)) => Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "clipboard writer busy",
                )),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    Err(io::Error::other("clipboard writer stopped"))
                }
            }
        }

        pub(crate) fn stop(&mut self) {
            self.writer.take();
            if let Some(writer_thread) = self.writer_thread.take() {
                let _ = writer_thread.join();
            }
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

    #[cfg(test)]
    mod backend_tests {
        use super::*;

        #[test]
        fn exclusion_formats_are_registered() {
            let (exclude, history, cloud) =
                exclusion_formats().expect("register clipboard exclusion formats");
            assert_ne!(exclude, 0);
            assert_ne!(history, 0);
            assert_ne!(cloud, 0);
        }

        #[test]
        fn clipboard_flag_reads_zero_and_nonzero_dwords() {
            for value in [0u32, 1] {
                // SAFETY: allocate a private movable block for this test.
                let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, 4) };
                assert!(!handle.is_null());
                // SAFETY: handle is live and exclusively owned here.
                let pointer = unsafe { GlobalLock(handle) };
                assert!(!pointer.is_null());
                // SAFETY: the private block is locked and has room for one
                // u32; unlock is paired with the successful lock.
                unsafe {
                    std::ptr::write(pointer.cast::<u32>(), value);
                    let _ = GlobalUnlock(handle);
                }
                assert_eq!(
                    read_clipboard_flag(handle).expect("read clipboard flag"),
                    value
                );
                // SAFETY: the block was never handed to the clipboard.
                unsafe {
                    let _ = GlobalFree(handle);
                }
            }
        }

        #[test]
        fn overlarge_clipboard_write_is_rejected_before_win32() {
            let gate = Mutex::new(SequenceGate::default());
            for invalid in [
                String::new(),
                "a\0b".to_owned(),
                "x".repeat(CLIPBOARD_TEXT_LIMIT + 1),
            ] {
                let error = write_clipboard_text(&gate, &invalid)
                    .expect_err("invalid clipboard text must be rejected");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            }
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
    fn sequence_gate_suppresses_each_remote_write_until_an_external_change() {
        let mut gate = SequenceGate::default();
        gate.suppress_next(10);
        assert!(!gate.should_emit(10));
        gate.suppress_next(11);
        assert!(!gate.should_emit(11));
        assert!(gate.should_emit(12));
        assert!(!gate.should_emit(12));
        gate.suppress_next(0);
        assert!(gate.should_emit(13));
        assert!(!gate.should_emit(0));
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

    #[test]
    fn clipboard_exclusion_flags_skip_password_manager_content() {
        assert!(clipboard_exclusion_flags_exclude(true, None, None));
        assert!(clipboard_exclusion_flags_exclude(false, Some(0), Some(1)));
        assert!(clipboard_exclusion_flags_exclude(false, Some(1), Some(0)));
        assert!(!clipboard_exclusion_flags_exclude(false, Some(1), Some(1)));
        assert!(!clipboard_exclusion_flags_exclude(false, None, None));
    }

    #[cfg(windows)]
    #[test]
    fn clipboard_listener_starts_and_stops_cleanly() {
        let (mut clipboard, _events) =
            WindowsClipboard::start().expect("start Windows clipboard listener");
        clipboard.stop();
    }
}
