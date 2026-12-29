//! Operating-system integration for the tray agent.
//!
//! Linux and Windows details for paths, autostart, shutdown, privilege
//! escalation, service control, and opening paths live here; the rest of the
//! agent uses only this facade.

#[cfg(unix)]
mod unix;
#[cfg(target_os = "linux")]
mod wayland_card;
#[cfg(any(test, windows))]
mod windows;
#[cfg(windows)]
mod windows_clipboard;
#[cfg(windows)]
mod windows_overlay;

#[cfg(unix)]
pub(crate) use unix::{
    autostart, control, diagnostics, paths, service, setup,
    shortcuts_inhibitor::ShortcutsInhibitor, shutdown, start_portable_node,
};
#[cfg(target_os = "linux")]
pub(crate) use wayland_card::WaylandCard;
#[cfg(windows)]
pub(crate) use windows::clipboard_worker::{
    claim_mutex as claim_clipboard_worker_mutex, resolve_socket as resolve_clipboard_worker_socket,
};
#[cfg(windows)]
pub(crate) use windows::paths::clipboard_log_candidates;
#[cfg(windows)]
pub(crate) use windows::{
    autostart, control, diagnostics, enable_dwm_shadow, limina_service_installed,
    open_network_settings, paths, public_network_active, run_elevated_cli, service,
    set_dwm_transparent, set_no_activate, setup, shortcuts_inhibitor::ShortcutsInhibitor, shutdown,
    start_portable_node,
};
#[cfg(windows)]
pub(crate) use windows_clipboard::run as run_clipboard_worker;
#[cfg(windows)]
pub(crate) use windows_overlay::notify as notify_visual_cue;

fn clipboard_card_marker_path() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .filter(|value| !value.is_empty())
                    .map(|profile| {
                        std::path::PathBuf::from(profile)
                            .join("AppData")
                            .join("Local")
                    })
            })?;
        Some(base.join("limina").join("clipboard-card.active"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
            .map(|dir| {
                std::path::PathBuf::from(dir)
                    .join("limina")
                    .join("clipboard-card.active")
            })
    }
}

#[derive(Debug, Default)]
pub(crate) struct ClipboardCardMarker {
    path: Option<std::path::PathBuf>,
    active: bool,
}

impl ClipboardCardMarker {
    pub(crate) fn new() -> Self {
        Self {
            path: clipboard_card_marker_path(),
            active: false,
        }
    }

    pub(crate) fn set(&mut self, active: bool) {
        if active == self.active {
            return;
        }
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if active {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(path, format!("{}\n", std::process::id())).is_ok() {
                self.active = true;
            }
        } else {
            let removed = match std::fs::remove_file(path) {
                Ok(()) => true,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            };
            if removed {
                self.active = false;
            }
        }
    }
}

impl Drop for ClipboardCardMarker {
    fn drop(&mut self) {
        if self.active {
            self.set(false);
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const SHORTCUT_MODIFIER_NAMES: [&str; 8] = [
    "LCtrl", "RCtrl", "LShift", "RShift", "LAlt", "RAlt", "LSuper", "RSuper",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionError {
    PermissionCancelled,
    PermissionStartFailed,
    PermissionFinishFailed,
    PermissionResultUnknown,
    ProgramMissing,
    CommandMissing,
    CommandFailed,
    ServiceStartFailed,
    ServiceNotRunning,
    PortableUnsupported,
    PortableFilesMissing,
    PortableStartFailed,
}

impl ActionError {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::PermissionCancelled => "permission_cancelled",
            Self::PermissionStartFailed => "permission_start_failed",
            Self::PermissionFinishFailed => "permission_finish_failed",
            Self::PermissionResultUnknown => "permission_result_unknown",
            Self::ProgramMissing => "program_missing",
            Self::CommandMissing => "command_missing",
            Self::CommandFailed => "command_failed",
            Self::ServiceStartFailed => "service_start_failed",
            Self::ServiceNotRunning => "service_not_running",
            Self::PortableUnsupported => "portable_unsupported",
            Self::PortableFilesMissing => "portable_files_missing",
            Self::PortableStartFailed => "portable_start_failed",
        }
    }

    pub(crate) fn from_code(code: &str) -> Option<Self> {
        const ALL: [ActionError; 12] = [
            ActionError::PermissionCancelled,
            ActionError::PermissionStartFailed,
            ActionError::PermissionFinishFailed,
            ActionError::PermissionResultUnknown,
            ActionError::ProgramMissing,
            ActionError::CommandMissing,
            ActionError::CommandFailed,
            ActionError::ServiceStartFailed,
            ActionError::ServiceNotRunning,
            ActionError::PortableUnsupported,
            ActionError::PortableFilesMissing,
            ActionError::PortableStartFailed,
        ];
        ALL.into_iter().find(|error| error.code() == code.trim())
    }

    pub(crate) fn from_io(error: &std::io::Error) -> Option<Self> {
        Self::from_code(&error.to_string())
    }

    pub(crate) fn message(self) -> String {
        use crate::i18n::{Key, t};
        match self {
            Self::PermissionCancelled => t(Key::ErrorPermissionCancelled).to_owned(),
            Self::PermissionStartFailed => t(Key::ErrorPermissionStartFailed).to_owned(),
            Self::PermissionFinishFailed => t(Key::ErrorPermissionFinishFailed).to_owned(),
            Self::PermissionResultUnknown => t(Key::ErrorPermissionResultUnknown).to_owned(),
            Self::ProgramMissing => t(Key::ErrorProgramMissing).to_owned(),
            Self::CommandMissing => t(Key::ErrorCommandMissing).to_owned(),
            Self::CommandFailed => t(Key::ErrorCommandFailed).to_owned(),
            Self::ServiceStartFailed => t(Key::ErrorServiceStartFailed).to_owned(),
            Self::ServiceNotRunning => t(Key::ErrorServiceNotRunning).to_owned(),
            Self::PortableUnsupported => t(Key::ErrorPortableUnsupported).to_owned(),
            Self::PortableFilesMissing => t(Key::ErrorPortableFilesMissing).to_owned(),
            Self::PortableStartFailed => t(Key::ErrorPortableStartFailed).to_owned(),
        }
    }
}

/// Width of the frameless resize hit zone, in logical points.
pub(crate) const RESIZE_EDGE_WIDTH: f32 = 7.0;

/// One of the eight frameless resize directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

impl ResizeEdge {
    pub(crate) fn hit_test(position: (f32, f32), size: (f32, f32), margin: f32) -> Option<Self> {
        let (x, y) = position;
        let (width, height) = size;
        if !margin.is_finite()
            || margin <= 0.0
            || !width.is_finite()
            || width <= 0.0
            || !height.is_finite()
            || height <= 0.0
        {
            return None;
        }
        if x < 0.0 || y < 0.0 || x > width || y > height {
            return None;
        }
        let left = x <= margin;
        let right = x >= width - margin;
        let top = y <= margin;
        let bottom = y >= height - margin;
        match (left, right, top, bottom) {
            (true, _, true, _) => Some(Self::NorthWest),
            (false, true, true, _) => Some(Self::NorthEast),
            (true, _, false, true) => Some(Self::SouthWest),
            (false, true, false, true) => Some(Self::SouthEast),
            (true, _, false, false) => Some(Self::West),
            (false, true, false, false) => Some(Self::East),
            (false, false, true, false) => Some(Self::North),
            (false, false, false, true) => Some(Self::South),
            _ => None,
        }
    }

    pub(crate) fn cursor_icon(self) -> winit::window::CursorIcon {
        use winit::window::CursorIcon;
        match self {
            Self::North | Self::South => CursorIcon::NsResize,
            Self::East | Self::West => CursorIcon::EwResize,
            Self::NorthWest | Self::SouthEast => CursorIcon::NwseResize,
            Self::NorthEast | Self::SouthWest => CursorIcon::NeswResize,
        }
    }

    pub(crate) fn resize_direction(self) -> winit::window::ResizeDirection {
        use winit::window::ResizeDirection;
        match self {
            Self::North => ResizeDirection::North,
            Self::South => ResizeDirection::South,
            Self::East => ResizeDirection::East,
            Self::West => ResizeDirection::West,
            Self::NorthEast => ResizeDirection::NorthEast,
            Self::NorthWest => ResizeDirection::NorthWest,
            Self::SouthEast => ResizeDirection::SouthEast,
            Self::SouthWest => ResizeDirection::SouthWest,
        }
    }
}

/// Update the precise left/right modifier mask from a winit keyboard event.
pub(crate) fn update_shortcut_modifier_mask(
    mask: u8,
    physical_key: winit::keyboard::PhysicalKey,
    state: winit::event::ElementState,
) -> u8 {
    use winit::event::ElementState;
    use winit::keyboard::{KeyCode, PhysicalKey};

    let PhysicalKey::Code(code) = physical_key else {
        return mask;
    };
    let bit = match code {
        KeyCode::ControlLeft => 0,
        KeyCode::ControlRight => 1,
        KeyCode::ShiftLeft => 2,
        KeyCode::ShiftRight => 3,
        KeyCode::AltLeft => 4,
        KeyCode::AltRight => 5,
        KeyCode::SuperLeft => 6,
        KeyCode::SuperRight => 7,
        _ => return mask,
    };
    match state {
        ElementState::Pressed => mask | (1 << bit),
        ElementState::Released => mask & !(1 << bit),
    }
}

/// Map a winit physical key code straight to the canonical shortcut name.
/// This path never passes through egui's logical-key filtering, so editing
/// shortcuts Ctrl+C/X/V, lock keys, keypad, media, and Pause all survive.
pub(crate) fn shortcut_key_name(code: winit::keyboard::KeyCode) -> Option<&'static str> {
    use winit::keyboard::KeyCode as K;
    Some(match code {
        K::ControlLeft => "LCtrl",
        K::ControlRight => "RCtrl",
        K::ShiftLeft => "LShift",
        K::ShiftRight => "RShift",
        K::AltLeft => "LAlt",
        K::AltRight => "RAlt",
        K::SuperLeft => "LSuper",
        K::SuperRight => "RSuper",
        K::Escape => "esc",
        K::Backquote => "grave",
        K::Digit1 => "1",
        K::Digit2 => "2",
        K::Digit3 => "3",
        K::Digit4 => "4",
        K::Digit5 => "5",
        K::Digit6 => "6",
        K::Digit7 => "7",
        K::Digit8 => "8",
        K::Digit9 => "9",
        K::Digit0 => "0",
        K::Minus => "minus",
        K::Equal => "equal",
        K::Backspace => "backspace",
        K::Tab => "tab",
        K::KeyQ => "q",
        K::KeyW => "w",
        K::KeyE => "e",
        K::KeyR => "r",
        K::KeyT => "t",
        K::KeyY => "y",
        K::KeyU => "u",
        K::KeyI => "i",
        K::KeyO => "o",
        K::KeyP => "p",
        K::BracketLeft => "leftbrace",
        K::BracketRight => "rightbrace",
        K::Backslash => "backslash",
        K::IntlBackslash => "102nd",
        K::CapsLock => "capslock",
        K::KeyA => "a",
        K::KeyS => "s",
        K::KeyD => "d",
        K::KeyF => "f",
        K::KeyG => "g",
        K::KeyH => "h",
        K::KeyJ => "j",
        K::KeyK => "k",
        K::KeyL => "l",
        K::Semicolon => "semicolon",
        K::Quote => "apostrophe",
        K::Enter => "enter",
        K::KeyZ => "z",
        K::KeyX => "x",
        K::KeyC => "c",
        K::KeyV => "v",
        K::KeyB => "b",
        K::KeyN => "n",
        K::KeyM => "m",
        K::Comma => "comma",
        K::Period => "period",
        K::Slash => "slash",
        K::Space => "space",
        K::F1 => "f1",
        K::F2 => "f2",
        K::F3 => "f3",
        K::F4 => "f4",
        K::F5 => "f5",
        K::F6 => "f6",
        K::F7 => "f7",
        K::F8 => "f8",
        K::F9 => "f9",
        K::F10 => "f10",
        K::F11 => "f11",
        K::F12 => "f12",
        K::F13 => "f13",
        K::F14 => "f14",
        K::F15 => "f15",
        K::F16 => "f16",
        K::F17 => "f17",
        K::F18 => "f18",
        K::F19 => "f19",
        K::F20 => "f20",
        K::F21 => "f21",
        K::F22 => "f22",
        K::F23 => "f23",
        K::F24 => "f24",
        K::PrintScreen => "printscreen",
        K::ScrollLock => "scrolllock",
        K::Pause => "pause",
        K::Insert => "insert",
        K::Home => "home",
        K::PageUp => "pageup",
        K::Delete => "delete",
        K::End => "end",
        K::PageDown => "pagedown",
        K::ArrowRight => "right",
        K::ArrowLeft => "left",
        K::ArrowDown => "down",
        K::ArrowUp => "up",
        K::NumLock => "numlock",
        K::NumpadDivide => "kpslash",
        K::NumpadMultiply | K::NumpadStar => "kpasterisk",
        K::NumpadSubtract => "kpminus",
        K::NumpadAdd => "kpplus",
        K::NumpadEnter => "kpenter",
        K::NumpadEqual => "kpequal",
        K::Numpad0 => "kp0",
        K::Numpad1 => "kp1",
        K::Numpad2 => "kp2",
        K::Numpad3 => "kp3",
        K::Numpad4 => "kp4",
        K::Numpad5 => "kp5",
        K::Numpad6 => "kp6",
        K::Numpad7 => "kp7",
        K::Numpad8 => "kp8",
        K::Numpad9 => "kp9",
        K::NumpadDecimal | K::NumpadComma => "kpdot",
        K::ContextMenu => "menu",
        K::AudioVolumeMute => "mute",
        K::AudioVolumeDown => "volumedown",
        K::AudioVolumeUp => "volumeup",
        K::MediaTrackNext => "nextsong",
        K::MediaPlayPause => "playpause",
        K::MediaTrackPrevious => "prevsong",
        K::MediaStop => "stopcd",
        _ => return None,
    })
}

const SHORTCUT_MODIFIER_MASK_ID: &str = "limina-shortcut-modifier-mask";

pub(crate) fn store_shortcut_modifier_mask(ctx: &egui::Context, mask: u8) {
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new(SHORTCUT_MODIFIER_MASK_ID), mask);
    });
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn shortcut_modifier_mask(ctx: &egui::Context) -> u8 {
    ctx.data(|data| {
        data.get_temp::<u8>(egui::Id::new(SHORTCUT_MODIFIER_MASK_ID))
            .unwrap_or(0)
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SetupError {
    SudoFailed(String),
    #[cfg_attr(all(windows, not(test)), expect(dead_code))]
    PkexecFailed(String),
    #[cfg_attr(all(windows, not(test)), expect(dead_code))]
    HelperMissing,
    #[cfg_attr(not(test), expect(dead_code))]
    Unsupported,
    #[cfg_attr(all(windows, not(test)), expect(dead_code))]
    Multiple(Vec<SetupError>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::event::ElementState;
    use winit::keyboard::{KeyCode, PhysicalKey};
    use winit::window::{CursorIcon, ResizeDirection};

    #[test]
    fn resize_edges_cover_eight_directions_with_seven_pixel_corner_hit_zones() {
        let size = (540.0, 560.0);
        let margin = 7.0;
        let cases = [
            (
                (0.0, 0.0),
                ResizeEdge::NorthWest,
                CursorIcon::NwseResize,
                ResizeDirection::NorthWest,
            ),
            (
                (size.0, 0.0),
                ResizeEdge::NorthEast,
                CursorIcon::NeswResize,
                ResizeDirection::NorthEast,
            ),
            (
                (0.0, size.1),
                ResizeEdge::SouthWest,
                CursorIcon::NeswResize,
                ResizeDirection::SouthWest,
            ),
            (
                (size.0, size.1),
                ResizeEdge::SouthEast,
                CursorIcon::NwseResize,
                ResizeDirection::SouthEast,
            ),
            (
                (size.0 / 2.0, 0.0),
                ResizeEdge::North,
                CursorIcon::NsResize,
                ResizeDirection::North,
            ),
            (
                (size.0 / 2.0, size.1),
                ResizeEdge::South,
                CursorIcon::NsResize,
                ResizeDirection::South,
            ),
            (
                (0.0, size.1 / 2.0),
                ResizeEdge::West,
                CursorIcon::EwResize,
                ResizeDirection::West,
            ),
            (
                (size.0, size.1 / 2.0),
                ResizeEdge::East,
                CursorIcon::EwResize,
                ResizeDirection::East,
            ),
        ];
        for (position, edge, cursor, direction) in cases {
            let hit = ResizeEdge::hit_test(position, size, margin);
            assert_eq!(hit, Some(edge), "position {position:?}");
            assert_eq!(edge.cursor_icon(), cursor, "edge {edge:?}");
            assert_eq!(edge.resize_direction(), direction, "edge {edge:?}");
        }
        assert_eq!(
            ResizeEdge::hit_test((margin, margin), size, margin),
            Some(ResizeEdge::NorthWest)
        );
        assert_eq!(
            ResizeEdge::hit_test((margin + 0.1, margin + 0.1), size, margin),
            None
        );
        assert_eq!(ResizeEdge::hit_test((-0.1, 10.0), size, margin), None);
        assert_eq!(
            ResizeEdge::hit_test((size.0 + 0.1, 10.0), size, margin),
            None
        );
        assert_eq!(
            ResizeEdge::hit_test((size.0 / 2.0, -1.0), size, margin),
            None
        );
        assert_eq!(
            ResizeEdge::hit_test((size.0 / 2.0, size.1 + 1.0), size, margin),
            None
        );
    }

    #[test]
    fn winit_modifier_events_map_exact_side_keys() {
        let cases = [
            (KeyCode::ControlLeft, 0u8, "LCtrl"),
            (KeyCode::ControlRight, 1, "RCtrl"),
            (KeyCode::ShiftLeft, 2, "LShift"),
            (KeyCode::ShiftRight, 3, "RShift"),
            (KeyCode::AltLeft, 4, "LAlt"),
            (KeyCode::AltRight, 5, "RAlt"),
            (KeyCode::SuperLeft, 6, "LSuper"),
            (KeyCode::SuperRight, 7, "RSuper"),
        ];
        for (key, bit, name) in cases {
            assert_eq!(SHORTCUT_MODIFIER_NAMES[usize::from(bit)], name);
            let pressed =
                update_shortcut_modifier_mask(0, PhysicalKey::Code(key), ElementState::Pressed);
            assert_eq!(pressed, 1 << bit, "pressed {key:?}");
            let repeated = update_shortcut_modifier_mask(
                pressed,
                PhysicalKey::Code(key),
                ElementState::Pressed,
            );
            assert_eq!(repeated, pressed, "repeat {key:?}");
            let released = update_shortcut_modifier_mask(
                pressed,
                PhysicalKey::Code(key),
                ElementState::Released,
            );
            assert_eq!(released, 0, "released {key:?}");
        }
        assert_eq!(
            update_shortcut_modifier_mask(
                0,
                PhysicalKey::Code(KeyCode::KeyA),
                ElementState::Pressed
            ),
            0
        );
    }

    #[test]
    fn winit_physical_recording_maps_filtered_keys_and_round_trips_parser() {
        let cases = [
            (KeyCode::KeyC, "c"),
            (KeyCode::KeyX, "x"),
            (KeyCode::KeyV, "v"),
            (KeyCode::Pause, "pause"),
            (KeyCode::PrintScreen, "printscreen"),
            (KeyCode::CapsLock, "capslock"),
            (KeyCode::NumLock, "numlock"),
            (KeyCode::ScrollLock, "scrolllock"),
            (KeyCode::ContextMenu, "menu"),
            (KeyCode::AudioVolumeMute, "mute"),
            (KeyCode::AudioVolumeDown, "volumedown"),
            (KeyCode::AudioVolumeUp, "volumeup"),
            (KeyCode::MediaPlayPause, "playpause"),
            (KeyCode::MediaTrackPrevious, "prevsong"),
            (KeyCode::MediaTrackNext, "nextsong"),
            (KeyCode::MediaStop, "stopcd"),
            (KeyCode::Numpad0, "kp0"),
            (KeyCode::Numpad9, "kp9"),
            (KeyCode::NumpadEnter, "kpenter"),
            (KeyCode::NumpadAdd, "kpplus"),
            (KeyCode::NumpadSubtract, "kpminus"),
            (KeyCode::NumpadMultiply, "kpasterisk"),
            (KeyCode::NumpadDivide, "kpslash"),
            (KeyCode::NumpadDecimal, "kpdot"),
            (KeyCode::ControlLeft, "LCtrl"),
            (KeyCode::ControlRight, "RCtrl"),
            (KeyCode::ShiftLeft, "LShift"),
            (KeyCode::ShiftRight, "RShift"),
            (KeyCode::AltLeft, "LAlt"),
            (KeyCode::AltRight, "RAlt"),
            (KeyCode::SuperLeft, "LSuper"),
            (KeyCode::SuperRight, "RSuper"),
            (KeyCode::F13, "f13"),
            (KeyCode::F24, "f24"),
            (KeyCode::IntlBackslash, "102nd"),
        ];
        for (code, expected) in cases {
            let name = shortcut_key_name(code).unwrap_or_else(|| panic!("missing {code:?}"));
            assert_eq!(name, expected, "{code:?}");
            limina_input::shortcuts::parse_shortcut(name)
                .unwrap_or_else(|error| panic!("{code:?} => {name}: {error}"));
        }
        assert_eq!(shortcut_key_name(KeyCode::Power), None);
    }

    #[test]
    fn shortcut_modifier_mask_round_trips_through_context_storage() {
        let ctx = egui::Context::default();
        assert_eq!(shortcut_modifier_mask(&ctx), 0);
        store_shortcut_modifier_mask(&ctx, 0b1010_0100);
        assert_eq!(shortcut_modifier_mask(&ctx), 0b1010_0100);
    }

    #[test]
    fn action_error_codes_are_stable_and_localized() {
        let cases = [
            (ActionError::PermissionCancelled, "permission_cancelled"),
            (
                ActionError::PermissionStartFailed,
                "permission_start_failed",
            ),
            (
                ActionError::PermissionFinishFailed,
                "permission_finish_failed",
            ),
            (
                ActionError::PermissionResultUnknown,
                "permission_result_unknown",
            ),
            (ActionError::ProgramMissing, "program_missing"),
            (ActionError::CommandMissing, "command_missing"),
            (ActionError::CommandFailed, "command_failed"),
            (ActionError::ServiceStartFailed, "service_start_failed"),
            (ActionError::ServiceNotRunning, "service_not_running"),
            (ActionError::PortableUnsupported, "portable_unsupported"),
            (ActionError::PortableFilesMissing, "portable_files_missing"),
            (ActionError::PortableStartFailed, "portable_start_failed"),
        ];
        crate::i18n::set_lang(crate::i18n::Lang::En);
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(ActionError::from_code(code), Some(error));
            let message = error.message();
            assert!(!message.trim().is_empty());
            assert!(!message.contains(code));
            assert!(!message.contains('_'));
        }
        let zh = crate::i18n::text(
            crate::i18n::Lang::Zh,
            crate::i18n::Key::ErrorPermissionCancelled,
        );
        assert!(zh.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)));
        crate::i18n::set_lang(crate::i18n::Lang::En);
        assert_eq!(
            ActionError::from_io(&std::io::Error::other("portable_files_missing")),
            Some(ActionError::PortableFilesMissing)
        );
    }
}
