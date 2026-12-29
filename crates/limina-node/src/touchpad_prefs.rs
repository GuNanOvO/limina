//! Shared Linux touchpad preference state between runtime and helper loop.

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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use limina_config::LocalSettings;

use crate::helper_bridge::{HelperCommand, HelperHandle, send_helper};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TouchpadPrefs {
    pub(crate) enabled: bool,
    pub(crate) tap_to_click: bool,
    pub(crate) natural_scroll: bool,
}

impl Default for TouchpadPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            tap_to_click: true,
            natural_scroll: false,
        }
    }
}

impl TouchpadPrefs {
    pub(crate) fn from_settings(settings: &LocalSettings) -> Self {
        Self {
            enabled: settings.capture_linux_touchpad,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
pub(crate) struct TouchpadPrefsHandle {
    enabled: AtomicBool,
    tap_to_click: AtomicBool,
    natural_scroll: AtomicBool,
}

impl Default for TouchpadPrefsHandle {
    fn default() -> Self {
        Self::new(TouchpadPrefs::default())
    }
}

impl TouchpadPrefsHandle {
    pub(crate) fn new(prefs: TouchpadPrefs) -> Self {
        Self {
            enabled: AtomicBool::new(prefs.enabled),
            tap_to_click: AtomicBool::new(prefs.tap_to_click),
            natural_scroll: AtomicBool::new(prefs.natural_scroll),
        }
    }

    pub(crate) fn snapshot(&self) -> TouchpadPrefs {
        TouchpadPrefs {
            enabled: self.enabled.load(Ordering::Acquire),
            tap_to_click: self.tap_to_click.load(Ordering::Acquire),
            natural_scroll: self.natural_scroll.load(Ordering::Acquire),
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) -> TouchpadPrefs {
        self.enabled.store(enabled, Ordering::Release);
        self.snapshot()
    }

    pub(crate) fn set_desktop(&self, tap_to_click: bool, natural_scroll: bool) -> TouchpadPrefs {
        self.tap_to_click.store(tap_to_click, Ordering::Release);
        self.natural_scroll.store(natural_scroll, Ordering::Release);
        self.snapshot()
    }
}

pub(crate) type SharedTouchpadPrefs = Arc<TouchpadPrefsHandle>;

pub(crate) async fn report_desktop_prefs(
    handle: &SharedTouchpadPrefs,
    helper: &Option<HelperHandle>,
    tap_to_click: bool,
    natural_scroll: bool,
) {
    let prefs = handle.set_desktop(tap_to_click, natural_scroll);
    let _ = send_helper(
        helper,
        HelperCommand::ConfigureTouchpad {
            enabled: prefs.enabled,
            tap_to_click: prefs.tap_to_click,
            natural_scroll: prefs.natural_scroll,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_desktop_updates_preserve_enabled() {
        let handle = TouchpadPrefsHandle::default();
        assert_eq!(
            handle.snapshot(),
            TouchpadPrefs {
                enabled: true,
                tap_to_click: true,
                natural_scroll: false,
            }
        );
        assert_eq!(
            handle.set_desktop(false, true),
            TouchpadPrefs {
                enabled: true,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
        assert_eq!(
            handle.set_enabled(false),
            TouchpadPrefs {
                enabled: false,
                tap_to_click: false,
                natural_scroll: true,
            }
        );
    }

    #[test]
    fn settings_projection_only_controls_enabled() {
        let settings = LocalSettings {
            capture_linux_touchpad: false,
            ..LocalSettings::default()
        };
        assert_eq!(
            TouchpadPrefs::from_settings(&settings),
            TouchpadPrefs {
                enabled: false,
                tap_to_click: true,
                natural_scroll: false,
            }
        );
    }
}
