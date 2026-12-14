use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{Command, PairingInfo, Reply, ReplyCode, SettingsPatch, Status};
use tokio::sync::mpsc::UnboundedReceiver;

use limina_input::shortcuts::{Shortcut, is_modifier_key, parse_shortcut};

use crate::i18n::{self, Key, t};
use crate::platform::setup::SetupError;

mod control;
mod worker;

use control::*;
pub use worker::worker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Status,
    Pairing,
    Layout,
    Settings,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub visible: bool,
    pub view: View,
    pub status: Status,
    pub pairing: Option<PairingInfo>,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub address: String,
    pub code: String,
    pub tray_available: bool,
    pub last_pairing_result: Option<String>,
    pub discovered: Vec<limina_discovery::Discovered>,
    pub discovery_busy: bool,
    pub link_error: Option<String>,
    pub confirm: Option<ConfirmKind>,
    pub auto_resume_pending: bool,
    pub receiver: ReceiverSettings,
    pub pairing_return: View,
    pub diagnostics_open: bool,
    pub close_request: bool,
    pub shortcut_capture: Option<ShortcutCapture>,
    pub emergency_capture: Option<ShortcutCapture>,
}

pub(crate) fn pretty_key(name: &str) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => "Ctrl".to_owned(),
        "lctrl" | "leftctrl" | "leftcontrol" => "LCtrl".to_owned(),
        "rctrl" | "rightctrl" | "rightcontrol" => "RCtrl".to_owned(),
        "shift" => "Shift".to_owned(),
        "lshift" | "leftshift" => "LShift".to_owned(),
        "rshift" | "rightshift" => "RShift".to_owned(),
        "alt" | "option" => "Alt".to_owned(),
        "lalt" | "leftalt" => "LAlt".to_owned(),
        "ralt" | "rightalt" => "RAlt".to_owned(),
        "super" | "meta" | "leftmeta" | "leftsuper" | "command" | "cmd" | "win" | "lsuper"
        | "lwin" => "Win".to_owned(),
        "rsuper" | "rightmeta" | "rightsuper" | "rwin" => "RWin".to_owned(),
        "leftbrace" => "[".to_owned(),
        "rightbrace" => "]".to_owned(),
        "backslash" => "\\".to_owned(),
        "semicolon" => ";".to_owned(),
        "apostrophe" => "'".to_owned(),
        "grave" | "backtick" => "`".to_owned(),
        "comma" => ",".to_owned(),
        "period" => ".".to_owned(),
        "slash" => "/".to_owned(),
        "minus" => "-".to_owned(),
        "equal" => "=".to_owned(),
        "space" => "Space".to_owned(),
        "esc" | "escape" => "Esc".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "tab" => "Tab".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" | "pgup" => "PageUp".to_owned(),
        "pagedown" | "pgdn" => "PageDown".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        other if other.chars().count() == 1 => other.to_ascii_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Raw shortcut used by the daemon for the effective emergency gesture.
pub fn effective_emergency_shortcut_input(status: &Status) -> String {
    let configured = status.emergency_shortcut.trim();
    if !configured.is_empty() {
        configured.to_owned()
    } else if status.emergency_single_key {
        "F12".to_owned()
    } else {
        "Ctrl+Alt+Shift+F12".to_owned()
    }
}

pub fn emergency_shortcut_label(status: &Status) -> String {
    effective_emergency_shortcut_input(status)
        .split('+')
        .map(|part| pretty_key(part.trim()))
        .collect::<Vec<_>>()
        .join(" + ")
}

fn is_single_modifier_shortcut(input: &str) -> bool {
    parse_shortcut(input)
        .map(|shortcut| shortcut.keys.len() == 1 && is_modifier_key(shortcut.key))
        .unwrap_or(false)
}

pub fn effective_emergency_trigger_mode(status: &Status) -> &'static str {
    match status.emergency_trigger_mode.as_str() {
        "press" => "press",
        "hold" => "hold",
        "multi_tap" => "multi_tap",
        _ => {
            let input = effective_emergency_shortcut_input(status);
            if status.emergency_single_key || is_single_modifier_shortcut(&input) {
                "hold"
            } else {
                "press"
            }
        }
    }
}

pub fn emergency_trigger_label(status: &Status) -> String {
    let mode = effective_emergency_trigger_mode(status);
    let label = match mode {
        "hold" => i18n::format(
            Key::StatusEmergencyTriggerHold,
            &[("ms", &status.emergency_hold_ms.to_string())],
        ),
        "multi_tap" => {
            let taps = if status.emergency_tap_count == 0 {
                2
            } else {
                status.emergency_tap_count
            };
            i18n::format(
                Key::StatusEmergencyTriggerMultiTap,
                &[
                    ("taps", &taps.to_string()),
                    ("ms", &status.emergency_double_tap_ms.to_string()),
                ],
            )
        }
        _ => t(Key::StatusEmergencyTriggerPress).to_owned(),
    };
    if status.emergency_allow_inactive {
        format!("{label} · {}", t(Key::StatusEmergencyInactiveAllowed))
    } else {
        label
    }
}

pub fn emergency_summary_label(status: &Status) -> String {
    format!(
        "{} · {}",
        emergency_shortcut_label(status),
        emergency_trigger_label(status)
    )
}

pub fn shortcut_is_single_key(chord: &str) -> bool {
    parse_shortcut(chord.trim())
        .map(|shortcut| shortcut.keys.len() == 1)
        .unwrap_or(false)
}

/// Editable copy of the receiver-local preferences shown in Settings.
/// The daemon's status is authoritative, but the periodic refresh must not
/// overwrite a value while it is being edited, so the view works on this
/// buffer and the worker re-syncs it after updates settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverSettings {
    pub blocked_shortcuts: Vec<ShortcutRow>,
    pub emergency_shortcut: ShortcutRow,
    pub emergency_single_key: bool,
    pub emergency_trigger_mode: String,
    pub emergency_tap_count: u32,
    pub emergency_hold_ms: u64,
    pub emergency_double_tap_ms: u64,
    pub emergency_allow_inactive: bool,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    pub pointer_scale_milli: u16,
    pub focus_lock: bool,
    pub remote_unlock: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutRow {
    pub slots: Vec<String>,
}

impl Default for ShortcutRow {
    fn default() -> Self {
        Self {
            slots: vec![String::new()],
        }
    }
}

impl ShortcutRow {
    pub fn from_chord(text: &str) -> Self {
        let slots: Vec<String> = text.split('+').map(|part| part.trim().to_owned()).collect();
        if slots.is_empty() {
            Self::default()
        } else {
            Self { slots }
        }
    }

    fn effective_slots(&self) -> Vec<&str> {
        let end = self
            .slots
            .iter()
            .rposition(|slot| !slot.trim().is_empty())
            .map_or(0, |index| index + 1);
        self.slots[..end].iter().map(|slot| slot.trim()).collect()
    }

    pub fn chord(&self) -> String {
        self.effective_slots().join("+")
    }

    pub fn apply_capture(&mut self, slot: usize, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let original_len = self.slots.len();
        while self.slots.len() < slot {
            self.slots.push(String::new());
        }
        if slot >= self.slots.len() {
            self.slots.extend(keys.iter().cloned());
            self.slots.push(String::new());
            return;
        }
        let was_last = slot + 1 == original_len;
        self.slots.splice(slot..=slot, keys.iter().cloned());
        if was_last {
            self.slots.push(String::new());
        }
    }

    pub fn remove_slot(&mut self, slot: usize) {
        if slot < self.slots.len() {
            self.slots.remove(slot);
            if self.slots.is_empty() {
                self.slots.push(String::new());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutCapture {
    pub row: usize,
    pub slot: usize,
    pub filter: String,
    pub captured: Vec<String>,
}

impl Default for ReceiverSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: Vec::new(),
            emergency_shortcut: ShortcutRow::from_chord("Ctrl+Alt+Shift+F12"),
            emergency_single_key: false,
            emergency_trigger_mode: "press".to_owned(),
            emergency_tap_count: 2,
            emergency_hold_ms: 1200,
            emergency_double_tap_ms: 350,
            emergency_allow_inactive: false,
            corner_deadzone_px: 0,
            edge_dwell_ms: 0,
            pointer_scale_milli: 1000,
            focus_lock: false,
            remote_unlock: false,
        }
    }
}

impl ReceiverSettings {
    pub(crate) fn from_status(status: &Status) -> Self {
        Self {
            blocked_shortcuts: status
                .blocked_shortcuts
                .iter()
                .map(|shortcut| ShortcutRow::from_chord(shortcut))
                .collect(),
            emergency_shortcut: ShortcutRow::from_chord(&effective_emergency_shortcut_input(
                status,
            )),
            emergency_single_key: status.emergency_single_key,
            emergency_trigger_mode: effective_emergency_trigger_mode(status).to_owned(),
            emergency_tap_count: if status.emergency_tap_count == 0 {
                2
            } else {
                status.emergency_tap_count
            },
            emergency_hold_ms: status.emergency_hold_ms,
            emergency_double_tap_ms: status.emergency_double_tap_ms,
            emergency_allow_inactive: status.emergency_allow_inactive,
            corner_deadzone_px: status.corner_deadzone_px,
            edge_dwell_ms: status.edge_dwell_ms,
            pointer_scale_milli: status.pointer_scale_milli,
            focus_lock: status.focus_lock,
            remote_unlock: status.remote_unlock,
        }
    }

    pub fn emergency_settings_error(&self) -> Option<String> {
        let slots = self.emergency_shortcut.effective_slots();
        if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
            return Some(t(Key::SettingsShortcutIncomplete).to_owned());
        }
        let input = slots.join("+");
        if let Err(err) = parse_shortcut(&input) {
            return Some(i18n::format(
                Key::SettingsShortcutInvalid,
                &[("error", &err.to_string())],
            ));
        }
        if self.emergency_single_key && !shortcut_is_single_key(&input) {
            return Some(t(Key::SettingsEmergencySingleKeyError).to_owned());
        }
        if !matches!(
            self.emergency_trigger_mode.as_str(),
            "press" | "hold" | "multi_tap"
        ) {
            return Some(t(Key::SettingsEmergencyInvalidMode).to_owned());
        }
        if !(2..=5).contains(&self.emergency_tap_count) {
            return Some(t(Key::SettingsEmergencyTapRange).to_owned());
        }
        if self.emergency_hold_ms != 0 && !(250..=5000).contains(&self.emergency_hold_ms) {
            return Some(t(Key::SettingsEmergencyHoldRange).to_owned());
        }
        if self.emergency_double_tap_ms != 0
            && !(100..=1000).contains(&self.emergency_double_tap_ms)
        {
            return Some(t(Key::SettingsEmergencyDoubleTapRange).to_owned());
        }
        None
    }

    pub fn emergency_patch(&self) -> Result<SettingsPatch, String> {
        if let Some(error) = self.emergency_settings_error() {
            return Err(error);
        }
        Ok(SettingsPatch {
            emergency_shortcut: Some(self.emergency_shortcut.chord()),
            emergency_single_key: Some(self.emergency_single_key),
            emergency_trigger_mode: Some(self.emergency_trigger_mode.clone()),
            emergency_tap_count: Some(self.emergency_tap_count),
            emergency_hold_ms: Some(self.emergency_hold_ms),
            emergency_double_tap_ms: Some(self.emergency_double_tap_ms),
            emergency_allow_inactive: Some(self.emergency_allow_inactive),
            ..SettingsPatch::default()
        })
    }

    fn emergency_matches_patch(&self, patch: &SettingsPatch) -> bool {
        let mut any = false;
        if let Some(value) = patch.emergency_shortcut.as_deref() {
            any = true;
            if self.emergency_shortcut.chord() != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_single_key {
            any = true;
            if self.emergency_single_key != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_trigger_mode.as_deref() {
            any = true;
            if self.emergency_trigger_mode != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_tap_count {
            any = true;
            if self.emergency_tap_count != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_hold_ms {
            any = true;
            if self.emergency_hold_ms != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_double_tap_ms {
            any = true;
            if self.emergency_double_tap_ms != value {
                return false;
            }
        }
        if let Some(value) = patch.emergency_allow_inactive {
            any = true;
            if self.emergency_allow_inactive != value {
                return false;
            }
        }
        any
    }

    /// Apply daemon-canonical values only for fields whose submitted patch
    /// still matches the local buffer; newer active edits are preserved.
    pub(crate) fn sync_after_patch(&mut self, status: &Status, patch: &SettingsPatch) {
        let fresh = Self::from_status(status);
        if let Some(shortcuts) = &patch.blocked_shortcuts {
            let current: Vec<String> = self
                .blocked_shortcuts
                .iter()
                .map(ShortcutRow::chord)
                .collect();
            if &current == shortcuts {
                self.blocked_shortcuts = fresh.blocked_shortcuts;
            }
        }
        if patch
            .corner_deadzone_px
            .is_some_and(|value| self.corner_deadzone_px == value)
        {
            self.corner_deadzone_px = fresh.corner_deadzone_px;
        }
        if patch
            .edge_dwell_ms
            .is_some_and(|value| self.edge_dwell_ms == value)
        {
            self.edge_dwell_ms = fresh.edge_dwell_ms;
        }
        if patch
            .pointer_scale_milli
            .is_some_and(|value| self.pointer_scale_milli == value)
        {
            self.pointer_scale_milli = fresh.pointer_scale_milli;
        }
        if patch
            .focus_lock
            .is_some_and(|value| self.focus_lock == value)
        {
            self.focus_lock = fresh.focus_lock;
        }
        if patch
            .remote_unlock
            .is_some_and(|value| self.remote_unlock == value)
        {
            self.remote_unlock = fresh.remote_unlock;
        }
        if self.emergency_matches_patch(patch) {
            self.emergency_shortcut = fresh.emergency_shortcut;
            self.emergency_single_key = fresh.emergency_single_key;
            self.emergency_trigger_mode = fresh.emergency_trigger_mode;
            self.emergency_tap_count = fresh.emergency_tap_count;
            self.emergency_hold_ms = fresh.emergency_hold_ms;
            self.emergency_double_tap_ms = fresh.emergency_double_tap_ms;
            self.emergency_allow_inactive = fresh.emergency_allow_inactive;
        }
    }
}

/// Immediate validation for the structured editor. A trailing empty slot is
/// an editing affordance; an empty slot in the middle is incomplete.
pub fn shortcut_row_errors(rows: &[ShortcutRow]) -> Vec<Option<String>> {
    let mut errors = Vec::with_capacity(rows.len());
    let mut seen: Vec<Shortcut> = Vec::new();
    for row in rows {
        let slots = row.effective_slots();
        if slots.is_empty() || slots.iter().any(|slot| slot.is_empty()) {
            errors.push(Some(t(Key::SettingsShortcutIncomplete).to_owned()));
            continue;
        }
        let input = slots.join("+");
        match parse_shortcut(&input) {
            Err(err) => errors.push(Some(i18n::format(
                Key::SettingsShortcutInvalid,
                &[("error", &err.to_string())],
            ))),
            Ok(shortcut) => {
                if let Some(reason) = shortcut.reserved_reason() {
                    errors.push(Some(i18n::format(
                        Key::SettingsShortcutReserved,
                        &[("reason", reason)],
                    )));
                } else if seen.iter().any(|existing| existing.same_chord(&shortcut)) {
                    errors.push(Some(t(Key::SettingsShortcutDuplicate).to_owned()));
                } else {
                    seen.push(shortcut);
                    errors.push(None);
                }
            }
        }
    }
    errors
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    LeaveNetwork { id: String, name: String },
    CloseNetwork { id: String, name: String },
}

impl Default for Model {
    fn default() -> Self {
        Self {
            visible: false,
            view: View::Status,
            status: Status::default(),
            pairing: None,
            busy: false,
            error: None,
            notice: None,
            address: String::new(),
            code: String::new(),
            tray_available: false,
            last_pairing_result: None,
            discovered: Vec::new(),
            discovery_busy: false,
            link_error: None,
            confirm: None,
            auto_resume_pending: false,
            receiver: ReceiverSettings::default(),
            pairing_return: View::Layout,
            diagnostics_open: false,
            close_request: false,
            shortcut_capture: None,
            emergency_capture: None,
        }
    }
}

impl Model {
    #[cfg(unix)]
    pub fn mode_line(&self) -> String {
        if self.status.role.is_empty() {
            t(Key::StatusWaitingForDaemon).to_owned()
        } else {
            i18n::format(
                Key::StatusModeLine,
                &[("role", &self.status.role), ("mode", &self.status.mode)],
            )
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Show,
    Minimize,
    Hide,
    Refresh,
    Reconnect,
    Operate(String),
    ReleaseTarget,
    Suspend,
    Resume,
    Away,
    ResumeNetwork,
    AutoResume,
    Initialize,
    Initialized(Result<String, String>),
    LanguageChanged,
    Pair,
    PairingBack,
    StartPairing,
    ShowLayout,
    ShowSettings,
    UpdateSettings(SettingsPatch),
    SetTopology(limina_proto::TopologyAnnounce),
    NetworkCreate,
    NetworkActivate(String),
    NetworkLeave(String),
    NetworkClose(String),
    Discover,
    Discovered(Result<Vec<limina_discovery::Discovered>, String>),
    Cancel,
    Submit {
        address: String,
        code: String,
    },
    PairConnectResult {
        token: u64,
        result: Box<Result<Reply, String>>,
    },
    Quit,
}

pub fn grouped_code(code: &str) -> String {
    if code.len() == 8 {
        format!("{} {}", &code[..4], &code[4..])
    } else {
        code.to_owned()
    }
}

pub fn bind_address(address: &str) -> String {
    for prefix in ["0.0.0.0:", "[::]:"] {
        if let Some(port) = address.strip_prefix(prefix) {
            return i18n::format(Key::PairingWildcardBind, &[("port", port)]);
        }
    }
    address.to_owned()
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

pub fn peer_short(peer: Option<&str>) -> String {
    match peer {
        Some(peer) if peer.len() > 8 => format!("{}…", &peer[..8]),
        Some(peer) => peer.to_owned(),
        None => t(Key::CommonNone).to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, set_lang};

    #[cfg(unix)]
    #[tokio::test]
    async fn control_inner_keeps_the_json_line_protocol() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept agent");
            let mut request = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut request)
                .await
                .expect("read control request");
            assert_eq!(request, "{\"cmd\":\"status\"}\n");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                .await
                .expect("write control reply");
        });
        let reply = control_inner(&socket, &Command::Status)
            .await
            .expect("control reply");
        assert!(reply.ok);
        server.await.expect("control server");
    }

    #[test]
    fn control_timeout_matches_command_urgency() {
        assert_eq!(command_timeout(&Command::Status), Duration::from_secs(2));
        assert_eq!(command_timeout(&Command::Shutdown), Duration::from_secs(2));
        assert_eq!(command_timeout(&Command::Away), Duration::from_secs(40));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_dispatches_manual_target_actions() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().expect("temporary control directory");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind control socket");
        let target = "00112233445566778899aabbccddeeff".to_owned();
        let operate = format!("{{\"cmd\":\"operate\",\"target\":\"{target}\"}}\n");
        let release = "{\"cmd\":\"release_target\"}\n".to_owned();
        let status = "{\"cmd\":\"status\"}\n".to_owned();
        let server = tokio::spawn(async move {
            let mut operated = false;
            let mut released = false;
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept agent");
                let mut line = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .await
                    .expect("read control request");
                if released {
                    // The worker always refreshes after a control action.
                    assert_eq!(line, status, "unexpected request after release");
                    stream
                        .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                        .await
                        .expect("write control reply");
                    break;
                }
                if line == status {
                    // The worker's periodic tick may interleave with actions.
                } else if line == operate {
                    assert!(!operated, "operate dispatched twice");
                    operated = true;
                } else if line == release {
                    assert!(operated, "release dispatched before operate");
                    released = true;
                } else {
                    panic!("unexpected control request: {line:?}");
                }
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"ok\"}\n")
                    .await
                    .expect("write control reply");
            }
        });

        let model = Arc::new(Mutex::new(Model::default()));
        let (actions_tx, actions_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(worker(
            socket,
            model.clone(),
            actions_tx.clone(),
            actions_rx,
            Arc::new(Mutex::new(None)),
            None,
        ));
        actions_tx
            .send(Action::Operate(target))
            .expect("queue operate");
        actions_tx
            .send(Action::ReleaseTarget)
            .expect("queue release");
        drop(actions_tx);

        // The worker keeps its own action sender for spawned tasks, so the
        // channel cannot be closed from the test. The fake control server is
        // the completion signal: it answers the refresh after the release.
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("control server completes")
            .expect("control server");
        worker.abort();
        let _ = worker.await;
        assert!(model.lock().expect("model mutex").error.is_none());
    }

    #[test]
    fn code_is_grouped_for_display() {
        assert_eq!(grouped_code("12345678"), "1234 5678");
        assert_eq!(grouped_code("123"), "123");
    }

    #[test]
    fn wildcard_bind_address_is_not_shown_as_connectable() {
        set_lang(Lang::En);
        assert_eq!(
            bind_address("0.0.0.0:7382"),
            "port 7382 (enter this host's address)"
        );
        assert_eq!(bind_address("127.0.0.1:7382"), "127.0.0.1:7382");
    }

    #[test]
    fn peer_is_shortened() {
        set_lang(Lang::En);
        assert_eq!(peer_short(Some("0123456789abcdef")), "01234567…");
        assert_eq!(peer_short(None), "none");
    }

    #[test]
    fn default_model_is_hidden_status() {
        let model = Model::default();
        assert!(!model.visible);
        assert_eq!(model.view, View::Status);
    }
    #[test]
    fn shortcut_rows_capture_slots_and_validate_conflicts() {
        set_lang(Lang::En);
        let mut row = ShortcutRow::from_chord("a+b");
        row.apply_capture(2, &["c".to_owned()]);
        assert_eq!(row.chord(), "a+b+c");
        assert_eq!(row.slots.last().map(String::as_str), Some(""));
        let mut middle = ShortcutRow::from_chord("Ctrl+Alt+a");
        middle.apply_capture(1, &["Shift".to_owned()]);
        assert_eq!(middle.chord(), "Ctrl+Shift+a");
        let mut multi = ShortcutRow::from_chord("Ctrl+Alt+a");
        multi.apply_capture(1, &["Shift".to_owned(), "b".to_owned()]);
        assert_eq!(multi.chord(), "Ctrl+Shift+b+a");
        assert_eq!(multi.slots, vec!["Ctrl", "Shift", "b", "a"]);
        multi.remove_slot(1);
        assert_eq!(multi.chord(), "Ctrl+b+a");
        multi.remove_slot(0);
        assert_eq!(multi.chord(), "b+a");
        assert_eq!(multi.slots, vec!["b", "a"]);

        let mut rows = vec![ShortcutRow::from_chord("a+b+c")];
        assert_eq!(shortcut_row_errors(&rows), vec![None]);
        rows.push(ShortcutRow::from_chord("c+b+a"));
        assert!(
            shortcut_row_errors(&rows)[1]
                .as_deref()
                .is_some_and(|error| error.contains("duplicates"))
        );
        rows[1] = ShortcutRow::from_chord("Super+L");
        assert!(
            shortcut_row_errors(&rows)[1]
                .as_deref()
                .is_some_and(|error| error.contains("reserved"))
        );
        rows[1] = ShortcutRow::default();
        assert!(shortcut_row_errors(&rows)[1].is_some());
    }

    #[test]
    fn emergency_labels_cover_fallbacks_and_modes() {
        set_lang(Lang::En);
        let default = Status::default();
        assert_eq!(
            emergency_shortcut_label(&default),
            "Ctrl + Alt + Shift + F12"
        );
        assert_eq!(emergency_trigger_label(&default), "Press");

        let f12 = Status {
            emergency_shortcut: String::new(),
            emergency_single_key: true,
            emergency_trigger_mode: String::new(),
            emergency_hold_ms: 800,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&f12), "F12");
        assert_eq!(emergency_trigger_label(&f12), "Hold 800 ms");

        let rshift = Status {
            emergency_shortcut: "RShift".to_owned(),
            emergency_trigger_mode: "hold".to_owned(),
            emergency_hold_ms: 800,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&rshift), "RShift");
        assert_eq!(emergency_trigger_label(&rshift), "Hold 800 ms");

        let multi = Status {
            emergency_shortcut: "RShift".to_owned(),
            emergency_trigger_mode: "multi_tap".to_owned(),
            emergency_tap_count: 3,
            emergency_double_tap_ms: 250,
            emergency_allow_inactive: true,
            ..Status::default()
        };
        assert_eq!(emergency_shortcut_label(&multi), "RShift");
        assert_eq!(
            emergency_trigger_label(&multi),
            "Multi-tap ×3 (250 ms) · inactive allowed"
        );
    }

    #[test]
    fn model_sync_builds_emergency_patch_and_preserves_active_edits() {
        set_lang(Lang::En);
        let status = Status {
            emergency_shortcut: "RShift".to_owned(),
            emergency_single_key: true,
            emergency_trigger_mode: "multi_tap".to_owned(),
            emergency_tap_count: 3,
            emergency_hold_ms: 800,
            emergency_double_tap_ms: 250,
            emergency_allow_inactive: true,
            ..Status::default()
        };
        let mut receiver = ReceiverSettings::from_status(&status);
        assert_eq!(receiver.emergency_shortcut.chord(), "RShift");
        assert_eq!(receiver.emergency_trigger_mode, "multi_tap");
        let patch = receiver.emergency_patch().expect("valid emergency patch");
        assert_eq!(patch.emergency_shortcut.as_deref(), Some("RShift"));
        assert_eq!(patch.emergency_single_key, Some(true));
        assert_eq!(patch.emergency_trigger_mode.as_deref(), Some("multi_tap"));
        assert_eq!(patch.emergency_tap_count, Some(3));
        assert_eq!(patch.emergency_hold_ms, Some(800));
        assert_eq!(patch.emergency_double_tap_ms, Some(250));
        assert_eq!(patch.emergency_allow_inactive, Some(true));

        let mut inconsistent = receiver.clone();
        inconsistent.emergency_single_key = true;
        inconsistent.emergency_shortcut = ShortcutRow::from_chord("Ctrl+RShift");
        assert!(inconsistent.emergency_settings_error().is_some());

        receiver.emergency_hold_ms = 900;
        let mut updated = status.clone();
        updated.emergency_hold_ms = 900;
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(
            receiver.emergency_hold_ms, 900,
            "newer local edit must not be overwritten"
        );

        let mut receiver = ReceiverSettings::from_status(&status);
        let patch = receiver.emergency_patch().expect("valid emergency patch");
        let mut updated = status.clone();
        updated.emergency_hold_ms = 1000;
        receiver.sync_after_patch(&updated, &patch);
        assert_eq!(
            receiver.emergency_hold_ms, 1000,
            "matching submitted patch syncs daemon status"
        );
    }

    #[test]
    fn setup_errors_map_to_the_existing_messages() {
        use crate::platform::setup::SetupError;

        set_lang(Lang::En);
        assert_eq!(
            setup_error_text(SetupError::SudoFailed("denied".to_owned())),
            "sudo setup failed: denied"
        );
        assert_eq!(
            setup_error_text(SetupError::PkexecFailed("denied".to_owned())),
            "pkexec setup failed: denied"
        );
        assert_eq!(
            setup_error_text(SetupError::HelperMissing),
            "no sudo or pkexec authentication helper is available"
        );
        assert_eq!(
            setup_error_text(SetupError::Unsupported),
            "administrator setup failed"
        );
    }

    #[test]
    fn multiple_setup_failures_keep_both_messages() {
        use crate::platform::setup::SetupError;

        set_lang(Lang::En);
        assert_eq!(
            setup_error_text(SetupError::Multiple(vec![
                SetupError::SudoFailed("denied".to_owned()),
                SetupError::PkexecFailed("denied".to_owned()),
            ])),
            "sudo setup failed: denied\npkexec setup failed: denied"
        );
    }
}
