//! Pure modifier tracking and edge-pause policy for local and inbound keys.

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

use limina_proto::InputEvent;

pub const MODIFIER_CTRL: u8 = 1;
pub const MODIFIER_ALT: u8 = 2;
pub const MODIFIER_SHIFT: u8 = 4;
pub const MODIFIER_META: u8 = 8;

pub const fn modifier_bit(code: u16) -> u8 {
    match code {
        29 | 97 => MODIFIER_CTRL,
        56 | 100 => MODIFIER_ALT,
        42 | 54 => MODIFIER_SHIFT,
        125 | 126 => MODIFIER_META,
        _ => 0,
    }
}

pub fn update_local_modifiers(current: u8, event: &InputEvent) -> u8 {
    if event.kind != 1 {
        return current;
    }
    let bit = modifier_bit(event.code);
    if bit == 0 {
        return current;
    }
    match event.value {
        0 => current & !bit,
        1 | 2 => current | bit,
        _ => current,
    }
}

pub fn inbound_modifier_mask(codes: impl IntoIterator<Item = u16>) -> u8 {
    codes
        .into_iter()
        .fold(0, |mask, code| mask | modifier_bit(code))
}

pub const fn edge_paused_by_modifiers(
    pause_enabled: bool,
    local_modifiers: u8,
    inbound_modifiers: u8,
) -> bool {
    pause_enabled && (local_modifiers != 0 || inbound_modifiers != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    #[test]
    fn local_modifiers_track_press_repeat_and_release_by_class() {
        let mut mask = 0;
        mask = update_local_modifiers(mask, &key(29, 1));
        assert_eq!(mask, MODIFIER_CTRL);
        mask = update_local_modifiers(mask, &key(29, 2));
        assert_eq!(mask, MODIFIER_CTRL);
        mask = update_local_modifiers(mask, &key(42, 1));
        assert_eq!(mask, MODIFIER_CTRL | MODIFIER_SHIFT);
        mask = update_local_modifiers(mask, &key(29, 0));
        assert_eq!(mask, MODIFIER_SHIFT);
        mask = update_local_modifiers(mask, &key(30, 1));
        assert_eq!(mask, MODIFIER_SHIFT);
        mask = update_local_modifiers(mask, &key(42, 0));
        assert_eq!(mask, 0);
    }

    #[test]
    fn inbound_and_edge_pause_checks_any_modifier() {
        assert_eq!(
            inbound_modifier_mask([29, 54, 125, 30]),
            MODIFIER_CTRL | MODIFIER_SHIFT | MODIFIER_META
        );
        assert!(edge_paused_by_modifiers(true, MODIFIER_CTRL, 0));
        assert!(edge_paused_by_modifiers(true, 0, MODIFIER_ALT));
        assert!(!edge_paused_by_modifiers(
            false,
            MODIFIER_CTRL,
            MODIFIER_ALT
        ));
        assert!(!edge_paused_by_modifiers(true, 0, 0));
    }
}
