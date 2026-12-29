//! Source-side per-peer scroll scaling and natural-scroll inversion.
//!
//! Frames that carry both `REL_WHEEL_HI_RES` and legacy `REL_WHEEL` (or the
//! horizontal pair) use the high-resolution axis as the single authoritative
//! source so scroll motion is scaled exactly once. Legacy-only frames are
//! upscaled to 120-unit notches before entering the same accumulator, and
//! legacy notches are synthesized from the emitted high-resolution total so
//! the two axes never drift apart.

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

use crate::windows_convert::{REL_HWHEEL, REL_WHEEL};
use crate::{EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES};
use limina_proto::InputEvent;

/// High-resolution wheel units per legacy wheel notch.
pub const WHEEL_UNITS_PER_NOTCH: i32 = 120;

/// Scales and optionally inverts wheel events for one outbound target.
#[derive(Debug, Default, Clone)]
pub struct ScrollScaler {
    residual_vertical: i64,
    residual_horizontal: i64,
    legacy_vertical: i64,
    legacy_horizontal: i64,
}

impl ScrollScaler {
    pub const fn new() -> Self {
        Self {
            residual_vertical: 0,
            residual_horizontal: 0,
            legacy_vertical: 0,
            legacy_horizontal: 0,
        }
    }

    /// Drop any fractional remainder, for example when the active lease
    /// switches to a different peer.
    pub fn reset(&mut self) {
        self.residual_vertical = 0;
        self.residual_horizontal = 0;
        self.legacy_vertical = 0;
        self.legacy_horizontal = 0;
    }

    /// Apply `scale_milli / 1000` and optional sign inversion to every wheel
    /// event in one frame while passing all other events through unchanged.
    ///
    /// When a frame contains a high-resolution wheel event for an axis, legacy
    /// events on that axis are discarded as redundant copies of the same
    /// physical motion. When only legacy events are present, each notch is
    /// expanded to 120 high-resolution units first.
    pub fn apply(
        &mut self,
        events: &[InputEvent],
        scale_milli: u16,
        invert: bool,
    ) -> Vec<InputEvent> {
        let mut has_vertical_hi = false;
        let mut has_horizontal_hi = false;
        let mut vertical_hi = 0i64;
        let mut horizontal_hi = 0i64;
        let mut vertical_legacy = 0i64;
        let mut horizontal_legacy = 0i64;
        for event in events {
            if event.kind != EV_REL {
                continue;
            }
            match event.code {
                REL_WHEEL_HI_RES => {
                    has_vertical_hi = true;
                    vertical_hi = vertical_hi.saturating_add(i64::from(event.value));
                }
                REL_WHEEL => {
                    vertical_legacy = vertical_legacy.saturating_add(i64::from(event.value));
                }
                REL_HWHEEL_HI_RES => {
                    has_horizontal_hi = true;
                    horizontal_hi = horizontal_hi.saturating_add(i64::from(event.value));
                }
                REL_HWHEEL => {
                    horizontal_legacy = horizontal_legacy.saturating_add(i64::from(event.value));
                }
                _ => {}
            }
        }
        let unit = i64::from(WHEEL_UNITS_PER_NOTCH);
        let vertical_input = if has_vertical_hi {
            vertical_hi
        } else {
            vertical_legacy.saturating_mul(unit)
        };
        let horizontal_input = if has_horizontal_hi {
            horizontal_hi
        } else {
            horizontal_legacy.saturating_mul(unit)
        };
        let scale = i64::from(if scale_milli == 0 { 1000 } else { scale_milli });
        let sign = if invert { -1i64 } else { 1i64 };

        let mut output = Vec::with_capacity(events.len());
        let mut emitted_vertical = false;
        let mut emitted_horizontal = false;
        for event in events {
            if event.kind != EV_REL {
                output.push(*event);
                continue;
            }
            match event.code {
                REL_WHEEL_HI_RES | REL_WHEEL => {
                    if emitted_vertical {
                        continue;
                    }
                    emitted_vertical = true;
                    let (hi, legacy) = scale_axis(
                        vertical_input.saturating_mul(sign),
                        scale,
                        &mut self.residual_vertical,
                        &mut self.legacy_vertical,
                    );
                    if hi != 0 {
                        output.push(relative(REL_WHEEL_HI_RES, hi));
                    }
                    if legacy != 0 {
                        output.push(relative(REL_WHEEL, legacy));
                    }
                }
                REL_HWHEEL_HI_RES | REL_HWHEEL => {
                    if emitted_horizontal {
                        continue;
                    }
                    emitted_horizontal = true;
                    let (hi, legacy) = scale_axis(
                        horizontal_input.saturating_mul(sign),
                        scale,
                        &mut self.residual_horizontal,
                        &mut self.legacy_horizontal,
                    );
                    if hi != 0 {
                        output.push(relative(REL_HWHEEL_HI_RES, hi));
                    }
                    if legacy != 0 {
                        output.push(relative(REL_HWHEEL, legacy));
                    }
                }
                _ => output.push(*event),
            }
        }
        output
    }
}

fn relative(code: u16, value: i32) -> InputEvent {
    InputEvent {
        kind: EV_REL,
        code,
        value,
    }
}

fn scale_axis(value: i64, scale: i64, residual: &mut i64, legacy: &mut i64) -> (i32, i32) {
    let total_milli = i128::from(value) * i128::from(scale) + i128::from(*residual);
    let units = total_milli / 1000;
    let remainder = total_milli % 1000;
    *residual = i64::try_from(remainder).unwrap_or(0);

    let notch_unit = i128::from(WHEEL_UNITS_PER_NOTCH);
    let legacy_total = i128::from(*legacy) + units;
    let notches = legacy_total / notch_unit;
    let legacy_remainder = legacy_total % notch_unit;
    *legacy = i64::try_from(legacy_remainder).unwrap_or(0);
    (clamp_i32(units), clamp_i32(notches))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EV_KEY;

    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: EV_REL,
            code,
            value,
        }
    }

    fn values(events: &[InputEvent]) -> Vec<(u16, u16, i32)> {
        events
            .iter()
            .map(|event| (event.kind, event.code, event.value))
            .collect()
    }

    #[test]
    fn two_sixty_unit_frames_accumulate_to_one_notch() {
        let mut scaler = ScrollScaler::new();
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 60)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60)]
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 60)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60), (EV_REL, REL_WHEEL, 1)]
        );
    }

    #[test]
    fn high_res_authority_avoids_double_scaling() {
        for events in [
            vec![rel(REL_WHEEL_HI_RES, 120), rel(REL_WHEEL, 1)],
            vec![rel(REL_WHEEL, 1), rel(REL_WHEEL_HI_RES, 120)],
        ] {
            let mut scaler = ScrollScaler::new();
            assert_eq!(
                values(&scaler.apply(&events, 2000, false)),
                vec![(EV_REL, REL_WHEEL_HI_RES, 240), (EV_REL, REL_WHEEL, 2)]
            );
        }
    }

    #[test]
    fn legacy_only_input_upscales_through_the_same_pipeline() {
        let mut scaler = ScrollScaler::new();
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL, 1)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 120), (EV_REL, REL_WHEEL, 1)]
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_HWHEEL, -2)], 1000, false)),
            vec![(EV_REL, REL_HWHEEL_HI_RES, -240), (EV_REL, REL_HWHEEL, -2)]
        );
    }

    #[test]
    fn fractional_scale_keeps_legacy_notches_consistent() {
        let mut scaler = ScrollScaler::new();
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 120)], 500, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60)]
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 120)], 500, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60), (EV_REL, REL_WHEEL, 1)]
        );
    }

    #[test]
    fn invert_flips_the_scroll_sign_on_both_axes() {
        let mut scaler = ScrollScaler::new();
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 120)], 1000, true)),
            vec![(EV_REL, REL_WHEEL_HI_RES, -120), (EV_REL, REL_WHEEL, -1)]
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_HWHEEL, 1)], 1000, true)),
            vec![(EV_REL, REL_HWHEEL_HI_RES, -120), (EV_REL, REL_HWHEEL, -1)]
        );
    }

    #[test]
    fn reset_clears_fractional_and_legacy_remainders() {
        let mut scaler = ScrollScaler::new();
        assert!(
            scaler
                .apply(&[rel(REL_WHEEL_HI_RES, 1)], 500, false)
                .is_empty()
        );
        scaler.reset();
        assert!(
            scaler
                .apply(&[rel(REL_WHEEL_HI_RES, 1)], 500, false)
                .is_empty()
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 1)], 500, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 1)]
        );

        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 120)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 120), (EV_REL, REL_WHEEL, 1)]
        );
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 60)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60)]
        );
        scaler.reset();
        assert_eq!(
            values(&scaler.apply(&[rel(REL_WHEEL_HI_RES, 60)], 1000, false)),
            vec![(EV_REL, REL_WHEEL_HI_RES, 60)]
        );
    }

    #[test]
    fn non_wheel_events_pass_through_in_order() {
        let mut scaler = ScrollScaler::new();
        let key = InputEvent {
            kind: EV_KEY,
            code: 30,
            value: 1,
        };
        let events = [key, rel(REL_WHEEL_HI_RES, 120), key];
        assert_eq!(
            values(&scaler.apply(&events, 1000, false)),
            vec![
                (EV_KEY, 30, 1),
                (EV_REL, REL_WHEEL_HI_RES, 120),
                (EV_REL, REL_WHEEL, 1),
                (EV_KEY, 30, 1),
            ]
        );
    }
}
