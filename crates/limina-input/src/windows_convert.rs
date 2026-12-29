//! Pure conversions between Windows input representations and canonical
//! `evdev` wire events.
//! Everything in this module is platform neutral so the conversion rules can
//! be unit tested on Linux CI. The Win32 backend in [`crate::windows`] only
//! feeds raw callback fields into these functions.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::{ScanCode, scan_to_evdev, vk_to_evdev};

use crate::{EV_KEY, EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES};

/// Window used to detect a third-party injection feedback loop.
pub const INJECTION_LOOP_WINDOW: Duration = Duration::from_millis(500);
/// External injected events allowed inside one window before capture fails
/// back to local input. One more trips the guard.
pub const INJECTION_LOOP_THRESHOLD: u32 = 400;

/// Sliding-window rate limiter for external injected input during active
/// capture. Low-rate remappers (PowerToys, AutoHotkey, on-screen keyboards)
/// stay well below the threshold; an injection ping-pong loop trips it and
/// fails capture back to local input.
#[derive(Debug, Clone)]
pub struct InjectionLoopGuard {
    events: VecDeque<Instant>,
}

impl Default for InjectionLoopGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl InjectionLoopGuard {
    pub const fn new() -> Self {
        Self {
            events: VecDeque::new(),
        }
    }

    pub fn reset(&mut self) {
        self.events.clear();
    }

    /// Record one external injected event and return true once more than
    /// [`INJECTION_LOOP_THRESHOLD`] events occurred inside the sliding
    /// [`INJECTION_LOOP_WINDOW`].
    pub fn record(&mut self, now: Instant) -> bool {
        while let Some(oldest) = self.events.front() {
            if now.saturating_duration_since(*oldest) >= INJECTION_LOOP_WINDOW {
                self.events.pop_front();
            } else {
                break;
            }
        }
        self.events.push_back(now);
        self.events.len() as u32 > INJECTION_LOOP_THRESHOLD
    }
}

/// Whether a low-level hook record was injected by something other than
/// Limina. Limina tags every `SendInput` frame with `INJECT_TAG` and those
/// events are always exempt from injection policy and loop counting.
pub const fn is_external_injection(limina_injected: bool, injected_flag: bool) -> bool {
    injected_flag && !limina_injected
}

/// Whether an injected hook event must pass through to the local desktop
/// instead of entering capture. Limina's own tagged injection is never
/// ignored; third-party injection is ignored while paused (software synthesis
/// must not masquerade as local activity) and, with the optional strict
/// policy enabled, during active capture as well.
pub const fn third_party_injection_ignored(
    limina_injected: bool,
    injected_flag: bool,
    paused: bool,
    ignore_third_party_injected: bool,
) -> bool {
    !limina_injected && injected_flag && (paused || ignore_third_party_injected)
}

/// Pointer counterpart of [`third_party_injection_ignored`], shared by the
/// low-level mouse hook (`LLMHF_INJECTED`) and Raw Input (a null device
/// handle). Both call sites must agree so a pointer event left local is never
/// also forwarded to the remote target.
pub const fn third_party_pointer_ignored(
    limina_injected: bool,
    synthetic_pointer: bool,
    paused: bool,
    ignore_third_party_injected: bool,
) -> bool {
    !limina_injected && synthetic_pointer && (paused || ignore_third_party_injected)
}

/// `evdev` relative pointer axes.
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
/// `evdev` wheel axes (one unit per notch).
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;

/// `evdev` mouse button codes.
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const BTN_SIDE: u16 = 0x113;
pub const BTN_EXTRA: u16 = 0x114;

/// Windows virtual keys that collide with other keys' set-1 scan codes.
pub const VK_PAUSE: u16 = 0x13;
pub const VK_SNAPSHOT: u16 = 0x2C;
const KEY_PAUSE: u16 = 119;
const KEY_SYSRQ: u16 = 99;

/// `WM_*` mouse messages produced by the low-level mouse hook.
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_RBUTTONDBLCLK: u32 = 0x0206;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MBUTTONDBLCLK: u32 = 0x0209;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_XBUTTONDBLCLK: u32 = 0x020D;

pub const XBUTTON1: u16 = 1;
pub const XBUTTON2: u16 = 2;

/// Low-level hook flags (`KBDLLHOOKSTRUCT::flags`).
pub const LLKHF_EXTENDED: u32 = 0x01;
pub const LLKHF_LOWER_IL_INJECTED: u32 = 0x02;
pub const LLKHF_INJECTED: u32 = 0x10;

/// Low-level mouse hook flags (`MSLLHOOKSTRUCT::flags`).
pub const LLMHF_INJECTED: u32 = 0x01;
pub const LLMHF_LOWER_IL_INJECTED: u32 = 0x02;

/// Raw Input mouse state flags (`RAWMOUSE::usFlags`).
pub const MOUSE_MOVE_RELATIVE: u16 = 0x00;
pub const MOUSE_MOVE_ABSOLUTE: u16 = 0x01;
pub const MOUSE_VIRTUAL_DESKTOP: u16 = 0x02;
pub const MOUSE_ATTRIBUTES_CHANGED: u16 = 0x04;
pub const MOUSE_MOVE_NOCOALESCE: u16 = 0x08;

/// One notch of a Windows wheel delta.
pub const WHEEL_DELTA: i32 = 120;
/// Wire absolute-warp coordinates span `0..=32767`.
pub const WIRE_ABSOLUTE_MAX: i32 = 32_767;
/// `MOUSEEVENTF_ABSOLUTE` coordinates span `0..=65535`.
pub const ABSOLUTE_MAX: i32 = 65_535;

/// Translate a low-level keyboard hook record to a canonical key event.
/// The set-1 scan code (plus its E0 prefix) is authoritative; the virtual key
/// is only a fallback for keys that have no scan code, such as media keys.
/// `VK_PAUSE` and `VK_SNAPSHOT` are checked first because their scan codes
/// collide with Num Lock and keypad `*` respectively.
pub fn key_code(scan: u8, extended: bool, vk: u16) -> Option<u16> {
    match vk {
        VK_PAUSE => return Some(KEY_PAUSE),
        VK_SNAPSHOT => return Some(KEY_SYSRQ),
        _ => {}
    }
    let scan = if extended {
        ScanCode::extended(scan)
    } else {
        ScanCode::plain(scan)
    };
    scan_to_evdev(scan).or_else(|| vk_to_evdev(vk))
}

const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;

/// Windows synthesizes a left Ctrl for AltGr and a Shift for keypad input.
/// Forwarding those synthetic modifiers makes remote AltGr press Ctrl and
/// leaves a phantom Shift latched, so the hook filters the raw records.
pub fn is_synthetic_modifier(scan: u32, vk: u16) -> bool {
    (vk == VK_LCONTROL && scan == 0x021D)
        || (matches!(vk, VK_LSHIFT | VK_RSHIFT) && matches!(scan, 0x022A | 0x0236))
}

/// Translate a low-level keyboard hook record to a canonical key event.
pub fn key_event(scan: u8, extended: bool, vk: u16, down: bool) -> Option<WireEvent> {
    Some(WireEvent {
        kind: EV_KEY,
        code: key_code(scan, extended, vk)?,
        value: if down { 1 } else { 0 },
    })
}

fn xbutton_code(xbutton: u16) -> Option<u16> {
    match xbutton {
        XBUTTON1 => Some(BTN_SIDE),
        XBUTTON2 => Some(BTN_EXTRA),
        _ => None,
    }
}

/// Translate a `WM_*BUTTON*` message to a canonical mouse button event.
pub fn mouse_button_event(message: u32, xbutton: u16) -> Option<WireEvent> {
    let (code, value) = match message {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => (BTN_LEFT, 1),
        WM_LBUTTONUP => (BTN_LEFT, 0),
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => (BTN_RIGHT, 1),
        WM_RBUTTONUP => (BTN_RIGHT, 0),
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => (BTN_MIDDLE, 1),
        WM_MBUTTONUP => (BTN_MIDDLE, 0),
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => (xbutton_code(xbutton)?, 1),
        WM_XBUTTONUP => (xbutton_code(xbutton)?, 0),
        _ => return None,
    };
    Some(WireEvent {
        kind: EV_KEY,
        code,
        value,
    })
}

/// Relative displacement from one Raw Input mouse report. Absolute reports
/// describe a virtual-desktop position rather than a delta and cannot feed the
/// post-edge push barrier.
pub const fn raw_relative_delta(flags: u16, last_x: i32, last_y: i32) -> Option<(i32, i32)> {
    if flags & MOUSE_MOVE_ABSOLUTE != 0 || (last_x == 0 && last_y == 0) {
        None
    } else {
        Some((last_x, last_y))
    }
}

fn axis_event(code: u16, value: i32) -> Option<WireEvent> {
    (value != 0).then_some(WireEvent {
        kind: EV_REL,
        code,
        value,
    })
}

/// Translate one Windows wheel delta into high-resolution and legacy `evdev`
/// wheel events. Partial notches produce only a high-resolution event.
pub fn wheel_events(delta: i32, horizontal: bool) -> [Option<WireEvent>; 2] {
    if delta == 0 {
        return [None, None];
    }
    let (hi_res, notches) = if horizontal {
        (REL_HWHEEL_HI_RES, REL_HWHEEL)
    } else {
        (REL_WHEEL_HI_RES, REL_WHEEL)
    };
    let notch_delta = delta / WHEEL_DELTA;
    [
        Some(WireEvent {
            kind: EV_REL,
            code: hi_res,
            value: delta,
        }),
        axis_event(notches, notch_delta),
    ]
}

/// Translate one Windows wheel delta while carrying partial notches across
/// callbacks. A precision touchpad can report 30/60 units per event; without
/// the remainder a target that only understands legacy notches never scrolls.
pub fn wheel_events_accumulated(
    delta: i32,
    horizontal: bool,
    remainder: &AtomicI32,
) -> [Option<WireEvent>; 2] {
    if delta == 0 {
        return [None, None];
    }
    let mut current = remainder.load(Ordering::Relaxed);
    let notches = loop {
        let total = i64::from(current) + i64::from(delta);
        let notches = total / i64::from(WHEEL_DELTA);
        let next = (total % i64::from(WHEEL_DELTA)) as i32;
        match remainder.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break notches as i32,
            Err(actual) => current = actual,
        }
    };
    let (hi_res, legacy) = if horizontal {
        (REL_HWHEEL_HI_RES, REL_HWHEEL)
    } else {
        (REL_WHEEL_HI_RES, REL_WHEEL)
    };
    [
        Some(WireEvent {
            kind: EV_REL,
            code: hi_res,
            value: delta,
        }),
        axis_event(legacy, notches),
    ]
}

/// Carry sub-notch wheel units across remote frames and return the whole
/// Windows wheel delta (a multiple of `WHEEL_DELTA`) to inject.
///
/// A precision touchpad reports partial units (for example 30 per frame).
/// Sending each partial delta directly makes applications that treat any
/// nonzero wheel delta as one notch scroll too far, so units accumulate until
/// they complete a notch. Positive and negative units cancel through the same
/// remainder, preventing phantom reverse notches.
pub fn wheel_delta_from_units(units: i32, remainder: &mut i32) -> i32 {
    let total = i64::from(*remainder) + i64::from(units);
    let notches = total / i64::from(WHEEL_DELTA);
    *remainder = (total % i64::from(WHEEL_DELTA)) as i32;
    (notches * i64::from(WHEEL_DELTA)) as i32
}

/// Translate relative pointer movement into `REL_X`/`REL_Y` events, dropping
/// zero axes.
pub fn relative_motion(dx: i32, dy: i32) -> [Option<WireEvent>; 2] {
    [axis_event(REL_X, dx), axis_event(REL_Y, dy)]
}

/// Translate a stateless Raw Input mouse report into relative pointer events.
/// Absolute reports need per-source state; use [`RawAbsoluteTracker`] for
/// those. The low-level hook still reports buttons.
pub fn raw_mouse_motion(flags: u16, dx: i32, dy: i32) -> [Option<WireEvent>; 2] {
    if flags & MOUSE_MOVE_ABSOLUTE != 0 {
        return [None, None];
    }
    relative_motion(dx, dy)
}

/// Maximum pixel delta accepted from one absolute report. Larger jumps are
/// clamped rather than injected as a single cursor teleport.
pub const MAX_ABSOLUTE_DELTA: i32 = 4096;
/// Source-id bit reserved for raw devices without a stable device handle.
/// Such sources share one virtual bucket; a discontinuity only re-baselines
/// because two different null-handle devices cannot be told apart.
pub const NULL_HANDLE_SOURCE_BIT: u64 = 1 << 63;
const RAW_ABSOLUTE_SOURCES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AbsoluteSourceState {
    source: u64,
    x: i32,
    y: i32,
    desktop: VirtualDesktop,
}

/// Per-device absolute-coordinate history for Raw Input mice.
///
/// VM, RDP, touchpad, and tablet devices can report `MOUSE_MOVE_ABSOLUTE`
/// with normalized coordinates instead of relative deltas. Each device keeps
/// its own previous absolute sample so switching devices cannot manufacture a
/// jump. The first sample after a reset, a zero-coordinate reset, or a desktop
/// geometry change only establishes a new baseline; it never emits motion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAbsoluteTracker {
    sources: [Option<AbsoluteSourceState>; RAW_ABSOLUTE_SOURCES],
    next_evict: usize,
}

impl Default for RawAbsoluteTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RawAbsoluteTracker {
    pub fn new() -> Self {
        Self {
            sources: [None; RAW_ABSOLUTE_SOURCES],
            next_evict: 0,
        }
    }

    pub fn reset(&mut self) {
        self.sources = [None; RAW_ABSOLUTE_SOURCES];
        self.next_evict = 0;
    }

    pub fn reset_source(&mut self, source: u64) {
        if let Some(entry) = self
            .sources
            .iter_mut()
            .find(|entry| entry.is_some_and(|entry| entry.source == source))
        {
            *entry = None;
        }
    }

    /// Translate one Raw Input mouse report for `source`. Absolute reports use
    /// `desktop` (the primary monitor or virtual desktop selected by the
    /// report flags); relative reports reset the source's absolute baseline so
    /// a later mode switch does not compute a stale delta.
    pub fn raw_mouse_motion(
        &mut self,
        source: u64,
        flags: u16,
        x: i32,
        y: i32,
        desktop: Option<VirtualDesktop>,
    ) -> [Option<WireEvent>; 2] {
        if flags & MOUSE_MOVE_ABSOLUTE == 0 {
            if x != 0 || y != 0 {
                self.reset_source(source);
            }
            return relative_motion(x, y);
        }
        let Some(desktop) = desktop.filter(|desktop| desktop.width > 1 && desktop.height > 1)
        else {
            self.reset_source(source);
            return [None, None];
        };
        let x = x.clamp(0, ABSOLUTE_MAX);
        let y = y.clamp(0, ABSOLUTE_MAX);
        // A zero-coordinate report marks contact/report reset on tablets and
        // remote sessions. Treat it as a fresh baseline, not a jump to the
        // desktop origin.
        if x == 0 && y == 0 {
            self.reset_source(source);
            return [None, None];
        }
        let state = AbsoluteSourceState {
            source,
            x,
            y,
            desktop,
        };
        let existing = self
            .sources
            .iter()
            .position(|entry| entry.is_some_and(|entry| entry.source == source));
        let Some(index) = existing else {
            let index = self
                .sources
                .iter()
                .position(Option::is_none)
                .unwrap_or_else(|| {
                    let index = self.next_evict;
                    self.next_evict = (self.next_evict + 1) % RAW_ABSOLUTE_SOURCES;
                    index
                });
            self.sources[index] = Some(state);
            return [None, None];
        };
        let Some(previous) = self.sources[index] else {
            self.sources[index] = Some(state);
            return [None, None];
        };
        self.sources[index] = Some(state);
        if previous.desktop != desktop {
            return [None, None];
        }
        let previous_x = raw_axis_to_pixel(previous.x, desktop.width);
        let previous_y = raw_axis_to_pixel(previous.y, desktop.height);
        let current_x = raw_axis_to_pixel(x, desktop.width);
        let current_y = raw_axis_to_pixel(y, desktop.height);
        let raw_dx = current_x - previous_x;
        let raw_dy = current_y - previous_y;
        if source & NULL_HANDLE_SOURCE_BIT != 0
            && (raw_dx.abs() > ambiguous_delta_limit(desktop.width)
                || raw_dy.abs() > ambiguous_delta_limit(desktop.height))
        {
            // A null handle cannot distinguish two interleaved devices. Treat
            // a desktop-implausible discontinuity as a new baseline instead of
            // clamping it into a teleport; the state was already advanced.
            return [None, None];
        }
        let dx = raw_dx.clamp(-MAX_ABSOLUTE_DELTA, MAX_ABSOLUTE_DELTA);
        let dy = raw_dy.clamp(-MAX_ABSOLUTE_DELTA, MAX_ABSOLUTE_DELTA);
        relative_motion(dx, dy)
    }
}

fn raw_axis_to_pixel(value: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let last = i64::from(extent) - 1;
    (i64::from(value.clamp(0, ABSOLUTE_MAX)) * last / i64::from(ABSOLUTE_MAX)) as i32
}

fn ambiguous_delta_limit(extent: i32) -> i32 {
    // A single absolute report covers one pointer frame. One eighth of the
    // desktop is generous for a real flick while still catching a full-screen
    // jump between two indistinguishable null-handle sources.
    (extent / 8).clamp(64, MAX_ABSOLUTE_DELTA)
}

/// Bounding rectangle of the Windows virtual desktop, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktop {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl VirtualDesktop {
    pub const fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }
}

fn normalize_axis(value: i32, origin: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let last = i64::from(extent) - 1;
    let relative = (i64::from(value) - i64::from(origin)).clamp(0, last);
    ((relative * i64::from(ABSOLUTE_MAX) + last / 2) / last) as i32
}

/// Normalize a virtual-desktop pixel point to `MOUSEEVENTF_ABSOLUTE` units.
/// Points outside the desktop are clamped; a degenerate axis maps to zero.
pub fn absolute_normalized(x: i32, y: i32, desktop: VirtualDesktop) -> (i32, i32) {
    (
        normalize_axis(x, desktop.left, desktop.width),
        normalize_axis(y, desktop.top, desktop.height),
    )
}

fn normalize_wire_axis(value: i32) -> i32 {
    let value = i64::from(value.clamp(0, WIRE_ABSOLUTE_MAX));
    let max = i64::from(ABSOLUTE_MAX);
    let wire_max = i64::from(WIRE_ABSOLUTE_MAX);
    ((value * max + wire_max / 2) / wire_max) as i32
}

/// Map a wire absolute-warp coordinate (`0..=32767`, relative to the sender's
/// workspace) across the local virtual desktop and normalize it for
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` in one rounding step.
pub fn absolute_from_wire(x: i32, y: i32, desktop: VirtualDesktop) -> (i32, i32) {
    (
        if desktop.width <= 1 {
            0
        } else {
            normalize_wire_axis(x)
        },
        if desktop.height <= 1 {
            0
        } else {
            normalize_wire_axis(y)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, value: i32) -> WireEvent {
        WireEvent {
            kind: EV_KEY,
            code,
            value,
        }
    }

    fn rel(code: u16, value: i32) -> WireEvent {
        WireEvent {
            kind: EV_REL,
            code,
            value,
        }
    }

    #[test]
    fn modifiers_keep_their_side_specific_codes() {
        assert_eq!(key_code(0x2A, false, 0xA0), Some(42)); // left shift
        assert_eq!(key_code(0x36, false, 0xA1), Some(54)); // right shift
        assert_eq!(key_code(0x1D, false, 0xA2), Some(29)); // left ctrl
        assert_eq!(key_code(0x1D, true, 0xA3), Some(97)); // right ctrl (E0)
        assert_eq!(key_code(0x38, false, 0xA4), Some(56)); // left alt
        assert_eq!(key_code(0x38, true, 0xA5), Some(100)); // right alt (E0)
        assert_eq!(key_code(0x5B, true, 0x5B), Some(125)); // left meta (E0)
        assert_eq!(key_code(0x5C, true, 0x5C), Some(126)); // right meta (E0)
    }

    #[test]
    fn extended_e0_keys_do_not_collide_with_plain_keys() {
        assert_eq!(key_code(0x1C, false, 0x0D), Some(28)); // main enter
        assert_eq!(key_code(0x1C, true, 0x0D), Some(96)); // keypad enter
        assert_eq!(key_code(0x47, false, 0x24), Some(71)); // keypad 7
        assert_eq!(key_code(0x47, true, 0x24), Some(102)); // home
        assert_eq!(key_code(0x48, true, 0x26), Some(103)); // up
        assert_eq!(key_code(0x4B, true, 0x25), Some(105)); // left
        assert_eq!(key_code(0x53, true, 0x2E), Some(111)); // delete
        assert_eq!(key_code(0x35, true, 0x6F), Some(98)); // keypad slash
        assert_eq!(key_code(0x4F, false, 0x61), Some(79)); // keypad 1
    }

    #[test]
    fn pause_and_print_screen_prefer_virtual_keys_over_colliding_scans() {
        assert_eq!(key_code(0x45, false, VK_PAUSE), Some(KEY_PAUSE));
        assert_eq!(key_code(0x45, false, 0x90), Some(69)); // Num Lock
        assert_eq!(key_code(0x37, true, VK_SNAPSHOT), Some(KEY_SYSRQ));
        assert_eq!(key_code(0x37, false, 0x6A), Some(55)); // keypad asterisk
    }

    #[test]
    fn media_keys_fall_back_to_virtual_keys() {
        assert_eq!(key_code(0, false, 0xAD), Some(113)); // mute
        assert_eq!(key_code(0, false, 0xAE), Some(114)); // volume down
        assert_eq!(key_code(0, false, 0xAF), Some(115)); // volume up
        assert_eq!(key_code(0, false, 0xB3), Some(164)); // play/pause
        assert_eq!(key_code(0, false, 0xA6), Some(158)); // browser back
        assert_eq!(key_code(0, false, 0xA7), Some(159)); // browser forward
        assert_eq!(key_code(0, false, 0xAC), Some(172)); // browser home
    }

    #[test]
    fn synthetic_altgr_and_keypad_shift_are_recognized() {
        assert!(is_synthetic_modifier(0x021D, 0xA2));
        assert!(!is_synthetic_modifier(0x01D, 0xA2));
        assert!(is_synthetic_modifier(0x022A, 0xA0));
        assert!(is_synthetic_modifier(0x0236, 0xA1));
        assert!(!is_synthetic_modifier(0x02A, 0xA0));
        assert!(!is_synthetic_modifier(0x036, 0xA1));
        assert!(!is_synthetic_modifier(0x022A, 0x10));
    }

    #[test]
    fn injection_loop_guard_ignores_low_rate_remapping() {
        let start = Instant::now();
        let mut guard = InjectionLoopGuard::new();
        for i in 0..50u64 {
            assert!(
                !guard.record(start + Duration::from_millis(i * 100)),
                "one injected event every 100ms must not trip the guard"
            );
        }
        // A sparse event stream across window boundaries also stays quiet.
        let mut sparse = InjectionLoopGuard::new();
        for i in 0..200u64 {
            assert!(!sparse.record(start + Duration::from_millis(i * 600)));
        }
    }

    #[test]
    fn injection_loop_guard_trips_on_oscillation_but_not_at_threshold() {
        let start = Instant::now();
        let mut guard = InjectionLoopGuard::new();
        for i in 0..INJECTION_LOOP_THRESHOLD {
            assert!(
                !guard.record(start + Duration::from_millis(u64::from(i))),
                "threshold events inside one window are allowed"
            );
        }
        assert!(
            guard.record(start + Duration::from_millis(u64::from(INJECTION_LOOP_THRESHOLD))),
            "the event above the threshold trips the guard"
        );

        // A window that expires drops the previous count.
        let mut guard = InjectionLoopGuard::new();
        for i in 0..INJECTION_LOOP_THRESHOLD {
            assert!(!guard.record(start + Duration::from_millis(u64::from(i))));
        }
        assert!(
            !guard.record(start + INJECTION_LOOP_WINDOW),
            "a fresh window starts after 500ms"
        );

        // The window slides: events from the previous fixed window still
        // count until they are individually older than 500ms.
        let mut sliding = InjectionLoopGuard::new();
        for _ in 0..200 {
            assert!(!sliding.record(start));
        }
        for _ in 0..200 {
            assert!(!sliding.record(start + Duration::from_millis(400)));
        }
        assert!(sliding.record(start + Duration::from_millis(450)));

        // Resume resets the guard for the next capture period.
        let mut guard = InjectionLoopGuard::new();
        for i in 0..=INJECTION_LOOP_THRESHOLD {
            guard.record(start + Duration::from_millis(u64::from(i)));
        }
        guard.reset();
        assert!(!guard.record(start + INJECTION_LOOP_WINDOW));
    }

    #[test]
    fn third_party_injection_is_ignored_only_when_paused_or_strict() {
        assert!(!third_party_injection_ignored(false, true, false, false));
        assert!(third_party_injection_ignored(false, true, false, true));
        assert!(third_party_injection_ignored(false, true, true, false));
        assert!(third_party_injection_ignored(false, true, true, true));
        assert!(!third_party_injection_ignored(false, false, false, true));
        assert!(!third_party_injection_ignored(false, false, true, true));
    }

    #[test]
    fn limina_injection_tag_is_always_exempt() {
        for paused in [false, true] {
            for strict in [false, true] {
                assert!(!is_external_injection(true, true));
                assert!(!third_party_injection_ignored(true, true, paused, strict));
                assert!(!third_party_pointer_ignored(true, true, paused, strict));
            }
        }
        assert!(is_external_injection(false, true));
        assert!(!is_external_injection(false, false));
    }

    #[test]
    fn mouse_hook_and_raw_pointer_passthrough_agree() {
        for limina in [false, true] {
            for marker in [false, true] {
                for paused in [false, true] {
                    for strict in [false, true] {
                        assert_eq!(
                            third_party_injection_ignored(limina, marker, paused, strict),
                            third_party_pointer_ignored(limina, marker, paused, strict),
                            "mouse and Raw Input must agree for limina={limina} \
                             marker={marker} paused={paused} strict={strict}"
                        );
                    }
                }
            }
        }
        assert!(third_party_pointer_ignored(false, true, false, true));
        assert!(!third_party_pointer_ignored(false, true, false, false));
    }

    #[test]
    fn key_events_carry_press_and_release_values() {
        assert_eq!(key_event(0x2A, false, 0xA0, true), Some(key(42, 1)));
        assert_eq!(key_event(0x2A, false, 0xA0, false), Some(key(42, 0)));
        assert_eq!(key_event(0xFF, false, 0xFFFF, true), None);
        assert_eq!(key_code(0, false, 0xFFFF), None);
    }

    #[test]
    fn dead_key_and_altgr_capture_records_keep_physical_boundaries() {
        // US-International dead keys arrive with ordinary set-1 scan codes.
        // Press and release must map to the same physical evdev key so the
        // remote target layout owns dead-key composition.
        assert_eq!(key_event(0x28, false, 0xDE, true), Some(key(40, 1)));
        assert_eq!(key_event(0x28, false, 0xDE, false), Some(key(40, 0)));
        assert_eq!(key_event(0x29, false, 0xC0, true), Some(key(41, 1)));
        assert_eq!(key_event(0x29, false, 0xC0, false), Some(key(41, 0)));
        assert_eq!(key_event(0x56, false, 0xE2, true), Some(key(86, 1)));

        // AltGr's synthetic left Ctrl is filtered, while the real right Alt
        // reaches the target as a physical modifier for layout/IME handling.
        assert!(is_synthetic_modifier(0x021D, 0xA2));
        assert_eq!(key_event(0x38, true, 0xA5, true), Some(key(100, 1)));
        assert_eq!(key_event(0x38, true, 0xA5, false), Some(key(100, 0)));
        assert_eq!(key_event(0x5D, true, 0x5D, true), Some(key(127, 1)));
    }

    #[test]
    fn altgr_synthetic_modifiers_are_filtered_and_right_alt_maps_physically() {
        for (scan, vk) in [
            (0x021D, 0xA2), // AltGr synthetic left Ctrl
            (0x022A, 0xA0), // keypad synthetic left Shift
            (0x022A, 0xA1),
            (0x0236, 0xA0),
            (0x0236, 0xA1),
        ] {
            assert!(is_synthetic_modifier(scan, vk), "{scan:#06x}/{vk:#04x}");
        }
        assert!(!is_synthetic_modifier(0x001D, 0xA2), "physical left Ctrl");
        assert!(!is_synthetic_modifier(0x002A, 0xA0), "physical left Shift");
        assert!(!is_synthetic_modifier(0x0036, 0xA1), "physical right Shift");
        assert!(!is_synthetic_modifier(0x0038, 0xA5), "physical right Alt");
        assert_eq!(key_code(0x38, true, 0xA5), Some(100));
        assert_eq!(key_event(0x38, true, 0xA5, true), Some(key(100, 1)));
        assert_eq!(key_event(0x38, true, 0xA5, false), Some(key(100, 0)));
    }

    #[test]
    fn chinese_ime_capslock_and_altgr_keep_physical_boundaries() {
        // Microsoft Pinyin/Rime toggle on Caps Lock. Conversion must deliver
        // the physical key on press and release without inventing modifiers or
        // extra key events. Auto-repeat tagging stays in the capture hook.
        assert_eq!(key_code(0x3A, false, 0x14), Some(58));
        assert_eq!(key_event(0x3A, false, 0x14, true), Some(key(58, 1)));
        assert_eq!(key_event(0x3A, false, 0x14, true), Some(key(58, 1)));
        assert_eq!(key_event(0x3A, false, 0x14, false), Some(key(58, 0)));

        // AltGr on a European layout is physical right Alt plus a key. The
        // synthetic left Ctrl Windows adds is filtered before mapping, so the
        // target IME sees only the physical right Alt and the letter.
        assert!(is_synthetic_modifier(0x021D, 0xA2));
        assert_eq!(key_event(0x38, true, 0xA5, true), Some(key(100, 1)));
        assert_eq!(key_event(0x10, false, 0x51, true), Some(key(16, 1)));
        assert_eq!(key_event(0x10, false, 0x51, false), Some(key(16, 0)));
        assert_eq!(key_event(0x38, true, 0xA5, false), Some(key(100, 0)));
    }

    #[test]
    fn raw_relative_delta_rejects_absolute_and_empty_reports() {
        assert_eq!(raw_relative_delta(0, 4, -9), Some((4, -9)));
        assert_eq!(
            raw_relative_delta(MOUSE_MOVE_ABSOLUTE, 4, -9),
            None,
            "absolute virtual-desktop coordinates are not displacement"
        );
        assert_eq!(raw_relative_delta(0, 0, 0), None);
    }

    #[test]
    fn mouse_buttons_map_to_evdev_buttons() {
        assert_eq!(
            mouse_button_event(WM_LBUTTONDOWN, 0),
            Some(key(BTN_LEFT, 1))
        );
        assert_eq!(mouse_button_event(WM_LBUTTONUP, 0), Some(key(BTN_LEFT, 0)));
        assert_eq!(
            mouse_button_event(WM_LBUTTONDBLCLK, 0),
            Some(key(BTN_LEFT, 1))
        );
        assert_eq!(
            mouse_button_event(WM_RBUTTONDOWN, 0),
            Some(key(BTN_RIGHT, 1))
        );
        assert_eq!(mouse_button_event(WM_RBUTTONUP, 0), Some(key(BTN_RIGHT, 0)));
        assert_eq!(
            mouse_button_event(WM_MBUTTONDOWN, 0),
            Some(key(BTN_MIDDLE, 1))
        );
        assert_eq!(
            mouse_button_event(WM_MBUTTONUP, 0),
            Some(key(BTN_MIDDLE, 0))
        );
        assert_eq!(
            mouse_button_event(WM_XBUTTONDOWN, XBUTTON1),
            Some(key(BTN_SIDE, 1))
        );
        assert_eq!(
            mouse_button_event(WM_XBUTTONDOWN, XBUTTON2),
            Some(key(BTN_EXTRA, 1))
        );
        assert_eq!(
            mouse_button_event(WM_XBUTTONUP, XBUTTON2),
            Some(key(BTN_EXTRA, 0))
        );
        assert_eq!(mouse_button_event(WM_XBUTTONDOWN, 9), None);
        assert_eq!(mouse_button_event(WM_MOUSEMOVE, 0), None);
        assert_eq!(mouse_button_event(0x1234, 0), None);
    }

    #[test]
    fn wheel_deltas_map_to_high_resolution_and_notches() {
        assert_eq!(
            wheel_events(120, false),
            [Some(rel(REL_WHEEL_HI_RES, 120)), Some(rel(REL_WHEEL, 1))]
        );
        assert_eq!(
            wheel_events(-240, false),
            [Some(rel(REL_WHEEL_HI_RES, -240)), Some(rel(REL_WHEEL, -2))]
        );
        assert_eq!(
            wheel_events(60, false),
            [Some(rel(REL_WHEEL_HI_RES, 60)), None]
        );
        assert_eq!(wheel_events(0, false), [None, None]);
        assert_eq!(
            wheel_events(-120, true),
            [
                Some(rel(REL_HWHEEL_HI_RES, -120)),
                Some(rel(REL_HWHEEL, -1))
            ]
        );
    }

    #[test]
    fn wheel_remainders_produce_legacy_notches_across_events() {
        let remainder = AtomicI32::new(0);
        assert_eq!(
            wheel_events_accumulated(60, false, &remainder),
            [Some(rel(REL_WHEEL_HI_RES, 60)), None]
        );
        assert_eq!(
            wheel_events_accumulated(60, false, &remainder),
            [Some(rel(REL_WHEEL_HI_RES, 60)), Some(rel(REL_WHEEL, 1))]
        );
        assert_eq!(remainder.load(Ordering::Relaxed), 0);
        assert_eq!(
            wheel_events_accumulated(-60, true, &remainder),
            [Some(rel(REL_HWHEEL_HI_RES, -60)), None]
        );
        assert_eq!(
            wheel_events_accumulated(-60, true, &remainder),
            [Some(rel(REL_HWHEEL_HI_RES, -60)), Some(rel(REL_HWHEEL, -1))]
        );
    }

    #[test]
    fn wheel_matrix_preserves_quadrants_without_loss_or_duplication() {
        // Precision-touchpad partial deltas accumulate to exactly one legacy
        // notch and leave no hidden remainder behind.
        let vertical = AtomicI32::new(0);
        let mut legacy = 0;
        for _ in 0..4 {
            if let Some(event) = wheel_events_accumulated(30, false, &vertical)[1] {
                legacy += event.value;
            }
        }
        assert_eq!(legacy, 1);
        assert_eq!(vertical.load(Ordering::Relaxed), 0);

        // A traditional wheel notch is represented once on both wire axes.
        let notch = wheel_events(120, false);
        assert_eq!(notch[0].unwrap().code, REL_WHEEL_HI_RES);
        assert_eq!(notch[1].unwrap().value, 1);
        assert_eq!(wheel_events(-240, false)[1].unwrap().value, -2);

        // High-resolution reverse input must not grow a phantom notch.
        let reverse = AtomicI32::new(0);
        let mut reverse_notches = 0;
        for _ in 0..4 {
            let events = wheel_events_accumulated(-30, false, &reverse);
            assert_eq!(events[0].unwrap().value, -30);
            if let Some(event) = events[1] {
                reverse_notches += event.value;
            }
        }
        assert_eq!(reverse_notches, -1);
        assert_eq!(reverse.load(Ordering::Relaxed), 0);

        // Horizontal precision input keeps its own accumulator and sign.
        let horizontal = AtomicI32::new(0);
        let mut horizontal_notches = 0;
        for delta in [-40, -40, -40, 40, 40, 40] {
            if let Some(event) = wheel_events_accumulated(delta, true, &horizontal)[1] {
                assert_eq!(event.code, REL_HWHEEL);
                horizontal_notches += event.value;
            }
        }
        assert_eq!(horizontal_notches, 0);
        assert_eq!(horizontal.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn wheel_units_accumulate_across_frames_into_windows_notches() {
        let mut vertical = 0;
        let touchpad: Vec<i32> = (0..4)
            .map(|_| wheel_delta_from_units(30, &mut vertical))
            .collect();
        assert_eq!(touchpad, [0, 0, 0, 120]);
        assert_eq!(vertical, 0);

        let mut reverse = 0;
        let reverse_touchpad: Vec<i32> = (0..4)
            .map(|_| wheel_delta_from_units(-30, &mut reverse))
            .collect();
        assert_eq!(reverse_touchpad, [0, 0, 0, -120]);
        assert_eq!(reverse, 0);

        let mut mixed = 0;
        assert_eq!(wheel_delta_from_units(90, &mut mixed), 0);
        assert_eq!(wheel_delta_from_units(90, &mut mixed), 120);
        assert_eq!(wheel_delta_from_units(-60, &mut mixed), 0);
        assert_eq!(mixed, 0, "net one notch must not leave a phantom reverse");

        let mut horizontal = 0;
        let horizontal_touchpad: Vec<i32> = (0..4)
            .map(|_| wheel_delta_from_units(-30, &mut horizontal))
            .collect();
        assert_eq!(horizontal_touchpad, [0, 0, 0, -120]);
        assert_eq!(horizontal, 0);

        // A legacy notch is 120 units and must never be amplified.
        let mut legacy = 0;
        assert_eq!(wheel_delta_from_units(120, &mut legacy), 120);
        assert_eq!(legacy, 0);
    }

    #[test]
    fn raw_mouse_relative_reports_keep_their_deltas() {
        assert_eq!(
            raw_mouse_motion(MOUSE_MOVE_RELATIVE, 5, -3),
            [Some(rel(REL_X, 5)), Some(rel(REL_Y, -3))]
        );
        assert_eq!(
            raw_mouse_motion(MOUSE_MOVE_NOCOALESCE, 0, 4),
            [None, Some(rel(REL_Y, 4))]
        );
        assert_eq!(raw_mouse_motion(MOUSE_MOVE_RELATIVE, 0, 0), [None, None]);
        assert_eq!(
            raw_mouse_motion(MOUSE_ATTRIBUTES_CHANGED, 1, 1),
            [Some(rel(REL_X, 1)), Some(rel(REL_Y, 1))]
        );
    }

    #[test]
    fn absolute_mouse_tracks_sources_deltas_and_clamps_jumps() {
        let desktop = VirtualDesktop::new(0, 0, 65_536, 65_536);
        let mut tracker = RawAbsoluteTracker::new();
        // First sample is a baseline only; switching sources never shares it.
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 1000, 2000, Some(desktop)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(2, MOUSE_MOVE_ABSOLUTE, 30000, 30000, Some(desktop)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 1010, 1990, Some(desktop)),
            [Some(rel(REL_X, 10)), Some(rel(REL_Y, -10))]
        );
        assert_eq!(
            tracker.raw_mouse_motion(2, MOUSE_MOVE_ABSOLUTE, 30020, 30000, Some(desktop)),
            [Some(rel(REL_X, 20)), None]
        );
        // A large discontinuity is clamped, not injected as a teleport.
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 65535, 65535, Some(desktop)),
            [
                Some(rel(REL_X, MAX_ABSOLUTE_DELTA)),
                Some(rel(REL_Y, MAX_ABSOLUTE_DELTA))
            ]
        );
    }

    #[test]
    fn absolute_mouse_ignores_first_sample_zero_reset_and_mode_switch() {
        let desktop = VirtualDesktop::new(0, 0, 1920, 1080);
        let mut tracker = RawAbsoluteTracker::new();
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 32768, 32768, Some(desktop)),
            [None, None]
        );
        // A zero-coordinate report resets the baseline instead of jumping.
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 0, 0, Some(desktop)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 32768, 32768, Some(desktop)),
            [None, None]
        );
        // A zero-motion relative report (for example a button-only report on
        // an absolute device) must not discard the absolute baseline.
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_RELATIVE, 0, 0, None),
            [None, None]
        );
        let moved = tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 33096, 33096, Some(desktop));
        assert_ne!(moved, [None, None]);
        // Actual relative motion switches modes and drops absolute history.
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_RELATIVE, 4, 0, None),
            [Some(rel(REL_X, 4)), None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(1, MOUSE_MOVE_ABSOLUTE, 32768, 32768, Some(desktop)),
            [None, None]
        );
        // A desktop geometry change establishes a fresh baseline.
        let virtual_desktop = VirtualDesktop::new(-1920, -200, 3840, 1280);
        assert_eq!(
            tracker.raw_mouse_motion(
                1,
                MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP,
                32768,
                32768,
                Some(virtual_desktop)
            ),
            [None, None]
        );
        let moved = tracker.raw_mouse_motion(
            1,
            MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP,
            49152,
            32768,
            Some(virtual_desktop),
        );
        assert_eq!(moved[0], Some(rel(REL_X, 960)));
        assert_eq!(moved[1], None);
    }

    #[test]
    fn ambiguous_null_source_rebaselines_large_jumps_without_motion() {
        let desktop = VirtualDesktop::new(0, 0, 1920, 1080);
        let source = NULL_HANDLE_SOURCE_BIT;
        let mut tracker = RawAbsoluteTracker::new();
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 1000, 1000, Some(desktop)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 60000, 1000, Some(desktop)),
            [None, None]
        );
        // The discontinuity became the new baseline; a nearby next sample is
        // relative motion again instead of an interleaved-source teleport.
        let moved =
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 60200, 1000, Some(desktop));
        assert_eq!(moved[0], Some(rel(REL_X, 6)));
        assert_eq!(moved[1], None);

        let desktop = VirtualDesktop::new(0, 0, 3840, 2160);
        let mut tracker = RawAbsoluteTracker::new();
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 1000, 1000, Some(desktop)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 60000, 1000, Some(desktop)),
            [None, None]
        );

        // A null-handle mode switch must reuse/reset the same bucket rather
        // than resurrect a stale absolute baseline.
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_RELATIVE, 4, 0, None),
            [Some(rel(REL_X, 4)), None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(source, MOUSE_MOVE_ABSOLUTE, 60100, 1000, Some(desktop)),
            [None, None]
        );
    }

    #[test]
    fn absolute_mouse_maps_virtual_desktop_width_and_ignores_bad_geometry() {
        let desktop = VirtualDesktop::new(-1920, -200, 3840, 1280);
        let mut tracker = RawAbsoluteTracker::new();
        assert_eq!(
            tracker.raw_mouse_motion(
                7,
                MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP,
                1000,
                2000,
                Some(desktop)
            ),
            [None, None]
        );
        let expected_dx =
            raw_axis_to_pixel(5000, desktop.width) - raw_axis_to_pixel(1000, desktop.width);
        let expected_dy =
            raw_axis_to_pixel(6000, desktop.height) - raw_axis_to_pixel(2000, desktop.height);
        assert_eq!(
            tracker.raw_mouse_motion(
                7,
                MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP,
                5000,
                6000,
                Some(desktop)
            ),
            [
                axis_event(REL_X, expected_dx),
                axis_event(REL_Y, expected_dy)
            ]
        );
        let degenerate = VirtualDesktop::new(0, 0, 1, 0);
        assert_eq!(
            tracker.raw_mouse_motion(7, MOUSE_MOVE_ABSOLUTE, 1000, 2000, Some(degenerate)),
            [None, None]
        );
        assert_eq!(
            tracker.raw_mouse_motion(7, MOUSE_MOVE_ABSOLUTE, 1000, 2000, None),
            [None, None]
        );
    }

    #[test]
    fn absolute_normalization_maps_and_clamps() {
        let primary = VirtualDesktop::new(0, 0, 1920, 1080);
        assert_eq!(absolute_normalized(0, 0, primary), (0, 0));
        assert_eq!(absolute_normalized(1919, 1079, primary), (65_535, 65_535));
        assert_eq!(absolute_normalized(960, 540, primary), (32_785, 32_798));
        assert_eq!(absolute_normalized(-100, -100, primary), (0, 0));
        assert_eq!(absolute_normalized(5_000, 5_000, primary), (65_535, 65_535));

        let left_of_primary = VirtualDesktop::new(-1920, -200, 3840, 1280);
        assert_eq!(absolute_normalized(-1920, -200, left_of_primary), (0, 0));
        assert_eq!(
            absolute_normalized(1919, 1079, left_of_primary),
            (65_535, 65_535)
        );
        assert_eq!(absolute_normalized(0, 0, left_of_primary), (32_776, 10_248));
    }

    #[test]
    fn normalize_axis_round_trips_with_integer_rounding() {
        let pixel_at = |normalized: i32, extent: i32| -> i32 {
            if extent <= 1 {
                return 0;
            }
            let last = i64::from(extent) - 1;
            ((i64::from(normalized) * last + i64::from(ABSOLUTE_MAX) / 2) / i64::from(ABSOLUTE_MAX))
                as i32
        };
        for extent in [2, 3, 17, 1080, 1440, 1920, 2160, 2560, 3840, 4096, 65_536] {
            let last = extent - 1;
            for relative in [0, 1, last / 3, last / 2, last - 1, last] {
                let normalized = normalize_axis(relative, 0, extent);
                let pixel = pixel_at(normalized, extent);
                assert_eq!(
                    pixel, relative,
                    "extent={extent} relative={relative} normalized={normalized}"
                );
            }
            if last <= 4096 {
                for relative in 0..=last {
                    let normalized = normalize_axis(relative, 0, extent);
                    assert_eq!(
                        pixel_at(normalized, extent),
                        relative,
                        "extent={extent} relative={relative}"
                    );
                }
            }
        }
    }

    #[test]
    fn degenerate_desktop_axes_normalize_to_zero() {
        let degenerate = VirtualDesktop::new(10, 20, 1, 0);
        assert_eq!(absolute_normalized(10, 20, degenerate), (0, 0));
        assert_eq!(absolute_normalized(i32::MIN, i32::MAX, degenerate), (0, 0));
        let negative = VirtualDesktop::new(0, 0, -100, -100);
        assert_eq!(absolute_normalized(50, 50, negative), (0, 0));
    }

    #[test]
    fn wire_absolute_coordinates_span_the_virtual_desktop() {
        let desktop = VirtualDesktop::new(0, 0, 1920, 1080);
        assert_eq!(absolute_from_wire(0, 0, desktop), (0, 0));
        assert_eq!(
            absolute_from_wire(32_767, 32_767, desktop),
            (65_535, 65_535)
        );
        assert_eq!(absolute_from_wire(-5, i32::MAX, desktop), (0, 65_535));

        let left_of_primary = VirtualDesktop::new(-1920, -200, 3840, 1280);
        assert_eq!(absolute_from_wire(0, 0, left_of_primary), (0, 0));
        assert_eq!(
            absolute_from_wire(WIRE_ABSOLUTE_MAX, WIRE_ABSOLUTE_MAX, left_of_primary),
            (65_535, 65_535)
        );
        let (x, y) = absolute_from_wire(16_384, 16_384, left_of_primary);
        assert!((32_000..33_600).contains(&x));
        assert!((32_000..33_600).contains(&y));
    }
}
