//! Windows input backend: low-level keyboard/mouse hooks, Raw Input, and
//! `SendInput` injection.
//! Capture consumes local input while active and enqueues canonical wire
//! events; pausing releases the hooks' suppression. The hook callbacks are deliberately
//! allocation-free and lock-free: mapping is pure table lookup and the only
//! shared operation is a bounded `ArrayQueue` push. A dedicated message-loop
//! thread owns the hooks, the raw-input window, and the queue drain into the
//! async channel.

use std::io;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicPtr, AtomicU32, AtomicU64, Ordering,
};

use crossbeam_queue::ArrayQueue;
use limina_proto::InputEvent as WireEvent;

use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HHOOK, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, PostQuitMessage, RegisterClassW,
    SPI_SETWORKAREA, SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_SETTINGCHANGE,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_EX_TOOLWINDOW,
};

use super::capture::Capture;
use super::inject::Injector;

use crate::windows_convert::{
    is_synthetic_modifier, key_event, mouse_button_event, raw_mouse_motion,
    wheel_events_accumulated,
};
use crate::{DeviceClass, DeviceInfo, InputBackend};

const EVENT_QUEUE_CAPACITY: usize = 4096;
pub(super) const EVENT_CHANNEL_CAPACITY: usize = 2048;
const TIMER_ID: usize = 1;
pub(super) const INJECT_TAG: usize = 0x4C49_4D4E;
const SYN_REPORT_EVENT: WireEvent = WireEvent {
    kind: 0,
    code: 0,
    value: 0,
};

/// Pointer to the single active hook state. Callbacks only perform one
/// acquire load; the queue drainer and the hook thread share the `Arc`.
static SHARED: AtomicPtr<Shared> = AtomicPtr::new(null_mut());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsMonitorEvent {
    Key(WireEvent),
    Pointer,
}

/// Covers every Linux `KEY_*` code used by the wire protocol.
const PRESSED_WORDS: usize = 16;
const PRESSED_BITS: u16 = (PRESSED_WORDS * 64) as u16;

pub(super) struct Shared {
    pub(super) queue: ArrayQueue<WireEvent>,
    pub(super) local: ArrayQueue<WindowsMonitorEvent>,
    pub(super) paused: AtomicBool,
    pub(super) stop: AtomicBool,
    pub(super) thread_id: AtomicU32,
    pub(super) hwnd: AtomicIsize,
    pub(super) display_changed: AtomicBool,
    pub(super) wheel_v: AtomicI32,
    pub(super) wheel_h: AtomicI32,
    /// Physical keys currently held. Windows reports auto-repeat as another
    /// key-down; the wire protocol uses `value = 2` for repeats so Linux
    /// targets repeat the key and the emergency gesture does not mistake a
    /// held key for a double tap.
    pub(super) pressed: [AtomicU64; PRESSED_WORDS],
}

impl Shared {
    pub(super) fn new() -> Self {
        Self {
            queue: ArrayQueue::new(EVENT_QUEUE_CAPACITY),
            local: ArrayQueue::new(EVENT_QUEUE_CAPACITY),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            thread_id: AtomicU32::new(0),
            hwnd: AtomicIsize::new(0),
            display_changed: AtomicBool::new(false),
            wheel_v: AtomicI32::new(0),
            wheel_h: AtomicI32::new(0),
            pressed: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

/// Record a physical key transition and report whether a key-down is an
/// auto-repeat. Key codes outside the table are treated as first presses.
fn note_pressed(pressed: &[AtomicU64; PRESSED_WORDS], code: u16, down: bool) -> bool {
    if code >= PRESSED_BITS {
        return false;
    }
    let index = usize::from(code / 64);
    let bit = 1u64 << (code % 64);
    if down {
        pressed[index].fetch_or(bit, Ordering::Relaxed) & bit != 0
    } else {
        pressed[index].fetch_and(!bit, Ordering::Relaxed);
        false
    }
}

/// Borrow the active hook state from a callback.
fn hook_shared() -> Option<&'static Shared> {
    let pointer = SHARED.load(Ordering::Acquire);
    // SAFETY: the pointer is non-null only while the hook thread keeps the
    // Arc alive, and it is cleared on that same thread after the hooks are
    // removed, so no callback can observe a dangling pointer.
    unsafe { pointer.as_ref() }
}

/// Hot-path enqueue: no allocation, no locking, bounded by the queue size.
fn enqueue(shared: &Shared, event: WireEvent) {
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
    let _ = shared.queue.push(event);
}

fn finish_frame(shared: &Shared) {
    let _ = shared.queue.push(SYN_REPORT_EVENT);
}

fn enqueue_local(shared: &Shared, event: WindowsMonitorEvent) {
    let _ = shared.local.push(event);
}

/// Where one physical key event must be delivered. A captured key travels
/// only on the input queue, where the node's input path observes it once for
/// the emergency gesture; a paused key travels only on the local activity
/// stream. Sending both duplicates the gesture and can inject a stray key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyDestination {
    /// Injected or unmapped keys are left alone for the local session.
    PassThrough,
    /// Capture is paused: report activity so local focus can preempt a lease.
    LocalOnly,
    /// Capture is active: consume the key and forward it on the input queue.
    Capture,
}

fn key_destination(injected: bool, paused: bool, mapped: bool) -> KeyDestination {
    if injected || !mapped {
        KeyDestination::PassThrough
    } else if paused {
        KeyDestination::LocalOnly
    } else {
        KeyDestination::Capture
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(shared) = hook_shared() {
            // SAFETY: for nCode >= 0 Windows passes a valid KBDLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let injected = info.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0;
            let message = wparam as u32;
            let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
            let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
            if down || up {
                if !injected && is_synthetic_modifier(info.scanCode, info.vkCode as u16) {
                    if !shared.paused.load(Ordering::Relaxed) {
                        return 1;
                    }
                } else {
                    let extended = info.flags & LLKHF_EXTENDED != 0;
                    let mut event =
                        key_event(info.scanCode as u8, extended, info.vkCode as u16, down);
                    if !injected {
                        if let Some(event) = event.as_mut() {
                            if note_pressed(&shared.pressed, event.code, down) && down {
                                event.value = 2;
                            }
                        }
                    }
                    let paused = shared.paused.load(Ordering::Relaxed);
                    match (key_destination(injected, paused, event.is_some()), event) {
                        (KeyDestination::LocalOnly, Some(event)) => {
                            enqueue_local(shared, WindowsMonitorEvent::Key(event));
                        }
                        (KeyDestination::Capture, Some(event)) => {
                            enqueue(shared, event);
                            finish_frame(shared);
                            // Capturing consumes the local key. Returning non-zero
                            // is the entire hot-path decision.
                            return 1;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    // SAFETY: every low-level hook invocation must be chained.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(shared) = hook_shared() {
            // SAFETY: for nCode >= 0 Windows passes a valid MSLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
            let injected = info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0;
            if !injected {
                enqueue_local(shared, WindowsMonitorEvent::Pointer);
                if !shared.paused.load(Ordering::Relaxed) {
                    let message = wparam as u32;
                    if message != WM_MOUSEMOVE {
                        if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
                            let delta = ((info.mouseData >> 16) & 0xffff) as u16 as i16 as i32;
                            let horizontal = message == WM_MOUSEHWHEEL;
                            let remainder = if horizontal {
                                &shared.wheel_h
                            } else {
                                &shared.wheel_v
                            };
                            for event in wheel_events_accumulated(delta, horizontal, remainder)
                                .into_iter()
                                .flatten()
                            {
                                enqueue(shared, event);
                            }
                            finish_frame(shared);
                        } else {
                            let xbutton = ((info.mouseData >> 16) & 0xffff) as u16;
                            if let Some(event) = mouse_button_event(message, xbutton) {
                                enqueue(shared, event);
                                finish_frame(shared);
                            }
                        }
                    }
                    return 1;
                }
            }
        }
    }
    // SAFETY: every low-level hook invocation must be chained.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn raw_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_INPUT => {
            handle_raw_input(lparam);
            // MSDN requires DefWindowProcW for WM_INPUT so the system can
            // release the raw-input handle.
            // SAFETY: default handling for the documented window message.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        // Display geometry, monitor DPI, and work areas can all change
        // without the window resizing. Re-enumeration polls this flag.
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if let Some(shared) = hook_shared() {
                shared.display_changed.store(true, Ordering::Release);
            }
            0
        }
        // WM_SETTINGCHANGE also reports fonts, themes, and locale; only a
        // work-area change affects monitor geometry.
        WM_SETTINGCHANGE => {
            if wparam == SPI_SETWORKAREA as WPARAM {
                if let Some(shared) = hook_shared() {
                    shared.display_changed.store(true, Ordering::Release);
                }
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: PostQuitMessage has no preconditions.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: default handling for every other window message.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// A raw mouse report is physical only when it carries a device handle and
/// was not synthesized by Limina's own `SendInput`. Windows delivers injected
/// input to `RIDEV_INPUTSINK` windows as `WM_INPUT` with a null `hDevice`, so
/// accepting it would feed remote motion back into local activity and edges.
fn raw_input_is_physical(device: HANDLE, extra_information: usize) -> bool {
    !device.is_null() && extra_information != INJECT_TAG
}

fn handle_raw_input(lparam: LPARAM) {
    let Some(shared) = hook_shared() else {
        return;
    };
    let mut raw = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    // SAFETY: `raw` is a writable RAWINPUT and `lparam` is the HRAWINPUT
    // supplied by the WM_INPUT dispatch.
    let read = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            (&mut raw as *mut RAWINPUT).cast(),
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == 0 || read == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: dwType == RIM_TYPEMOUSE makes the mouse arm of the union active.
    let mouse = unsafe { raw.data.mouse };
    // Filter before touching either queue: closing this path is what keeps
    // `SendInput` from being observed as local activity.
    if !raw_input_is_physical(raw.header.hDevice, mouse.ulExtraInformation as usize) {
        return;
    }
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
    let mut any = false;
    for event in raw_mouse_motion(mouse.usFlags, mouse.lLastX, mouse.lLastY)
        .into_iter()
        .flatten()
    {
        enqueue(shared, event);
        any = true;
    }
    if any {
        finish_frame(shared);
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HookSetup {
    hwnd: HWND,
    keyboard: HHOOK,
    mouse: HHOOK,
    timer: usize,
    module: HINSTANCE,
    class_name: Vec<u16>,
    class_registered: bool,
    raw_input_registered: bool,
    claimed: bool,
}

impl HookSetup {
    unsafe fn install(shared: &Arc<Shared>) -> io::Result<Self> {
        // SAFETY: requesting the current module handle has no preconditions.
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut setup = Self {
            hwnd: null_mut(),
            keyboard: null_mut(),
            mouse: null_mut(),
            timer: 0,
            module,
            class_name: wide("LiminaInputHook"),
            class_registered: false,
            raw_input_registered: false,
            claimed: false,
        };
        // SAFETY: only this thread's window, hooks, and class are touched.
        match unsafe { install_parts(shared, &mut setup) } {
            Ok(()) => Ok(setup),
            Err(error) => {
                // SAFETY: release tolerates partially installed state.
                unsafe { release(&setup) };
                Err(error)
            }
        }
    }
}

unsafe fn install_parts(shared: &Arc<Shared>, setup: &mut HookSetup) -> io::Result<()> {
    // SAFETY: both calls operate on the current thread.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };

    let class = WNDCLASSW {
        lpfnWndProc: Some(raw_window_proc),
        hInstance: setup.module,
        lpszClassName: setup.class_name.as_ptr(),
        ..WNDCLASSW::default()
    };
    // SAFETY: `class` is a fully initialized WNDCLASSW whose class name
    // outlives registration.
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
            return Err(error);
        }
    } else {
        setup.class_registered = true;
    }

    let title = wide("Limina input hook");
    // SAFETY: the class name and title are NUL-terminated and the module is
    // the current executable; the window is never shown.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            setup.class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            setup.module,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(io::Error::last_os_error());
    }
    setup.hwnd = hwnd;
    // SAFETY: GetCurrentThreadId has no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    shared.thread_id.store(thread_id, Ordering::Release);
    shared.hwnd.store(hwnd as isize, Ordering::Release);

    // Claim the process-wide hook state before registering raw input so a
    // second capture cannot replace the first registration.
    let pointer = Arc::as_ptr(shared).cast_mut();
    if SHARED
        .compare_exchange(null_mut(), pointer, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Windows input capture is already running",
        ));
    }
    setup.claimed = true;

    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    // SAFETY: a one-element RAWINPUTDEVICE array with its declared size.
    let registered = unsafe {
        RegisterRawInputDevices(&device, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
    };
    if registered == 0 {
        return Err(io::Error::last_os_error());
    }
    setup.raw_input_registered = true;

    // SAFETY: the hook procedures have the HOOKPROC signature and stay valid
    // for the process lifetime.
    let keyboard =
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), setup.module, 0) };
    if keyboard.is_null() {
        return Err(io::Error::last_os_error());
    }
    setup.keyboard = keyboard;

    // SAFETY: same as the keyboard hook.
    let mouse = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), setup.module, 0) };
    if mouse.is_null() {
        return Err(io::Error::last_os_error());
    }
    setup.mouse = mouse;

    // The timer is only a latency bound when no hook or raw-input message
    // wakes the message loop; failure is not fatal.
    // SAFETY: the window handle and timer id are valid for this thread.
    setup.timer = unsafe { SetTimer(hwnd, TIMER_ID, 1, None) };
    Ok(())
}

unsafe fn release(setup: &HookSetup) {
    if setup.timer != 0 {
        // SAFETY: the timer belongs to this window.
        unsafe { KillTimer(setup.hwnd, setup.timer) };
    }
    if !setup.mouse.is_null() {
        // SAFETY: the hook was installed by this thread.
        unsafe { UnhookWindowsHookEx(setup.mouse) };
    }
    if !setup.keyboard.is_null() {
        // SAFETY: the hook was installed by this thread.
        unsafe { UnhookWindowsHookEx(setup.keyboard) };
    }
    if setup.claimed {
        SHARED.store(null_mut(), Ordering::Release);
    }
    if setup.raw_input_registered {
        let remove = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_REMOVE,
            hwndTarget: null_mut(),
        };
        // SAFETY: removal uses the same usage page/usage pair and no target.
        unsafe {
            RegisterRawInputDevices(&remove, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
        };
    }
    if !setup.hwnd.is_null() {
        // SAFETY: the window was created by this thread.
        unsafe { DestroyWindow(setup.hwnd) };
    }
    if setup.class_registered {
        // SAFETY: the class name is NUL-terminated and the class was
        // registered in this module.
        unsafe { UnregisterClassW(setup.class_name.as_ptr(), setup.module) };
    }
}

fn drain_local(shared: &Shared, sender: &tokio::sync::mpsc::Sender<WindowsMonitorEvent>) {
    while let Some(event) = shared.local.pop() {
        match sender.try_send(event) {
            Ok(())
            | Err(tokio::sync::mpsc::error::TrySendError::Full(_))
            | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

fn drain_queue(shared: &Shared, sender: &tokio::sync::mpsc::Sender<WireEvent>) {
    while let Some(event) = shared.queue.pop() {
        if shared.paused.load(Ordering::Relaxed) {
            continue;
        }
        match sender.try_send(event) {
            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

pub(super) fn run_hook_thread(
    shared: Arc<Shared>,
    sender: tokio::sync::mpsc::Sender<WireEvent>,
    local_sender: tokio::sync::mpsc::Sender<WindowsMonitorEvent>,
    ready: std::sync::mpsc::SyncSender<io::Result<()>>,
) {
    // SAFETY: installation and release both run on this thread and keep the
    // shared Arc alive for the whole hook lifetime.
    let setup = match unsafe { HookSetup::install(&shared) } {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(()));

    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is a valid MSG; a null HWND retrieves both thread
        // and window messages for this thread.
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        // SAFETY: GetMessageW filled `message`.
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        drain_queue(&shared, &sender);
        drain_local(&shared, &local_sender);
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
    }
    drain_queue(&shared, &sender);
    drain_local(&shared, &local_sender);
    // SAFETY: the hooks, window, and class were created by this thread.
    unsafe { release(&setup) };
}

/// Event capture from the process-wide low-level hooks and Raw Input.
pub struct Backend;

/// Historical name used by the pre-backend Windows skeleton.
pub type WindowsBackend = Backend;

impl InputBackend for Backend {
    type Capture = Capture;
    type Injector = Injector;
    type Prepared = ();

    fn discover(&self) -> io::Result<Vec<DeviceInfo>> {
        Ok(vec![
            DeviceInfo {
                path: PathBuf::from(r"\\.\Limina-Windows-Keyboard"),
                name: "Windows low-level keyboard".to_owned(),
                class: DeviceClass::Keyboard,
            },
            DeviceInfo {
                path: PathBuf::from(r"\\.\Limina-Windows-Pointer"),
                name: "Windows low-level pointer".to_owned(),
                class: DeviceClass::Pointer,
            },
        ])
    }

    fn prepare(&self, _devices: &[DeviceInfo]) -> io::Result<Self::Prepared> {
        Ok(())
    }

    async fn start_prepared(&self, _prepared: Self::Prepared) -> io::Result<Self::Capture> {
        tokio::task::spawn_blocking(Capture::start)
            .await
            .map_err(|error| io::Error::other(format!("Windows input hook task failed: {error}")))?
    }

    fn injector(&self) -> io::Result<Self::Injector> {
        Injector::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        INJECT_TAG, KeyDestination, PRESSED_WORDS, key_destination, note_pressed,
        raw_input_is_physical,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    fn physical_handle() -> windows_sys::Win32::Foundation::HANDLE {
        1usize as windows_sys::Win32::Foundation::HANDLE
    }

    #[test]
    fn synthetic_raw_input_is_not_physical() {
        let handle = physical_handle();
        assert!(!raw_input_is_physical(std::ptr::null_mut(), 0));
        assert!(!raw_input_is_physical(handle, INJECT_TAG));
        assert!(raw_input_is_physical(handle, 0));
        assert!(raw_input_is_physical(handle, 0x1234));
    }

    #[test]
    fn held_key_down_is_reported_as_auto_repeat() {
        let pressed: [AtomicU64; PRESSED_WORDS] = std::array::from_fn(|_| AtomicU64::new(0));
        assert!(!note_pressed(&pressed, 30, true), "first press is value 1");
        assert!(note_pressed(&pressed, 30, true), "repeat is value 2");
        assert!(!note_pressed(&pressed, 30, false), "release clears the bit");
        assert!(!note_pressed(&pressed, 30, true), "next press is value 1");
        assert_eq!(pressed[0].load(Ordering::Relaxed), 1 << 30);
    }

    #[test]
    fn a_key_is_delivered_to_exactly_one_stream() {
        assert_eq!(key_destination(false, false, true), KeyDestination::Capture);
        assert_eq!(
            key_destination(false, true, true),
            KeyDestination::LocalOnly
        );
        assert_eq!(
            key_destination(true, false, true),
            KeyDestination::PassThrough
        );
        assert_eq!(
            key_destination(true, true, true),
            KeyDestination::PassThrough
        );
        assert_eq!(
            key_destination(false, false, false),
            KeyDestination::PassThrough
        );
    }
}
