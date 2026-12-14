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
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicPtr, AtomicU32, Ordering};
use std::time::Duration;

use crossbeam_queue::ArrayQueue;
use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::{ScanPrefix, evdev_to_scan, evdev_to_vk};

use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, LLKHF_INJECTED,
    LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT,
    PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetTimer, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_EX_TOOLWINDOW, XBUTTON1, XBUTTON2,
};

use crate::windows_convert::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, REL_HWHEEL, REL_WHEEL, REL_X, REL_Y,
    VirtualDesktop, WHEEL_DELTA, absolute_from_wire, key_event, mouse_button_event,
    raw_mouse_motion, wheel_events,
};
use crate::{
    DeviceClass, DeviceInfo, EV_ABS, EV_KEY, EV_REL, EV_SYN, HeldInput, InputBackend, InputCapture,
    InputInjector, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, is_blocked_key, is_button,
};

const EVENT_QUEUE_CAPACITY: usize = 4096;
const EVENT_CHANNEL_CAPACITY: usize = 2048;
const TIMER_ID: usize = 1;
const INJECT_TAG: usize = 0x4C49_4D4E;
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

struct Shared {
    queue: ArrayQueue<WireEvent>,
    local: ArrayQueue<WindowsMonitorEvent>,
    paused: AtomicBool,
    stop: AtomicBool,
    thread_id: AtomicU32,
    hwnd: AtomicIsize,
    display_changed: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            queue: ArrayQueue::new(EVENT_QUEUE_CAPACITY),
            local: ArrayQueue::new(EVENT_QUEUE_CAPACITY),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            thread_id: AtomicU32::new(0),
            hwnd: AtomicIsize::new(0),
            display_changed: AtomicBool::new(false),
        }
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

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        if let Some(shared) = hook_shared() {
            // SAFETY: for nCode >= 0 Windows passes a valid KBDLLHOOKSTRUCT.
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let injected = info.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0;
            if !injected {
                let message = wparam as u32;
                let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
                let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
                if down || up {
                    let extended = info.flags & LLKHF_EXTENDED != 0;
                    if let Some(event) =
                        key_event(info.scanCode as u8, extended, info.vkCode as u16, down)
                    {
                        enqueue_local(shared, WindowsMonitorEvent::Key(event));
                        if !shared.paused.load(Ordering::Relaxed) {
                            enqueue(shared, event);
                            finish_frame(shared);
                            // Capturing consumes the local key. Returning
                            // non-zero is the entire hot-path decision.
                            return 1;
                        }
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
                            for event in wheel_events(delta, message == WM_MOUSEHWHEEL)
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
            0
        }
        WM_DISPLAYCHANGE => {
            if let Some(shared) = hook_shared() {
                shared.display_changed.store(true, Ordering::Release);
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

fn handle_raw_input(lparam: LPARAM) {
    let Some(shared) = hook_shared() else {
        return;
    };
    enqueue_local(shared, WindowsMonitorEvent::Pointer);
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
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
    if !setup.hwnd.is_null() {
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

fn run_hook_thread(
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
pub struct Capture {
    events: Option<tokio::sync::mpsc::Receiver<WireEvent>>,
    local_events: Option<tokio::sync::mpsc::Receiver<WindowsMonitorEvent>>,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    paused: bool,
}

impl Capture {
    pub fn start() -> io::Result<Self> {
        let (sender, events) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (local_sender, local_events) = tokio::sync::mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(Shared::new());
        let (ready_sender, ready) = std::sync::mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("limina-win-input".to_owned())
            .spawn(move || run_hook_thread(thread_shared, sender, local_sender, ready_sender))?;
        match ready.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                events: Some(events),
                local_events: Some(local_events),
                shared,
                thread: Some(thread),
                paused: false,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                let thread_id = shared.thread_id.load(Ordering::Acquire);
                if thread_id != 0 {
                    // SAFETY: posting WM_QUIT to a live thread is safe.
                    unsafe {
                        PostThreadMessageW(thread_id, WM_QUIT, 0, 0);
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows input hook thread did not start",
                ))
            }
        }
    }

    pub async fn next_event(&mut self) -> Option<WireEvent> {
        match self.events.as_mut() {
            Some(events) => events.recv().await,
            None => None,
        }
    }

    pub fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        self.events.take()
    }

    pub fn take_local_activity(
        &mut self,
    ) -> Option<tokio::sync::mpsc::Receiver<WindowsMonitorEvent>> {
        self.local_events.take()
    }

    /// Consume a WM_DISPLAYCHANGE notification. The helper re-enumerates
    /// monitors and republishes outputs when this returns true.
    pub fn take_display_change(&self) -> bool {
        self.shared.display_changed.swap(false, Ordering::AcqRel)
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub async fn pause(&mut self) -> io::Result<()> {
        self.paused = true;
        self.shared.paused.store(true, Ordering::Release);
        Ok(())
    }

    pub async fn resume(&mut self) -> io::Result<()> {
        self.paused = false;
        self.shared.paused.store(false, Ordering::Release);
        Ok(())
    }

    pub fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.paused.store(true, Ordering::Release);
        self.shared.stop.store(true, Ordering::Release);
        let thread_id = self.shared.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            // SAFETY: posting WM_QUIT to the hook thread is safe.
            let posted = unsafe { PostThreadMessageW(thread_id, WM_QUIT, 0, 0) };
            if posted == 0 {
                let hwnd = self.shared.hwnd.load(Ordering::Acquire) as HWND;
                if !hwnd.is_null() {
                    // SAFETY: the captured window handle is valid until the
                    // hook thread tears it down.
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                }
            }
        }
        let _ = thread.join();
        self.events.take();
    }

    pub async fn stop_and_drain(&mut self) {
        self.stop();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

impl InputCapture for Capture {
    async fn next_event(&mut self) -> Option<WireEvent> {
        Capture::next_event(self).await
    }

    fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        Capture::take_events(self)
    }

    fn is_paused(&self) -> bool {
        Capture::is_paused(self)
    }

    async fn pause(&mut self) -> io::Result<()> {
        Capture::pause(self).await
    }

    async fn resume(&mut self) -> io::Result<()> {
        Capture::resume(self).await
    }

    fn stop(&mut self) {
        Capture::stop(self);
    }

    async fn stop_and_drain(&mut self) {
        Capture::stop_and_drain(self).await;
    }
}

#[derive(Default)]
struct Pending {
    dx: i32,
    dy: i32,
    wheel_v: i32,
    wheel_h: i32,
    abs: [Option<i32>; 2],
}

impl Pending {
    fn reset_motion(&mut self) {
        self.dx = 0;
        self.dy = 0;
        self.wheel_v = 0;
        self.wheel_h = 0;
    }
}

/// Owns the `SendInput` path and the held-key state used for safe cleanup.
pub struct Injector {
    held: HeldInput,
    inputs: Vec<INPUT>,
}

impl Injector {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            held: HeldInput::default(),
            inputs: Vec::with_capacity(32),
        })
    }

    pub fn held(&self) -> &HeldInput {
        &self.held
    }

    pub fn apply(&mut self, events: &[WireEvent]) -> io::Result<()> {
        // A frame that carries high-resolution wheel data must not also emit
        // the legacy notch events from the same device report.
        let hires_v = events
            .iter()
            .any(|event| event.kind == EV_REL && event.code == REL_WHEEL_HI_RES);
        let hires_h = events
            .iter()
            .any(|event| event.kind == EV_REL && event.code == REL_HWHEEL_HI_RES);
        let mut pending = Pending::default();
        for event in events {
            if is_blocked_key(event, &self.held) {
                continue;
            }
            match event.kind {
                EV_KEY if is_button(event.code) => {
                    if let Some(input) = button_input(event.code, event.value != 0) {
                        self.held.observe(event);
                        self.send(&[input])?;
                    }
                }
                EV_KEY => {
                    if let Some(input) = key_input(event.code, event.value != 0) {
                        self.held.observe(event);
                        self.send(&[input])?;
                    }
                }
                EV_REL => match event.code {
                    REL_X => pending.dx = pending.dx.saturating_add(event.value),
                    REL_Y => pending.dy = pending.dy.saturating_add(event.value),
                    REL_WHEEL_HI_RES => {
                        pending.wheel_v = pending.wheel_v.saturating_add(event.value);
                    }
                    REL_HWHEEL_HI_RES => {
                        pending.wheel_h = pending.wheel_h.saturating_add(event.value);
                    }
                    REL_WHEEL if !hires_v => {
                        pending.wheel_v = pending
                            .wheel_v
                            .saturating_add(event.value.saturating_mul(WHEEL_DELTA));
                    }
                    REL_HWHEEL if !hires_h => {
                        pending.wheel_h = pending
                            .wheel_h
                            .saturating_add(event.value.saturating_mul(WHEEL_DELTA));
                    }
                    _ => {}
                },
                EV_ABS if event.code < 2 => {
                    pending.abs[event.code as usize] = Some(event.value);
                }
                EV_SYN => self.flush(&mut pending)?,
                _ => {}
            }
        }
        self.flush(&mut pending)
    }

    pub fn release_all(&mut self) -> io::Result<()> {
        if self.held.keys().next().is_none() && self.held.buttons().next().is_none() {
            return Ok(());
        }
        let events = self.held.release_events();
        self.apply(&events)
    }

    fn flush(&mut self, pending: &mut Pending) -> io::Result<()> {
        let mut inputs = std::mem::take(&mut self.inputs);
        inputs.clear();
        if pending.dx != 0 || pending.dy != 0 {
            inputs.push(mouse_input(pending.dx, pending.dy, 0, MOUSEEVENTF_MOVE));
        }
        if pending.wheel_v != 0 {
            inputs.push(mouse_input(0, 0, pending.wheel_v as u32, MOUSEEVENTF_WHEEL));
        }
        if pending.wheel_h != 0 {
            inputs.push(mouse_input(
                0,
                0,
                pending.wheel_h as u32,
                MOUSEEVENTF_HWHEEL,
            ));
        }
        if let (Some(x), Some(y)) = (pending.abs[0], pending.abs[1]) {
            let desktop = virtual_desktop();
            let (nx, ny) = absolute_from_wire(x, y, desktop);
            inputs.push(mouse_input(
                nx,
                ny,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ));
            pending.abs = [None, None];
        }
        let result = self.send(&inputs);
        pending.reset_motion();
        self.inputs = inputs;
        result
    }

    fn send(&mut self, inputs: &[INPUT]) -> io::Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        // SAFETY: `inputs` is a valid contiguous INPUT array of the declared
        // length and SendInput only reads it synchronously.
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        if sent as usize == inputs.len() {
            Ok(())
        } else if sent == 0 {
            Err(io::Error::last_os_error())
        } else {
            Err(io::Error::other(format!(
                "SendInput injected {sent} of {} events",
                inputs.len()
            )))
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

impl InputInjector for Injector {
    fn apply(&mut self, events: &[WireEvent]) -> io::Result<()> {
        Injector::apply(self, events)
    }

    fn release_all(&mut self) -> io::Result<()> {
        Injector::release_all(self)
    }

    fn held(&self) -> &HeldInput {
        Injector::held(self)
    }
}

fn key_input(code: u16, down: bool) -> Option<INPUT> {
    if let Some(scan) = evdev_to_scan(code) {
        let mut flags = KEYEVENTF_SCANCODE;
        if matches!(scan.prefix, ScanPrefix::E0) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        Some(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: u16::from(scan.code),
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECT_TAG,
                },
            },
        })
    } else {
        let vk = evdev_to_vk(code)?;
        Some(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if down { 0 } else { KEYEVENTF_KEYUP },
                    time: 0,
                    dwExtraInfo: INJECT_TAG,
                },
            },
        })
    }
}

fn button_input(code: u16, down: bool) -> Option<INPUT> {
    let (down_flag, up_flag, data) = match code {
        BTN_LEFT => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        BTN_RIGHT => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        BTN_MIDDLE => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        BTN_SIDE => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
        BTN_EXTRA => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        _ => return None,
    };
    Some(mouse_input(
        0,
        0,
        data,
        if down { down_flag } else { up_flag },
    ))
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_TAG,
            },
        },
    }
}

fn virtual_desktop() -> VirtualDesktop {
    // SAFETY: GetSystemMetrics is a side-effect-free query with no pointers.
    unsafe {
        VirtualDesktop::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// Windows backend factory.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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
