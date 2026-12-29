//! Pure `windows-sys` clipboard window, reader, and writer.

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

use std::cell::RefCell;
use std::path::PathBuf;
use std::ptr;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use limina_clipboard::cache;
use limina_clipboard::loop_guard::is_under_received_roots;
use limina_clipboard::policy::{
    ClipboardClassification, classify_formats, decode_png_rgba, decode_utf16_text, dib_to_png,
    encode_cf_html, encode_dib_from_rgba, encode_utf16_text,
};
use limina_proto::{
    CLIPBOARD_CONTENT_MAX_BYTES, CLIPBOARD_IMAGE_DECODE_MAX_BYTES, CLIPBOARD_TEXT_MAX_BYTES,
    clipboard_formats_are_sensitive,
};
use tokio::sync::mpsc as tokio_mpsc;
use windows_sys::Win32::Foundation::{
    GlobalFree, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardFormatNameW, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Threading::Sleep;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostQuitMessage, RegisterClassW, SetTimer, TranslateMessage,
    WM_CLIPBOARDUPDATE, WM_DESTROY, WM_TIMER, WNDCLASSW,
};
use zeroize::Zeroizing;

use super::{BackendInput, LocalCapture, RemotePayload, UiCommand};

const CF_TEXT_STANDARD: u32 = 1;
const CF_DIB_STANDARD: u32 = 8;
const CF_UNICODETEXT_STANDARD: u32 = 13;
const CF_HDROP_STANDARD: u32 = 15;
const CF_DIBV5_STANDARD: u32 = 17;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_MOVE: u32 = 2;
const MAX_ENUM_FORMATS: usize = 512;
const FORMAT_NAME_LEN: usize = 128;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 25;
const DEBOUNCE: Duration = Duration::from_millis(80);
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(20);
const OPEN_RETRY_ATTEMPTS: usize = 15;
const OPEN_ATTEMPT_SLEEP_MS: u32 = 20;
const LARGE_IMAGE_BYTES: usize = 256 * 1024;

struct Formats {
    png: u32,
    html: u32,
    preferred_drop_effect: u32,
    exclude_monitor: u32,
    viewer_ignore: u32,
    can_include: u32,
    can_upload: u32,
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn register_format(name: &str) -> u32 {
    let name = wide(name);
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

impl Formats {
    fn register() -> Self {
        Self {
            png: register_format("PNG"),
            html: register_format("HTML Format"),
            preferred_drop_effect: register_format("Preferred DropEffect"),
            exclude_monitor: register_format("ExcludeClipboardContentFromMonitorProcessing"),
            viewer_ignore: register_format("Clipboard Viewer Ignore"),
            can_include: register_format("CanIncludeInClipboardHistory"),
            can_upload: register_format("CanUploadToCloudClipboard"),
        }
    }
}

struct PreparedMem {
    format: u32,
    handle: HGLOBAL,
}

impl PreparedMem {
    fn free(self) {
        if !self.handle.is_null() {
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            unsafe {
                let _ = GlobalFree(self.handle);
            }
        }
    }
}

fn allocate_global(bytes: &[u8]) -> Option<HGLOBAL> {
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1)) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let pointer = unsafe { GlobalLock(handle) };
    if pointer.is_null() {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        unsafe {
            let _ = GlobalFree(handle);
        }
        return None;
    }
    if !bytes.is_empty() {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        }
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let _ = unsafe { GlobalUnlock(handle) };
    Some(handle)
}

fn free_prepared(mut items: Vec<PreparedMem>) {
    for item in items.drain(..) {
        item.free();
    }
}

fn read_property_dword(format: u32) -> Option<u32> {
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let handle = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let pointer = unsafe { GlobalLock(handle as HGLOBAL) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let size = unsafe { GlobalSize(handle as HGLOBAL) };
    if size < 4 {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { GlobalUnlock(handle as HGLOBAL) };
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let value = unsafe { ptr::read_unaligned(pointer.cast::<u32>()) };
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let _ = unsafe { GlobalUnlock(handle as HGLOBAL) };
    Some(value)
}

fn format_present(format: u32) -> bool {
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
}

fn drop_effect_is_cut(value: Option<u32>) -> bool {
    value.is_some_and(|effect| (effect & DROPEFFECT_COPY) == 0 && (effect & DROPEFFECT_MOVE) != 0)
}

fn cut_drop_effect(formats: &Formats) -> bool {
    format_present(formats.preferred_drop_effect)
        && drop_effect_is_cut(read_property_dword(formats.preferred_drop_effect))
}

fn sensitive_formats_present(formats: &Formats) -> bool {
    if format_present(formats.exclude_monitor) || format_present(formats.viewer_ignore) {
        return true;
    }
    for format in [formats.can_include, formats.can_upload] {
        if format_present(format) && read_property_dword(format).unwrap_or(0) == 0 {
            return true;
        }
    }
    false
}

fn format_name(format: u32) -> Option<String> {
    match format {
        CF_UNICODETEXT_STANDARD => return Some("CF_UNICODETEXT".to_owned()),
        CF_DIB_STANDARD => return Some("CF_DIB".to_owned()),
        CF_DIBV5_STANDARD => return Some("CF_DIBV5".to_owned()),
        CF_HDROP_STANDARD => return Some("CF_HDROP".to_owned()),
        CF_TEXT_STANDARD => return Some("CF_TEXT".to_owned()),
        _ => {}
    }
    if format < 0xC000 {
        return None;
    }
    let mut name = [0u16; FORMAT_NAME_LEN];
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let count = unsafe {
        GetClipboardFormatNameW(
            format,
            name.as_mut_ptr(),
            i32::try_from(FORMAT_NAME_LEN).unwrap_or(128),
        )
    };
    if count <= 0 {
        return None;
    }
    String::from_utf16(name.get(..usize::try_from(count).ok()?)?).ok()
}

fn enumerate_formats() -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut format = 0u32;
    let mut seen = 0usize;
    loop {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 || seen >= MAX_ENUM_FORMATS {
            break;
        }
        seen = seen.saturating_add(1);
        if let Some(name) = format_name(format)
            && !name.is_empty()
            && name.len() <= 128
            && !names
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
        {
            names.push(name);
        }
    }
    names
}

fn read_format_bytes(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    if !format_present(format) {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let handle = unsafe { GetClipboardData(format) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let size = unsafe { GlobalSize(handle as HGLOBAL) };
    if size == 0 || size > max_bytes {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let pointer = unsafe { GlobalLock(handle as HGLOBAL) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let slice = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) };
    let bytes = slice.to_vec();
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let _ = unsafe { GlobalUnlock(handle as HGLOBAL) };
    if bytes.is_empty() { None } else { Some(bytes) }
}

fn read_text_bytes(max_bytes: usize) -> Option<Zeroizing<Vec<u8>>> {
    read_format_bytes(CF_UNICODETEXT_STANDARD, max_bytes).map(Zeroizing::new)
}

fn decode_text_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut text = Zeroizing::new(decode_utf16_text(bytes).ok()?);
    if text.is_empty() || text.len() > CLIPBOARD_TEXT_MAX_BYTES {
        return None;
    }
    Some(std::mem::take(&mut *text).into_bytes())
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    let array: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(array))
}

fn decode_hdrop(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    if bytes.len() < 20 || bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    let offset = usize::try_from(le_u32(bytes, 0)?).ok()?;
    if offset < 20 || offset > bytes.len() {
        return None;
    }
    let wide = le_u32(bytes, 16)? != 0;
    let data = bytes.get(offset..)?;
    let mut paths = Vec::new();
    if wide {
        let mut index = 0usize;
        while index + 2 <= data.len() && paths.len() < 10_000 {
            let mut units = Vec::new();
            loop {
                let slice = data.get(index..index + 2)?;
                let unit = u16::from_le_bytes(slice.try_into().ok()?);
                index += 2;
                if unit == 0 {
                    break;
                }
                units.push(unit);
            }
            if units.is_empty() {
                if paths.is_empty() {
                    return None;
                }
                break;
            }
            let text = String::from_utf16(&units).ok()?;
            if text.len() > 4096 || text.contains('\0') {
                return None;
            }
            paths.push(PathBuf::from(text));
        }
    } else {
        let mut start = 0usize;
        while start < data.len() && paths.len() < 10_000 {
            let end = data.get(start..)?.iter().position(|byte| *byte == 0)? + start;
            if end == start {
                if paths.is_empty() {
                    return None;
                }
                break;
            }
            let text = std::str::from_utf8(data.get(start..end)?).ok()?;
            if text.len() > 4096 {
                return None;
            }
            paths.push(PathBuf::from(text));
            start = end + 1;
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn encode_hdrop(paths: &[PathBuf]) -> Option<Vec<u8>> {
    if paths.is_empty() || paths.len() > 10_000 {
        return None;
    }
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&20u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    for path in paths {
        let text = path.to_string_lossy();
        if text.contains('\0') || text.len() > 4096 {
            return None;
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    Some(out)
}

fn write_motw(paths: &[PathBuf]) {
    for path in paths {
        write_motw_path(path);
    }
}

fn write_motw_path(path: &std::path::Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                write_motw_path(&entry.path());
            }
        }
        return;
    }
    if metadata.is_file() {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n".as_slice());
    }
}

enum ClipboardSnapshot {
    Sensitive,
    Image {
        png: Option<Zeroizing<Vec<u8>>>,
        dibs: Vec<Zeroizing<Vec<u8>>>,
    },
    RichText {
        html: Option<Zeroizing<Vec<u8>>>,
        plain: Option<Zeroizing<Vec<u8>>>,
    },
    Text(Option<Zeroizing<Vec<u8>>>),
    Files(Option<Zeroizing<Vec<u8>>>),
    Ignored,
}

fn snapshot_open_clipboard(formats: &Formats) -> ClipboardSnapshot {
    if sensitive_formats_present(formats) {
        return ClipboardSnapshot::Sensitive;
    }
    let names = enumerate_formats();
    if clipboard_formats_are_sensitive(&names) {
        return ClipboardSnapshot::Sensitive;
    }
    let class = classify_formats(&names, None);
    if class == ClipboardClassification::Sensitive {
        return ClipboardSnapshot::Sensitive;
    }
    if cut_drop_effect(formats) {
        return ClipboardSnapshot::Ignored;
    }
    match class {
        ClipboardClassification::Sensitive => ClipboardSnapshot::Sensitive,
        ClipboardClassification::Image => {
            let png = if format_present(formats.png) {
                read_format_bytes(formats.png, CLIPBOARD_CONTENT_MAX_BYTES).map(Zeroizing::new)
            } else {
                None
            };
            let mut dibs = Vec::new();
            if png.is_none() {
                for format in [CF_DIBV5_STANDARD, CF_DIB_STANDARD] {
                    if format_present(format)
                        && let Some(bytes) =
                            read_format_bytes(format, CLIPBOARD_IMAGE_DECODE_MAX_BYTES)
                    {
                        dibs.push(Zeroizing::new(bytes));
                    }
                }
            }
            ClipboardSnapshot::Image { png, dibs }
        }
        ClipboardClassification::RichText => {
            let html = if format_present(formats.html) {
                read_format_bytes(
                    formats.html,
                    CLIPBOARD_TEXT_MAX_BYTES.saturating_add(64 * 1024),
                )
                .map(Zeroizing::new)
            } else {
                None
            };
            let plain = read_text_bytes(CLIPBOARD_TEXT_MAX_BYTES.saturating_mul(2));
            ClipboardSnapshot::RichText { html, plain }
        }
        ClipboardClassification::Text => {
            ClipboardSnapshot::Text(read_text_bytes(CLIPBOARD_TEXT_MAX_BYTES.saturating_mul(2)))
        }
        ClipboardClassification::FilesCandidate | ClipboardClassification::Ignored => {
            let hdrop = if format_present(CF_HDROP_STANDARD) {
                read_format_bytes(CF_HDROP_STANDARD, 8 * 1024 * 1024).map(Zeroizing::new)
            } else {
                None
            };
            ClipboardSnapshot::Files(hdrop)
        }
    }
}

fn take_zeroizing(mut buffer: Zeroizing<Vec<u8>>) -> Vec<u8> {
    std::mem::take(&mut *buffer)
}

fn resolve_snapshot(snapshot: ClipboardSnapshot) -> BackendInput {
    match snapshot {
        ClipboardSnapshot::Sensitive => BackendInput::Sensitive,
        ClipboardSnapshot::Image { png, dibs } => {
            let image = match png {
                Some(png) => Some(("image/png".to_owned(), take_zeroizing(png))),
                None => {
                    let mut resolved = None;
                    for bytes in dibs {
                        if let Ok(png) = dib_to_png(&bytes) {
                            let png = Zeroizing::new(png);
                            if png.len() <= CLIPBOARD_CONTENT_MAX_BYTES {
                                resolved = Some(("image/png".to_owned(), take_zeroizing(png)));
                                break;
                            }
                        }
                    }
                    resolved
                }
            };
            match image {
                Some(image) => BackendInput::Local(LocalCapture {
                    html: None,
                    plain: None,
                    image: Some(image),
                }),
                None => BackendInput::Ignored,
            }
        }
        ClipboardSnapshot::RichText { html, plain } => {
            let plain = plain.and_then(|bytes| decode_text_bytes(&bytes));
            match (html, plain) {
                (Some(html), Some(plain)) => BackendInput::Local(LocalCapture {
                    html: Some(take_zeroizing(html)),
                    plain: Some(plain),
                    image: None,
                }),
                (None, Some(plain)) => BackendInput::Local(LocalCapture {
                    html: None,
                    plain: Some(plain),
                    image: None,
                }),
                _ => BackendInput::Ignored,
            }
        }
        ClipboardSnapshot::Text(bytes) => match bytes.and_then(|bytes| decode_text_bytes(&bytes)) {
            Some(plain) => BackendInput::Local(LocalCapture {
                html: None,
                plain: Some(plain),
                image: None,
            }),
            None => BackendInput::Ignored,
        },
        ClipboardSnapshot::Files(bytes) => {
            if let Some(bytes) = bytes
                && let Some(paths) = decode_hdrop(&bytes)
            {
                let roots: Vec<PathBuf> = cache::default_cache_root().into_iter().collect();
                if !paths
                    .iter()
                    .any(|path| is_under_received_roots(path, &roots))
                {
                    return BackendInput::LocalFiles(paths);
                }
            }
            BackendInput::Ignored
        }
        ClipboardSnapshot::Ignored => BackendInput::Ignored,
    }
}

fn to_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            other => out.push(other),
        }
    }
    out
}

struct Win32State {
    formats: Formats,
    ui_rx: Receiver<UiCommand>,
    input_tx: tokio_mpsc::Sender<BackendInput>,
    hwnd: isize,
    debounce_deadline: Option<Instant>,
    skip_sequence: Option<u32>,
    enabled: bool,
}

impl Win32State {
    fn new(
        formats: Formats,
        ui_rx: Receiver<UiCommand>,
        input_tx: tokio_mpsc::Sender<BackendInput>,
    ) -> Self {
        Self {
            formats,
            ui_rx,
            input_tx,
            hwnd: 0,
            debounce_deadline: None,
            skip_sequence: None,
            enabled: false,
        }
    }

    fn on_clipboard_update(&mut self) {
        if !self.enabled {
            self.debounce_deadline = None;
            return;
        }
        self.debounce_deadline = Some(Instant::now() + DEBOUNCE);
    }

    fn on_timer(&mut self) -> bool {
        while let Ok(command) = self.ui_rx.try_recv() {
            match command {
                UiCommand::Publish(payload) => {
                    if self.enabled {
                        self.publish(payload);
                    }
                }
                UiCommand::SetEnabled(enabled) => {
                    self.enabled = enabled;
                    if !enabled {
                        self.debounce_deadline = None;
                    }
                }
                UiCommand::Shutdown => {
                    self.shutdown();
                    return true;
                }
            }
        }
        if self.enabled
            && self
                .debounce_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.debounce_deadline = None;
            self.capture();
        }
        false
    }

    fn shutdown(&self) {
        if self.hwnd != 0 {
            let hwnd = self.hwnd as HWND;
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            let _ = unsafe { KillTimer(hwnd, TIMER_ID) };
        }
    }

    fn capture(&mut self) {
        if !self.enabled {
            return;
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if self.skip_sequence == Some(sequence) {
            self.skip_sequence = None;
            return;
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        if unsafe { OpenClipboard(self.hwnd as HWND) } == 0 {
            self.debounce_deadline = Some(Instant::now() + OPEN_RETRY_DELAY);
            return;
        }
        let snapshot = snapshot_open_clipboard(&self.formats);
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { CloseClipboard() };
        let outcome = resolve_snapshot(snapshot);
        let _ = self.input_tx.blocking_send(outcome);
    }

    fn publish(&mut self, payload: RemotePayload) {
        if !self.enabled {
            return;
        }
        let mut buffers: Vec<(u32, Zeroizing<Vec<u8>>)> = Vec::new();
        let mut large_image = false;
        if let Some(plain) = payload.plain
            && let Ok(text) = std::str::from_utf8(&plain)
        {
            let normalized = Zeroizing::new(to_crlf(text));
            if let Ok(encoded) = encode_utf16_text(&normalized) {
                let encoded = Zeroizing::new(encoded);
                buffers.push((CF_UNICODETEXT_STANDARD, encoded));
            }
        }
        if let Some(html) = payload.html
            && let Ok(fragment) = std::str::from_utf8(&html)
        {
            let encoded = Zeroizing::new(encode_cf_html(fragment, None));
            if !encoded.is_empty() {
                buffers.push((self.formats.html, encoded));
            }
        }
        if let Some(png) = payload.png
            && let Ok(decoded) = decode_png_rgba(&png)
        {
            let width = decoded.width;
            let height = decoded.height;
            let rgba = Zeroizing::new(decoded.rgba);
            if let Ok(dib) = encode_dib_from_rgba(width, height, &rgba) {
                let dib = Zeroizing::new(dib);
                large_image = png.len() > LARGE_IMAGE_BYTES;
                buffers.push((self.formats.png, png));
                buffers.push((CF_DIB_STANDARD, dib));
            }
        }
        let mut motw_paths = Vec::new();
        if !payload.files.is_empty()
            && let Some(hdrop) = encode_hdrop(&payload.files)
        {
            large_image = true;
            motw_paths = payload.files;
            let hdrop = Zeroizing::new(hdrop);
            buffers.push((CF_HDROP_STANDARD, hdrop));
            buffers.push((
                self.formats.preferred_drop_effect,
                Zeroizing::new(1u32.to_le_bytes().to_vec()),
            ));
        }
        if buffers.is_empty() {
            return;
        }
        let privacy_zero = Zeroizing::new(vec![0u8; 4]);
        buffers.push((self.formats.can_upload, privacy_zero.clone()));
        if large_image {
            buffers.push((self.formats.can_include, privacy_zero));
        }
        let mut prepared = Vec::with_capacity(buffers.len());
        for (format, bytes) in buffers {
            let Some(handle) = allocate_global(&bytes) else {
                free_prepared(prepared);
                return;
            };
            prepared.push(PreparedMem { format, handle });
        }
        let mut opened = false;
        for _ in 0..OPEN_RETRY_ATTEMPTS {
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            if unsafe { OpenClipboard(self.hwnd as HWND) } != 0 {
                opened = true;
                break;
            }
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            unsafe {
                Sleep(OPEN_ATTEMPT_SLEEP_MS);
            }
        }
        if !opened {
            free_prepared(prepared);
            return;
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { EmptyClipboard() };
        for item in prepared {
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            let result = unsafe { SetClipboardData(item.format, item.handle) };
            if result.is_null() {
                item.free();
            }
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { CloseClipboard() };
        write_motw(&motw_paths);
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        self.skip_sequence = Some(unsafe { GetClipboardSequenceNumber() });
        self.debounce_deadline = None;
    }
}

thread_local! {
    static WIN32_STATE: RefCell<Option<Win32State>> = const { RefCell::new(None) };
}

fn with_state<R>(operation: impl FnOnce(&mut Win32State) -> R) -> Option<R> {
    WIN32_STATE.with(|cell| {
        let mut borrow = cell.try_borrow_mut().ok()?;
        borrow.as_mut().map(operation)
    })
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => {
            let _ = with_state(|state| state.on_clipboard_update());
            0
        }
        WM_TIMER => {
            let quit = with_state(|state| state.on_timer()).unwrap_or(false);
            if quit {
                // SAFETY: PostQuitMessage posts to the current message loop.
                unsafe { PostQuitMessage(0) };
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

pub(super) fn run(
    ui_rx: Receiver<UiCommand>,
    input_tx: tokio_mpsc::Sender<BackendInput>,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let formats = Formats::register();
    let class_name = wide("LiminaClipboardWorker");
    let window_name = wide("Limina Clipboard Worker");
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let instance = unsafe { GetModuleHandleW(ptr::null()) } as HINSTANCE;
    let class = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        let _ = ready.send(Err("RegisterClassW failed".to_owned()));
        return;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            instance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        let _ = ready.send(Err("CreateWindowExW failed".to_owned()));
        return;
    }
    WIN32_STATE.with(|cell| {
        *cell.borrow_mut() = Some(Win32State::new(formats, ui_rx, input_tx));
    });
    let _ = with_state(|state| state.hwnd = hwnd as isize);
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = ready.send(Err("AddClipboardFormatListener failed".to_owned()));
        return;
    }
    // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
    if unsafe { SetTimer(hwnd, TIMER_ID, TIMER_MS, None) } == 0 {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { DestroyWindow(hwnd) };
        let _ = ready.send(Err("SetTimer failed".to_owned()));
        return;
    }
    let _ = ready.send(Ok(()));
    loop {
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let mut message: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let result = unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { TranslateMessage(&message) };
        // SAFETY: Win32 clipboard/window API called with valid handles and bounded buffers.
        let _ = unsafe { DispatchMessageW(&message) };
    }
    WIN32_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crlf_output_converts_mixed_newlines() {
        assert_eq!(to_crlf("a\nb\r\nc\rd"), "a\r\nb\r\nc\r\nd");
    }

    #[test]
    fn provider_names_map_standard_formats() {
        assert_eq!(
            format_name(CF_UNICODETEXT_STANDARD).as_deref(),
            Some("CF_UNICODETEXT")
        );
        assert_eq!(format_name(CF_DIB_STANDARD).as_deref(), Some("CF_DIB"));
        assert_eq!(format_name(CF_DIBV5_STANDARD).as_deref(), Some("CF_DIBV5"));
        assert_eq!(format_name(CF_HDROP_STANDARD).as_deref(), Some("CF_HDROP"));
    }

    #[test]
    fn drop_effect_cut_requires_move_without_copy() {
        assert!(!drop_effect_is_cut(None));
        assert!(!drop_effect_is_cut(Some(0)));
        assert!(!drop_effect_is_cut(Some(DROPEFFECT_COPY)));
        assert!(drop_effect_is_cut(Some(DROPEFFECT_MOVE)));
        assert!(!drop_effect_is_cut(Some(DROPEFFECT_COPY | DROPEFFECT_MOVE)));
        assert!(drop_effect_is_cut(Some(DROPEFFECT_MOVE | 4)));
        assert!(!drop_effect_is_cut(Some(DROPEFFECT_COPY | 4)));
    }
}
