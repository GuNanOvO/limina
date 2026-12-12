//! Operating-system integration for the tray agent.
//!
//! Linux and Windows details for paths, autostart, shutdown, privilege
//! escalation, service control, and opening paths live here; the rest of the
//! agent uses only this facade.

#[cfg(unix)]
mod unix;
#[cfg(any(test, windows))]
mod windows;

#[cfg(unix)]
pub(crate) use unix::{autostart, diagnostics, paths, service, setup, shutdown};
#[cfg(windows)]
pub(crate) use windows::{autostart, diagnostics, paths, service, setup, shutdown};

#[derive(Debug)]
pub(crate) enum SetupError {
    #[cfg_attr(windows, expect(dead_code))]
    SudoFailed(String),
    #[cfg_attr(windows, expect(dead_code))]
    PkexecFailed(String),
    #[cfg_attr(windows, expect(dead_code))]
    HelperMissing,
    #[cfg_attr(all(unix, not(test)), expect(dead_code))]
    Unsupported,
}
