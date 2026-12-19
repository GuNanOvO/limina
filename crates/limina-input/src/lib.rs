//! Platform-neutral input boundaries with a Linux `evdev` backend.
//! The wire protocol carries `evdev` key codes unchanged. Platform adapters
//! implement [`InputCapture`] and [`InputInjector`] (and optionally the
//! [`InputBackend`] factory) while the rest of the engine stays independent
//! of Linux device APIs.

#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;

use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::modifier;

pub mod pointer;
pub mod shortcuts;
pub mod windows_convert;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
/// Used to separate multi-touch packets; never forwarded to the wire.
pub const SYN_MT_REPORT: u16 = 2;
/// Kernel event-ring overflow marker. Capture resynchronises key state instead
/// of forwarding this event.
pub const SYN_DROPPED: u16 = 3;
/// High-resolution vertical wheel delta (120 units per notch in evdev).
pub const REL_WHEEL_HI_RES: u16 = 11;
/// High-resolution horizontal wheel delta.
pub const REL_HWHEEL_HI_RES: u16 = 12;

const BTN_FIRST: u16 = 0x100;
const BTN_LAST: u16 = 0x11f;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;
const KEY_DELETE: u16 = 111;
const KEY_BACKSPACE: u16 = 14;
const KEY_SYSRQ: u16 = 99;
const KEY_POWER: u16 = 116;
const KEY_SLEEP: u16 = 142;
const KEY_WAKEUP: u16 = 143;
const KEY_SUSPEND: u16 = 205;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    Keyboard,
    Pointer,
    /// A pure absolute pointer (touchpad/touchscreen) that can be monitored
    /// for local activity but must not be grabbed as a relative capture
    /// device because evdev capture forwards relative axes only.
    Touchpad,
    Other,
}

impl DeviceClass {
    /// Whether capture may grab devices of this class as relative input
    /// sources. Touchpads stay monitor-only even while their activity
    /// preempts a remote lease.
    pub const fn is_capturable(self) -> bool {
        matches!(self, Self::Keyboard | Self::Pointer)
    }

    /// Whether local monitoring may watch devices of this class.
    pub const fn is_monitorable(self) -> bool {
        !matches!(self, Self::Other)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub class: DeviceClass,
}

/// Tracks keys and buttons currently pressed on the injected side.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HeldInput {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
}

impl HeldInput {
    pub fn observe(&mut self, event: &WireEvent) {
        if event.kind != EV_KEY {
            return;
        }
        let set = if is_button(event.code) {
            &mut self.buttons
        } else {
            &mut self.keys
        };
        if event.value == 0 {
            set.remove(&event.code);
        } else {
            set.insert(event.code);
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.keys.iter().copied()
    }

    pub fn buttons(&self) -> impl Iterator<Item = u16> + '_ {
        self.buttons.iter().copied()
    }

    pub fn contains_key(&self, code: u16) -> bool {
        self.keys.contains(&code)
    }

    /// Apply a release plan through `emit`, retaining any key/button whose
    /// release failed so a later teardown can retry it. This is the shared
    /// four-quadrant safety path used by the Linux and Windows injectors.
    pub fn release_all_with<F>(&mut self, mut emit: F) -> io::Result<()>
    where
        F: FnMut(&WireEvent) -> io::Result<()>,
    {
        if self.keys.is_empty() && self.buttons.is_empty() {
            return Ok(());
        }
        let events = self.release_events();
        let mut first_error = None;
        for event in events {
            let before = self.clone();
            if let Err(err) = emit(&event) {
                *self = before;
                first_error.get_or_insert(err);
            } else {
                self.observe(&event);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn release_events(&self) -> Vec<WireEvent> {
        let mut events = Vec::with_capacity(self.keys.len() + self.buttons.len() + 1);
        let (modifiers, keys): (Vec<_>, Vec<_>) = self
            .keys
            .iter()
            .copied()
            .partition(|code| modifier(*code).is_some());
        for code in keys {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
        for code in self.buttons.iter().copied() {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
        for code in modifiers {
            events.push(WireEvent {
                kind: EV_KEY,
                code,
                value: 0,
            });
        }
        events.push(WireEvent {
            kind: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
        events
    }
}

pub fn is_forwardable(event: &WireEvent) -> bool {
    match event.kind {
        EV_SYN => event.code == SYN_REPORT,
        EV_KEY | EV_REL => true,
        _ => false,
    }
}

pub fn is_button(code: u16) -> bool {
    (BTN_FIRST..=BTN_LAST).contains(&code)
}

/// Wire codes of the three pointer buttons that suppress an edge crossing.
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// Bit mask of the pointer buttons currently held, shared by the Linux
/// `evdev` monitor and the Windows hook so both feed the same node barrier.
pub const POINTER_BUTTON_LEFT: u8 = 1 << 0;
pub const POINTER_BUTTON_RIGHT: u8 = 1 << 1;
pub const POINTER_BUTTON_MIDDLE: u8 = 1 << 2;

/// Bit for one pointer button code, or `None` for keys and auxiliary buttons.
pub const fn pointer_button_bit(code: u16) -> Option<u8> {
    match code {
        BTN_LEFT => Some(POINTER_BUTTON_LEFT),
        BTN_RIGHT => Some(POINTER_BUTTON_RIGHT),
        BTN_MIDDLE => Some(POINTER_BUTTON_MIDDLE),
        _ => None,
    }
}

/// Apply one left/right/middle transition to a held-button mask.
pub fn update_pointer_buttons(mut mask: u8, code: u16, down: bool) -> u8 {
    let Some(bit) = pointer_button_bit(code) else {
        return mask;
    };
    if down {
        mask |= bit;
    } else {
        mask &= !bit;
    }
    mask
}

/// Split one relative evdev event into a pointer displacement. Wheel and
/// auxiliary axes are not displacement and return `None`.
pub const fn relative_pointer_delta(code: u16, value: i32) -> Option<(i32, i32)> {
    match code {
        0 => Some((value, 0)),
        1 => Some((0, value)),
        _ => None,
    }
}

/// Dangerous remote keys that can escape the desktop session or power off
/// the machine. VT switches and Ctrl+Alt+Delete/Backspace are blocked in the
/// Ctrl+Alt combination. Super+L is forwarded so a source can lock a remote
/// desktop; users who want to prevent that can add it to `blocked_shortcuts`.
pub fn is_blocked_key(event: &WireEvent, held: &HeldInput) -> bool {
    if event.kind != EV_KEY || event.value == 0 {
        return false;
    }
    if matches!(
        event.code,
        KEY_SYSRQ | KEY_POWER | KEY_SLEEP | KEY_WAKEUP | KEY_SUSPEND
    ) {
        return true;
    }
    let vt_switch = matches!(event.code, 59..=68 | 87 | 88);
    let ctrl = held.contains_key(KEY_LEFTCTRL) || held.contains_key(KEY_RIGHTCTRL);
    let alt = held.contains_key(KEY_LEFTALT) || held.contains_key(KEY_RIGHTALT);
    ctrl && alt && (vt_switch || matches!(event.code, KEY_DELETE | KEY_BACKSPACE))
}

/// Capture side of an input backend.
#[allow(async_fn_in_trait)]
pub trait InputCapture {
    async fn next_event(&mut self) -> Option<WireEvent>;
    fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>>;
    fn is_paused(&self) -> bool;
    async fn pause(&mut self) -> io::Result<()>;
    async fn resume(&mut self) -> io::Result<()>;
    fn stop(&mut self);
    async fn stop_and_drain(&mut self);
}

/// Injection side of an input backend.
pub trait InputInjector {
    fn apply(&mut self, events: &[WireEvent]) -> io::Result<()>;
    fn release_all(&mut self) -> io::Result<()>;
    fn held(&self) -> &HeldInput;
}

/// Optional factory boundary for platform-specific device discovery and
/// prepared-capture handoff.
#[allow(async_fn_in_trait)]
pub trait InputBackend {
    type Capture: InputCapture;
    type Injector: InputInjector;
    type Prepared;

    fn discover(&self) -> io::Result<Vec<DeviceInfo>>;
    fn prepare(&self, devices: &[DeviceInfo]) -> io::Result<Self::Prepared>;
    async fn start_prepared(&self, prepared: Self::Prepared) -> io::Result<Self::Capture>;
    fn injector(&self) -> io::Result<Self::Injector>;
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{
    Capture, GrabbedDevice, Injector, LinuxBackend, LocalMonitor, LocalMonitorEvent,
    PreparedCapture, classify, discover, from_wire, to_wire,
};

#[cfg(any(test, target_os = "windows", target_os = "macos"))]
pub mod unsupported;

#[cfg(any(test, target_os = "windows"))]
pub mod windows;

#[cfg(any(test, target_os = "macos"))]
pub mod macos;

#[cfg(test)]
mod platform_tests {
    use std::io;

    use crate::InputBackend;

    #[test]
    fn macos_skeleton_reports_unsupported() {
        let backend = crate::macos::MacosBackend;
        assert_eq!(
            backend
                .discover()
                .expect_err("skeleton must not discover")
                .kind(),
            io::ErrorKind::Unsupported
        );
    }
}

#[cfg(test)]
mod pointer_button_tests {
    use super::*;

    #[test]
    fn masks_track_only_left_right_middle() {
        let mut mask = 0;
        mask = update_pointer_buttons(mask, BTN_LEFT, true);
        assert_eq!(mask, POINTER_BUTTON_LEFT);
        mask = update_pointer_buttons(mask, BTN_RIGHT, true);
        mask = update_pointer_buttons(mask, BTN_MIDDLE, true);
        assert_eq!(
            mask,
            POINTER_BUTTON_LEFT | POINTER_BUTTON_RIGHT | POINTER_BUTTON_MIDDLE
        );
        mask = update_pointer_buttons(mask, BTN_LEFT, false);
        assert_eq!(mask, POINTER_BUTTON_RIGHT | POINTER_BUTTON_MIDDLE);
        // Side buttons and keyboard codes never affect edge suppression.
        assert_eq!(update_pointer_buttons(mask, 0x113, true), mask);
        assert_eq!(update_pointer_buttons(mask, 30, true), mask);
        mask = update_pointer_buttons(mask, BTN_RIGHT, false);
        mask = update_pointer_buttons(mask, BTN_MIDDLE, false);
        assert_eq!(mask, 0);
    }

    #[test]
    fn relative_delta_ignores_wheel_and_absolute_events() {
        assert_eq!(relative_pointer_delta(0, 7), Some((7, 0)));
        assert_eq!(relative_pointer_delta(1, -4), Some((0, -4)));
        assert_eq!(relative_pointer_delta(8, 120), None);
        assert_eq!(relative_pointer_delta(11, 120), None);
    }
}

#[cfg(test)]
mod release_matrix_tests {
    use super::*;
    use std::io;

    fn key(code: u16, value: i32) -> WireEvent {
        WireEvent {
            kind: EV_KEY,
            code,
            value,
        }
    }

    fn failed_once(expected: u16) -> impl FnMut(&WireEvent) -> io::Result<()> {
        move |event| {
            if event.code == expected {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "UIPI denied",
                ))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn release_matrix_covers_key_button_both_and_drag_with_retry() {
        for (label, fail_code, presses) in [
            ("key", 30, vec![key(30, 1)]),
            ("button", 0x110, vec![key(0x110, 1)]),
            ("key+button", 30, vec![key(30, 1), key(0x110, 1)]),
            (
                "drag-across-edge",
                30,
                vec![key(30, 1), key(0x110, 1), key(30, 2)],
            ),
        ] {
            let mut held = HeldInput::default();
            for press in presses {
                held.observe(&press);
            }
            let mut attempted = Vec::new();
            let mut fail_once = failed_once(fail_code);
            let error = held
                .release_all_with(|event| {
                    attempted.push((event.code, event.value));
                    fail_once(event)
                })
                .expect_err(label);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(
                held.contains_key(fail_code) || held.buttons().any(|button| button == fail_code),
                "{label}: failed release must remain tracked"
            );
            assert!(
                attempted.iter().any(|(_, value)| *value == 0),
                "{label}: no release event attempted"
            );
            let mut emitted = Vec::new();
            held.release_all_with(|event| {
                emitted.push((event.code, event.value));
                Ok(())
            })
            .expect("retry succeeds");
            assert!(held.keys().next().is_none(), "{label}: stuck key");
            assert!(held.buttons().next().is_none(), "{label}: stuck button");
            assert!(
                emitted.iter().all(|(_, value)| *value == 0),
                "{label}: retry only emits releases"
            );
        }
    }

    #[test]
    fn release_all_with_is_idempotent_when_nothing_is_held() {
        let mut held = HeldInput::default();
        let mut calls = 0;
        held.release_all_with(|_| {
            calls += 1;
            Ok(())
        })
        .expect("empty release");
        assert_eq!(calls, 0);
    }
}
