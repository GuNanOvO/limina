//! Pure Linux multi-touch touchpad translation.
//!
//! Translates absolute multi-touch contact updates into standard relative
//! pointer motion, high-resolution wheel events, tap-to-click, tap-and-drag,
//! and physical clickpad buttons. All geometry is normalized to micrometers
//! using each axis' `resolution` in units per millimetre, with a 40 units/mm
//! fallback when the driver omits it.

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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::windows_convert::{REL_X, REL_Y};
use crate::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_SYN, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES,
    SYN_DROPPED, SYN_REPORT,
};
use limina_proto::InputEvent;

/// Fallback axis resolution when the kernel driver reports none.
pub const DEFAULT_UNITS_PER_MM: i32 = 40;
/// Maximum duration of a tap.
pub const TAP_MAX_DURATION_MS: u64 = 200;
/// Maximum travel of a tap, in micrometres (2.5 mm).
pub const TAP_MAX_MOVE_UM: i64 = 2_500;
/// Window after a single-finger tap in which a second contact may drag.
pub const DRAG_WINDOW_MS: u64 = 200;
/// Touchpad suppression window after a physical key press.
pub const TYPING_SUPPRESSION_MS: u64 = 250;
/// Contact diameter above which a touch is treated as a palm.
pub const PALM_TOUCH_MAJOR_UM: i64 = 15_000;
/// High-resolution wheel units per millimetre of two-finger travel.
pub const SCROLL_UNITS_PER_MM: i64 = 60;
/// Micro-pixels generated per micrometre of one-finger travel (4 px/mm).
pub const PIXELS_PER_MM_MICRO_PER_UM: i64 = 4_000;

const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BTN_FORWARD: u16 = 0x115;
const BTN_BACK: u16 = 0x116;
const BTN_TASK: u16 = 0x117;
const BTN_TOOL_FINGER: u16 = 0x145;
const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
const BTN_TOOL_TRIPLETAP: u16 = 0x14e;
const BTN_TOOL_QUINTTAP: u16 = 0x148;
const BTN_TOUCH: u16 = 0x14a;
const BTN_TOOL_QUADTAP: u16 = 0x14f;
const MAX_SLOT: i32 = 31;
const MICRO: i128 = 1_000_000;
const SPEED_BASE_UM_PER_MS: i64 = 200;
const SPEED_RANGE_UM_PER_MS: i64 = 2800;
const SPEED_MAX_GAIN_PERMILLE: i64 = 300;

/// Absolute axis calibration reported by the evdev device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsInfo {
    pub min: i32,
    pub max: i32,
    pub resolution: i32,
}

impl AbsInfo {
    pub const fn new(min: i32, max: i32, resolution: i32) -> Self {
        Self {
            min,
            max,
            resolution,
        }
    }

    /// Driver resolution in units per millimetre, or the 40 units/mm fallback.
    pub const fn units_per_mm(&self) -> i32 {
        if self.resolution > 0 {
            self.resolution
        } else {
            DEFAULT_UNITS_PER_MM
        }
    }

    fn to_micrometers(self, raw: i32) -> i64 {
        let units = i64::from(self.units_per_mm());
        (i64::from(raw) - i64::from(self.min)).saturating_mul(1000) / units
    }
}

/// User-configurable touchpad gestures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchpadConfig {
    pub tap_to_click: bool,
    pub natural_scroll: bool,
}

impl Default for TouchpadConfig {
    fn default() -> Self {
        Self {
            tap_to_click: true,
            natural_scroll: false,
        }
    }
}

#[derive(Debug, Clone)]
struct Contact {
    tracking_id: i32,
    x_raw: i32,
    y_raw: i32,
    has_pos: bool,
    prev_x_um: Option<i64>,
    prev_y_um: Option<i64>,
    start_x_um: i64,
    start_y_um: i64,
    touch_major: i32,
    move_sq_um2: i128,
}

/// Stateful multi-touch translator for one touchpad device.
#[derive(Debug)]
pub struct TouchpadTranslator {
    x_info: AbsInfo,
    y_info: AbsInfo,
    config: TouchpadConfig,
    typing_ms: Arc<AtomicU64>,
    /// Traditional touchpads expose dedicated physical right/middle buttons and
    /// pass physical button events through unchanged; clickpads report only
    /// `BTN_LEFT` and map it by finger count.
    physical_buttons: bool,
    contacts: BTreeMap<u8, Contact>,
    current_slot: u8,
    physical_button: Option<u16>,
    tool_finger: bool,
    tool_doubletap: bool,
    tool_tripletap: bool,
    motion_acc_x: i64,
    motion_acc_y: i64,
    scroll_v_rem: i128,
    scroll_h_rem: i128,
    last_motion_ms: Option<u64>,
    gesture_start_ms: Option<u64>,
    gesture_fingers_max: u8,
    gesture_move_sq: i128,
    tap_cancelled: bool,
    dragging: bool,
    drag_arm_until_ms: Option<u64>,
    held_buttons: BTreeSet<u16>,
    drop_until_sync: bool,
}

impl TouchpadTranslator {
    pub fn new(
        x_info: AbsInfo,
        y_info: AbsInfo,
        config: TouchpadConfig,
        typing_ms: Arc<AtomicU64>,
        physical_buttons: bool,
    ) -> Self {
        Self {
            x_info,
            y_info,
            config,
            typing_ms,
            physical_buttons,
            contacts: BTreeMap::new(),
            current_slot: 0,
            physical_button: None,
            tool_finger: false,
            tool_doubletap: false,
            tool_tripletap: false,
            motion_acc_x: 0,
            motion_acc_y: 0,
            scroll_v_rem: 0,
            scroll_h_rem: 0,
            last_motion_ms: None,
            gesture_start_ms: None,
            gesture_fingers_max: 0,
            gesture_move_sq: 0,
            tap_cancelled: false,
            dragging: false,
            drag_arm_until_ms: None,
            held_buttons: BTreeSet::new(),
            drop_until_sync: false,
        }
    }

    pub fn config(&self) -> TouchpadConfig {
        self.config
    }

    pub fn set_config(&mut self, config: TouchpadConfig) {
        self.config = config;
    }

    /// Drop all contact, gesture, button, and accumulator state.
    ///
    /// Held translated buttons are cleared without emitting releases; callers
    /// that need a clean remote button state on pause/error/detach must use
    /// [`Self::reset_with_releases`] instead.
    pub fn reset(&mut self) {
        self.clear_state();
    }

    /// Drop all state and synthesize releases for any translated button still
    /// held from an earlier frame (tap-and-drag or a physical clickpad press).
    /// The returned events end with `SYN_REPORT` when any release is emitted.
    pub fn reset_with_releases(&mut self) -> Vec<InputEvent> {
        let held: Vec<u16> = self.held_buttons.iter().copied().collect();
        self.clear_state();
        let mut output = Vec::with_capacity(held.len() + 1);
        for code in held {
            output.push(key_event(code, 0));
        }
        if !output.is_empty() {
            output.push(syn_report());
        }
        output
    }

    fn clear_state(&mut self) {
        self.contacts.clear();
        self.current_slot = 0;
        self.physical_button = None;
        self.tool_finger = false;
        self.tool_doubletap = false;
        self.tool_tripletap = false;
        self.motion_acc_x = 0;
        self.motion_acc_y = 0;
        self.scroll_v_rem = 0;
        self.scroll_h_rem = 0;
        self.last_motion_ms = None;
        self.gesture_start_ms = None;
        self.gesture_fingers_max = 0;
        self.gesture_move_sq = 0;
        self.tap_cancelled = false;
        self.dragging = false;
        self.drag_arm_until_ms = None;
        self.held_buttons.clear();
        self.drop_until_sync = false;
    }

    fn emit_key(&mut self, code: u16, value: i32, output: &mut Vec<InputEvent>) {
        if value == 0 {
            self.held_buttons.remove(&code);
        } else {
            self.held_buttons.insert(code);
        }
        output.push(key_event(code, value));
    }

    /// Translate one or more `SYN_REPORT`-delimited evdev frames.
    ///
    /// Each frame that produces translated events ends with `EV_SYN/SYN_REPORT`.
    /// `SYN_DROPPED` resets in-flight state and emits releases for held
    /// translated buttons; subsequent events are ignored until the next
    /// `SYN_REPORT`.
    pub fn translate(&mut self, now_ms: u64, events: &[InputEvent]) -> Vec<InputEvent> {
        let mut output = Vec::with_capacity(events.len());
        let mut frame_start = 0usize;
        let mut dirty = false;
        for event in events {
            if event.kind == EV_SYN {
                if event.code == SYN_DROPPED {
                    if dirty {
                        self.finish_frame(now_ms, &mut output);
                        if output.len() > frame_start {
                            output.push(syn_report());
                        }
                        dirty = false;
                    }
                    output.extend(self.reset_with_releases());
                    self.drop_until_sync = true;
                    frame_start = output.len();
                    continue;
                }
                if event.code == SYN_REPORT {
                    if self.drop_until_sync {
                        self.drop_until_sync = false;
                        dirty = false;
                        continue;
                    }
                    if dirty {
                        self.finish_frame(now_ms, &mut output);
                        if output.len() > frame_start {
                            output.push(syn_report());
                        }
                        frame_start = output.len();
                        dirty = false;
                    }
                    continue;
                }
            }
            if self.drop_until_sync {
                continue;
            }
            dirty = true;
            self.process_event(now_ms, event, &mut output);
        }
        if dirty && !self.drop_until_sync {
            self.finish_frame(now_ms, &mut output);
            if output.len() > frame_start {
                output.push(syn_report());
            }
        }
        output
    }

    fn process_event(&mut self, now_ms: u64, event: &InputEvent, out: &mut Vec<InputEvent>) {
        match event.kind {
            EV_ABS => self.process_abs(now_ms, event, out),
            EV_KEY => self.process_key(event, out),
            _ => {}
        }
    }

    fn process_abs(&mut self, now_ms: u64, event: &InputEvent, out: &mut Vec<InputEvent>) {
        match event.code {
            ABS_MT_SLOT => {
                self.current_slot = slot_from_value(event.value);
            }
            ABS_MT_TRACKING_ID => {
                let slot = self.current_slot;
                if event.value >= 0 {
                    let drag_armed = self.drag_arm_until_ms.is_some_and(|until| {
                        now_ms < until
                            && self.config.tap_to_click
                            && !self.typing_suppressed(now_ms)
                            && self.active_non_palm_count() == 0
                    });
                    if drag_armed {
                        self.dragging = true;
                        self.drag_arm_until_ms = None;
                        self.tap_cancelled = true;
                        self.emit_key(BTN_LEFT, 1, out);
                    }
                    self.contacts.insert(
                        slot,
                        Contact {
                            tracking_id: event.value,
                            x_raw: 0,
                            y_raw: 0,
                            has_pos: false,
                            prev_x_um: None,
                            prev_y_um: None,
                            start_x_um: 0,
                            start_y_um: 0,
                            touch_major: 0,
                            move_sq_um2: 0,
                        },
                    );
                } else if let Some(contact) = self.contacts.get_mut(&slot)
                    && contact.tracking_id >= 0
                {
                    contact.tracking_id = -1;
                }
            }
            ABS_MT_POSITION_X => {
                if let Some(contact) = self.contacts.get_mut(&self.current_slot) {
                    contact.x_raw = event.value;
                    contact.has_pos = true;
                }
            }
            ABS_MT_POSITION_Y => {
                if let Some(contact) = self.contacts.get_mut(&self.current_slot) {
                    contact.y_raw = event.value;
                    contact.has_pos = true;
                }
            }
            ABS_MT_TOUCH_MAJOR => {
                if let Some(contact) = self.contacts.get_mut(&self.current_slot) {
                    contact.touch_major = event.value;
                }
            }
            _ => {}
        }
    }

    fn process_key(&mut self, event: &InputEvent, out: &mut Vec<InputEvent>) {
        match event.code {
            BTN_LEFT if !self.physical_buttons => {
                if event.value == 1 {
                    if self.physical_button.is_none() {
                        let button = clickpad_button(self.click_finger_count());
                        self.physical_button = Some(button);
                        self.tap_cancelled = true;
                        self.emit_key(button, 1, out);
                    }
                } else if event.value == 0 {
                    let button = self.physical_button.take();
                    if let Some(button) = button {
                        self.emit_key(button, 0, out);
                    }
                }
            }
            BTN_TOOL_FINGER => self.tool_finger = event.value != 0,
            BTN_TOOL_DOUBLETAP => self.tool_doubletap = event.value != 0,
            BTN_TOOL_TRIPLETAP => self.tool_tripletap = event.value != 0,
            code if self.physical_buttons && code == BTN_LEFT
                || matches!(
                    code,
                    BTN_RIGHT
                        | BTN_MIDDLE
                        | BTN_SIDE
                        | BTN_EXTRA
                        | BTN_FORWARD
                        | BTN_BACK
                        | BTN_TASK
                ) =>
            {
                if event.value != 0 {
                    self.tap_cancelled = true;
                }
                if code == BTN_LEFT {
                    if event.value == 1 && self.physical_button.is_none() {
                        self.physical_button = Some(BTN_LEFT);
                    } else if event.value == 0 && self.physical_button == Some(BTN_LEFT) {
                        self.physical_button = None;
                    }
                }
                self.emit_key(code, event.value, out);
            }
            BTN_TOOL_QUADTAP | BTN_TOOL_QUINTTAP | BTN_TOUCH => {}
            _ => {}
        }
    }

    fn finish_frame(&mut self, now_ms: u64, out: &mut Vec<InputEvent>) {
        if self.drag_arm_until_ms.is_some_and(|until| now_ms >= until) {
            self.drag_arm_until_ms = None;
        }

        let x_info = self.x_info;
        let y_info = self.y_info;
        let units = x_info.units_per_mm();
        let slots: Vec<u8> = self.contacts.keys().copied().collect();
        let mut motions: Vec<(u8, i64, i64)> = Vec::new();
        let mut local_move_sq = 0i128;
        for slot in slots {
            let Some(contact) = self.contacts.get_mut(&slot) else {
                continue;
            };
            if !contact.has_pos {
                continue;
            }
            let x_um = x_info.to_micrometers(contact.x_raw);
            let y_um = y_info.to_micrometers(contact.y_raw);
            let (dx, dy) = match (contact.prev_x_um, contact.prev_y_um) {
                (Some(px), Some(py)) => (x_um.saturating_sub(px), y_um.saturating_sub(py)),
                _ => {
                    contact.start_x_um = x_um;
                    contact.start_y_um = y_um;
                    (0, 0)
                }
            };
            contact.prev_x_um = Some(x_um);
            contact.prev_y_um = Some(y_um);
            let from_start_x = x_um.saturating_sub(contact.start_x_um);
            let from_start_y = y_um.saturating_sub(contact.start_y_um);
            let sq = i128::from(from_start_x) * i128::from(from_start_x)
                + i128::from(from_start_y) * i128::from(from_start_y);
            if sq > contact.move_sq_um2 {
                contact.move_sq_um2 = sq;
            }
            if !touch_major_is_palm(contact.touch_major, units) {
                if contact.move_sq_um2 > local_move_sq {
                    local_move_sq = contact.move_sq_um2;
                }
                if contact.tracking_id >= 0 {
                    motions.push((slot, dx, dy));
                }
            }
        }

        let mut active_non_palm = 0usize;
        let mut lifting_non_palm = 0usize;
        for contact in self.contacts.values() {
            if touch_major_is_palm(contact.touch_major, units) {
                continue;
            }
            if contact.tracking_id >= 0 {
                active_non_palm += 1;
            } else {
                lifting_non_palm += 1;
            }
        }
        let frame_non_palm = active_non_palm + lifting_non_palm;
        if frame_non_palm > 0 {
            if self.gesture_start_ms.is_none() {
                self.gesture_start_ms = Some(now_ms);
            }
            let fingers = u8::try_from(frame_non_palm).unwrap_or(u8::MAX);
            if fingers > self.gesture_fingers_max {
                self.gesture_fingers_max = fingers;
            }
            if local_move_sq > self.gesture_move_sq {
                self.gesture_move_sq = local_move_sq;
            }
        }

        if self.dragging && active_non_palm != 1 {
            self.dragging = false;
            self.drag_arm_until_ms = None;
            self.emit_key(BTN_LEFT, 0, out);
        }

        let dt_ms = match self.last_motion_ms {
            Some(last) => now_ms.saturating_sub(last),
            None => 0,
        };
        if active_non_palm > 0 {
            self.last_motion_ms = Some(now_ms);
        }
        if active_non_palm == 1
            && let [(_, dx, dy)] = motions.as_slice()
            && (self.dragging || !self.typing_suppressed(now_ms) || self.physical_button.is_some())
        {
            self.emit_motion(*dx, *dy, dt_ms, out);
        } else if active_non_palm == 2
            && let [(_, dx1, dy1), (_, dx2, dy2)] = motions.as_slice()
        {
            let dx = average(*dx1, *dx2);
            let dy = average(*dy1, *dy2);
            self.emit_scroll(dx, dy, out);
        }

        let lifting: Vec<u8> = self
            .contacts
            .iter()
            .filter_map(|(slot, contact)| (contact.tracking_id < 0).then_some(*slot))
            .collect();
        if !lifting.is_empty() {
            if active_non_palm > 0 && lifting_non_palm > 0 {
                self.tap_cancelled = true;
            }
            if active_non_palm == 0 && lifting_non_palm > 0 {
                self.finalize_tap(now_ms, out);
            }
            for slot in lifting {
                self.contacts.remove(&slot);
            }
        }
        if self.contacts.is_empty() {
            self.gesture_start_ms = None;
            self.gesture_fingers_max = 0;
            self.gesture_move_sq = 0;
            self.tap_cancelled = false;
            self.motion_acc_x = 0;
            self.motion_acc_y = 0;
            self.scroll_v_rem = 0;
            self.scroll_h_rem = 0;
            self.last_motion_ms = None;
        }
    }

    fn finalize_tap(&mut self, now_ms: u64, out: &mut Vec<InputEvent>) {
        if !self.config.tap_to_click || self.tap_cancelled || self.typing_suppressed(now_ms) {
            return;
        }
        let Some(start) = self.gesture_start_ms else {
            return;
        };
        if now_ms.saturating_sub(start) >= TAP_MAX_DURATION_MS {
            return;
        }
        let limit = i128::from(TAP_MAX_MOVE_UM) * i128::from(TAP_MAX_MOVE_UM);
        if self.gesture_move_sq >= limit {
            return;
        }
        let button = match self.gesture_fingers_max {
            0 => return,
            1 => BTN_LEFT,
            2 => BTN_RIGHT,
            _ => BTN_MIDDLE,
        };
        self.emit_key(button, 1, out);
        self.emit_key(button, 0, out);
        if self.gesture_fingers_max == 1 {
            self.drag_arm_until_ms = Some(now_ms.saturating_add(DRAG_WINDOW_MS));
        }
    }

    fn emit_motion(&mut self, dx_um: i64, dy_um: i64, dt_ms: u64, out: &mut Vec<InputEvent>) {
        let dt = i64::try_from(dt_ms.max(4)).unwrap_or(i64::MAX);
        let distance = i128::from(dx_um.abs()) + i128::from(dy_um.abs());
        let speed = distance / i128::from(dt);
        let extra = speed
            .saturating_sub(i128::from(SPEED_BASE_UM_PER_MS))
            .max(0)
            .min(i128::from(SPEED_RANGE_UM_PER_MS));
        let gain_permille = 1000i128
            + extra * i128::from(SPEED_MAX_GAIN_PERMILLE) / i128::from(SPEED_RANGE_UM_PER_MS);
        let factor = i128::from(PIXELS_PER_MM_MICRO_PER_UM) * gain_permille / 1000;
        let micro_x = i128::from(dx_um) * factor;
        let micro_y = i128::from(dy_um) * factor;
        self.motion_acc_x = clamp_i64(i128::from(self.motion_acc_x) + micro_x);
        self.motion_acc_y = clamp_i64(i128::from(self.motion_acc_y) + micro_y);
        let px_x = clamp_i32(i128::from(self.motion_acc_x) / MICRO);
        let px_y = clamp_i32(i128::from(self.motion_acc_y) / MICRO);
        self.motion_acc_x = clamp_i64(i128::from(self.motion_acc_x) % MICRO);
        self.motion_acc_y = clamp_i64(i128::from(self.motion_acc_y) % MICRO);
        if px_x != 0 {
            out.push(rel_event(REL_X, px_x));
        }
        if px_y != 0 {
            out.push(rel_event(REL_Y, px_y));
        }
    }

    fn emit_scroll(&mut self, dx_um: i64, dy_um: i64, out: &mut Vec<InputEvent>) {
        let sign = if self.config.natural_scroll {
            1i128
        } else {
            -1i128
        };
        let vertical = accumulate_scroll(dy_um, sign, &mut self.scroll_v_rem);
        let horizontal = accumulate_scroll(dx_um, sign, &mut self.scroll_h_rem);
        if vertical != 0 {
            out.push(rel_event(REL_WHEEL_HI_RES, vertical));
        }
        if horizontal != 0 {
            out.push(rel_event(REL_HWHEEL_HI_RES, horizontal));
        }
    }

    fn typing_suppressed(&self, now_ms: u64) -> bool {
        let last = self.typing_ms.load(Ordering::Relaxed);
        last != 0 && now_ms.saturating_sub(last) < TYPING_SUPPRESSION_MS
    }

    fn active_non_palm_count(&self) -> usize {
        let units = self.x_info.units_per_mm();
        self.contacts
            .values()
            .filter(|contact| {
                contact.tracking_id >= 0 && !touch_major_is_palm(contact.touch_major, units)
            })
            .count()
    }

    fn click_finger_count(&self) -> u8 {
        let count = self.active_non_palm_count();
        if count > 0 {
            return u8::try_from(count).unwrap_or(u8::MAX);
        }
        if self.tool_tripletap {
            3
        } else if self.tool_doubletap {
            2
        } else if self.tool_finger {
            1
        } else {
            0
        }
    }
}

fn slot_from_value(value: i32) -> u8 {
    u8::try_from(value.clamp(0, MAX_SLOT)).unwrap_or(0)
}

fn touch_major_is_palm(touch_major: i32, units_per_mm: i32) -> bool {
    if touch_major <= 0 {
        return false;
    }
    let units = i64::from(units_per_mm);
    let major_um = i64::from(touch_major).saturating_mul(1000) / units;
    major_um > PALM_TOUCH_MAJOR_UM
}

fn clickpad_button(fingers: u8) -> u16 {
    match fingers {
        0 | 1 => BTN_LEFT,
        2 => BTN_RIGHT,
        _ => BTN_MIDDLE,
    }
}

fn average(first: i64, second: i64) -> i64 {
    let sum = i128::from(first) + i128::from(second);
    clamp_i64(sum / 2)
}

fn accumulate_scroll(delta_um: i64, sign: i128, remainder: &mut i128) -> i32 {
    let total = i128::from(delta_um) * sign * i128::from(SCROLL_UNITS_PER_MM) + *remainder;
    let units = total / 1000;
    *remainder = total % 1000;
    clamp_i32(units)
}

fn clamp_i64(value: i128) -> i64 {
    if value > i128::from(i64::MAX) {
        i64::MAX
    } else if value < i128::from(i64::MIN) {
        i64::MIN
    } else {
        i64::try_from(value).unwrap_or(0)
    }
}

fn clamp_i32(value: i128) -> i32 {
    if value > i128::from(i32::MAX) {
        i32::MAX
    } else if value < i128::from(i32::MIN) {
        i32::MIN
    } else {
        i32::try_from(value).unwrap_or(0)
    }
}

fn key_event(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: EV_KEY,
        code,
        value,
    }
}

fn rel_event(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: crate::EV_REL,
        code,
        value,
    }
}

fn syn_report() -> InputEvent {
    InputEvent {
        kind: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EV_ABS,
            code,
            value,
        }
    }

    fn key(code: u16, value: i32) -> InputEvent {
        key_event(code, value)
    }

    fn syn() -> InputEvent {
        syn_report()
    }

    fn contact(slot: u8, id: i32, x: i32, y: i32) -> Vec<InputEvent> {
        vec![
            abs(ABS_MT_SLOT, i32::from(slot)),
            abs(ABS_MT_TRACKING_ID, id),
            abs(ABS_MT_POSITION_X, x),
            abs(ABS_MT_POSITION_Y, y),
            syn(),
        ]
    }

    fn move_to(slot: u8, x: i32, y: i32) -> Vec<InputEvent> {
        vec![
            abs(ABS_MT_SLOT, i32::from(slot)),
            abs(ABS_MT_POSITION_X, x),
            abs(ABS_MT_POSITION_Y, y),
            syn(),
        ]
    }

    fn lift(slot: u8) -> Vec<InputEvent> {
        vec![
            abs(ABS_MT_SLOT, i32::from(slot)),
            abs(ABS_MT_TRACKING_ID, -1),
            syn(),
        ]
    }

    fn new_translator(config: TouchpadConfig, typing: Arc<AtomicU64>) -> TouchpadTranslator {
        new_translator_with_buttons(config, typing, false)
    }

    fn new_translator_with_buttons(
        config: TouchpadConfig,
        typing: Arc<AtomicU64>,
        physical_buttons: bool,
    ) -> TouchpadTranslator {
        TouchpadTranslator::new(
            AbsInfo::new(0, 4000, 40),
            AbsInfo::new(0, 3000, 40),
            config,
            typing,
            physical_buttons,
        )
    }

    fn plain() -> TouchpadTranslator {
        new_translator(TouchpadConfig::default(), Arc::new(AtomicU64::new(0)))
    }

    fn traditional() -> TouchpadTranslator {
        new_translator_with_buttons(TouchpadConfig::default(), Arc::new(AtomicU64::new(0)), true)
    }

    fn pairs(events: &[InputEvent]) -> Vec<(u16, u16, i32)> {
        events
            .iter()
            .map(|event| (event.kind, event.code, event.value))
            .collect()
    }

    fn only_key(events: &[InputEvent]) -> Vec<(u16, i32)> {
        events
            .iter()
            .filter(|event| event.kind == EV_KEY)
            .map(|event| (event.code, event.value))
            .collect()
    }

    fn only_rel(events: &[InputEvent]) -> Vec<(u16, i32)> {
        events
            .iter()
            .filter(|event| event.kind == crate::EV_REL)
            .map(|event| (event.code, event.value))
            .collect()
    }

    #[test]
    fn resolution_fallback_is_40_units_per_mm() {
        let missing = AbsInfo::new(0, 4000, 0);
        assert_eq!(missing.units_per_mm(), DEFAULT_UNITS_PER_MM);
        assert_eq!(missing.to_micrometers(400), 10_000);
        let explicit = AbsInfo::new(0, 4000, 80);
        assert_eq!(explicit.units_per_mm(), 80);
        assert_eq!(explicit.to_micrometers(400), 5_000);
    }

    #[test]
    fn single_finger_motion_uses_calibrated_mm_and_subpixel_accumulation() {
        let mut translator = new_translator(TouchpadConfig::default(), Arc::new(AtomicU64::new(0)));
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        // 400 units at 40 units/mm = 10 mm = 40 px.
        let out = translator.translate(100, &move_to(0, 1400, 1000));
        assert_eq!(only_rel(&out), vec![(REL_X, 40)]);

        let mut translator = new_translator(TouchpadConfig::default(), Arc::new(AtomicU64::new(0)));
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        // 5 units = 0.125 mm = 0.5 px per frame.
        let first = translator.translate(100, &move_to(0, 1005, 1000));
        assert!(only_rel(&first).is_empty());
        let second = translator.translate(200, &move_to(0, 1010, 1000));
        assert_eq!(only_rel(&second), vec![(REL_X, 1)]);
    }

    #[test]
    fn two_finger_scroll_emits_vertical_and_horizontal_hi_res() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let mut second = contact(1, 2, 2000, 1000);
        second.pop();
        let mut frame = second;
        frame.extend([abs(ABS_MT_POSITION_Y, 1000), syn()]);
        let _ = translator.translate(10, &frame);

        // Average 10 mm vertical + 5 mm horizontal movement.
        let mut frame = move_to(0, 1400, 1400);
        frame.pop();
        let mut other = move_to(1, 2000, 1400);
        other.pop();
        frame.extend(other);
        frame.push(syn());
        let out = translator.translate(100, &frame);
        assert_eq!(
            only_rel(&out),
            vec![(REL_WHEEL_HI_RES, -600), (REL_HWHEEL_HI_RES, -300)]
        );
    }

    #[test]
    fn natural_scroll_flips_the_wheel_sign() {
        let mut translator = new_translator(
            TouchpadConfig {
                tap_to_click: false,
                natural_scroll: true,
            },
            Arc::new(AtomicU64::new(0)),
        );
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let mut frame = contact(1, 2, 2000, 1000);
        frame.pop();
        frame.extend([abs(ABS_MT_POSITION_Y, 1000), syn()]);
        let _ = translator.translate(10, &frame);
        let mut frame = move_to(0, 1400, 1400);
        frame.pop();
        let mut other = move_to(1, 2000, 1400);
        other.pop();
        frame.extend(other);
        frame.push(syn());
        let out = translator.translate(100, &frame);
        assert_eq!(
            only_rel(&out),
            vec![(REL_WHEEL_HI_RES, 600), (REL_HWHEEL_HI_RES, 300)]
        );
    }

    #[test]
    fn taps_click_with_one_two_and_three_fingers() {
        for (fingers, expected) in [(1usize, BTN_LEFT), (2, BTN_RIGHT), (3, BTN_MIDDLE)] {
            let mut translator = plain();
            let mut frame = Vec::new();
            for slot in 0..fingers {
                let slot_u8 = u8::try_from(slot).unwrap_or(0);
                frame.extend(contact(
                    slot_u8,
                    i32::try_from(slot).unwrap_or(0) + 1,
                    1000,
                    1000,
                ));
                frame.pop();
            }
            frame.push(syn());
            let _ = translator.translate(0, &frame);
            let mut lift_frame = Vec::new();
            for slot in 0..fingers {
                let slot_u8 = u8::try_from(slot).unwrap_or(0);
                lift_frame.extend(lift(slot_u8));
                lift_frame.pop();
            }
            lift_frame.push(syn());
            let out = translator.translate(100, &lift_frame);
            assert_eq!(
                only_key(&out),
                vec![(expected, 1), (expected, 0)],
                "{fingers} finger tap"
            );
        }
    }

    #[test]
    fn slow_or_moving_taps_are_not_clicks() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let out = translator.translate(250, &lift(0));
        assert!(only_key(&out).is_empty(), "long press is not a tap");

        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        // 120 units = 3 mm, beyond the 2.5 mm tap budget.
        let _ = translator.translate(50, &move_to(0, 1120, 1000));
        let out = translator.translate(100, &lift(0));
        assert!(only_key(&out).is_empty(), "moved contact is not a tap");
    }

    #[test]
    fn tap_to_click_disabled_suppresses_taps_but_not_motion() {
        let mut translator = new_translator(
            TouchpadConfig {
                tap_to_click: false,
                natural_scroll: false,
            },
            Arc::new(AtomicU64::new(0)),
        );
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let _ = translator.translate(50, &move_to(0, 1200, 1000));
        let out = translator.translate(100, &lift(0));
        assert!(only_key(&out).is_empty());
    }

    #[test]
    fn tap_and_drag_holds_left_until_release() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let tap = translator.translate(100, &lift(0));
        assert_eq!(only_key(&tap), vec![(BTN_LEFT, 1), (BTN_LEFT, 0)]);

        let drag_down = translator.translate(200, &contact(0, 2, 1000, 1000));
        assert_eq!(only_key(&drag_down), vec![(BTN_LEFT, 1)]);
        let drag_move = translator.translate(300, &move_to(0, 1400, 1000));
        assert_eq!(only_rel(&drag_move), vec![(REL_X, 40)]);
        let release = translator.translate(400, &lift(0));
        assert_eq!(only_key(&release), vec![(BTN_LEFT, 0)]);
    }

    #[test]
    fn traditional_touchpad_forwards_physical_buttons_unchanged() {
        let mut translator = traditional();
        for (code, value) in [
            (BTN_RIGHT, 1),
            (BTN_RIGHT, 0),
            (BTN_MIDDLE, 1),
            (BTN_MIDDLE, 0),
            (BTN_SIDE, 1),
            (BTN_SIDE, 0),
            (BTN_EXTRA, 1),
            (BTN_EXTRA, 0),
        ] {
            let out = translator.translate(10, &[key(code, value), syn()]);
            assert_eq!(only_key(&out), vec![(code, value)]);
        }
    }

    #[test]
    fn touchpad_tool_and_touch_codes_are_not_forwarded_or_tap_cancelling() {
        for mut translator in [plain(), traditional()] {
            let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
            for code in [BTN_TOOL_QUINTTAP, BTN_TOUCH, BTN_TOOL_QUADTAP] {
                let out = translator.translate(10, &[key(code, 1), syn()]);
                assert!(
                    only_key(&out).is_empty(),
                    "tool/touch code {code:#x} must not be forwarded"
                );
            }
            let tap = translator.translate(100, &lift(0));
            assert_eq!(
                only_key(&tap),
                vec![(BTN_LEFT, 1), (BTN_LEFT, 0)],
                "tool/touch codes must not cancel a pending tap"
            );
        }
    }

    #[test]
    fn traditional_touchpad_physical_left_ignores_finger_count() {
        let mut translator = traditional();
        let mut frame = contact(0, 1, 1000, 1000);
        frame.pop();
        frame.extend(contact(1, 2, 2000, 1000));
        let _ = translator.translate(0, &frame);
        let down = translator.translate(20, &[key(BTN_LEFT, 1), syn()]);
        assert_eq!(only_key(&down), vec![(BTN_LEFT, 1)]);
        let up = translator.translate(40, &[key(BTN_LEFT, 0), syn()]);
        assert_eq!(only_key(&up), vec![(BTN_LEFT, 0)]);
    }

    #[test]
    fn physical_clickpad_chooses_button_by_finger_count() {
        for (fingers, expected) in [(1usize, BTN_LEFT), (2, BTN_RIGHT), (3, BTN_MIDDLE)] {
            let mut translator = plain();
            let mut frame = Vec::new();
            for slot in 0..fingers {
                let slot_u8 = u8::try_from(slot).unwrap_or(0);
                frame.extend(contact(
                    slot_u8,
                    i32::try_from(slot).unwrap_or(0) + 1,
                    1000,
                    1000,
                ));
                frame.pop();
            }
            frame.push(syn());
            let _ = translator.translate(0, &frame);
            let down = translator.translate(20, &[key(BTN_LEFT, 1), syn()]);
            assert_eq!(only_key(&down), vec![(expected, 1)]);
            let up = translator.translate(40, &[key(BTN_LEFT, 0), syn()]);
            assert_eq!(only_key(&up), vec![(expected, 0)]);
        }
    }

    #[test]
    fn palm_contacts_are_ignored_and_cannot_click() {
        let mut translator = plain();
        let mut frame = contact(0, 1, 1000, 1000);
        frame.pop();
        frame.extend([abs(ABS_MT_TOUCH_MAJOR, 800), syn()]);
        let _ = translator.translate(0, &frame);
        let out = translator.translate(100, &move_to(0, 1400, 1000));
        assert!(only_rel(&out).is_empty());
        let lifted = translator.translate(150, &lift(0));
        assert!(only_key(&lifted).is_empty());
    }

    #[test]
    fn typing_suppression_blocks_taps_and_motion_but_keeps_physical_click() {
        let typing = Arc::new(AtomicU64::new(1000));
        let mut translator = new_translator(TouchpadConfig::default(), Arc::clone(&typing));
        let _ = translator.translate(1050, &contact(0, 1, 1000, 1000));
        let suppressed_move = translator.translate(1100, &move_to(0, 1400, 1000));
        assert!(only_rel(&suppressed_move).is_empty());
        let suppressed_tap = translator.translate(1150, &lift(0));
        assert!(only_key(&suppressed_tap).is_empty());

        let physical = translator.translate(1200, &[key(BTN_LEFT, 1), syn()]);
        assert_eq!(only_key(&physical), vec![(BTN_LEFT, 1)]);
        let physical_up = translator.translate(1210, &[key(BTN_LEFT, 0), syn()]);
        assert_eq!(only_key(&physical_up), vec![(BTN_LEFT, 0)]);

        let after = translator.translate(1300, &contact(0, 2, 1000, 1000));
        assert!(only_rel(&after).is_empty());
        let moved = translator.translate(1350, &move_to(0, 1400, 1000));
        assert_eq!(only_rel(&moved), vec![(REL_X, 40)]);
        let _ = translator.translate(1400, &lift(0));

        typing.store(2000, Ordering::Relaxed);
        let _ = translator.translate(2100, &contact(0, 3, 1000, 1000));
        let suppressed_move = translator.translate(2150, &move_to(0, 1040, 1000));
        assert!(only_rel(&suppressed_move).is_empty());
        let tap = translator.translate(2260, &lift(0));
        assert_eq!(only_key(&tap), vec![(BTN_LEFT, 1), (BTN_LEFT, 0)]);
    }

    #[test]
    fn slot_switching_keeps_contacts_independent() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 10, 1000, 1000));
        let _ = translator.translate(10, &contact(1, 20, 2000, 1000));

        // Alternate slot updates within one frame: both move 400 units in Y.
        let frame = vec![
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_POSITION_X, 1400),
            abs(ABS_MT_POSITION_Y, 1400),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_POSITION_X, 2000),
            abs(ABS_MT_POSITION_Y, 1400),
            syn(),
        ];
        let out = translator.translate(100, &frame);
        assert_eq!(
            only_rel(&out),
            vec![(REL_WHEEL_HI_RES, -600), (REL_HWHEEL_HI_RES, -300)]
        );

        // Releasing slot 1 leaves slot 0 as a one-finger pointer.
        let partial = translator.translate(150, &lift(1));
        assert!(only_key(&partial).is_empty());
        let single = translator.translate(200, &move_to(0, 1800, 1400));
        assert_eq!(only_rel(&single), vec![(REL_X, 40)]);
        let tap = translator.translate(220, &lift(0));
        assert!(
            only_key(&tap).is_empty(),
            "partial multi-touch is not a tap"
        );
    }

    #[test]
    fn reset_with_releases_emits_held_button_releases() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let down = translator.translate(20, &[key(BTN_LEFT, 1), syn()]);
        assert_eq!(only_key(&down), vec![(BTN_LEFT, 1)]);
        let releases = translator.reset_with_releases();
        assert_eq!(only_key(&releases), vec![(BTN_LEFT, 0)]);
        assert_eq!(
            pairs(&releases).last(),
            Some(&(EV_SYN, SYN_REPORT, 0)),
            "button release is terminated by SYN_REPORT"
        );
        assert!(
            translator.reset_with_releases().is_empty(),
            "release is emitted only once"
        );

        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let _ = translator.translate(100, &lift(0));
        let drag = translator.translate(150, &contact(0, 2, 1000, 1000));
        assert_eq!(only_key(&drag), vec![(BTN_LEFT, 1)]);
        assert_eq!(
            only_key(&translator.reset_with_releases()),
            vec![(BTN_LEFT, 0)]
        );
    }

    #[test]
    fn reset_clears_all_in_flight_state() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let down = translator.translate(20, &[key(BTN_LEFT, 1), syn()]);
        assert_eq!(only_key(&down), vec![(BTN_LEFT, 1)]);
        translator.reset();
        let out = translator.translate(30, &move_to(0, 1400, 1000));
        assert!(out.is_empty());
        let lift_frame = translator.translate(40, &lift(0));
        assert!(lift_frame.is_empty());
    }

    #[test]
    fn syn_dropped_releases_held_buttons_and_ignores_until_syn_report() {
        let mut translator = plain();
        let _ = translator.translate(0, &contact(0, 1, 1000, 1000));
        let down = translator.translate(20, &[key(BTN_LEFT, 1), syn()]);
        assert_eq!(only_key(&down), vec![(BTN_LEFT, 1)]);

        let dropped = translator.translate(
            30,
            &[InputEvent {
                kind: EV_SYN,
                code: crate::SYN_DROPPED,
                value: 0,
            }],
        );
        assert_eq!(only_key(&dropped), vec![(BTN_LEFT, 0)]);
        assert_eq!(pairs(&dropped).last(), Some(&(EV_SYN, SYN_REPORT, 0)));

        let ignored = translator.translate(40, &move_to(0, 1400, 1000));
        assert!(
            ignored.is_empty(),
            "events before SYN_REPORT must be dropped"
        );
        let ignored_tail = translator.translate(
            45,
            &[InputEvent {
                kind: EV_SYN,
                code: crate::SYN_DROPPED,
                value: 0,
            }],
        );
        assert!(ignored_tail.is_empty());
        let _ = translator.translate(50, &move_to(0, 1000, 1000));

        let mut fresh = translator.translate(60, &contact(0, 2, 1000, 1000));
        assert!(fresh.is_empty());
        fresh = translator.translate(70, &lift(0));
        assert_eq!(only_key(&fresh), vec![(BTN_LEFT, 1), (BTN_LEFT, 0)]);
    }

    #[test]
    fn output_frames_end_with_syn_report() {
        let mut translator = plain();
        let out = translator.translate(0, &contact(0, 1, 1000, 1000));
        assert!(out.is_empty());
        let out = translator.translate(100, &move_to(0, 1400, 1000));
        assert_eq!(pairs(&out).last(), Some(&(EV_SYN, SYN_REPORT, 0)));
    }
}
