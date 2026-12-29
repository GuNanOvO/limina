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
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::control::{ControlLink, REQUEST_TIMEOUT};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const COMMAND_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_KDE_CONFIG_BYTES: u64 = 256 * 1024;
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

fn read_kde_config(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_KDE_CONFIG_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_KDE_CONFIG_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_KDE_CONFIG_BYTES.saturating_add(1))
        .read_to_string(&mut text)
        .ok()?;
    (u64::try_from(text.len()).unwrap_or(u64::MAX) <= MAX_KDE_CONFIG_BYTES).then_some(text)
}

fn read_kde_prefs() -> Option<TouchpadPrefs> {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    let path = kde_config_path_from(xdg_config_home.as_deref(), home.as_deref())?;
    let text = read_kde_config(&path)?;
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
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (output_tx, output_rx) = mpsc::channel();
    let _reader = std::thread::spawn(move || {
        let mut output = String::new();
        let limit = u64::try_from(MAX_COMMAND_OUTPUT_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut limited = stdout.take(limit);
        if limited.read_to_string(&mut output).is_ok() {
            let _ = output_tx.send(output);
        }
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let output = output_rx.recv_timeout(remaining).ok();
                return status
                    .success()
                    .then_some(output)
                    .flatten()
                    .filter(|text| text.len() <= MAX_COMMAND_OUTPUT_BYTES);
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
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config");
        let home = dir.path().join("home");
        let xdg = kde_config_path_from(Some(config.as_os_str()), Some(home.as_os_str()))
            .expect("xdg path");
        assert_eq!(xdg, config.join("kcminputrc"));
        let resolved = kde_config_path_from(None, Some(home.as_os_str())).expect("home path");
        assert_eq!(resolved, home.join(".config/kcminputrc"));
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
    fn kde_config_reader_bounds_size_and_rejects_non_regular_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(read_kde_config(dir.path()), None);
        let oversized = dir.path().join("oversized");
        std::fs::write(
            &oversized,
            "a".repeat(usize::try_from(MAX_KDE_CONFIG_BYTES).unwrap_or(0) + 1),
        )
        .expect("write oversized");
        assert_eq!(read_kde_config(&oversized), None);
        let valid = dir.path().join("kcminputrc");
        std::fs::write(&valid, "[Touchpad]\nTapToClick=true\nNaturalScroll=false\n")
            .expect("write valid");
        assert!(read_kde_config(&valid).is_some_and(|text| text.contains("TapToClick")));
    }

    #[test]
    fn command_timeout_returns_promptly_for_slow_commands() {
        let mut command = Command::new("sh");
        command.args(["-c", "exec sleep 1"]);
        let started = Instant::now();
        assert_eq!(
            run_command_with_timeout(&mut command, Duration::from_millis(40)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));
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
