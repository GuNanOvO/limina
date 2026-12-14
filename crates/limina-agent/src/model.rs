use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{Command, PairingInfo, Reply, ReplyCode, SettingsPatch, Status};
use tokio::sync::mpsc::UnboundedReceiver;

use limina_input::shortcuts::{Shortcut, parse_shortcut};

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
}

/// Editable copy of the receiver-local preferences shown in Settings.
/// The daemon's status is authoritative, but the periodic refresh must not
/// overwrite a value while it is being edited, so the view works on this
/// buffer and the worker re-syncs it after updates settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverSettings {
    pub blocked_shortcuts: Vec<ShortcutRow>,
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
            corner_deadzone_px: 0,
            edge_dwell_ms: 0,
            pointer_scale_milli: 1000,
            focus_lock: false,
            remote_unlock: false,
        }
    }
}

impl ReceiverSettings {
    fn from_status(status: &Status) -> Self {
        Self {
            blocked_shortcuts: status
                .blocked_shortcuts
                .iter()
                .map(|shortcut| ShortcutRow::from_chord(shortcut))
                .collect(),
            corner_deadzone_px: status.corner_deadzone_px,
            edge_dwell_ms: status.edge_dwell_ms,
            pointer_scale_milli: status.pointer_scale_milli,
            focus_lock: status.focus_lock,
            remote_unlock: status.remote_unlock,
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
    #[cfg(unix)]
    SetFocusLock(bool),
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
