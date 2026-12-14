//! Pure conversions between Windows input representations and canonical
//! `evdev` wire events.
//! Everything in this module is platform neutral so the conversion rules can
//! be unit tested on Linux CI. The Win32 backend in [`crate::windows`] only
//! feeds raw callback fields into these functions.

use std::sync::atomic::{AtomicI32, Ordering};

use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::{ScanCode, scan_to_evdev, vk_to_evdev};

use crate::{EV_KEY, EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES};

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
        || (matches!(vk, VK_LSHIFT | VK_RSHIFT) && matches!(scan, 0x02A | 0x036))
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

/// Translate relative pointer movement into `REL_X`/`REL_Y` events, dropping
/// zero axes.
pub fn relative_motion(dx: i32, dy: i32) -> [Option<WireEvent>; 2] {
    [axis_event(REL_X, dx), axis_event(REL_Y, dy)]
}

/// Translate a Raw Input mouse report into relative pointer events.
/// Raw Input may report absolute coordinates (tablets, touchpads in absolute
/// mode). Those cannot be turned into a relative delta without per-device
/// state, so they are ignored; the low-level hook still reports buttons.
pub fn raw_mouse_motion(flags: u16, dx: i32, dy: i32) -> [Option<WireEvent>; 2] {
    if flags & MOUSE_MOVE_ABSOLUTE != 0 {
        return [None, None];
    }
    relative_motion(dx, dy)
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
    (relative * i64::from(ABSOLUTE_MAX) / last) as i32
}

/// Normalize a virtual-desktop pixel point to `MOUSEEVENTF_ABSOLUTE` units.
/// Points outside the desktop are clamped; a degenerate axis maps to zero.
pub fn absolute_normalized(x: i32, y: i32, desktop: VirtualDesktop) -> (i32, i32) {
    (
        normalize_axis(x, desktop.left, desktop.width),
        normalize_axis(y, desktop.top, desktop.height),
    )
}

fn wire_to_pixel(value: i32, origin: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return origin;
    }
    let last = i64::from(extent) - 1;
    let relative =
        i64::from(value.clamp(0, WIRE_ABSOLUTE_MAX)) * last / i64::from(WIRE_ABSOLUTE_MAX);
    (i64::from(origin) + relative).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Map a wire absolute-warp coordinate (`0..=32767`, relative to the sender's
/// workspace) across the local virtual desktop and normalize it for
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn absolute_from_wire(x: i32, y: i32, desktop: VirtualDesktop) -> (i32, i32) {
    absolute_normalized(
        wire_to_pixel(x, desktop.left, desktop.width),
        wire_to_pixel(y, desktop.top, desktop.height),
        desktop,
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
        assert!(is_synthetic_modifier(0x02A, 0xA0));
        assert!(is_synthetic_modifier(0x036, 0xA1));
        assert!(!is_synthetic_modifier(0x02A, 0x10));
    }

    #[test]
    fn key_events_carry_press_and_release_values() {
        assert_eq!(key_event(0x2A, false, 0xA0, true), Some(key(42, 1)));
        assert_eq!(key_event(0x2A, false, 0xA0, false), Some(key(42, 0)));
        assert_eq!(key_event(0xFF, false, 0xFFFF, true), None);
        assert_eq!(key_code(0, false, 0xFFFF), None);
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
    fn raw_mouse_reports_relative_motion_only() {
        assert_eq!(
            raw_mouse_motion(MOUSE_MOVE_RELATIVE, 5, -3),
            [Some(rel(REL_X, 5)), Some(rel(REL_Y, -3))]
        );
        assert_eq!(
            raw_mouse_motion(MOUSE_MOVE_NOCOALESCE, 0, 4),
            [None, Some(rel(REL_Y, 4))]
        );
        assert_eq!(raw_mouse_motion(MOUSE_MOVE_RELATIVE, 0, 0), [None, None]);
        assert_eq!(raw_mouse_motion(MOUSE_MOVE_ABSOLUTE, 10, 10), [None, None]);
        assert_eq!(
            raw_mouse_motion(MOUSE_MOVE_ABSOLUTE | MOUSE_VIRTUAL_DESKTOP, 10, 10),
            [None, None]
        );
        assert_eq!(
            raw_mouse_motion(MOUSE_ATTRIBUTES_CHANGED, 1, 1),
            [Some(rel(REL_X, 1)), Some(rel(REL_Y, 1))]
        );
    }

    #[test]
    fn absolute_normalization_maps_and_clamps() {
        let primary = VirtualDesktop::new(0, 0, 1920, 1080);
        assert_eq!(absolute_normalized(0, 0, primary), (0, 0));
        assert_eq!(absolute_normalized(1919, 1079, primary), (65_535, 65_535));
        assert_eq!(absolute_normalized(960, 540, primary), (32_784, 32_797));
        assert_eq!(absolute_normalized(-100, -100, primary), (0, 0));
        assert_eq!(absolute_normalized(5_000, 5_000, primary), (65_535, 65_535));

        let left_of_primary = VirtualDesktop::new(-1920, -200, 3840, 1280);
        assert_eq!(absolute_normalized(-1920, -200, left_of_primary), (0, 0));
        assert_eq!(
            absolute_normalized(1919, 1079, left_of_primary),
            (65_535, 65_535)
        );
        assert_eq!(absolute_normalized(0, 0, left_of_primary), (32_776, 10_247));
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
