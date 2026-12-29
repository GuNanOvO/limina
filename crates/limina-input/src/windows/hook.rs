//! Windows input backend: low-level keyboard/mouse hooks, Raw Input, and
//! `SendInput` injection.
//! Capture consumes local input while active and enqueues canonical wire
//! events; pausing releases the hooks' suppression. The hook callbacks keep
//! their critical section short: mapping is pure table lookup and the only
//! shared operation is a bounded queue operation. Wakeups are coalesced into
//! a single `PostMessageW(WM_APP_DRAIN)` so the message loop sleeps completely
//! while idle and drains immediately when input arrives.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering,
};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_queue::ArrayQueue;
use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::vk_to_evdev;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CLASS_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, GetCurrentThreadId, SetEvent, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST, WaitForSingleObject,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
    PostMessageW, PostQuitMessage, RegisterClassW, SPI_SETWORKAREA, SetTimer, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
    WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_SETTINGCHANGE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW,
};

use super::capture::Capture;
use super::hook_state::{HookLiveness, ResumeGate};
use super::inject::Injector;

use crate::windows_convert::{
    BTN_EXTRA, BTN_SIDE, InjectionLoopGuard, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP,
    NULL_HANDLE_SOURCE_BIT, RawAbsoluteTracker, WM_XBUTTONDOWN, WM_XBUTTONUP,
    is_external_injection, is_synthetic_modifier, key_event, mouse_button_event,
    raw_relative_delta, third_party_injection_ignored, third_party_pointer_ignored,
    wheel_events_accumulated,
};
use crate::{DeviceClass, DeviceInfo, EV_REL, EV_SYN, InputBackend, update_pointer_buttons};

const EVENT_QUEUE_CAPACITY: usize = 4096;
const REL_COALESCE_THRESHOLD: usize = EVENT_QUEUE_CAPACITY * 3 / 4;
const MAX_COALESCED_FRAME_EVENTS: usize = 16;
const WM_APP_DRAIN: u32 = WM_APP + 1;
const WM_APP_RESUME: u32 = WM_APP + 2;
pub(super) const EVENT_CHANNEL_CAPACITY: usize = 2048;
pub(super) const INJECT_TAG: usize = 0x4C49_4D4E;
const HOOK_LIVENESS_TIMER_ID: usize = 0x4C49;
const HOOK_LIVENESS_INTERVAL_MS: u32 = 200;
const HOOK_LIVENESS_SILENT_TICKS: u32 = 5;
const RESUME_TIMEOUT: Duration = Duration::from_secs(1);
const SYN_REPORT_EVENT: WireEvent = WireEvent {
    kind: 0,
    code: 0,
    value: 0,
};

fn is_sync(event: WireEvent) -> bool {
    event.kind == EV_SYN && event.code == 0
}

/// Bounded event queue with frame-aware backpressure. When the queue nears its
/// capacity, adjacent frames that contain only relative motion are merged
/// into one frame. Key and button frames are never discarded or coalesced.
struct EventQueue {
    events: VecDeque<WireEvent>,
}

impl EventQueue {
    fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(EVENT_QUEUE_CAPACITY),
        }
    }

    fn push_event(&mut self, event: WireEvent) {
        if self.events.len() >= EVENT_QUEUE_CAPACITY && event.kind == EV_REL {
            // Coalesce is normally done at frame completion; this is the hard
            // last resort that may drop motion but never a key/button event.
            self.coalesce_last_two_rel_frames();
            if self.events.len() >= EVENT_QUEUE_CAPACITY {
                return;
            }
        }
        self.events.push_back(event);
    }

    fn finish_frame(&mut self) {
        self.events.push_back(SYN_REPORT_EVENT);
        if self.events.len() >= REL_COALESCE_THRESHOLD {
            self.coalesce_last_two_rel_frames();
        }
    }

    fn pop(&mut self) -> Option<WireEvent> {
        self.events.pop_front()
    }

    fn clear(&mut self) {
        self.events.clear();
    }

    fn push_front(&mut self, event: WireEvent) {
        self.events.push_front(event);
    }

    /// Merge the last two complete frames when both contain only `EV_REL`
    /// events. Their values are summed by axis, preserving order relative to
    /// every key/button frame around them.
    fn coalesce_last_two_rel_frames(&mut self) -> bool {
        let len = self.events.len();
        if len < 4 || !is_sync(self.events[len - 1]) {
            return false;
        }
        let Some(prev_syn) = (0..len - 1).rev().find(|&i| is_sync(self.events[i])) else {
            return false;
        };
        let last_start = prev_syn + 1;
        let last_syn = len - 1;
        if last_start >= last_syn {
            return false;
        }
        let prev_start = (0..prev_syn)
            .rev()
            .find(|&i| is_sync(self.events[i]))
            .map_or(0, |i| i + 1);
        if prev_start >= prev_syn {
            return false;
        }
        if !(last_start..last_syn).all(|i| self.events[i].kind == EV_REL)
            || !(prev_start..prev_syn).all(|i| self.events[i].kind == EV_REL)
        {
            return false;
        }
        let last_count = last_syn - last_start;
        if last_count > MAX_COALESCED_FRAME_EVENTS {
            return false;
        }
        let mut pending = [SYN_REPORT_EVENT; MAX_COALESCED_FRAME_EVENTS];
        for (slot, index) in pending.iter_mut().zip(last_start..last_syn) {
            *slot = self.events[index];
        }
        let _ = self.events.pop_back();
        for _ in 0..last_count {
            let _ = self.events.pop_back();
        }
        let mut syn_index = self.events.len() - 1;
        for event in &pending[..last_count] {
            if let Some(index) =
                (prev_start..syn_index).find(|&i| self.events[i].code == event.code)
            {
                if let Some(slot) = self.events.get_mut(index) {
                    slot.value = slot.value.saturating_add(event.value);
                }
            } else {
                self.events.insert(syn_index, *event);
                syn_index += 1;
            }
        }
        true
    }
}

/// Pointer to the single active hook state. Callbacks only perform one
/// acquire load; the queue drainer and the hook thread share the `Arc`.
static SHARED: AtomicPtr<Shared> = AtomicPtr::new(null_mut());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsMonitorEvent {
    Key(WireEvent),
    Pointer,
    /// Unthrottled relative displacement sampled while the push barrier is
    /// armed. Raw Input keeps reporting device motion after the cursor clamps
    /// at a screen edge.
    PointerDelta {
        dx: i32,
        dy: i32,
    },
    /// Left/right/middle button state changed on the local desktop.
    PointerButtons {
        buttons: u8,
    },
    /// A relative Raw Input report was observed, so push tracking is usable.
    PointerCapability {
        available: bool,
    },
    /// A third-party injection feedback loop was detected and capture has
    /// failed back to local input until capture resumes.
    InputConflict {
        active: bool,
    },
}

/// Covers every Linux `KEY_*` code used by the wire protocol.
const PRESSED_WORDS: usize = 16;
const PRESSED_BITS: u16 = (PRESSED_WORDS * 64) as u16;
const UNMAPPED_WORDS: usize = 4;
const UNMAPPED_BITS: u16 = (UNMAPPED_WORDS * 64) as u16;

pub(super) struct Shared {
    queue: Mutex<EventQueue>,
    pub(super) local: ArrayQueue<WindowsMonitorEvent>,
    pub(super) paused: AtomicBool,
    resume_sequence: AtomicU32,
    resume_token: AtomicU32,
    resume_ack: AtomicU32,
    resume_gate: ResumeGate,
    pub(super) stop: AtomicBool,
    pub(super) thread_id: AtomicU32,
    pub(super) hwnd: AtomicIsize,
    cursor_restore_event: AtomicIsize,
    pub(super) display_changed: AtomicBool,
    pub(super) wheel_v: AtomicI32,
    pub(super) wheel_h: AtomicI32,
    raw_absolute: Mutex<RawAbsoluteTracker>,
    /// Left/right/middle buttons held by physical mouse events.
    pub(super) buttons: AtomicU8,
    /// Emit raw relative displacement to the local monitor. Armed by the
    /// daemon only while an edge push barrier is pending.
    pub(super) push_track: AtomicBool,
    /// Emit raw relative displacement to the local monitor for shake detection.
    pub(super) shake_track: AtomicBool,
    /// Mouse side buttons configured as local action hotkeys.
    pub(super) action_side_buttons: AtomicU8,
    /// False until a non-absolute Raw Input report proves relative motion.
    pub(super) raw_relative_seen: AtomicBool,
    /// Set while a `WM_APP_DRAIN` wakeup is in flight so a burst of hook
    /// records posts at most one message.
    wake_pending: AtomicBool,
    /// Physical keys currently held. Windows reports auto-repeat as another
    /// key-down; the wire protocol uses `value = 2` for repeats so Linux
    /// targets repeat the key and the emergency gesture does not mistake a
    /// held key for a double tap.
    pub(super) pressed: [AtomicU64; PRESSED_WORDS],
    /// Keys and mouse buttons held when local capture resumed. Their first
    /// release must pass through to the local desktop instead of being
    /// swallowed or forwarded to a remote target.
    preheld: [AtomicU64; PRESSED_WORDS],
    /// Raw virtual-key markers for unmapped keys held when capture resumes.
    /// Their first release must pass through to release the locally delivered
    /// key-down even though active capture consumes unmapped keys.
    unmapped_preheld: [AtomicU64; UNMAPPED_WORDS],
    /// Physical key/button transitions already delivered while capture was
    /// paused, merged into `preheld` atomically at resume. This closes the
    /// window where a local key-down was delivered before unpause but its
    /// release callback is still queued behind the resume message.
    paused_pressed: [AtomicU64; PRESSED_WORDS],
    paused_unmapped: [AtomicU64; UNMAPPED_WORDS],
    raw_input_events: AtomicU64,
    mouse_hook_events: AtomicU64,
    raw_keyboard_events: AtomicU64,
    keyboard_hook_events: AtomicU64,
    pub(super) hook_lost: AtomicBool,
    /// Set when the injection loop guard trips so callbacks pass input
    /// through locally and Raw Input stops forwarding until capture resumes.
    pub(super) conflict_active: AtomicBool,
    /// Optional strict policy: third-party injected input passes through even
    /// during active capture. Limina's own tagged injection stays unaffected.
    pub(super) ignore_third_party_injected: AtomicBool,
    injection_guard: Mutex<InjectionLoopGuard>,
    liveness: Mutex<HookLiveness>,
}

impl Shared {
    pub(super) fn new() -> Self {
        Self {
            queue: Mutex::new(EventQueue::new()),
            local: ArrayQueue::new(EVENT_QUEUE_CAPACITY),
            // Startup is paused until the helper explicitly resumes capture.
            // This closes the window where hooks are installed but the owner
            // has not yet selected a focus target.
            paused: AtomicBool::new(true),
            resume_sequence: AtomicU32::new(0),
            resume_token: AtomicU32::new(0),
            resume_ack: AtomicU32::new(0),
            resume_gate: ResumeGate::new(),
            stop: AtomicBool::new(false),
            thread_id: AtomicU32::new(0),
            hwnd: AtomicIsize::new(0),
            cursor_restore_event: AtomicIsize::new(0),
            display_changed: AtomicBool::new(false),
            wheel_v: AtomicI32::new(0),
            wheel_h: AtomicI32::new(0),
            raw_absolute: Mutex::new(RawAbsoluteTracker::new()),
            buttons: AtomicU8::new(0),
            push_track: AtomicBool::new(false),
            shake_track: AtomicBool::new(false),
            action_side_buttons: AtomicU8::new(0),
            raw_relative_seen: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
            pressed: std::array::from_fn(|_| AtomicU64::new(0)),
            preheld: std::array::from_fn(|_| AtomicU64::new(0)),
            unmapped_preheld: std::array::from_fn(|_| AtomicU64::new(0)),
            paused_pressed: std::array::from_fn(|_| AtomicU64::new(0)),
            paused_unmapped: std::array::from_fn(|_| AtomicU64::new(0)),
            raw_input_events: AtomicU64::new(0),
            mouse_hook_events: AtomicU64::new(0),
            raw_keyboard_events: AtomicU64::new(0),
            keyboard_hook_events: AtomicU64::new(0),
            hook_lost: AtomicBool::new(false),
            conflict_active: AtomicBool::new(false),
            ignore_third_party_injected: AtomicBool::new(false),
            injection_guard: Mutex::new(InjectionLoopGuard::new()),
            liveness: Mutex::new(HookLiveness::default()),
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

/// Whether a physical event should be left for the local session because its
/// key/button was already down when capture began. A release clears the marker
/// so later presses are captured normally; injected events never use this
/// branch, preserving remote-held release delivery.
fn preheld_event_passthrough(
    injected: bool,
    paused: bool,
    down: bool,
    pressed: &[AtomicU64; PRESSED_WORDS],
    code: u16,
) -> bool {
    if injected || paused || code >= PRESSED_BITS {
        return false;
    }
    let index = usize::from(code / 64);
    let bit = 1u64 << (code % 64);
    if down {
        pressed[index].load(Ordering::Relaxed) & bit != 0
    } else {
        pressed[index].fetch_and(!bit, Ordering::Relaxed) & bit != 0
    }
}

fn clear_preheld_bit(pressed: &[AtomicU64; PRESSED_WORDS], code: u16) {
    if code < PRESSED_BITS {
        pressed[usize::from(code / 64)].fetch_and(!(1u64 << (code % 64)), Ordering::Relaxed);
    }
}

// Windows reports keypad Enter and the NumLock navigation keys through a
// shared or mode-dependent VK while the hook maps their scan codes to distinct
// evdev codes. Mark the aliases together for a pre-held snapshot; physical
// releases clear only the released code so two simultaneously held aliases
// cannot clear each other's marker.
fn set_held_bit(pressed: &[AtomicU64; PRESSED_WORDS], code: u16) {
    if code < PRESSED_BITS {
        pressed[usize::from(code / 64)].fetch_or(1u64 << (code % 64), Ordering::Relaxed);
    }
}

fn track_paused_event(shared: &Shared, code: u16, down: bool) {
    if down {
        set_held_bit(&shared.paused_pressed, code);
    } else {
        clear_preheld_bit(&shared.paused_pressed, code);
    }
}

fn unmapped_bit(vk: u16) -> Option<(usize, u64)> {
    if vk >= UNMAPPED_BITS {
        return None;
    }
    Some((usize::from(vk / 64), 1u64 << (vk % 64)))
}

fn track_paused_unmapped(shared: &Shared, vk: u16, down: bool) {
    let Some((index, bit)) = unmapped_bit(vk) else {
        return;
    };
    if down {
        shared.paused_unmapped[index].fetch_or(bit, Ordering::Relaxed);
    } else {
        shared.paused_unmapped[index].fetch_and(!bit, Ordering::Relaxed);
    }
}

fn unmapped_preheld_passthrough(down: bool, words: &[AtomicU64; UNMAPPED_WORDS], vk: u16) -> bool {
    let Some((index, bit)) = unmapped_bit(vk) else {
        return false;
    };
    if down {
        words[index].load(Ordering::Relaxed) & bit != 0
    } else {
        words[index].fetch_and(!bit, Ordering::Relaxed) & bit != 0
    }
}

fn merge_paused_preheld(shared: &Shared) {
    for (slot, paused) in shared.preheld.iter().zip(shared.paused_pressed.iter()) {
        let bits = paused.swap(0, Ordering::AcqRel);
        slot.fetch_or(bits, Ordering::AcqRel);
    }
    for (slot, paused) in shared
        .unmapped_preheld
        .iter()
        .zip(shared.paused_unmapped.iter())
    {
        let bits = paused.swap(0, Ordering::AcqRel);
        slot.fetch_or(bits, Ordering::AcqRel);
    }
}

fn alias_codes_for_vk(vk: u16) -> &'static [u16] {
    match vk {
        0x0D => &[28, 96],  // Enter / KP Enter
        0x0C => &[76],      // KP 5 with NumLock off
        0x23 => &[107, 79], // End / KP 1
        0x28 => &[108, 80], // Down / KP 2
        0x22 => &[109, 81], // PageDown / KP 3
        0x25 => &[105, 75], // Left / KP 4
        0x27 => &[106, 77], // Right / KP 6
        0x24 => &[102, 71], // Home / KP 7
        0x26 => &[103, 72], // Up / KP 8
        0x21 => &[104, 73], // PageUp / KP 9
        0x2D => &[110, 82], // Insert / KP 0
        0x2E => &[111, 83], // Delete / KP .
        _ => &[],
    }
}

fn set_preheld_code(words: &mut [u64; PRESSED_WORDS], code: u16) {
    if code < PRESSED_BITS {
        words[usize::from(code / 64)] |= 1u64 << (code % 64);
    }
}

fn claim_resume(shared: &Shared, generation: u32) -> bool {
    shared
        .resume_token
        .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn cancel_resume(shared: &Shared, generation: u32) -> bool {
    shared
        .resume_token
        .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn force_resume_paused(shared: &Shared) {
    shared.paused.store(true, Ordering::Release);
    clear_preheld(shared);
    clear_raw_absolute_state(shared);
}

fn request_cursor_restore(shared: &Shared) {
    let event = shared.cursor_restore_event.load(Ordering::Acquire) as HANDLE;
    if !event.is_null() {
        // SAFETY: the event handle is created before hooks are installed and
        // closed only after the hook thread stops using it.
        unsafe {
            SetEvent(event);
        }
    }
}

fn run_cursor_restore_worker(shared: Arc<Shared>, event: isize) {
    let event = event as HANDLE;
    loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        // SAFETY: `event` is a live auto-reset event owned by this hook
        // lifetime; the bounded wait lets teardown observe `stop` promptly.
        let result = unsafe { WaitForSingleObject(event, 100) };
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if result == WAIT_OBJECT_0 {
            let _ = super::display::restore_cursor_visibility();
        }
    }
}

fn stop_cursor_restore_worker(
    shared: &Shared,
    worker: Option<std::thread::JoinHandle<()>>,
    event: HANDLE,
) {
    shared.stop.store(true, Ordering::SeqCst);
    if !event.is_null() {
        // SAFETY: the event is owned by the hook lifetime and is still open.
        unsafe {
            SetEvent(event);
        }
    }
    if let Some(worker) = worker {
        let _ = worker.join();
    }
    shared.cursor_restore_event.store(0, Ordering::SeqCst);
    if !event.is_null() {
        // SAFETY: the worker was joined and no hook callback can run after
        // the hook thread is leaving release().
        unsafe {
            CloseHandle(event);
        }
    }
}

pub(super) fn request_resume(shared: &Shared) -> io::Result<u32> {
    let hwnd = shared.hwnd.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Windows hook window is unavailable",
        ));
    }
    let generation = loop {
        let candidate = shared
            .resume_sequence
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if candidate != 0 {
            break candidate;
        }
    };
    shared.resume_gate.begin(generation);
    shared.resume_token.store(generation, Ordering::Release);
    // SAFETY: the hidden window stays alive until the hook thread tears it
    // down; PostMessageW only queues a message.
    if unsafe { PostMessageW(hwnd, WM_APP_RESUME, generation as usize, 0) } == 0 {
        let error = io::Error::last_os_error();
        let _ = cancel_resume(shared, generation);
        let _ = shared.resume_gate.try_abort(generation);
        return Err(error);
    }
    Ok(generation)
}

pub(super) async fn await_resume(shared: &Shared, generation: u32) -> io::Result<()> {
    await_resume_with(shared, generation, RESUME_TIMEOUT).await
}

async fn await_resume_with(shared: &Shared, generation: u32, timeout: Duration) -> io::Result<()> {
    let first_deadline = Instant::now() + timeout;
    loop {
        if shared.resume_ack.load(Ordering::Acquire) == generation {
            return Ok(());
        }
        if Instant::now() >= first_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // The hook thread never claimed the token. Invalidating the token makes
    // any queued WM_APP_RESUME claim fail, so it can never unpause later.
    if cancel_resume(shared, generation) {
        let _ = shared.resume_gate.try_abort(generation);
        force_resume_paused(shared);
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Windows hook thread did not acknowledge resume",
        ));
    }
    // The hook thread claimed the token but has not published the ack yet.
    // A dead or wedged hook thread must never leave resume waiting forever.
    let second_deadline = Instant::now() + timeout;
    loop {
        if shared.resume_ack.load(Ordering::Acquire) == generation {
            return Ok(());
        }
        if shared.resume_gate.committed(generation) {
            // The hook published its commit after the preheld snapshot; it
            // is immediately about to clear `paused`. Finish consistently.
            shared.paused.store(false, Ordering::Release);
            return Ok(());
        }
        if shared.stop.load(Ordering::Acquire) {
            if shared.resume_gate.try_abort(generation) || shared.resume_gate.aborted(generation) {
                force_resume_paused(shared);
                let _ = super::display::restore_cursor_visibility();
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Windows hook thread stopped during resume",
                ));
            }
            shared.paused.store(false, Ordering::Release);
            return Ok(());
        }
        if Instant::now() >= second_deadline {
            if shared.resume_gate.try_abort(generation) || shared.resume_gate.aborted(generation) {
                force_resume_paused(shared);
                let _ = super::display::restore_cursor_visibility();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows hook thread claimed resume but did not finish",
                ));
            }
            // Abort lost the race: the hook committed the resume, so keeping
            // `paused` false matches the hook's state and avoids a late flip.
            shared.paused.store(false, Ordering::Release);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Snapshot keys/buttons currently down into the pre-held set. The closure is
/// injectable so unit tests can exercise the mapping without a live desktop.
fn snapshot_preheld_from(shared: &Shared, is_down: impl Fn(u16) -> bool) {
    let mut words = [0u64; PRESSED_WORDS];
    let mut unmapped_words = [0u64; UNMAPPED_WORDS];
    for vk in 0u16..=0xFF {
        if !is_down(vk) {
            continue;
        }
        let mut mapped = false;
        if let Some(code) = vk_to_evdev(vk) {
            set_preheld_code(&mut words, code);
            mapped = true;
        }
        for &code in alias_codes_for_vk(vk) {
            set_preheld_code(&mut words, code);
            mapped = true;
        }
        if !mapped && let Some((index, bit)) = unmapped_bit(vk) {
            unmapped_words[index] |= bit;
        }
    }
    for (slot, value) in shared.preheld.iter().zip(words) {
        slot.store(value, Ordering::Release);
    }
    for (slot, value) in shared.unmapped_preheld.iter().zip(unmapped_words) {
        slot.store(value, Ordering::Release);
    }
}

pub(super) fn snapshot_preheld(shared: &Shared) {
    snapshot_preheld_from(shared, |vk| {
        // SAFETY: GetAsyncKeyState is a query taking a virtual-key code.
        (unsafe { GetAsyncKeyState(i32::from(vk)) }) < 0
    });
}

pub(super) fn clear_preheld(shared: &Shared) {
    for slot in &shared.preheld {
        slot.store(0, Ordering::Release);
    }
    for slot in &shared.paused_pressed {
        slot.store(0, Ordering::Release);
    }
    for slot in &shared.unmapped_preheld {
        slot.store(0, Ordering::Release);
    }
    for slot in &shared.paused_unmapped {
        slot.store(0, Ordering::Release);
    }
}

/// Only Limina's own injected events carry `INJECT_TAG`; they are always
/// exempt from injection policy and loop counting. Third-party injected or
/// remapped input (PowerToys, AutoHotkey, and similar tools) defaults to
/// capture while active, and is passed through by the strict isolation policy
/// or a tripped loop guard.
fn is_limina_injected(extra_info: usize) -> bool {
    extra_info == INJECT_TAG
}

/// Drop absolute-coordinate history when capture pauses or resumes so a
/// sample from the previous active period cannot produce a jump.
pub(super) fn clear_raw_absolute_state(shared: &Shared) {
    shared
        .raw_absolute
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
}

/// Borrow the active hook state from a callback.
fn hook_shared() -> Option<&'static Shared> {
    let pointer = SHARED.load(Ordering::Acquire);
    // SAFETY: the pointer is non-null only while the hook thread keeps the
    // Arc alive, and it is cleared on that same thread after the hooks are
    // removed, so no callback can observe a dangling pointer.
    unsafe { pointer.as_ref() }
}

fn check_hook_liveness(shared: &Shared) {
    let mouse_raw = shared.raw_input_events.load(Ordering::Relaxed);
    let mouse_hook = shared.mouse_hook_events.load(Ordering::Relaxed);
    let keyboard_raw = shared.raw_keyboard_events.load(Ordering::Relaxed);
    let keyboard_hook = shared.keyboard_hook_events.load(Ordering::Relaxed);
    let mut state = shared
        .liveness
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if shared.paused.load(Ordering::Relaxed) || shared.stop.load(Ordering::Relaxed) {
        state.reset(mouse_raw, mouse_hook, keyboard_raw, keyboard_hook);
        return;
    }
    let loss = state.observe(
        mouse_raw,
        mouse_hook,
        keyboard_raw,
        keyboard_hook,
        HOOK_LIVENESS_SILENT_TICKS,
    );
    if loss.any() {
        shared.hook_lost.store(true, Ordering::Release);
    }
}

fn queue_lock(shared: &Shared) -> MutexGuard<'_, EventQueue> {
    shared
        .queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Wake the hook thread without flooding its message queue. If a wakeup is
/// already pending, the existing `WM_APP_DRAIN` will observe this event too.
fn signal_drain(shared: &Shared) {
    if shared.wake_pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let hwnd = shared.hwnd.load(Ordering::Acquire) as HWND;
    if hwnd.is_null() {
        shared.wake_pending.store(false, Ordering::Release);
        return;
    }
    // SAFETY: hwnd is the hidden window created and kept alive by the hook
    // thread until release() destroys it; PostMessageW only queues a message.
    if unsafe { PostMessageW(hwnd, WM_APP_DRAIN, 0, 0) } == 0 {
        shared.wake_pending.store(false, Ordering::Release);
    }
}

/// Hot-path enqueue: no allocation, bounded queue, short critical section.
fn enqueue(shared: &Shared, event: WireEvent) {
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
    queue_lock(shared).push_event(event);
    signal_drain(shared);
}

fn finish_frame(shared: &Shared) {
    queue_lock(shared).finish_frame();
    signal_drain(shared);
}

fn enqueue_local(shared: &Shared, event: WindowsMonitorEvent) {
    let _ = shared.local.push(event);
    signal_drain(shared);
}

/// Chain the low-level hook without processing the event.
fn passthrough(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: every low-level hook invocation must be chained.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Drop queued wire events so capture failing back to local input does not
/// deliver anything captured before the conflict.
fn clear_queue(shared: &Shared) {
    queue_lock(shared).clear();
}

/// Count one active external injected event toward the loop guard and report
/// whether the guard has tripped capture back to local input.
fn note_external_injection(shared: &Shared) -> bool {
    let tripped = {
        let mut guard = shared
            .injection_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.record(Instant::now())
    };
    if tripped {
        trip_input_conflict(shared);
    }
    shared.conflict_active.load(Ordering::Acquire)
}

fn trip_input_conflict(shared: &Shared) {
    if shared.conflict_active.swap(true, Ordering::AcqRel) {
        return;
    }
    clear_queue(shared);
    for slot in &shared.pressed {
        slot.store(0, Ordering::Relaxed);
    }
    enqueue_local(shared, WindowsMonitorEvent::InputConflict { active: true });
}

pub(super) fn reset_conflict_state(shared: &Shared) {
    shared.conflict_active.store(false, Ordering::Release);
    shared
        .injection_guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
}

/// Decide whether an external injected event must pass through locally
/// instead of entering capture. While paused, third-party injection is
/// ignored; while active it is recorded toward the loop guard and passed
/// through only after the guard trips or strict isolation is enabled.
fn external_injection_passthrough(
    shared: &Shared,
    limina_injected: bool,
    synthetic: bool,
    paused: bool,
    pointer: bool,
) -> bool {
    if !is_external_injection(limina_injected, synthetic) {
        return false;
    }
    if paused {
        return true;
    }
    let ignore = shared.ignore_third_party_injected.load(Ordering::Relaxed);
    let ignored = if pointer {
        third_party_pointer_ignored(limina_injected, synthetic, false, ignore)
    } else {
        third_party_injection_ignored(limina_injected, synthetic, false, ignore)
    };
    if ignored {
        return true;
    }
    note_external_injection(shared)
}

/// Where one physical key event must be delivered. A captured key travels
/// only on the input queue, where the node's input path observes it once for
/// the emergency gesture; a paused key travels only on the local activity
/// stream. Sending both duplicates the gesture and can inject a stray key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyDestination {
    /// Limina-injected or paused unmapped keys are left for the local session.
    PassThrough,
    /// Capture is paused: report activity so local focus can preempt a lease.
    LocalOnly,
    /// Capture is active: consume the key and forward it on the input queue.
    Capture,
    /// Capture is active and the key has no wire mapping: consume it without
    /// forwarding so it cannot leak to the local desktop.
    Consume,
}

fn key_destination(limina_injected: bool, paused: bool, mapped: bool) -> KeyDestination {
    if limina_injected {
        KeyDestination::PassThrough
    } else if paused {
        if mapped {
            KeyDestination::LocalOnly
        } else {
            KeyDestination::PassThrough
        }
    } else if mapped {
        KeyDestination::Capture
    } else {
        KeyDestination::Consume
    }
}

/// Delivery decision for one key event reaching the normal path. Paused and
/// strict-mode injected events, loop-guard conflicts, and Limina's own tagged
/// injection already take the pass-through path before this helper. Default
/// active capture keeps third-party remappers (PowerToys, AutoHotkey, and
/// similar tools) captured.
fn physical_key_destination(
    limina_injected: bool,
    injected_flag: bool,
    paused: bool,
    mapped: bool,
) -> KeyDestination {
    if limina_injected || (paused && injected_flag) {
        KeyDestination::PassThrough
    } else {
        key_destination(false, paused, mapped)
    }
}

/// Whether a low-level mouse event is local physical activity for the paused
/// monitor. Paused and strict-mode third-party injection, loop-guard
/// conflicts, and Limina's own tagged injection already pass through before
/// this helper; default active capture keeps third-party remappers captured.
fn observes_mouse_monitor(limina_injected: bool, injected_flag: bool, paused: bool) -> bool {
    !(limina_injected || (paused && injected_flag))
}

/// Paused mouse side buttons are reported as monitor keys so action hotkeys
/// can observe `MouseBack` / `MouseForward`; left/right/middle stay pointer
/// button state only.
fn paused_mouse_key_event(message: u32, event: Option<WireEvent>) -> Option<WireEvent> {
    if matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP) {
        event
    } else {
        None
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && let Some(shared) = hook_shared()
    {
        // SAFETY: for nCode >= 0 Windows passes a valid KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let limina_injected = is_limina_injected(info.dwExtraInfo);
        let injected_flag = info.flags & LLKHF_INJECTED != 0;
        let message = wparam as u32;
        let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
        if down || up {
            let extended = info.flags & LLKHF_EXTENDED != 0;
            let event = key_event(info.scanCode as u8, extended, info.vkCode as u16, down);
            // A tripped loop guard acts as forced local ownership until the
            // next resume: physical input passes through and is only observed.
            let paused = shared.paused.load(Ordering::Relaxed)
                || shared.conflict_active.load(Ordering::Acquire);
            if !paused && !limina_injected {
                shared.keyboard_hook_events.fetch_add(1, Ordering::Relaxed);
            }
            if external_injection_passthrough(shared, limina_injected, injected_flag, paused, false)
            {
                return passthrough(code, wparam, lparam);
            }
            // Windows handles Win+L in the shell and cannot be suppressed
            // by WH_KEYBOARD_LL. Restore the system cursors in the hook
            // callback before Windows switches to the lock screen; the
            // normal security tick may only run after the desktop switch.
            if !limina_injected
                && !paused
                && event.as_ref().is_some_and(|event| {
                    event.code == 38 && event.value != 0 && {
                        // SAFETY: GetAsyncKeyState is a read-only
                        // query of the current keyboard state.
                        unsafe {
                            GetAsyncKeyState(0x5B) as u16 & 0x8000 != 0
                                || GetAsyncKeyState(0x5C) as u16 & 0x8000 != 0
                        }
                    }
                })
            {
                request_cursor_restore(shared);
            }
            if !limina_injected && paused {
                if let Some(event) = event.as_ref() {
                    track_paused_event(shared, event.code, down);
                } else {
                    track_paused_unmapped(shared, info.vkCode as u16, down);
                }
            }
            if limina_injected {
                // Remote-held releases stay ordinary injected passes. Clear a
                // stale pre-held marker for the same code so a later physical
                // press after this capture began is captured normally.
                if !down && let Some(event) = event.as_ref() {
                    clear_preheld_bit(&shared.preheld, event.code);
                }
            } else if event.as_ref().is_some_and(|event| {
                preheld_event_passthrough(false, paused, down, &shared.preheld, event.code)
            }) {
                // The key was already held when capture began: let the OS
                // finish the local press (including repeats and the first
                // release) instead of swallowing or forwarding it.
                if !down && let Some(event) = event.as_ref() {
                    note_pressed(&shared.pressed, event.code, false);
                }
            } else if is_synthetic_modifier(info.scanCode, info.vkCode as u16) {
                if !paused {
                    return 1;
                }
            } else if let Some(mut event) = event {
                if note_pressed(&shared.pressed, event.code, down) && down {
                    event.value = 2;
                }
                match physical_key_destination(limina_injected, injected_flag, paused, true) {
                    KeyDestination::LocalOnly => {
                        enqueue_local(shared, WindowsMonitorEvent::Key(event));
                    }
                    KeyDestination::Capture => {
                        enqueue(shared, event);
                        finish_frame(shared);
                        // Capturing consumes the local key. Returning non-zero
                        // is the entire hot-path decision.
                        return 1;
                    }
                    KeyDestination::PassThrough => {}
                    KeyDestination::Consume => {}
                }
            } else if !paused
                && unmapped_preheld_passthrough(down, &shared.unmapped_preheld, info.vkCode as u16)
            {
                // The local application saw this unmapped key-down before
                // capture became active; let its first release (and repeats)
                // finish locally instead of sticking the key.
            } else if physical_key_destination(limina_injected, injected_flag, paused, false)
                == KeyDestination::Consume
            {
                // Keep unmapped keys local while paused, but never let them
                // leak to the local desktop while capture owns input.
                return 1;
            }
        }
    }
    passthrough(code, wparam, lparam)
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0
        && let Some(shared) = hook_shared()
    {
        // SAFETY: for nCode >= 0 Windows passes a valid MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let limina_injected = is_limina_injected(info.dwExtraInfo);
        let injected_flag = info.flags & LLMHF_INJECTED != 0;
        let message = wparam as u32;
        let xbutton = ((info.mouseData >> 16) & 0xffff) as u16;
        let button_event = if message == WM_MOUSEMOVE {
            None
        } else {
            mouse_button_event(message, xbutton)
        };
        // A tripped loop guard acts as forced local ownership until the next
        // resume: physical input passes through and is only observed.
        let paused =
            shared.paused.load(Ordering::Relaxed) || shared.conflict_active.load(Ordering::Acquire);
        if !paused && !limina_injected {
            shared.mouse_hook_events.fetch_add(1, Ordering::Relaxed);
        }
        if external_injection_passthrough(shared, limina_injected, injected_flag, paused, true) {
            return passthrough(code, wparam, lparam);
        }
        let observes = observes_mouse_monitor(limina_injected, injected_flag, paused);
        if observes
            && !limina_injected
            && let Some(event) = button_event
        {
            let previous = shared.buttons.load(Ordering::Acquire);
            let next = update_pointer_buttons(previous, event.code, event.value != 0);
            shared.buttons.store(next, Ordering::Release);
            enqueue_local(
                shared,
                WindowsMonitorEvent::PointerButtons { buttons: next },
            );
        }
        let mut swallow_side_button = false;
        if !observes {
            if limina_injected {
                // Remote-held button releases stay ordinary injected passes.
                // Clear a stale pre-held marker so later physical presses are
                // captured normally.
                if let Some(event) = button_event.as_ref()
                    && event.value == 0
                {
                    clear_preheld_bit(&shared.preheld, event.code);
                }
            }
        } else {
            if paused && let Some(event) = button_event.as_ref() {
                track_paused_event(shared, event.code, event.value != 0);
                if let Some(monitor_key) = paused_mouse_key_event(message, button_event) {
                    enqueue_local(shared, WindowsMonitorEvent::Key(monitor_key));
                    swallow_side_button = paused_side_button_swallowed(shared, monitor_key.code);
                }
            }
            enqueue_local(shared, WindowsMonitorEvent::Pointer);
            if !paused {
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
                        return 1;
                    }
                    if let Some(event) = button_event {
                        let down = event.value != 0;
                        if preheld_event_passthrough(
                            false,
                            false,
                            down,
                            &shared.preheld,
                            event.code,
                        ) {
                            // A button held before capture passes its first
                            // release (and any repeats) to the local desktop.
                        } else {
                            enqueue(shared, event);
                            finish_frame(shared);
                            return 1;
                        }
                    } else {
                        return 1;
                    }
                } else {
                    return 1;
                }
            }
        }
        if swallow_side_button {
            return 1;
        }
    }
    passthrough(code, wparam, lparam)
}

unsafe extern "system" fn raw_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_APP_DRAIN => {
            if let Some(shared) = hook_shared() {
                // Clear before the message loop drains so events arriving
                // during the drain schedule another wakeup instead of being
                // stranded behind a stale flag.
                shared.wake_pending.store(false, Ordering::Release);
            }
            0
        }
        WM_TIMER => {
            if let Some(shared) = hook_shared() {
                check_hook_liveness(shared);
            }
            0
        }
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
            if wparam == SPI_SETWORKAREA as WPARAM
                && let Some(shared) = hook_shared()
            {
                shared.display_changed.store(true, Ordering::Release);
            }
            0
        }
        WM_APP_RESUME => {
            if let Some(shared) = hook_shared() {
                let generation = wparam as u32;
                if claim_resume(shared, generation) {
                    // This runs on the hook thread, so no input callback can
                    // interleave between the snapshot and unpausing capture.
                    clear_raw_absolute_state(shared);
                    snapshot_preheld(shared);
                    merge_paused_preheld(shared);
                    if shared.resume_gate.try_commit(generation) {
                        reset_conflict_state(shared);
                        shared.paused.store(false, Ordering::Release);
                        shared.resume_ack.store(generation, Ordering::Release);
                    } else {
                        // The waiter timed out and aborted. Never unpause
                        // after reporting failure; discard the snapshot work.
                        clear_preheld(shared);
                        clear_raw_absolute_state(shared);
                        shared.paused.store(true, Ordering::Release);
                    }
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

/// Limina tags every synthetic `SendInput` frame with `INJECT_TAG`. Raw
/// Input may report a null device handle for virtual/RDP/tablet devices and
/// for third-party injected input; only Limina's own tag is rejected here.
/// Null-handle pointer reports are handled by the strict injection policy
/// and the loop guard before forwarding.
fn raw_input_is_physical(extra_information: usize) -> bool {
    extra_information != INJECT_TAG
}

fn paused_relative_tracking(shared: &Shared) -> bool {
    shared.push_track.load(Ordering::Relaxed) || shared.shake_track.load(Ordering::Relaxed)
}

const ACTION_SIDE_BACK: u8 = 1;
const ACTION_SIDE_FORWARD: u8 = 2;

pub(super) fn action_side_button_mask(mouse_back: bool, mouse_forward: bool) -> u8 {
    u8::from(mouse_back) * ACTION_SIDE_BACK + u8::from(mouse_forward) * ACTION_SIDE_FORWARD
}

fn paused_side_button_swallowed(shared: &Shared, code: u16) -> bool {
    let configured = shared.action_side_buttons.load(Ordering::Relaxed);
    (code == BTN_SIDE && configured & ACTION_SIDE_BACK != 0)
        || (code == BTN_EXTRA && configured & ACTION_SIDE_FORWARD != 0)
}

/// A null handle cannot distinguish virtual/RDP/tablet or third-party injected
/// devices. Keep one stable ambiguous source bucket instead of incorporating
/// transient report flags/extra data, which would split one device into stale
/// per-mode baselines.
fn raw_mouse_source(device: HANDLE) -> u64 {
    let handle = device as usize as u64;
    if handle != 0 {
        handle
    } else {
        NULL_HANDLE_SOURCE_BIT
    }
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
    if read == 0 || read == u32::MAX {
        return;
    }
    match raw.header.dwType {
        RIM_TYPEMOUSE => {
            // SAFETY: dwType == RIM_TYPEMOUSE makes the mouse arm of the union active.
            let mouse = unsafe { raw.data.mouse };
            // Filter before touching either queue: closing this path is what keeps
            // `SendInput` from being observed as local activity.
            if !raw_input_is_physical(mouse.ulExtraInformation as usize) {
                return;
            }
            if shared.conflict_active.load(Ordering::Acquire) {
                return;
            }
            if shared.paused.load(Ordering::Relaxed) {
                let relative =
                    raw_relative_delta(mouse.usFlags, mouse.lLastX, mouse.lLastY).is_some();
                if relative && !shared.raw_relative_seen.swap(true, Ordering::AcqRel) {
                    enqueue_local(
                        shared,
                        WindowsMonitorEvent::PointerCapability { available: true },
                    );
                } else if !relative && shared.raw_relative_seen.swap(false, Ordering::AcqRel) {
                    enqueue_local(
                        shared,
                        WindowsMonitorEvent::PointerCapability { available: false },
                    );
                }
                // While the local desktop owns the cursor, Raw Input still
                // reports device displacement after the pointer clamps at an
                // outer edge. Feed it to push barriers and shake detection
                // only while armed.
                if paused_relative_tracking(shared)
                    && let Some((dx, dy)) =
                        raw_relative_delta(mouse.usFlags, mouse.lLastX, mouse.lLastY)
                {
                    enqueue_local(shared, WindowsMonitorEvent::PointerDelta { dx, dy });
                }
                return;
            }
            shared.raw_input_events.fetch_add(1, Ordering::Relaxed);
            let synthetic_pointer =
                raw.header.hDevice.is_null() && !super::display::is_remote_desktop_session();
            if external_injection_passthrough(shared, false, synthetic_pointer, false, true) {
                return;
            }
            let source = raw_mouse_source(raw.header.hDevice);
            let flags = mouse.usFlags;
            let desktop = if flags & MOUSE_MOVE_ABSOLUTE != 0 {
                super::display::raw_input_desktop(flags & MOUSE_VIRTUAL_DESKTOP != 0)
            } else {
                None
            };
            let motion = shared
                .raw_absolute
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .raw_mouse_motion(source, flags, mouse.lLastX, mouse.lLastY, desktop);
            let mut any = false;
            for event in motion.into_iter().flatten() {
                enqueue(shared, event);
                any = true;
            }
            if any {
                finish_frame(shared);
            }
        }
        RIM_TYPEKEYBOARD => {
            // SAFETY: dwType == RIM_TYPEKEYBOARD makes the keyboard arm active.
            let keyboard = unsafe { raw.data.keyboard };
            if !raw_input_is_physical(keyboard.ExtraInformation as usize) {
                return;
            }
            if shared.paused.load(Ordering::Relaxed)
                || shared.conflict_active.load(Ordering::Acquire)
            {
                return;
            }
            // Raw keyboard is counted only so a silently removed keyboard hook
            // can be detected; key events themselves stay on the low-level hook.
            shared.raw_keyboard_events.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HookSetup {
    hwnd: HWND,
    keyboard: HHOOK,
    mouse: HHOOK,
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
    // Publish hwnd before thread_id: a concurrent stop that sees no thread id
    // can still post WM_CLOSE to the window. SeqCst pairs with signal_stop's
    // stop store/load handshake so a timeout cannot miss the wakeup.
    shared.hwnd.store(hwnd as isize, Ordering::SeqCst);
    shared.thread_id.store(thread_id, Ordering::SeqCst);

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

    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
        RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        },
    ];
    // SAFETY: a two-element RAWINPUTDEVICE array with its declared size.
    let registered = unsafe {
        RegisterRawInputDevices(
            devices.as_ptr(),
            devices.len() as u32,
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        )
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
    // Periodic message-loop timer checks that the low-level mouse hook still
    // fires while Raw Input is active. Windows silently removes a hook that
    // exceeds LowLevelHooksTimeout; this lets the thread release capture
    // instead of leaving the node blind with hooks gone.
    // SAFETY: hwnd is the live hidden window created on this thread.
    if unsafe {
        SetTimer(
            hwnd,
            HOOK_LIVENESS_TIMER_ID,
            HOOK_LIVENESS_INTERVAL_MS,
            None,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

unsafe fn release(setup: &HookSetup) {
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
        let remove = [
            RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: null_mut(),
            },
            RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x06,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: null_mut(),
            },
        ];
        // SAFETY: removal uses the same usage page/usage pairs and no target.
        unsafe {
            RegisterRawInputDevices(
                remove.as_ptr(),
                remove.len() as u32,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            )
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

fn drain_queue(shared: &Shared, sender: &tokio::sync::mpsc::Sender<WireEvent>) -> bool {
    use tokio::sync::mpsc::error::TrySendError;

    let mut queue = queue_lock(shared);
    while let Some(event) = queue.pop() {
        if shared.paused.load(Ordering::Relaxed) || shared.conflict_active.load(Ordering::Acquire) {
            continue;
        }
        match sender.try_send(event) {
            Ok(()) | Err(TrySendError::Closed(_)) => {}
            Err(TrySendError::Full(event)) => {
                if event.kind == EV_REL {
                    continue;
                }
                queue.push_front(event);
                return true;
            }
        }
    }
    false
}

pub(super) fn run_hook_thread(
    shared: Arc<Shared>,
    sender: tokio::sync::mpsc::Sender<WireEvent>,
    local_sender: tokio::sync::mpsc::Sender<WindowsMonitorEvent>,
    ready: std::sync::mpsc::SyncSender<io::Result<()>>,
) {
    // SAFETY: CreateEventW accepts nullable security descriptor and name
    // pointers and returns an owned event handle.
    let cursor_event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if cursor_event.is_null() {
        let _ = ready.send(Err(io::Error::last_os_error()));
        return;
    }
    shared
        .cursor_restore_event
        .store(cursor_event as isize, Ordering::SeqCst);
    let worker_shared = Arc::clone(&shared);
    let cursor_event_value = cursor_event as isize;
    let cursor_worker = match std::thread::Builder::new()
        .name("limina-cursor-restore".to_owned())
        .spawn(move || run_cursor_restore_worker(worker_shared, cursor_event_value))
    {
        Ok(worker) => Some(worker),
        Err(error) => {
            shared.cursor_restore_event.store(0, Ordering::SeqCst);
            // SAFETY: the event is owned here because no worker was spawned.
            unsafe {
                CloseHandle(cursor_event);
            }
            let _ = ready.send(Err(io::Error::other(error)));
            return;
        }
    };
    // SAFETY: installation and release both run on this thread and keep the
    // shared Arc alive for the whole hook lifetime.
    let setup = match unsafe { HookSetup::install(&shared) } {
        Ok(setup) => setup,
        Err(error) => {
            stop_cursor_restore_worker(&shared, cursor_worker, cursor_event);
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(()));

    let mut message = MSG::default();
    // A start timeout can set `stop` before installation finishes; in that
    // case the thread must exit without entering GetMessageW.
    if !shared.stop.load(Ordering::SeqCst) {
        loop {
            // SAFETY: `message` is a valid MSG; a null HWND retrieves both
            // thread and window messages for this thread.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            // SAFETY: GetMessageW filled `message`.
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if shared.hook_lost.load(Ordering::Acquire) {
                shared.paused.store(true, Ordering::Release);
                clear_preheld(&shared);
                clear_raw_absolute_state(&shared);
                let _ = super::display::restore_cursor_visibility();
                break;
            }
            if drain_queue(&shared, &sender) {
                std::thread::sleep(Duration::from_millis(1));
                signal_drain(&shared);
            }
            drain_local(&shared, &local_sender);
            if shared.stop.load(Ordering::SeqCst) {
                break;
            }
        }
    }
    let _ = drain_queue(&shared, &sender);
    drain_local(&shared, &local_sender);
    // SAFETY: the hooks, window, and class were created by this thread.
    unsafe { release(&setup) };
    stop_cursor_restore_worker(&shared, cursor_worker, cursor_event);
}

/// Event capture from the process-wide low-level hooks and Raw Input.
pub struct Backend;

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
        EV_REL, EV_SYN, EventQueue, INJECT_TAG, KeyDestination, PRESSED_WORDS, Shared,
        action_side_button_mask, cancel_resume, claim_resume, clear_preheld, clear_preheld_bit,
        enqueue_local, is_limina_injected, key_destination, merge_paused_preheld,
        note_external_injection, note_pressed, observes_mouse_monitor, paused_mouse_key_event,
        paused_relative_tracking, paused_side_button_swallowed, physical_key_destination,
        preheld_event_passthrough, raw_input_is_physical, raw_mouse_source, reset_conflict_state,
        snapshot_preheld_from, track_paused_event, track_paused_unmapped, trip_input_conflict,
        unmapped_preheld_passthrough, vk_to_evdev,
    };
    use crate::EV_KEY;
    use crate::windows_convert::{
        BTN_EXTRA, BTN_LEFT, BTN_SIDE, INJECTION_LOOP_THRESHOLD, NULL_HANDLE_SOURCE_BIT, REL_X,
        REL_Y, WM_LBUTTONDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP, XBUTTON1, XBUTTON2,
        mouse_button_event,
    };
    use limina_proto::InputEvent as WireEvent;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn event(kind: u16, code: u16, value: i32) -> WireEvent {
        WireEvent { kind, code, value }
    }

    fn push_frame(queue: &mut EventQueue, events: &[WireEvent]) {
        for event in events {
            queue.push_event(*event);
        }
        queue.finish_frame();
    }

    #[test]
    fn shared_starts_paused() {
        let shared = Shared::new();
        assert!(shared.paused.load(Ordering::Acquire));
        assert!(!shared.conflict_active.load(Ordering::Acquire));
        assert!(!shared.ignore_third_party_injected.load(Ordering::Acquire));
        assert!(!shared.push_track.load(Ordering::Acquire));
        assert!(!shared.shake_track.load(Ordering::Acquire));
        assert_eq!(shared.action_side_buttons.load(Ordering::Acquire), 0);
    }

    #[test]
    fn paused_side_buttons_swallow_only_configured_buttons() {
        let shared = Shared::new();
        assert!(!paused_side_button_swallowed(&shared, BTN_SIDE));
        shared
            .action_side_buttons
            .store(action_side_button_mask(true, false), Ordering::Release);
        assert!(paused_side_button_swallowed(&shared, BTN_SIDE));
        assert!(!paused_side_button_swallowed(&shared, BTN_EXTRA));
        shared
            .action_side_buttons
            .store(action_side_button_mask(false, true), Ordering::Release);
        assert!(!paused_side_button_swallowed(&shared, BTN_SIDE));
        assert!(paused_side_button_swallowed(&shared, BTN_EXTRA));
        shared.action_side_buttons.store(0, Ordering::Release);
        assert!(!paused_side_button_swallowed(&shared, BTN_SIDE));
    }

    #[test]
    fn paused_relative_tracking_accepts_either_arm() {
        let shared = Shared::new();
        assert!(!paused_relative_tracking(&shared));
        shared.shake_track.store(true, Ordering::Release);
        assert!(paused_relative_tracking(&shared));
        shared.shake_track.store(false, Ordering::Release);
        shared.push_track.store(true, Ordering::Release);
        assert!(paused_relative_tracking(&shared));
        shared.push_track.store(false, Ordering::Release);
        assert!(!paused_relative_tracking(&shared));
    }

    #[test]
    fn loop_guard_trips_once_and_resume_resets_it() {
        let shared = Shared::new();
        shared.paused.store(false, Ordering::Release);
        let mut tripped = false;
        for _ in 0..=INJECTION_LOOP_THRESHOLD {
            tripped |= note_external_injection(&shared);
        }
        assert!(tripped);
        assert!(shared.conflict_active.load(Ordering::Acquire));
        assert_eq!(
            shared.local.pop(),
            Some(super::WindowsMonitorEvent::InputConflict { active: true })
        );
        assert!(shared.local.pop().is_none());
        trip_input_conflict(&shared);
        assert!(shared.local.pop().is_none());
        reset_conflict_state(&shared);
        assert!(!shared.conflict_active.load(Ordering::Acquire));
        assert!(!note_external_injection(&shared));
    }

    #[test]
    fn queue_coalesces_motion_without_dropping_keys_or_buttons() {
        let mut queue = EventQueue::new();
        let mut expected_keys = Vec::new();
        let mut expected_x = 0i32;
        let mut expected_y = 0i32;

        // Fill past the coalescing threshold while interleaving key frames.
        for i in 0..2000u16 {
            push_frame(&mut queue, &[event(EV_REL, REL_X, 1)]);
            expected_x += 1;
            if i % 250 == 0 {
                let code = if i == 0 { 30 } else { 31 + i / 250 };
                push_frame(&mut queue, &[event(EV_KEY, code, 1)]);
                expected_keys.push((code, 1));
            }
        }

        push_frame(&mut queue, &[event(EV_KEY, BTN_LEFT, 1)]);
        expected_keys.push((BTN_LEFT, 1));
        // Two adjacent relative frames at the tail must merge into one frame.
        push_frame(
            &mut queue,
            &[event(EV_REL, REL_X, 5), event(EV_REL, REL_Y, 7)],
        );
        expected_x += 5;
        expected_y += 7;
        push_frame(
            &mut queue,
            &[event(EV_REL, REL_X, 2), event(EV_REL, REL_Y, 3)],
        );
        expected_x += 2;
        expected_y += 3;
        push_frame(&mut queue, &[event(EV_KEY, BTN_LEFT, 0)]);
        expected_keys.push((BTN_LEFT, 0));

        let events: Vec<WireEvent> = std::iter::from_fn(|| queue.pop()).collect();
        let keys: Vec<(u16, i32)> = events
            .iter()
            .filter(|event| event.kind == EV_KEY)
            .map(|event| (event.code, event.value))
            .collect();
        assert_eq!(keys, expected_keys);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == EV_REL && event.code == REL_X)
                .map(|event| event.value)
                .sum::<i32>(),
            expected_x
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == EV_REL && event.code == REL_Y)
                .map(|event| event.value)
                .sum::<i32>(),
            expected_y
        );

        let down = events
            .iter()
            .position(|event| event.kind == EV_KEY && event.code == BTN_LEFT && event.value == 1)
            .expect("button down");
        let up = events
            .iter()
            .position(|event| event.kind == EV_KEY && event.code == BTN_LEFT && event.value == 0)
            .expect("button up");
        let between = &events[down + 1..up];
        assert_eq!(
            between.iter().filter(|event| event.kind == EV_SYN).count(),
            2,
            "button frame sync plus one merged motion frame sync"
        );
        let motion: Vec<(u16, i32)> = between
            .iter()
            .filter(|event| event.kind == EV_REL)
            .map(|event| (event.code, event.value))
            .collect();
        assert_eq!(motion, vec![(REL_X, 7), (REL_Y, 10)]);
    }

    #[test]
    fn synthetic_raw_input_is_filtered_only_by_the_limina_tag() {
        assert!(!raw_input_is_physical(INJECT_TAG));
        assert!(raw_input_is_physical(0));
        assert!(raw_input_is_physical(0x1234));
    }

    #[test]
    fn null_handle_raw_sources_use_one_stable_ambiguous_bucket() {
        let null = std::ptr::null_mut();
        assert_eq!(raw_mouse_source(null), NULL_HANDLE_SOURCE_BIT);
        assert_eq!(
            raw_mouse_source(null),
            raw_mouse_source(std::ptr::null_mut())
        );
        assert_eq!(raw_mouse_source(1usize as _), 1);
        assert_eq!(raw_mouse_source(0x1234usize as _), 0x1234);
    }

    #[test]
    fn unmapped_key_pressed_while_paused_passes_first_release_after_resume() {
        let shared = Shared::new();
        track_paused_unmapped(&shared, 0xFE, true);
        merge_paused_preheld(&shared);
        assert!(unmapped_preheld_passthrough(
            true,
            &shared.unmapped_preheld,
            0xFE
        ));
        assert!(unmapped_preheld_passthrough(
            false,
            &shared.unmapped_preheld,
            0xFE
        ));
        assert!(!unmapped_preheld_passthrough(
            false,
            &shared.unmapped_preheld,
            0xFE
        ));

        let shared = Shared::new();
        track_paused_unmapped(&shared, 0xFE, true);
        track_paused_unmapped(&shared, 0xFE, false);
        merge_paused_preheld(&shared);
        assert!(!unmapped_preheld_passthrough(
            false,
            &shared.unmapped_preheld,
            0xFE
        ));
    }

    #[test]
    fn unmapped_key_held_at_resume_is_passed_until_first_release() {
        let shared = Shared::new();
        snapshot_preheld_from(&shared, |vk| vk == 0xFE);
        assert!(unmapped_preheld_passthrough(
            false,
            &shared.unmapped_preheld,
            0xFE
        ));
        assert!(!unmapped_preheld_passthrough(
            false,
            &shared.unmapped_preheld,
            0xFE
        ));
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
    fn capslock_repeat_is_not_a_fresh_press_until_release() {
        let pressed: [AtomicU64; PRESSED_WORDS] = std::array::from_fn(|_| AtomicU64::new(0));
        assert!(
            !note_pressed(&pressed, 58, true),
            "Caps Lock press is value 1"
        );
        for _ in 0..3 {
            assert!(note_pressed(&pressed, 58, true), "held repeat is value 2");
        }
        assert!(!note_pressed(&pressed, 58, false), "release clears the bit");
        assert!(
            !note_pressed(&pressed, 58, true),
            "the next physical press is value 1 again"
        );
        assert_eq!(pressed[0].load(Ordering::Relaxed), 1 << 58);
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
            KeyDestination::Consume
        );
        assert_eq!(
            key_destination(false, true, false),
            KeyDestination::PassThrough
        );
        assert_eq!(
            key_destination(true, false, false),
            KeyDestination::PassThrough
        );
    }

    #[test]
    fn only_limina_tag_marks_injected_events_synthetic() {
        assert!(is_limina_injected(INJECT_TAG));
        assert!(!is_limina_injected(0));
        assert!(!is_limina_injected(0x1234));
        // A third-party injected/remapped key (flags are not carried into
        // this helper) is captured like a physical key under the default
        // active-capture policy; strict isolation is decided before this.
        let third_party = is_limina_injected(0x1234);
        assert_eq!(
            key_destination(third_party, false, true),
            KeyDestination::Capture
        );
        assert_eq!(
            key_destination(third_party, true, true),
            KeyDestination::LocalOnly
        );
    }

    #[test]
    fn unmapped_keys_are_consumed_only_while_capture_is_active() {
        assert_eq!(
            key_destination(false, false, false),
            KeyDestination::Consume
        );
        assert_eq!(
            key_destination(false, true, false),
            KeyDestination::PassThrough
        );
    }

    #[test]
    fn held_snapshot_maps_keys_and_buttons_and_passes_only_first_release() {
        let shared = Shared::new();
        snapshot_preheld_from(&shared, |vk| matches!(vk, 0x01 | 0x06 | 0x41 | 0xFE));
        let key = vk_to_evdev(0x41).expect("key A maps to evdev");
        let left_button = vk_to_evdev(0x01).expect("left button maps to evdev");
        let extra_button = vk_to_evdev(0x06).expect("X2 button maps to evdev");

        assert!(
            preheld_event_passthrough(false, false, true, &shared.preheld, key),
            "a held key's repeat is left for the local desktop"
        );
        assert!(
            preheld_event_passthrough(false, false, false, &shared.preheld, key),
            "the first release is passed through locally"
        );
        assert!(
            !preheld_event_passthrough(false, false, false, &shared.preheld, key),
            "the next release is captured normally"
        );
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            left_button
        ));
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            extra_button
        ));
    }

    #[test]
    fn remote_held_release_and_paused_events_do_not_use_preheld_passthrough() {
        let shared = Shared::new();
        let key = vk_to_evdev(0x41).expect("key A maps to evdev");
        snapshot_preheld_from(&shared, |vk| vk == 0x41);

        assert!(!preheld_event_passthrough(
            true,
            false,
            false,
            &shared.preheld,
            key
        ));
        assert_eq!(
            key_destination(true, false, true),
            KeyDestination::PassThrough
        );
        assert!(!preheld_event_passthrough(
            false,
            true,
            false,
            &shared.preheld,
            key
        ));
        // Paused observation must not consume the marker; active capture does.
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            key
        ));

        snapshot_preheld_from(&shared, |vk| vk == 0x41);
        clear_preheld_bit(&shared.preheld, key);
        assert!(!preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            key
        ));
        snapshot_preheld_from(&shared, |vk| vk == 0x41);
        clear_preheld(&shared);
        assert!(!preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            key
        ));
    }

    #[test]
    fn held_snapshot_marks_vk_aliases_for_keypad_releases() {
        let shared = Shared::new();
        snapshot_preheld_from(&shared, |vk| matches!(vk, 0x0D | 0x23 | 0x0C));

        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            96
        ));
        assert!(!preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            96
        ));
        // Releasing KP Enter must not clear the simultaneously held main Enter.
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            28
        ));
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            79
        ));
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            107
        ));
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            76
        ));
    }

    #[test]
    fn resume_token_claim_and_timeout_cancel_are_exclusive() {
        let shared = Shared::new();
        shared.resume_token.store(7, Ordering::Release);
        assert!(claim_resume(&shared, 7));
        assert!(!cancel_resume(&shared, 7));
        assert!(!claim_resume(&shared, 7));

        let shared = Shared::new();
        shared.resume_token.store(8, Ordering::Release);
        assert!(cancel_resume(&shared, 8));
        assert!(!claim_resume(&shared, 8));
    }

    #[test]
    fn paused_xbuttons_forward_as_monitor_keys() {
        let down = mouse_button_event(WM_XBUTTONDOWN, XBUTTON1).expect("xbutton1 down");
        assert_eq!(
            down,
            WireEvent {
                kind: EV_KEY,
                code: BTN_SIDE,
                value: 1
            }
        );
        assert_eq!(
            paused_mouse_key_event(WM_XBUTTONDOWN, Some(down)),
            Some(down)
        );

        let up = mouse_button_event(WM_XBUTTONUP, XBUTTON2).expect("xbutton2 up");
        assert_eq!(
            up,
            WireEvent {
                kind: EV_KEY,
                code: BTN_EXTRA,
                value: 0
            }
        );
        assert_eq!(paused_mouse_key_event(WM_XBUTTONUP, Some(up)), Some(up));

        let left = mouse_button_event(WM_LBUTTONDOWN, 0).expect("left down");
        assert_eq!(paused_mouse_key_event(WM_LBUTTONDOWN, Some(left)), None);
        assert_eq!(paused_mouse_key_event(WM_XBUTTONDOWN, None), None);
    }

    #[test]
    fn paused_injected_events_are_ignored_even_without_limina_tag() {
        assert_eq!(
            physical_key_destination(false, true, true, true),
            KeyDestination::PassThrough
        );
        assert_eq!(
            physical_key_destination(false, true, false, true),
            KeyDestination::Capture,
            "active capture keeps third-party injected/remapped keys"
        );
        assert_eq!(
            physical_key_destination(false, false, true, true),
            KeyDestination::LocalOnly,
            "paused physical mapped keys are reported locally"
        );
        assert!(!observes_mouse_monitor(false, true, true));
        assert!(observes_mouse_monitor(false, true, false));
        assert!(!observes_mouse_monitor(true, false, false));
        assert!(!observes_mouse_monitor(true, false, true));
        assert!(observes_mouse_monitor(false, false, true));

        // Exercise the actual Shared.local monitor queue using the decisions
        // the proc functions take for third-party injected input while paused:
        // neither keyboard nor mouse may enqueue a monitor event.
        let shared = Shared::new();
        let event = WireEvent {
            kind: EV_KEY,
            code: 30,
            value: 1,
        };
        let key_destination = physical_key_destination(false, true, true, true);
        if key_destination == KeyDestination::LocalOnly {
            enqueue_local(&shared, super::WindowsMonitorEvent::Key(event));
        }
        if observes_mouse_monitor(false, true, true) {
            enqueue_local(&shared, super::WindowsMonitorEvent::Pointer);
        }
        assert!(shared.local.pop().is_none());
        assert_eq!(key_destination, KeyDestination::PassThrough);
    }

    #[test]
    fn paused_transitions_merge_into_preheld_at_resume() {
        let shared = Shared::new();
        track_paused_event(&shared, 30, true);
        merge_paused_preheld(&shared);
        assert!(preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            30
        ));
        assert_eq!(shared.paused_pressed[0].load(Ordering::Relaxed), 0);

        let shared = Shared::new();
        track_paused_event(&shared, 31, true);
        track_paused_event(&shared, 31, false);
        merge_paused_preheld(&shared);
        assert!(!preheld_event_passthrough(
            false,
            false,
            false,
            &shared.preheld,
            31
        ));
    }

    #[tokio::test]
    async fn resume_ack_wait_times_out_instead_of_hanging() {
        let shared = Shared::new();
        shared.resume_gate.begin(7);
        shared.resume_token.store(7, Ordering::Release);
        let error = super::await_resume_with(&shared, 7, std::time::Duration::from_millis(5))
            .await
            .expect_err("unclaimed resume token must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(shared.resume_token.load(Ordering::Acquire), 0);
        assert!(shared.paused.load(Ordering::Acquire));
        assert!(shared.resume_gate.aborted(7));
    }

    #[tokio::test]
    async fn claimed_but_unacked_resume_cannot_late_unpause_after_timeout() {
        let shared = Shared::new();
        shared.resume_gate.begin(7);
        // Default token 0 models a hook callback that already claimed token 7
        // but has not committed or acknowledged the resume yet.
        shared.resume_token.store(0, Ordering::Release);
        let error = super::await_resume_with(&shared, 7, std::time::Duration::from_millis(5))
            .await
            .expect_err("claimed but unacked resume must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(shared.paused.load(Ordering::Acquire));
        assert!(shared.resume_gate.aborted(7));
        assert!(
            !shared.resume_gate.try_commit(7),
            "late hook callback must not win after the waiter aborted"
        );
        assert!(shared.paused.load(Ordering::Acquire));
    }

    #[test]
    fn liveness_flags_raw_input_without_matching_mouse_hook() {
        let shared = Shared::new();
        shared.paused.store(false, Ordering::Release);
        for tick in 0..super::HOOK_LIVENESS_SILENT_TICKS {
            shared.raw_input_events.fetch_add(1, Ordering::Relaxed);
            super::check_hook_liveness(&shared);
            // An idle gap between short bursts must preserve the streak.
            super::check_hook_liveness(&shared);
            if tick + 1 < super::HOOK_LIVENESS_SILENT_TICKS {
                assert!(!shared.hook_lost.load(Ordering::Acquire));
            }
        }
        assert!(shared.hook_lost.load(Ordering::Acquire));

        let healthy = Shared::new();
        healthy.paused.store(false, Ordering::Release);
        for _ in 0..super::HOOK_LIVENESS_SILENT_TICKS {
            healthy.raw_input_events.fetch_add(1, Ordering::Relaxed);
            healthy.mouse_hook_events.fetch_add(1, Ordering::Relaxed);
            healthy.raw_keyboard_events.fetch_add(1, Ordering::Relaxed);
            healthy.keyboard_hook_events.fetch_add(1, Ordering::Relaxed);
            super::check_hook_liveness(&healthy);
            super::check_hook_liveness(&healthy);
        }
        assert!(!healthy.hook_lost.load(Ordering::Acquire));
    }

    #[test]
    fn liveness_flags_raw_keyboard_input_without_matching_keyboard_hook() {
        let shared = Shared::new();
        shared.paused.store(false, Ordering::Release);
        for tick in 0..super::HOOK_LIVENESS_SILENT_TICKS {
            // Mouse stays healthy while the keyboard hook silently disappears.
            shared.raw_input_events.fetch_add(1, Ordering::Relaxed);
            shared.mouse_hook_events.fetch_add(1, Ordering::Relaxed);
            shared.raw_keyboard_events.fetch_add(1, Ordering::Relaxed);
            super::check_hook_liveness(&shared);
            super::check_hook_liveness(&shared);
            if tick + 1 < super::HOOK_LIVENESS_SILENT_TICKS {
                assert!(!shared.hook_lost.load(Ordering::Acquire));
            }
        }
        assert!(shared.hook_lost.load(Ordering::Acquire));

        let recovered = Shared::new();
        recovered.paused.store(false, Ordering::Release);
        for _ in 0..super::HOOK_LIVENESS_SILENT_TICKS {
            recovered
                .raw_keyboard_events
                .fetch_add(1, Ordering::Relaxed);
            recovered
                .keyboard_hook_events
                .fetch_add(1, Ordering::Relaxed);
            super::check_hook_liveness(&recovered);
            super::check_hook_liveness(&recovered);
        }
        assert!(!recovered.hook_lost.load(Ordering::Acquire));
    }
}
