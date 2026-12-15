//! Privileged input helper: the only process with evdev/uinput access.
//! `unsafe` is denied except for the single raw-descriptor adoption required
//! by systemd socket activation.
//!
//! The connection loop lives in `serve`; `unix` and `windows` are the platform
//! backends and own their captures, monitors, timers, and teardown.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]

#[cfg(unix)]
mod auth;
mod serve;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(any(windows, test))]
mod windows_clipboard;
#[cfg(windows)]
mod windows_main;

#[cfg(unix)]
fn main() {
    if let Err(err) = unix::run() {
        eprintln!("limina-helper: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    windows_main::run()
}
