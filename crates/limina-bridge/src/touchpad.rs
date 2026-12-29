//! Desktop touchpad preference reporter for Linux compositors.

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

use std::ffi::OsStr;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::control::{ControlLink, REQUEST_TIMEOUT};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(400);
const GNOME_TOUCHPAD_SCHEMA: &str = "org.gnome.desktop.peripherals.touchpad";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TouchpadPrefs {
    pub(crate) tap_to_click: bool,
    pub(crate) natural_scroll: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopKind {
    Kde,
    Gnome,
    Other,
}

#[derive(Debug, Default)]
struct PrefsReporter {
    last_sent: Option<TouchpadPrefs>,
    pending: Option<TouchpadPrefs>,
}

impl PrefsReporter {
    fn observe(&mut self, current: Option<TouchpadPrefs>) -> Option<TouchpadPrefs> {
        self.pending = current.filter(|prefs| Some(*prefs) != self.last_sent);
        self.pending
    }

    fn commit(&mut self, prefs: TouchpadPrefs) {
        self.last_sent = Some(prefs);
        self.pending = None;
    }
}

pub(crate) fn start(socket: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("limina-touchpad-prefs".to_owned())
        .spawn(move || {
            let mut link = ControlLink::with_timeout(socket, REQUEST_TIMEOUT);
            let mut reporter = PrefsReporter::default();
            loop {
                let _ = report_once(&mut link, &mut reporter);
                std::thread::sleep(POLL_INTERVAL);
            }
        });
}

fn report_once(link: &mut ControlLink, reporter: &mut PrefsReporter) -> bool {
    let Some(prefs) = reporter.observe(desktop_prefs()) else {
        return false;
    };
    let sent = link
        .request(&prefs_payload(prefs))
        .is_some_and(|reply| reply.ok);
    if sent {
        reporter.commit(prefs);
    }
    sent
}

fn prefs_payload(prefs: TouchpadPrefs) -> Value {
    json!({
        "cmd": "report_touchpad_prefs",
        "tap_to_click": prefs.tap_to_click,
        "natural_scroll": prefs.natural_scroll,
    })
}

fn parse_desktop(value: &str) -> DesktopKind {
    let lower = value.to_ascii_lowercase();
    if lower.contains("kde") || lower.contains("plasma") {
        DesktopKind::Kde
    } else if lower.contains("gnome") {
        DesktopKind::Gnome
    } else {
        DesktopKind::Other
    }
}

fn desktop_prefs() -> Option<TouchpadPrefs> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    match parse_desktop(&desktop) {
        DesktopKind::Kde => read_kde_prefs(),
        DesktopKind::Gnome => read_gnome_prefs(),
        DesktopKind::Other => None,
    }
}

fn kde_config_path_from(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("kcminputrc"));
    }
    home.filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".config").join("kcminputrc"))
}

fn read_kde_prefs() -> Option<TouchpadPrefs> {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    let path = kde_config_path_from(xdg_config_home.as_deref(), home.as_deref())?;
    let text = std::fs::read_to_string(path).ok()?;
    parse_kcminputrc(&text)
}

fn parse_bool_value(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_kcminputrc(text: &str) -> Option<TouchpadPrefs> {
    let mut in_touchpad = false;
    let mut tap_to_click = None;
    let mut natural_scroll = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            let section = section.to_ascii_lowercase();
            in_touchpad = section.contains("touchpad") || section.contains("libinput");
            continue;
        }
        if !in_touchpad {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        match key.as_str() {
            "taptoclick" | "tap-to-click" | "tap_to_click" => {
                tap_to_click = parse_bool_value(value);
            }
            "naturalscroll" | "natural-scroll" | "natural_scroll" => {
                natural_scroll = parse_bool_value(value);
            }
            _ => {}
        }
    }
    Some(TouchpadPrefs {
        tap_to_click: tap_to_click?,
        natural_scroll: natural_scroll?,
    })
}

fn parse_gsettings_bool(output: &str) -> Option<bool> {
    match output.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn run_command_with_timeout(command: &mut Command, timeout: Duration) -> Option<String> {
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut output = String::new();
                let mut stdout = child.stdout.take()?;
                let _ = stdout.read_to_string(&mut output);
                return status.success().then_some(output);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn gsettings_get(key: &str) -> Option<String> {
    let mut command = Command::new("gsettings");
    command.args(["get", GNOME_TOUCHPAD_SCHEMA, key]);
    run_command_with_timeout(&mut command, COMMAND_TIMEOUT)
}

fn read_gnome_prefs() -> Option<TouchpadPrefs> {
    let tap_to_click = parse_gsettings_bool(&gsettings_get("tap-to-click")?)?;
    let natural_scroll = parse_gsettings_bool(&gsettings_get("natural-scroll")?)?;
    Some(TouchpadPrefs {
        tap_to_click,
        natural_scroll,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kde_touchpad_section_keys() {
        let text = "\
[Mouse]\nTapToClick=true\nNaturalScroll=true\n\n[Libinput][2][2][SynPS/2 Synaptics TouchPad]\nTapToClick=false\nNaturalScroll=true\n";
        assert_eq!(
            parse_kcminputrc(text),
            Some(TouchpadPrefs {
                tap_to_click: false,
                natural_scroll: true,
            })
        );
    }

    #[test]
    fn kde_parser_requires_both_keys_in_matching_section() {
        let text = "[Mouse]\nTapToClick=true\nNaturalScroll=true\n";
        assert_eq!(parse_kcminputrc(text), None);
        let partial = "[Touchpad]\nTapToClick=true\n";
        assert_eq!(parse_kcminputrc(partial), None);
    }

    #[test]
    fn kde_config_path_prefers_xdg_then_home() {
        let xdg = kde_config_path_from(
            Some(OsStr::new("/tmp/config")),
            Some(OsStr::new("/home/me")),
        )
        .expect("xdg path");
        assert_eq!(xdg, PathBuf::from("/tmp/config/kcminputrc"));
        let home = kde_config_path_from(None, Some(OsStr::new("/home/me"))).expect("home path");
        assert_eq!(home, PathBuf::from("/home/me/.config/kcminputrc"));
        assert_eq!(kde_config_path_from(None, None), None);
    }

    #[test]
    fn parses_gsettings_booleans_and_desktop_names() {
        assert_eq!(parse_gsettings_bool("true\n"), Some(true));
        assert_eq!(parse_gsettings_bool(" false "), Some(false));
        assert_eq!(parse_gsettings_bool("uint32 1"), None);
        assert_eq!(parse_desktop("KDE"), DesktopKind::Kde);
        assert_eq!(parse_desktop("ubuntu:GNOME"), DesktopKind::Gnome);
        assert_eq!(parse_desktop("sway"), DesktopKind::Other);
    }

    #[test]
    fn reporter_dedupes_and_retries_until_commit() {
        let a = TouchpadPrefs {
            tap_to_click: true,
            natural_scroll: false,
        };
        let b = TouchpadPrefs {
            tap_to_click: false,
            natural_scroll: true,
        };
        let mut reporter = PrefsReporter::default();
        assert_eq!(reporter.observe(None), None);
        assert_eq!(reporter.observe(Some(a)), Some(a));
        assert_eq!(reporter.observe(Some(a)), Some(a));
        reporter.commit(a);
        assert_eq!(reporter.observe(Some(a)), None);
        assert_eq!(reporter.observe(Some(b)), Some(b));
        assert_eq!(reporter.observe(Some(b)), Some(b));
        assert_eq!(reporter.observe(None), None);
    }

    #[test]
    fn payload_matches_control_command_shape() {
        let prefs = TouchpadPrefs {
            tap_to_click: false,
            natural_scroll: true,
        };
        assert_eq!(
            prefs_payload(prefs),
            json!({
                "cmd": "report_touchpad_prefs",
                "tap_to_click": false,
                "natural_scroll": true,
            })
        );
    }
}
