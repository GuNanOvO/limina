use std::path::PathBuf;

use clap::Parser;
use limina_proto::InputEvent;

#[derive(Debug, Parser)]
#[command(name = "liminad", version, about = "Limina symmetric node daemon")]
pub(crate) struct Args {
    /// Mesh listener address.
    #[arg(long, default_value = "0.0.0.0:7381")]
    pub(crate) listen: String,
    /// Pairing listener address.
    #[arg(long, default_value = "0.0.0.0:7382")]
    pub(crate) pair_listen: String,
    /// Authenticated pointer-only UDP fast path bind port. 0 disables it.
    #[arg(long, default_value_t = limina_mesh::POINTER_UDP_PORT)]
    pub(crate) udp_port: u16,
    /// Port advertised to peers when the UDP bind is behind NAT/port
    /// forwarding. Defaults to the bound port.
    #[arg(long)]
    pub(crate) udp_advertise_port: Option<u16>,
    #[arg(long)]
    pub(crate) config_dir: Option<PathBuf>,
    #[arg(long)]
    pub(crate) runtime_dir: Option<PathBuf>,
    #[arg(long)]
    pub(crate) control_socket: Option<PathBuf>,
    #[arg(long)]
    pub(crate) helper_socket: Option<PathBuf>,
    #[arg(long)]
    pub(crate) target_uid: Option<u32>,
    /// logind seat whose active session and lock state gate input capture.
    #[arg(long, default_value = "seat0")]
    pub(crate) seat: String,
    #[arg(long)]
    pub(crate) control_group: Option<String>,
    #[arg(long)]
    pub(crate) dry_run_input: bool,
    /// Stable display name used by discovery and pairing.
    #[arg(long)]
    pub(crate) name: Option<String>,
    /// Answer UDP discovery queries on port 7384.
    #[arg(long)]
    pub(crate) discovery: bool,
    /// Enable clipboard sharing with paired peers. Off by default.
    #[arg(long)]
    pub(crate) clipboard: bool,
    /// Run under the Windows Service Control Manager.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    pub(crate) service: bool,
}

/// Local escape hatch for a single-keyboard setup: this chord is consumed by
/// the daemon on every node, including a non-focus source, and reclaims focus
/// locally with an explicit takeover.
#[derive(Default)]
pub(crate) struct FocusHotkey {
    ctrl: bool,
    alt: bool,
    shift: bool,
    f12_down: bool,
}

impl FocusHotkey {
    pub(crate) fn feed(&mut self, events: &[InputEvent]) -> bool {
        let mut trigger = false;
        for event in events {
            if event.kind != 1 {
                continue;
            }
            let pressed = event.value != 0;
            match event.code {
                29 | 97 => self.ctrl = pressed,  // KEY_LEFTCTRL / RIGHTCTRL
                56 | 100 => self.alt = pressed,  // KEY_LEFTALT / RIGHTALT
                42 | 54 => self.shift = pressed, // KEY_LEFTSHIFT / RIGHTSHIFT
                88 => {
                    // KEY_F12: trigger once on the initial press.
                    if event.value == 1 && !self.f12_down && self.ctrl && self.alt && self.shift {
                        trigger = true;
                    }
                    self.f12_down = pressed;
                }
                _ => {}
            }
        }
        trigger
    }
}

#[cfg(test)]
mod focus_hotkey_tests {
    use super::*;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    #[test]
    fn ctrl_alt_shift_f12_claims_focus() {
        let mut hotkey = FocusHotkey::default();
        assert!(!hotkey.feed(&[key(29, 1)]));
        assert!(!hotkey.feed(&[key(56, 1)]));
        assert!(!hotkey.feed(&[key(42, 1)]));
        assert!(hotkey.feed(&[key(88, 1)]));
        assert!(!hotkey.feed(&[key(88, 1)]));
    }

    #[test]
    fn incomplete_chord_does_not_trigger() {
        let mut hotkey = FocusHotkey::default();
        assert!(!hotkey.feed(&[key(29, 1), key(56, 1), key(88, 1)]));
    }
}
