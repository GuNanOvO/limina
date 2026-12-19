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
    VirtualDesktop, WHEEL_DELTA, absolute_from_wire, wheel_delta_from_units,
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

#[cfg(test)]
type SendHook = Box<dyn FnMut(&[INPUT]) -> io::Result<u32>>;

/// Owns the `SendInput` path and the held-key state used for safe cleanup.
pub struct Injector {
    held: HeldInput,
    inputs: Vec<INPUT>,
    wheel_v_remainder: i32,
    wheel_h_remainder: i32,
    #[cfg(test)]
    send_hook: Option<SendHook>,
}

impl Injector {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            held: HeldInput::default(),
            inputs: Vec::with_capacity(32),
            wheel_v_remainder: 0,
            wheel_h_remainder: 0,
            #[cfg(test)]
            send_hook: None,
        })
    }

    #[cfg(test)]
    fn set_send_hook<F>(&mut self, hook: F)
    where
        F: FnMut(&[INPUT]) -> io::Result<u32> + 'static,
    {
        self.send_hook = Some(Box::new(hook));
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
        let mut held = std::mem::take(&mut self.held);
        let result = held.release_all_with(|event| self.apply(std::slice::from_ref(event)));
        self.held = held;
        result
    }

    fn flush(&mut self, pending: &mut Pending) -> io::Result<()> {
        let mut inputs = std::mem::take(&mut self.inputs);
        inputs.clear();
        if pending.dx != 0 || pending.dy != 0 {
            inputs.push(mouse_input(pending.dx, pending.dy, 0, MOUSEEVENTF_MOVE));
        }
        let wheel_v = wheel_delta_from_units(pending.wheel_v, &mut self.wheel_v_remainder);
        if wheel_v != 0 {
            inputs.push(mouse_input(0, 0, wheel_v as u32, MOUSEEVENTF_WHEEL));
        }
        let wheel_h = wheel_delta_from_units(pending.wheel_h, &mut self.wheel_h_remainder);
        if wheel_h != 0 {
            inputs.push(mouse_input(0, 0, wheel_h as u32, MOUSEEVENTF_HWHEEL));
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
        #[cfg(test)]
        let sent = match self.send_hook.as_mut() {
            Some(hook) => hook(inputs)?,
            None => send_input(inputs),
        };
        #[cfg(not(test))]
        let sent = send_input(inputs);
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

fn send_input(inputs: &[INPUT]) -> u32 {
    // SAFETY: `inputs` is a valid contiguous INPUT array of the declared
    // length and SendInput only reads it synchronously.
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        Uipi,
        Partial,
        ClosedChannel,
    }

    type SharedFault = Rc<RefCell<Option<Fault>>>;
    type InputLog = Rc<RefCell<Vec<INPUT>>>;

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

    fn sync() -> WireEvent {
        WireEvent {
            kind: EV_SYN,
            code: 0,
            value: 0,
        }
    }

    fn input_sig(input: &INPUT) -> (u32, u32, u32, u32, u32) {
        // SAFETY: the active union member is selected by `r#type`.
        unsafe {
            match input.r#type {
                INPUT_KEYBOARD => (
                    input.r#type,
                    input.Anonymous.ki.dwFlags,
                    u32::from(input.Anonymous.ki.wScan),
                    u32::from(input.Anonymous.ki.wVk),
                    0,
                ),
                INPUT_MOUSE => (
                    input.r#type,
                    input.Anonymous.mi.dwFlags,
                    input.Anonymous.mi.mouseData,
                    input.Anonymous.mi.dx as u32,
                    input.Anonymous.mi.dy as u32,
                ),
                _ => (input.r#type, 0, 0, 0, 0),
            }
        }
    }

    fn install_hook(injector: &mut Injector, fault: SharedFault) -> InputLog {
        let log: InputLog = Rc::new(RefCell::new(Vec::new()));
        let log_for_hook = Rc::clone(&log);
        injector.set_send_hook(move |inputs| match *fault.borrow() {
            None => {
                log_for_hook.borrow_mut().extend_from_slice(inputs);
                Ok(inputs.len() as u32)
            }
            Some(Fault::Uipi) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "UIPI denied",
            )),
            Some(Fault::ClosedChannel) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injection channel closed",
            )),
            Some(Fault::Partial) => {
                if inputs.len() > 1 {
                    log_for_hook
                        .borrow_mut()
                        .extend_from_slice(&inputs[..inputs.len() - 1]);
                    Ok((inputs.len() - 1) as u32)
                } else {
                    Err(io::Error::other(format!(
                        "SendInput injected 0 of {} events",
                        inputs.len()
                    )))
                }
            }
        });
        log
    }

    #[test]
    fn release_quadrants_clear_after_uipi_partial_and_closed_faults() {
        let cases = [
            ("single key", vec![key(30, 1), sync()], vec![30]),
            (
                "single button",
                vec![key(BTN_LEFT, 1), sync()],
                vec![BTN_LEFT],
            ),
            (
                "key+button",
                vec![key(30, 1), key(BTN_LEFT, 1), sync()],
                vec![30, BTN_LEFT],
            ),
            (
                "drag across disconnect",
                vec![
                    key(30, 1),
                    key(BTN_LEFT, 1),
                    rel(REL_X, 12),
                    rel(REL_Y, -4),
                    sync(),
                ],
                vec![30, BTN_LEFT],
            ),
        ];
        let faults = [
            ("UIPI denied", Fault::Uipi, io::ErrorKind::PermissionDenied),
            ("partial SendInput", Fault::Partial, io::ErrorKind::Other),
            (
                "closed channel",
                Fault::ClosedChannel,
                io::ErrorKind::BrokenPipe,
            ),
        ];

        for (label, presses, codes) in cases {
            for (fault_label, fault_kind, expected_error) in faults {
                let context = format!("{label} / {fault_label}");
                let mut injector = Injector::new().expect("injector");
                let fault: SharedFault = Rc::new(RefCell::new(None));
                let log = install_hook(&mut injector, Rc::clone(&fault));
                injector.apply(&presses).expect("press events");
                *fault.borrow_mut() = Some(fault_kind);

                let error = injector.release_all().expect_err("faulted release");
                assert_eq!(error.kind(), expected_error, "{context}: fault error");

                for code in &codes {
                    let retained = if is_button(*code) {
                        injector.held().buttons().any(|button| button == *code)
                    } else {
                        injector.held().contains_key(*code)
                    };
                    assert!(
                        retained,
                        "{context}: failed release must stay tracked for code {code}"
                    );
                }

                *fault.borrow_mut() = None;
                injector.release_all().expect("retry release");
                assert!(
                    injector.held().keys().next().is_none(),
                    "{context}: stuck key"
                );
                assert!(
                    injector.held().buttons().next().is_none(),
                    "{context}: stuck button"
                );

                let sent = log.borrow();
                for code in &codes {
                    let expected = if is_button(*code) {
                        button_input(*code, false).expect("button release input")
                    } else {
                        key_input(*code, false).expect("key release input")
                    };
                    assert!(
                        sent.iter()
                            .any(|input| input_sig(input) == input_sig(&expected)),
                        "{context}: missing release-to-zero for code {code}"
                    );
                }
            }
        }
    }

    #[test]
    fn partial_send_input_failure_preserves_held_state_for_release() {
        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));
        injector
            .apply(&[key(30, 1), key(BTN_LEFT, 1), sync()])
            .expect("press events");
        *fault.borrow_mut() = Some(Fault::Partial);

        // A flush with motion and wheel entries sends multiple INPUTs, so a
        // short count models a partial SendInput write.
        let error = injector
            .apply(&[
                rel(REL_X, 5),
                rel(REL_Y, -3),
                rel(REL_WHEEL_HI_RES, 120),
                sync(),
            ])
            .expect_err("partial send must be reported");
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(injector.held().contains_key(30));
        assert!(injector.held().buttons().any(|button| button == BTN_LEFT));

        *fault.borrow_mut() = None;
        injector.release_all().expect("release after partial");
        assert!(injector.held().keys().next().is_none());
        assert!(injector.held().buttons().next().is_none());
        let sent = log.borrow();
        for code in [30, BTN_LEFT] {
            let expected = if is_button(code) {
                button_input(code, false).expect("button release input")
            } else {
                key_input(code, false).expect("key release input")
            };
            assert!(
                sent.iter()
                    .any(|input| input_sig(input) == input_sig(&expected))
            );
        }
    }

    fn mouse_wheel_values(log: &[INPUT], flags: u32) -> Vec<i32> {
        log.iter()
            .filter_map(|input| {
                // SAFETY: `r#type` selects the active mouse union member.
                unsafe {
                    (input.r#type == INPUT_MOUSE && input.Anonymous.mi.dwFlags == flags)
                        .then_some(input.Anonymous.mi.mouseData as i32)
                }
            })
            .collect()
    }

    #[test]
    fn touchpad_high_res_wheel_accumulates_to_windows_notches() {
        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));

        for _ in 0..4 {
            injector
                .apply(&[rel(REL_WHEEL_HI_RES, 30), sync()])
                .expect("touchpad frame");
        }
        assert_eq!(mouse_wheel_values(&log.borrow(), MOUSEEVENTF_WHEEL), [120]);

        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));
        for _ in 0..4 {
            injector
                .apply(&[rel(REL_WHEEL_HI_RES, -30), sync()])
                .expect("reverse touchpad frame");
        }
        assert_eq!(mouse_wheel_values(&log.borrow(), MOUSEEVENTF_WHEEL), [-120]);
    }

    #[test]
    fn mixed_high_res_reverse_does_not_emit_phantom_notches() {
        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));
        for delta in [90, 90, -60, 60, 60] {
            injector
                .apply(&[rel(REL_WHEEL_HI_RES, delta), sync()])
                .expect("mixed wheel frame");
        }
        assert_eq!(
            mouse_wheel_values(&log.borrow(), MOUSEEVENTF_WHEEL),
            [120, 120]
        );
    }

    #[test]
    fn horizontal_high_res_wheel_uses_its_own_accumulator() {
        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));
        injector
            .apply(&[rel(REL_WHEEL_HI_RES, 90), sync()])
            .expect("vertical partial frame");
        for _ in 0..4 {
            injector
                .apply(&[rel(REL_HWHEEL_HI_RES, -30), sync()])
                .expect("horizontal frame");
        }
        injector
            .apply(&[rel(REL_WHEEL_HI_RES, 30), sync()])
            .expect("vertical completion frame");

        let sent = log.borrow();
        assert_eq!(mouse_wheel_values(&sent, MOUSEEVENTF_WHEEL), [120]);
        assert_eq!(mouse_wheel_values(&sent, MOUSEEVENTF_HWHEEL), [-120]);
    }

    #[test]
    fn wire_notch_pair_is_not_doubled_and_legacy_notch_is_normalized() {
        let mut injector = Injector::new().expect("injector");
        let fault: SharedFault = Rc::new(RefCell::new(None));
        let log = install_hook(&mut injector, Rc::clone(&fault));
        injector
            .apply(&[rel(REL_WHEEL_HI_RES, 120), rel(REL_WHEEL, 1), sync()])
            .expect("notch pair frame");
        injector
            .apply(&[rel(REL_WHEEL, 1), sync()])
            .expect("legacy notch frame");
        assert_eq!(
            mouse_wheel_values(&log.borrow(), MOUSEEVENTF_WHEEL),
            [120, 120]
        );
    }
}
