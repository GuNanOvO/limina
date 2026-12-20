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
#[cfg(unix)]
mod serve;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows_main;

fn install_abort_on_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        std::process::abort();
    }));
}

#[cfg(unix)]
fn main() {
    install_abort_on_panic_hook();
    if let Err(err) = unix::harden_process() {
        eprintln!("limina-helper: {err}");
        std::process::exit(1);
    }
    if let Err(err) = unix::run() {
        eprintln!("limina-helper: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_abort_on_panic_hook();
    windows_main::run()
}
