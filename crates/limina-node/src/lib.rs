//! Hardware-free node state shared by the daemon binary and its tests.
//! The binary keeps the hardware-facing runtime (helper IPC, evdev, D-Bus,
//! mesh loop) while this library owns the pure focus policy, the durable
//! network state, and the capture release ordering.

#![forbid(unsafe_code)]

pub mod edge_policy;
pub mod edge_push;
pub mod emergency;
pub mod focus;
pub mod helper_mode;
pub mod input_state;
pub mod naming;
pub mod network;
pub mod release;
pub mod session;
pub mod watchdog;
pub mod windows_session;

use std::fmt::Write as _;

/// Lowercase hex encoding used for peer ids on the wire and in status views.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
