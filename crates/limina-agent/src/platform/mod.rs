//! Operating-system integration for the tray agent.
//!
//! Linux and Windows details for paths, autostart, shutdown, privilege
//! escalation, service control, and opening paths live here; the rest of the
//! agent uses only this facade.

#[cfg(unix)]
mod unix;
#[cfg(any(test, windows))]
mod windows;
#[cfg(any(test, windows))]
mod windows_clipboard;

#[cfg(unix)]
pub(crate) use unix::{
    autostart, control, diagnostics, paths, service, setup, shortcut_modifier_mask, shutdown,
    start_portable_node,
};
#[cfg(windows)]
pub(crate) use windows::{
    autostart, control, diagnostics, limina_service_installed, open_network_settings, paths,
    public_network_active, run_elevated_cli, service, setup, shortcut_modifier_mask, shutdown,
    start_portable_node,
};
#[cfg(windows)]
pub(crate) use windows_clipboard::run as run_clipboard;

pub(crate) const SHORTCUT_MODIFIER_NAMES: [&str; 8] = [
    "leftctrl",
    "rctrl",
    "leftshift",
    "rshift",
    "leftalt",
    "ralt",
    "leftsuper",
    "rsuper",
];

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
