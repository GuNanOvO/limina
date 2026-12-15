use std::io;

use limina_proto::InputEvent as WireEvent;
use limina_proto::keymap::{ScanPrefix, evdev_to_scan, evdev_to_vk};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};

use super::hook::INJECT_TAG;
use crate::windows_convert::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, REL_HWHEEL, REL_WHEEL, REL_X, REL_Y,
    VirtualDesktop, WHEEL_DELTA, absolute_from_wire,
};
use crate::{
    EV_ABS, EV_KEY, EV_REL, EV_SYN, HeldInput, InputInjector, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES,
    is_blocked_key, is_button,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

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
                    self.flush(&mut pending)?;
                    if let Some(input) = button_input(event.code, event.value != 0) {
                        self.held.observe(event);
                        self.send(&[input])?;
                    }
                }
                EV_KEY => {
                    self.flush(&mut pending)?;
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
        let mut first_error = None;
        for event in events {
            let held_before = self.held.clone();
            if let Err(err) = self.apply(&[event]) {
                // `apply` records intent before the OS call. Restore that
                // intent on failure so a later release still knows the key
                // may remain pressed.
                self.held = held_before;
                first_error.get_or_insert(err);
            }
        }
        first_error.map_or(Ok(()), Err)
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
