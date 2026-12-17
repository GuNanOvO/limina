//! Fractional accumulation for receiver-side pointer sensitivity scaling.

use limina_proto::InputEvent as WireEvent;

use crate::EV_REL;

#[derive(Debug, Clone, PartialEq)]
pub struct PointerScaler {
    scale: f64,
    remainder_x: f64,
    remainder_y: f64,
}

impl Default for PointerScaler {
    fn default() -> Self {
        Self {
            scale: 1.0,
            remainder_x: 0.0,
            remainder_y: 0.0,
        }
    }
}

impl PointerScaler {
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Set a sensitivity multiplier. Invalid values keep the old setting.
    pub fn set_scale(&mut self, scale: f64) -> bool {
        if !scale.is_finite() || !(0.2..=5.0).contains(&scale) {
            return false;
        }
        self.scale = scale;
        self.remainder_x = 0.0;
        self.remainder_y = 0.0;
        true
    }

    pub fn apply(&mut self, events: &mut [WireEvent]) {
        if (self.scale - 1.0).abs() < f64::EPSILON {
            return;
        }
        for event in events {
            if event.kind != EV_REL {
                continue;
            }
            let remainder = match event.code {
                0 => &mut self.remainder_x,
                1 => &mut self.remainder_y,
                _ => continue,
            };
            let scaled = f64::from(event.value) * self.scale + *remainder;
            let whole = scaled.trunc();
            *remainder = scaled - whole;
            event.value = whole as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(code: u16, value: i32) -> WireEvent {
        WireEvent {
            kind: EV_REL,
            code,
            value,
        }
    }

    #[test]
    fn accumulates_subpixel_remainder_across_events() {
        let mut scaler = PointerScaler::default();
        assert!(scaler.set_scale(1.5));
        let mut events = vec![rel(0, 1), rel(0, 1), rel(0, 1), rel(1, -1), rel(1, -1)];
        scaler.apply(&mut events);
        assert_eq!(
            events.iter().map(|event| event.value).collect::<Vec<_>>(),
            vec![1, 2, 1, -1, -2]
        );
        let mut events = vec![rel(0, 0)];
        scaler.apply(&mut events);
        assert_eq!(events[0].value, 0);
    }

    #[test]
    fn one_x_is_a_noop_and_invalid_values_are_rejected() {
        let mut scaler = PointerScaler::default();
        let mut events = vec![rel(0, 1), rel(1, 2)];
        scaler.apply(&mut events);
        assert_eq!(events[0].value, 1);
        assert_eq!(events[1].value, 2);
        assert!(!scaler.set_scale(0.0));
        assert!(!scaler.set_scale(f64::NAN));
        assert!(!scaler.set_scale(0.19));
        assert!(!scaler.set_scale(5.01));
        assert_eq!(scaler.scale(), 1.0);
        assert!(scaler.set_scale(0.2));
        assert_eq!(scaler.scale(), 0.2);
        assert!(scaler.set_scale(5.0));
        assert_eq!(scaler.scale(), 5.0);
    }

    #[test]
    fn non_pointer_events_are_untouched() {
        let mut scaler = PointerScaler::default();
        assert!(scaler.set_scale(2.0));
        let mut events = vec![WireEvent {
            kind: EV_REL,
            code: 8,
            value: 120,
        }];
        scaler.apply(&mut events);
        assert_eq!(events[0].value, 120);
    }
}
