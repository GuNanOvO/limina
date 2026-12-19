//! Passive Windows visual-cue overlay rendered by a lazy worker thread.
//!
//! The overlay is a hidden topmost layered popup with click-through extended
//! styles. A cue allocates a premultiplied 32-bit DIB, draws its edge/ring
//! geometry with `UpdateLayeredWindow`, and frees the DIB when the cue ends.

use std::collections::VecDeque;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use limina_ipc::{
    VISUAL_CUE_BLUE, VISUAL_CUE_GREEN, VISUAL_CUE_RED, VISUAL_EDGE_THICKNESS, VISUAL_RING_STROKE,
    VisualCue, VisualCueKind, VisualRect, cue_alpha, edge_flash_rect, ring_radius,
};
use limina_proto::Side;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HTTRANSPARENT, HWND_TOPMOST,
    MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
    UnregisterClassW, UpdateLayeredWindow, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const PINK: [u8; 3] = [VISUAL_CUE_RED, VISUAL_CUE_GREEN, VISUAL_CUE_BLUE];
const CALIBRATION_CYAN: [u8; 3] = [80, 210, 255];
const CALIBRATION_PROTECTED: [u8; 3] = [145, 150, 165];
const EDGE_MAX_OPACITY: f32 = 0.95;
const RING_MAX_OPACITY: f32 = 0.95;
const MAX_CUE_DURATION_MS: u32 = 1000;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MAX_SURFACE_DIMENSION: i32 = 16_384;
const MAX_SURFACE_PIXELS: usize = 33_554_432;
const ALL_SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];
const OVERLAY_EX_STYLE: u32 =
    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
const OVERLAY_WINDOW_STYLE: u32 = WS_POPUP;
const OVERLAY_CLASS_NAME: &str = "LiminaVisualOverlay";

enum OverlayCommand {
    Cue(VisualCue),
    Hide,
}

struct ChannelState {
    sender: Sender<OverlayCommand>,
    last_sequence: Option<u64>,
}

static OVERLAY: OnceLock<Mutex<ChannelState>> = OnceLock::new();

/// Notify the overlay of the latest cue. `None` hides an active cue when the
/// worker has already been initialized and never creates the worker itself.
pub(crate) fn notify(cue: Option<&VisualCue>) {
    match cue {
        None => {
            let Some(channel) = OVERLAY.get() else {
                return;
            };
            let mut guard = channel.lock().unwrap_or_else(PoisonError::into_inner);
            guard.last_sequence = None;
            let _ = guard.sender.send(OverlayCommand::Hide);
        }
        Some(cue) => {
            if !cue.valid() {
                return;
            }
            let channel = OVERLAY.get_or_init(|| {
                let (sender, receiver) = mpsc::channel();
                let _ = thread::Builder::new()
                    .name("limina-visual-overlay".to_owned())
                    .spawn(move || worker(receiver));
                Mutex::new(ChannelState {
                    sender,
                    last_sequence: None,
                })
            });
            let mut guard = channel.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.last_sequence == Some(cue.sequence) {
                return;
            }
            if guard.sender.send(OverlayCommand::Cue(cue.clone())).is_ok() {
                guard.last_sequence = Some(cue.sequence);
            }
        }
    }
}

#[derive(Default)]
struct SequenceFilter {
    last: Option<u64>,
}

impl SequenceFilter {
    fn accept(&mut self, sequence: u64) -> bool {
        if self.last == Some(sequence) {
            return false;
        }
        self.last = Some(sequence);
        true
    }
}

fn worker(receiver: Receiver<OverlayCommand>) {
    // SAFETY: this thread opts into per-monitor DPI awareness once before
    // creating any windows.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut overlay = Overlay::default();
    let mut sequences = SequenceFilter::default();
    let mut queued: VecDeque<VisualCue> = VecDeque::new();

    loop {
        if overlay.active.is_none() {
            let command = match queued.pop_front() {
                Some(cue) => OverlayCommand::Cue(cue),
                None => match receiver.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            match command {
                OverlayCommand::Hide => {
                    queued.clear();
                    sequences = SequenceFilter::default();
                    overlay.hide();
                }
                OverlayCommand::Cue(cue) => {
                    if cue.valid() && sequences.accept(cue.sequence) {
                        overlay.start(&cue);
                    }
                }
            }
            continue;
        }

        loop {
            match receiver.try_recv() {
                Ok(OverlayCommand::Hide) => {
                    queued.clear();
                    sequences = SequenceFilter::default();
                    overlay.hide();
                }
                Ok(OverlayCommand::Cue(cue)) => {
                    if cue.valid() && sequences.accept(cue.sequence) {
                        if cue.kind == VisualCueKind::Calibration {
                            queued.clear();
                            overlay.apply(&cue);
                        } else {
                            queued.push_back(cue);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    overlay.hide();
                    return;
                }
            }
        }

        if overlay.active.is_none() {
            continue;
        }
        if !overlay.frame() {
            overlay.hide();
            continue;
        }
        thread::sleep(FRAME_INTERVAL);
    }

    overlay.hide();
}

#[derive(Default)]
struct Overlay {
    window: Option<OverlayWindow>,
    active: Option<ActiveCue>,
}

impl Overlay {
    fn apply(&mut self, cue: &VisualCue) -> bool {
        if let Some(active) = self.active.as_mut()
            && active.cue.kind == VisualCueKind::Calibration
            && cue.kind == VisualCueKind::Calibration
            && active.cue.output == cue.output
        {
            active.cue = cue.clone();
            active.duration_ms = cue_duration_ms(cue);
            active.started = Instant::now();
            return true;
        }
        self.start(cue)
    }

    fn start(&mut self, cue: &VisualCue) -> bool {
        self.hide();
        let Some(rect) = target_monitor_rect(cue.output) else {
            return false;
        };
        if self.window.is_none() {
            self.window = OverlayWindow::create(rect);
        }
        let Some(window) = self.window.as_ref() else {
            return false;
        };
        // SAFETY: `window.hwnd` is a live top-level window and `rect` describes
        // the target monitor in physical pixels.
        unsafe {
            SetWindowPos(
                window.hwnd,
                HWND_TOPMOST,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
        let Some(surface) = Surface::new(rect) else {
            return false;
        };
        self.active = Some(ActiveCue {
            cue: cue.clone(),
            duration_ms: cue_duration_ms(cue),
            started: Instant::now(),
            surface,
            shown: false,
        });
        true
    }

    fn frame(&mut self) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let Some(window) = self.window.as_ref() else {
            return false;
        };
        let elapsed_ms = active
            .started
            .elapsed()
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        if elapsed_ms >= active.duration_ms {
            return false;
        }
        {
            // SAFETY: `Surface::new` allocated `byte_len` writable bytes for
            // this bitmap and the surface is not aliased elsewhere.
            let data = unsafe {
                std::slice::from_raw_parts_mut(active.surface.bits, active.surface.byte_len)
            };
            let mut canvas = Canvas::new(data, active.surface.rect);
            draw_cue(
                &mut canvas,
                active.surface.rect,
                &active.cue,
                elapsed_ms,
                active.duration_ms,
            );
        }
        if !active.surface.update(window.hwnd) {
            return false;
        }
        if !active.shown {
            // SAFETY: `window.hwnd` is a live overlay window.
            unsafe {
                ShowWindow(window.hwnd, SW_SHOWNOACTIVATE);
            }
            active.shown = true;
        }
        pump_messages();
        true
    }

    fn hide(&mut self) {
        self.active = None;
        if let Some(window) = self.window.as_ref() {
            // SAFETY: `window.hwnd` is a live overlay window.
            unsafe {
                ShowWindow(window.hwnd, SW_HIDE);
            }
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.hide();
    }
}

struct ActiveCue {
    cue: VisualCue,
    duration_ms: u32,
    started: Instant,
    surface: Surface,
    shown: bool,
}

struct OverlayWindow {
    hwnd: HWND,
    instance: HINSTANCE,
    class_name: Vec<u16>,
}

impl OverlayWindow {
    fn create(rect: VisualRect) -> Option<Self> {
        // SAFETY: the class is registered before the window is created and
        // every pointer remains valid for the duration of each Win32 call.
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null() {
                return None;
            }
            let class_name: Vec<u16> = OVERLAY_CLASS_NAME.encode_utf16().chain([0]).collect();
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(overlay_window_proc),
                hInstance: instance,
                lpszClassName: class_name.as_ptr(),
                ..WNDCLASSEXW::default()
            };
            if RegisterClassExW(&class) == 0 {
                return None;
            }
            let hwnd = CreateWindowExW(
                OVERLAY_EX_STYLE,
                class_name.as_ptr(),
                null(),
                OVERLAY_WINDOW_STYLE,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                let _ = UnregisterClassW(class_name.as_ptr(), instance);
                return None;
            }
            Some(Self {
                hwnd,
                instance,
                class_name,
            })
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        // SAFETY: this instance owns the window and class registration; both
        // are destroyed exactly once here.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(self.class_name.as_ptr(), self.instance);
        }
    }
}

unsafe extern "system" fn overlay_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        // SAFETY: default handling for messages this overlay does not own.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is valid writable storage for this thread's queue.
    unsafe {
        while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

struct Surface {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut u8,
    rect: VisualRect,
    byte_len: usize,
}

impl Surface {
    fn new(rect: VisualRect) -> Option<Self> {
        let (width, height) = surface_dimensions(rect)?;
        let pixel_count = width.checked_mul(height)?;
        let byte_len = pixel_count.checked_mul(4)?;
        if pixel_count > u32::MAX as usize {
            return None;
        }
        // SAFETY: BITMAPINFO is a plain-old-data Win32 structure for which
        // all-zero is a valid initial value.
        let mut bmi = unsafe { std::mem::zeroed::<BITMAPINFO>() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: rect.width,
            biHeight: -rect.height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: byte_len as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        // SAFETY: the DC, DIB section, and selected bitmap are created and
        // released as a unit in this constructor and `Drop`.
        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                return None;
            }
            let mut bits: *mut core::ffi::c_void = null_mut();
            let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return None;
            }
            let old_bitmap = SelectObject(mem_dc, bitmap);
            if old_bitmap.is_null() {
                let _ = DeleteObject(bitmap);
                let _ = DeleteDC(mem_dc);
                ReleaseDC(null_mut(), screen_dc);
                return None;
            }
            Some(Self {
                screen_dc,
                mem_dc,
                bitmap,
                old_bitmap,
                bits: bits.cast::<u8>(),
                rect,
                byte_len,
            })
        }
    }

    fn update(&self, hwnd: HWND) -> bool {
        let dst = POINT {
            x: self.rect.x,
            y: self.rect.y,
        };
        let size = SIZE {
            cx: self.rect.width,
            cy: self.rect.height,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: all handles and buffers belong to this surface and remain
        // valid for the duration of the call.
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                self.screen_dc,
                &dst,
                &size,
                self.mem_dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            ) != 0
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: these handles were created by `Surface::new` and are released
        // exactly once here.
        unsafe {
            SelectObject(self.mem_dc, self.old_bitmap);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(null_mut(), self.screen_dc);
        }
    }
}

/// Map a daemon output id to the same sorted monitor list the helper reports.
/// Fall back to the first monitor when an older peer omits or remaps an output.
fn target_monitor_rect(output: u16) -> Option<VisualRect> {
    let monitors = limina_input::windows::display::monitors();
    let monitor = monitors
        .get(usize::from(output))
        .or_else(|| monitors.first())?;
    let rect = VisualRect {
        x: monitor.x,
        y: monitor.y,
        width: monitor.width,
        height: monitor.height,
    };
    surface_dimensions(rect).map(|_| rect)
}

fn surface_dimensions(rect: VisualRect) -> Option<(usize, usize)> {
    if !rect.is_valid() || rect.width > MAX_SURFACE_DIMENSION || rect.height > MAX_SURFACE_DIMENSION
    {
        return None;
    }
    let width = usize::try_from(rect.width).ok()?;
    let height = usize::try_from(rect.height).ok()?;
    let pixels = width.checked_mul(height)?;
    if pixels == 0 || pixels > MAX_SURFACE_PIXELS {
        return None;
    }
    Some((width, height))
}

fn cue_duration_ms(cue: &VisualCue) -> u32 {
    cue.duration_ms.clamp(1, MAX_CUE_DURATION_MS)
}

struct Canvas<'a> {
    data: &'a mut [u8],
    origin_x: i32,
    origin_y: i32,
    width: usize,
    height: usize,
}

impl<'a> Canvas<'a> {
    fn new(data: &'a mut [u8], rect: VisualRect) -> Self {
        Self {
            data,
            origin_x: rect.x,
            origin_y: rect.y,
            width: rect.width.max(0) as usize,
            height: rect.height.max(0) as usize,
        }
    }

    fn clear(&mut self) {
        self.data.fill(0);
    }

    fn write_local(&mut self, x: usize, y: usize, color: [u8; 3], alpha: u8) {
        if alpha == 0 || x >= self.width || y >= self.height {
            return;
        }
        let Some(index) = y
            .checked_mul(self.width)
            .and_then(|row| row.checked_add(x))
            .and_then(|pixel| pixel.checked_mul(4))
        else {
            return;
        };
        let Some(dst) = self.data.get_mut(index..index.saturating_add(4)) else {
            return;
        };
        if dst.len() < 4 {
            return;
        }
        let src_alpha = u32::from(alpha);
        let dst_alpha = u32::from(dst[3]);
        let inv = 255 - src_alpha;
        let channels = [color[2], color[1], color[0]];
        for (channel, &value) in dst[..3].iter_mut().zip(channels.iter()) {
            let src = u32::from(premultiplied_byte(value, alpha));
            let out = (src * 255 + u32::from(*channel) * inv + 127) / 255;
            *channel = out.min(255) as u8;
        }
        let out_alpha = (src_alpha * 255 + dst_alpha * inv + 127) / 255;
        dst[3] = out_alpha.min(255) as u8;
    }

    fn fill_rect(&mut self, rect: VisualRect, color: [u8; 3], alpha: u8) {
        if alpha == 0 || rect.width <= 0 || rect.height <= 0 {
            return;
        }
        let origin_x = i64::from(self.origin_x);
        let origin_y = i64::from(self.origin_y);
        let x0 = (i64::from(rect.x) - origin_x).max(0).min(self.width as i64) as usize;
        let x1 = ((i64::from(rect.x) + i64::from(rect.width)) - origin_x)
            .max(0)
            .min(self.width as i64) as usize;
        let y0 = (i64::from(rect.y) - origin_y)
            .max(0)
            .min(self.height as i64) as usize;
        let y1 = ((i64::from(rect.y) + i64::from(rect.height)) - origin_y)
            .max(0)
            .min(self.height as i64) as usize;
        for y in y0..y1 {
            for x in x0..x1 {
                self.write_local(x, y, color, alpha);
            }
        }
    }

    fn draw_ring(&mut self, center: (i32, i32), radius: i32, alpha: u8) {
        if alpha == 0 || radius <= 0 {
            return;
        }
        let cx = i64::from(center.0) - i64::from(self.origin_x);
        let cy = i64::from(center.1) - i64::from(self.origin_y);
        let half_stroke = i64::from(VISUAL_RING_STROKE / 2);
        let outer = i64::from(radius) + half_stroke;
        let inner = (i64::from(radius) - half_stroke).max(0);
        let x0 = (cx - outer).max(0).min(self.width as i64) as usize;
        let x1 = (cx + outer + 1).max(0).min(self.width as i64) as usize;
        let y0 = (cy - outer).max(0).min(self.height as i64) as usize;
        let y1 = (cy + outer + 1).max(0).min(self.height as i64) as usize;
        let outer_sq = outer * outer;
        let inner_sq = inner * inner;
        for y in y0..y1 {
            let dy = y as i64 - cy;
            for x in x0..x1 {
                let dx = x as i64 - cx;
                let distance_sq = dx * dx + dy * dy;
                if distance_sq <= outer_sq && distance_sq >= inner_sq {
                    self.write_local(x, y, PINK, alpha);
                }
            }
        }
    }
}

fn premultiplied_byte(channel: u8, alpha: u8) -> u8 {
    ((u32::from(channel) * u32::from(alpha) + 127) / 255) as u8
}

fn scaled_alpha(envelope: f32, max_opacity: f32) -> u8 {
    if !envelope.is_finite() {
        return 0;
    }
    (envelope.clamp(0.0, 1.0) * max_opacity.clamp(0.0, 1.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn ring_center(rect: VisualRect, cue: &VisualCue) -> Option<(i32, i32)> {
    let x = cue.x?;
    let y = cue.y?;
    Some((rect.x.checked_add(x)?, rect.y.checked_add(y)?))
}

fn draw_edge(canvas: &mut Canvas<'_>, rect: VisualRect, side: Side, alpha: u8) {
    if let Some(band) = edge_flash_rect(rect, side, VISUAL_EDGE_THICKNESS) {
        canvas.fill_rect(band, PINK, alpha);
    }
}

fn calibration_band(
    rect: VisualRect,
    side: Side,
    start: u16,
    end: u16,
    thickness: i32,
) -> Option<VisualRect> {
    if !rect.is_valid() || start >= end || end > 1000 {
        return None;
    }
    let (extent, offset) = match side {
        Side::Left | Side::Right => (rect.height, rect.y),
        Side::Top | Side::Bottom => (rect.width, rect.x),
    };
    let extent = extent.max(1);
    let begin = offset + i32::from(start) * extent / 1000;
    let finish = offset + i32::from(end) * extent / 1000;
    let length = (finish - begin).max(1);
    let thickness = thickness.min(rect.width.min(rect.height)).max(1);
    Some(match side {
        Side::Left => VisualRect {
            x: rect.x,
            y: begin,
            width: thickness,
            height: length,
        },
        Side::Right => VisualRect {
            x: rect.x + rect.width - thickness,
            y: begin,
            width: thickness,
            height: length,
        },
        Side::Top => VisualRect {
            x: begin,
            y: rect.y,
            width: length,
            height: thickness,
        },
        Side::Bottom => VisualRect {
            x: begin,
            y: rect.y + rect.height - thickness,
            width: length,
            height: thickness,
        },
    })
}

fn calibration_laser(
    rect: VisualRect,
    side: Side,
    cursor: u16,
    thickness: i32,
) -> Option<VisualRect> {
    if !rect.is_valid() || cursor > 1000 {
        return None;
    }
    let thickness = thickness.clamp(1, rect.width.min(rect.height));
    let length = 34.min(match side {
        Side::Left | Side::Right => rect.width,
        Side::Top | Side::Bottom => rect.height,
    });
    Some(match side {
        Side::Left => VisualRect {
            x: rect.x,
            y: rect.y + i32::from(cursor) * rect.height.max(1) / 1000,
            width: length,
            height: thickness,
        },
        Side::Right => VisualRect {
            x: rect.x + rect.width - length,
            y: rect.y + i32::from(cursor) * rect.height.max(1) / 1000,
            width: length,
            height: thickness,
        },
        Side::Top => VisualRect {
            x: rect.x + i32::from(cursor) * rect.width.max(1) / 1000,
            y: rect.y,
            width: thickness,
            height: length,
        },
        Side::Bottom => VisualRect {
            x: rect.x + i32::from(cursor) * rect.width.max(1) / 1000,
            y: rect.y + rect.height - length,
            width: thickness,
            height: length,
        },
    })
}

fn draw_calibration(canvas: &mut Canvas<'_>, rect: VisualRect, cue: &VisualCue) {
    let (Some(side), Some(calibration)) = (cue.side, cue.calibration) else {
        return;
    };
    if let Some(protected) = edge_flash_rect(rect, side, 2) {
        canvas.fill_rect(protected, CALIBRATION_PROTECTED, 70);
    }
    if let Some(band) = calibration_band(rect, side, calibration.start, calibration.end, 8) {
        canvas.fill_rect(band, CALIBRATION_CYAN, 210);
    }
    if let Some(cursor) = calibration.cursor {
        if let Some(glow) = calibration_laser(rect, side, cursor, 4) {
            canvas.fill_rect(glow, CALIBRATION_CYAN, 70);
        }
        if let Some(laser) = calibration_laser(rect, side, cursor, 2) {
            canvas.fill_rect(laser, CALIBRATION_CYAN, 255);
        }
    }
}

fn draw_cue(
    canvas: &mut Canvas<'_>,
    rect: VisualRect,
    cue: &VisualCue,
    elapsed_ms: u32,
    duration_ms: u32,
) {
    canvas.clear();
    if cue.kind == VisualCueKind::Calibration {
        draw_calibration(canvas, rect, cue);
        return;
    }
    let envelope = cue_alpha(elapsed_ms, duration_ms);
    if envelope.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return;
    }
    let edge_alpha = scaled_alpha(envelope, EDGE_MAX_OPACITY);
    let ring_alpha = scaled_alpha(envelope, RING_MAX_OPACITY);
    match cue.kind {
        VisualCueKind::EdgeFlash => {
            if let Some(side) = cue.side {
                draw_edge(canvas, rect, side, edge_alpha);
            }
        }
        VisualCueKind::IdentifyScreen => {
            for side in ALL_SIDES {
                draw_edge(canvas, rect, side, edge_alpha);
            }
        }
        VisualCueKind::Calibration => {}
        VisualCueKind::Enter => {
            if let Some(side) = cue.side {
                draw_edge(canvas, rect, side, edge_alpha);
            }
            if let Some(center) = ring_center(rect, cue) {
                let phase = if duration_ms == 0 {
                    1.0
                } else {
                    (elapsed_ms as f32 / duration_ms as f32).clamp(0.0, 1.0)
                };
                canvas.draw_ring(center, ring_radius(phase), ring_alpha);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::VisualCalibration;
    use windows_sys::Win32::UI::WindowsAndMessaging::WS_VISIBLE;

    fn rect() -> VisualRect {
        VisualRect {
            x: 10,
            y: 20,
            width: 120,
            height: 90,
        }
    }

    fn render(cue: &VisualCue, elapsed_ms: u32) -> (VisualRect, Vec<u8>) {
        let rect = rect();
        let mut data = vec![0u8; usize::try_from(rect.width * rect.height * 4).unwrap()];
        let mut canvas = Canvas::new(&mut data, rect);
        draw_cue(&mut canvas, rect, cue, elapsed_ms, cue.duration_ms);
        (rect, data)
    }

    fn pixel(data: &[u8], rect: VisualRect, x: i32, y: i32) -> [u8; 4] {
        let local_x = usize::try_from(x - rect.x).unwrap();
        let local_y = usize::try_from(y - rect.y).unwrap();
        let index = (local_y * usize::try_from(rect.width).unwrap() + local_x) * 4;
        [
            data[index],
            data[index + 1],
            data[index + 2],
            data[index + 3],
        ]
    }

    #[test]
    fn overlay_styles_are_passive_layered_popup() {
        assert_eq!(
            OVERLAY_EX_STYLE,
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
        );
        assert_eq!(OVERLAY_WINDOW_STYLE, WS_POPUP);
        assert_eq!(OVERLAY_WINDOW_STYLE & WS_VISIBLE, 0);
    }

    #[test]
    fn sequence_filter_ignores_duplicate_sequences() {
        let mut filter = SequenceFilter::default();
        assert!(filter.accept(1));
        assert!(!filter.accept(1));
        assert!(filter.accept(2));
        assert!(!filter.accept(2));
        assert!(filter.accept(3));
    }

    #[test]
    fn edge_flash_draws_only_requested_side_in_soft_pink() {
        let cue = VisualCue::edge_flash(1, 0, Side::Left);
        let (rect, data) = render(&cue, 100);
        let edge = pixel(&data, rect, rect.x, rect.y + rect.height / 2);
        assert!(edge[3] > 0);
        assert!(edge[2] > edge[0] && edge[0] > edge[1]);
        assert!(edge[3] < 255);
        let inside_band = pixel(&data, rect, rect.x + VISUAL_EDGE_THICKNESS - 1, rect.y + 40);
        assert!(inside_band[3] > 0);
        let outside_band = pixel(&data, rect, rect.x + VISUAL_EDGE_THICKNESS, rect.y + 40);
        assert_eq!(outside_band, [0, 0, 0, 0]);
        let right_edge = pixel(&data, rect, rect.x + rect.width - 1, rect.y + 40);
        assert_eq!(right_edge, [0, 0, 0, 0]);
        let center = pixel(
            &data,
            rect,
            rect.x + rect.width / 2,
            rect.y + rect.height / 2,
        );
        assert_eq!(center, [0, 0, 0, 0]);
    }

    #[test]
    fn calibration_draws_protected_zones_band_and_laser() {
        let cue = VisualCue::calibration(
            9,
            0,
            Side::Right,
            VisualCalibration {
                start: 200,
                end: 800,
                cursor: Some(500),
            },
        );
        let (rect, data) = render(&cue, 0);
        let protected = pixel(&data, rect, rect.x + rect.width - 1, rect.y + 5);
        assert!(protected[3] > 0);
        let band = pixel(&data, rect, rect.x + rect.width - 4, rect.y + 45);
        assert!(band[3] > 0);
        let outside_band = pixel(&data, rect, rect.x + rect.width - 4, rect.y + 2);
        assert_eq!(outside_band, [0, 0, 0, 0]);
        let laser = pixel(&data, rect, rect.x + rect.width - 8, rect.y + 65);
        assert!(laser[3] > 0);
        let center = pixel(
            &data,
            rect,
            rect.x + rect.width / 2,
            rect.y + rect.height / 2,
        );
        assert_eq!(center, [0, 0, 0, 0]);
    }

    #[test]
    fn identify_screen_draws_all_outer_edges() {
        let cue = VisualCue::identify_screen(2, 0);
        let (rect, data) = render(&cue, 100);
        for (x, y) in [
            (rect.x, rect.y + rect.height / 2),
            (rect.x + rect.width - 1, rect.y + rect.height / 2),
            (rect.x + rect.width / 2, rect.y),
            (rect.x + rect.width / 2, rect.y + rect.height - 1),
        ] {
            assert!(pixel(&data, rect, x, y)[3] > 0);
        }
        let center = pixel(
            &data,
            rect,
            rect.x + rect.width / 2,
            rect.y + rect.height / 2,
        );
        assert_eq!(center, [0, 0, 0, 0]);
    }

    #[test]
    fn enter_draws_edge_flash_and_expanding_ring() {
        let cue = VisualCue::enter(3, 0, Side::Top, 60, 45);
        let (rect, data) = render(&cue, 150);
        let edge = pixel(&data, rect, rect.x + 60, rect.y);
        assert!(edge[3] > 0);
        let phase = 150.0 / f32::from(u16::try_from(cue.duration_ms).unwrap());
        let radius = ring_radius(phase);
        let ring = pixel(&data, rect, rect.x + 60 + radius, rect.y + 45);
        assert!(ring[3] > 0);
        let center = pixel(&data, rect, rect.x + 60, rect.y + 45);
        assert_eq!(center, [0, 0, 0, 0]);
        let left_edge = pixel(&data, rect, rect.x, rect.y + 45);
        assert_eq!(left_edge, [0, 0, 0, 0]);
    }

    #[test]
    fn offscreen_and_overflowing_ring_centers_are_clipped() {
        let rect = VisualRect {
            x: 1,
            y: 1,
            width: 32,
            height: 32,
        };
        let mut data = vec![0u8; 32 * 32 * 4];
        {
            let mut canvas = Canvas::new(&mut data, rect);
            canvas.draw_ring((i32::MAX, i32::MAX), 25, 90);
            canvas.draw_ring((i32::MIN, i32::MIN), 25, 90);
            canvas.draw_ring((rect.x + 20, rect.y + 20), 25, 90);
        }
        assert!(data.iter().any(|byte| *byte != 0));
        let cue = VisualCue::enter(4, 0, Side::Bottom, i32::MAX, 10);
        let mut data = vec![0u8; 32 * 32 * 4];
        let mut canvas = Canvas::new(&mut data, rect);
        draw_cue(&mut canvas, rect, &cue, 150, cue.duration_ms);
        assert!(pixel(&data, rect, rect.x + 5, rect.y + rect.height - 1)[3] > 0);
    }

    #[test]
    fn alpha_scaling_and_duration_are_bounded() {
        assert_eq!(scaled_alpha(f32::NAN, 1.0), 0);
        assert_eq!(scaled_alpha(cue_alpha(0, 350), EDGE_MAX_OPACITY), 0);
        let peak = scaled_alpha(1.0, EDGE_MAX_OPACITY);
        assert!(peak > 0 && peak < 255);
        assert_eq!(premultiplied_byte(255, 0), 0);
        assert_eq!(premultiplied_byte(255, 128), 128);

        let mut cue = VisualCue::edge_flash(5, 0, Side::Left);
        cue.duration_ms = 5000;
        assert_eq!(cue_duration_ms(&cue), 1000);
        cue.duration_ms = 0;
        assert_eq!(cue_duration_ms(&cue), 1);
    }

    #[test]
    fn surface_dimensions_reject_invalid_or_excessive_rects() {
        assert!(
            surface_dimensions(VisualRect {
                x: 0,
                y: 0,
                width: 0,
                height: 10
            })
            .is_none()
        );
        assert!(
            surface_dimensions(VisualRect {
                x: 0,
                y: 0,
                width: 20_000,
                height: 10
            })
            .is_none()
        );
        assert_eq!(
            surface_dimensions(VisualRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600
            }),
            Some((800, 600))
        );
    }
}
