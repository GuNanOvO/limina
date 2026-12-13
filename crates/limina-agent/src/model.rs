use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{Command, PairingInfo, Reply, ReplyCode, SettingsPatch, Status};
use tokio::sync::mpsc::UnboundedReceiver;

use limina_input::shortcuts::{Shortcut, parse_shortcut};

use crate::i18n::{self, Key, t};
use crate::platform::setup::SetupError;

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
        let mut slots = self.slots.clone();
        while slots.len() < slot {
            slots.push(String::new());
        }
        if keys.len() == 1 && slot < slots.len() {
            slots[slot] = keys[0].clone();
            if slot + 1 == slots.len() {
                slots.push(String::new());
            }
        } else {
            slots.truncate(slot);
            slots.extend(keys.iter().cloned());
            slots.push(String::new());
        }
        self.slots = slots;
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

fn command_timeout(command: &Command) -> Duration {
    match command {
        Command::Status | Command::Shutdown => Duration::from_secs(2),
        _ => Duration::from_secs(40),
    }
}

async fn control(socket: &Path, command: &Command) -> Result<Reply, String> {
    tokio::time::timeout(command_timeout(command), control_inner(socket, command))
        .await
        .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())?
}

async fn control_inner(socket: &Path, command: &Command) -> Result<Reply, String> {
    let mut client = crate::platform::control::connect(socket)
        .await
        .map_err(|err| i18n::format(Key::ErrorDaemonUnavailable, &[("error", &err.to_string())]))?;
    let line = serde_json::to_string(command).map_err(|err| err.to_string())?;
    client
        .write_line(&line)
        .await
        .map_err(|err| i18n::format(Key::ErrorControlWrite, &[("error", &err.to_string())]))?;
    let mut reply = String::new();
    client
        .read_line(&mut reply)
        .await
        .map_err(|err| i18n::format(Key::ErrorControlRead, &[("error", &err.to_string())]))?;
    serde_json::from_str(reply.trim())
        .map_err(|err| i18n::format(Key::ErrorInvalidReply, &[("error", &err.to_string())]))
}

fn reply_error_text(reply: &Reply) -> String {
    match reply.code {
        Some(code) => i18n::error_text(code, &reply.params),
        None => reply.message.clone(),
    }
}

fn setup_error_text(error: SetupError) -> String {
    match error {
        SetupError::SudoFailed(error) => i18n::format(Key::SetupSudoFailed, &[("error", &error)]),
        SetupError::PkexecFailed(error) => {
            i18n::format(Key::SetupPkexecFailed, &[("error", &error)])
        }
        SetupError::HelperMissing => t(Key::SetupHelperMissing).to_owned(),
        SetupError::Unsupported => t(Key::SetupFailed).to_owned(),
        SetupError::Multiple(errors) => errors
            .into_iter()
            .map(setup_error_text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn apply_reply(model: &Arc<Mutex<Model>>, reply: Reply) {
    let error_text = (!reply.ok).then(|| reply_error_text(&reply));
    if let Ok(mut model) = model.lock() {
        if let Some(status) = reply.status {
            model.status = status;
        }
        model.busy = false;
        if reply.ok {
            model.error = None;
        } else {
            model.error = error_text;
        }
    }
}

fn set_error(model: &Arc<Mutex<Model>>, error: String) {
    if let Ok(mut model) = model.lock() {
        model.busy = false;
        model.error = Some(error);
    }
}

fn set_visible(model: &Arc<Mutex<Model>>, visible: bool) {
    if let Ok(mut model) = model.lock() {
        model.visible = visible;
    }
}

async fn refresh(socket: &Path, model: &Arc<Mutex<Model>>) {
    match control(socket, &Command::Status).await {
        Ok(reply) => {
            if let Ok(mut model) = model.lock() {
                if let Some(status) = reply.status {
                    let was_offline = model.status.role.is_empty();
                    if model.view != View::Settings || was_offline {
                        model.receiver = ReceiverSettings::from_status(&status);
                    }
                    model.status = status;
                }
                model.link_error = None;
                let pairing = model.status.pairing.clone();
                if let Some(error) = model.status.pairing_error.clone() {
                    model.error = Some(error);
                    model.busy = false;
                    model.pairing = None;
                } else if let Some(result) = model.status.pairing_result.clone() {
                    if model.last_pairing_result.as_deref() != Some(result.as_str()) {
                        model.notice = Some(
                            match (
                                model.status.pairing_peer_name.as_deref(),
                                model.status.pairing_peer_fingerprint.as_deref(),
                                model.status.local_name.as_deref(),
                            ) {
                                (Some(peer), Some(fingerprint), Some(local)) => i18n::format(
                                    Key::NoticePairingCompletedDetail,
                                    &[
                                        ("peer", i18n::display_device_name(peer)),
                                        ("fingerprint", fingerprint),
                                        ("local", i18n::display_device_name(local)),
                                    ],
                                ),
                                _ => result.clone(),
                            },
                        );
                        if model.view == View::Pairing {
                            model.view = model.pairing_return;
                        }
                        model.last_pairing_result = Some(result);
                    }
                    model.pairing = pairing;
                } else if model.status.pairing_active {
                    if pairing.is_some() {
                        model.pairing = pairing;
                    }
                } else {
                    if pairing.is_none() && model.pairing.is_some() {
                        model.notice = Some(t(Key::PairingEnded).to_owned());
                    }
                    model.pairing = pairing;
                }
            }
        }
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                model.link_error = Some(err);
                model.busy = false;
                model.pairing = None;
                model.status.connected = false;
            }
        }
    }
}

async fn show_pair(socket: &Path, model: &Arc<Mutex<Model>>) {
    if let Ok(mut model) = model.lock() {
        model.visible = true;
        if model.view != View::Pairing {
            model.pairing_return = model.view;
        }
        model.view = View::Pairing;
        model.error = None;
    }
    refresh(socket, model).await;
}

async fn start_pairing(socket: &Path, model: &Arc<Mutex<Model>>) {
    if let Ok(mut model) = model.lock() {
        model.busy = true;
        model.error = None;
    }
    let reply = control(socket, &Command::PairStart { listen: None }).await;
    match reply {
        Ok(reply) => {
            let pairing = reply
                .status
                .as_ref()
                .and_then(|status| status.pairing.clone());
            apply_reply(model, reply);
            if let Ok(mut model) = model.lock() {
                if let Some(pairing) = pairing {
                    model.pairing = Some(pairing);
                }
                model.notice = None;
            }
        }
        Err(err) => {
            if let Ok(mut model) = model.lock() {
                model.busy = false;
                model.error = Some(err);
            }
        }
    }
}

async fn cancel(socket: &Path, model: &Arc<Mutex<Model>>) {
    let result = control(socket, &Command::PairCancel).await;
    if let Ok(mut model) = model.lock() {
        model.busy = false;
        if result.is_ok() {
            model.pairing = None;
            model.notice = Some(t(Key::NoticePairingCancelled).to_owned());
        } else if let Err(err) = result {
            model.error = Some(err);
        }
    }
}

async fn update_settings(socket: &Path, model: &Arc<Mutex<Model>>, patch: SettingsPatch) {
    let shortcuts_changed = patch.blocked_shortcuts.is_some();
    let result = control(socket, &Command::UpdateSettings { patch }).await;
    let ok = matches!(&result, Ok(reply) if reply.ok);
    match result {
        Ok(reply) if reply.ok => apply_reply(model, reply),
        Ok(reply) => set_error(model, reply_error_text(&reply)),
        Err(err) => set_error(model, err),
    }
    refresh(socket, model).await;
    if ok {
        if let Ok(mut model) = model.lock() {
            let pending_shortcuts = model.receiver.blocked_shortcuts.clone();
            model.receiver = ReceiverSettings::from_status(&model.status);
            if !shortcuts_changed {
                model.receiver.blocked_shortcuts = pending_shortcuts;
            }
            model.notice = Some(t(Key::SettingsSaved).to_owned());
        }
    }
}

fn wake(repaint: &Arc<Mutex<Option<eframe::egui::Context>>>, visible: bool) {
    if let Ok(ctx) = repaint.lock() {
        if let Some(ctx) = ctx.as_ref() {
            ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(visible));
            if visible {
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
            }
            ctx.request_repaint();
        }
    }
}

async fn attempt_resume(socket: &Path, model: &Arc<Mutex<Model>>) {
    let result = control(socket, &Command::Capture { enabled: true }).await;
    if let Ok(mut model) = model.lock() {
        match result {
            Ok(reply) if reply.ok => {
                model.error = None;
                model.auto_resume_pending = false;
            }
            Ok(reply) => model.error = Some(reply_error_text(&reply)),
            Err(err) => model.error = Some(err),
        }
    }
}

pub async fn worker(
    socket: PathBuf,
    model: Arc<Mutex<Model>>,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Action>,
    mut actions: UnboundedReceiver<Action>,
    repaint: Arc<Mutex<Option<eframe::egui::Context>>>,
    mut tray: Option<crate::tray::TrayHandle>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(900));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pairing_token = 0u64;
    loop {
        tokio::select! {
            action = actions.recv() => {
                let Some(action) = action else { break; };
                match action {
                    Action::Show => {
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Status;
                            model.error = None;
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Minimize => {
                        set_visible(&model, false);
                    }
                    Action::Hide => {
                        if !model.lock().map(|model| model.tray_available).unwrap_or(false) {
                            if let Ok(mut model) = model.lock() {
                                model.visible = true;
                                model.close_request = true;
                            }
                        } else {
                            set_visible(&model, false);
                        }
                    }
                    Action::Refresh => refresh(&socket, &model).await,
                    Action::Away => {
                        let result = control(&socket, &Command::Away).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::ResumeNetwork => {
                        let result = control(&socket, &Command::ResumeNetwork).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Reconnect => {
                        let result = control(&socket, &Command::Reconnect).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Operate(target) => {
                        let result = control(&socket, &Command::Operate { target }).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::ReleaseTarget => {
                        let result = control(&socket, &Command::ReleaseTarget).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Suspend => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = false;
                        }
                        let result = control(&socket, &Command::Capture { enabled: false }).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply_error_text(&reply)),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::AutoResume => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = true;
                        }
                        attempt_resume(&socket, &model).await;
                        refresh(&socket, &model).await;
                    }
                    Action::Resume => {
                        if let Ok(mut model) = model.lock() {
                            model.auto_resume_pending = false;
                        }
                        attempt_resume(&socket, &model).await;
                        refresh(&socket, &model).await;
                    }
                    Action::Initialize => {
                        if let Ok(mut model) = model.lock() {
                            model.busy = true;
                            model.error = None;
                        }
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = match crate::platform::setup::run().await {
                                Ok(message) => Ok(message),
                                Err(error) => Err(setup_error_text(error)),
                            };
                            let _ = actions_tx.send(Action::Initialized(result));
                        });
                    }
                    Action::Initialized(result) => {
                        if let Ok(mut model) = model.lock() {
                            model.busy = false;
                            model.view = View::Status;
                            match result {
                                Ok(message) => {
                                    model.error = None;
                                    model.notice = Some(if message.is_empty() {
                                        t(Key::SetupDaemonInitialized).to_owned()
                                    } else {
                                        message
                                    });
                                }
                                Err(message) => {
                                    model.error = Some(if message.is_empty() {
                                        t(Key::SetupFailed).to_owned()
                                    } else {
                                        message
                                    });
                                }
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Pair => show_pair(&socket, &model).await,
                    Action::PairingBack => {
                        if let Ok(mut model) = model.lock() {
                            model.view = model.pairing_return;
                            model.visible = true;
                            model.error = None;
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::LanguageChanged => {
                        if let Some(tray) = tray.as_ref() {
                            tray.update().await;
                        }
                    }
                    Action::StartPairing => start_pairing(&socket, &model).await,
                    Action::ShowSettings => {
                        refresh(&socket, &model).await;
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Settings;
                            model.error = None;
                            model.shortcut_capture = None;
                            if !model.status.role.is_empty() {
                                model.receiver = ReceiverSettings::from_status(&model.status);
                            }
                        }
                    }
                    #[cfg(unix)]
                    Action::SetFocusLock(enabled) => {
                        update_settings(
                            &socket,
                            &model,
                            SettingsPatch {
                                focus_lock: Some(enabled),
                                ..Default::default()
                            },
                        )
                        .await;
                    }
                    Action::UpdateSettings(patch) => {
                        update_settings(&socket, &model, patch).await;
                    }
                    Action::ShowLayout => {
                        refresh(&socket, &model).await;
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Layout;
                            model.error = None;
                        }
                    }
                    Action::SetTopology(topology) => {
                        let result = control(&socket, &Command::SetTopology { topology }).await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(t(Key::NoticeTopologyUpdated).to_owned());
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::NetworkCreate => {
                        let result = control(
                            &socket,
                            &Command::NetworkCreate { name: None },
                        )
                        .await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(t(Key::NoticeNetworkCreated).to_owned());
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::NetworkActivate(id) => {
                        let notice =
                            i18n::format(Key::NoticeNetworkActivated, &[("network", &id)]);
                        let result = control(&socket, &Command::NetworkActivate { id }).await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(notice);
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::NetworkLeave(network) => {
                        let notice = i18n::format(Key::NoticeNetworkLeft, &[("network", &network)]);
                        let result =
                            control(&socket, &Command::NetworkLeave { network }).await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(notice);
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::NetworkClose(network) => {
                        let notice =
                            i18n::format(Key::NoticeNetworkClosed, &[("network", &network)]);
                        let result =
                            control(&socket, &Command::NetworkClose { network }).await;
                        match result {
                            Ok(reply) if reply.ok => {
                                if let Ok(mut model) = model.lock() {
                                    model.error = None;
                                    model.notice = Some(notice);
                                }
                            }
                            Ok(reply) => set_error(&model, reply_error_text(&reply)),
                            Err(err) => set_error(&model, err),
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Discover => {
                        if let Ok(mut model) = model.lock() {
                            model.discovery_busy = true;
                            model.error = None;
                        }
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = limina_discovery::discover(
                                Duration::from_secs(2),
                                None,
                            )
                            .await
                            .map_err(|err| {
                                i18n::format(
                                    Key::ErrorDiscoveryFailed,
                                    &[("error", &err.to_string())],
                                )
                            });
                            let _ = actions_tx.send(Action::Discovered(result));
                        });
                    }
                    Action::Discovered(result) => {
                        if let Ok(mut model) = model.lock() {
                            model.discovery_busy = false;
                            match result {
                                Ok(peers) => {
                                    let local = model.status.local_peer_id.clone();
                                    model.discovered = peers
                                        .into_iter()
                                        .filter(|peer| {
                                            local.is_empty()
                                                || hex(&peer.announcement.peer_id.0) != local
                                        })
                                        .collect();
                                }
                                Err(err) => model.error = Some(err),
                            }
                        }
                    }
                    Action::Cancel => {
                        if model.lock().map(|model| model.busy).unwrap_or(false) {
                            pairing_token = pairing_token.wrapping_add(1);
                            cancel(&socket, &model).await;
                        }
                    }
                    Action::Submit { address, code } => {
                        if let Ok(mut model) = model.lock() {
                            model.busy = true;
                            model.error = None;
                        }
                        pairing_token = pairing_token.wrapping_add(1);
                        let token = pairing_token;
                        let socket = socket.clone();
                        let actions_tx = actions_tx.clone();
                        tokio::spawn(async move {
                            let result = control(
                                &socket,
                                &Command::PairConnect {
                                    connect: address,
                                    code,
                                    name: None,
                                },
                            )
                            .await;
                            let _ = actions_tx.send(Action::PairConnectResult {
                                token,
                                result: Box::new(result),
                            });
                        });
                    }
                    Action::PairConnectResult { token, result } => {
                        if token == pairing_token {
                            match *result {
                                Ok(reply) => {
                                    if reply.code == Some(ReplyCode::PairingCancelled) {
                                        if let Ok(mut model) = model.lock() {
                                            model.busy = false;
                                            model.notice =
                                                Some(t(Key::NoticePairingCancelled).to_owned());
                                        }
                                    } else {
                                        let ok = reply.ok;
                                        apply_reply(&model, reply);
                                        if ok {
                                            if let Ok(mut model) = model.lock() {
                                                model.view = model.pairing_return;
                                                model.code.clear();
                                                model.notice =
                                                    Some(t(Key::NoticePairingJoined).to_owned());
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    if let Ok(mut model) = model.lock() {
                                        model.busy = false;
                                        model.error = Some(err);
                                    }
                                }
                            }
                        }
                    }
                    Action::Quit => {
                        // A tray Quit stops capture and tears down the daemon
                        // and helper, so no privileged process is left behind.
                        let _ = control(&socket, &Command::Shutdown).await;
                        let _ = crate::platform::service::stop_bridge();
                        // Drop the tray before process::exit skips destructors;
                        // the handle's drop removes the icon and joins its
                        // thread with a bounded wait.
                        drop(tray.take());
                        std::process::exit(0);
                    }
                }
                if let Some(tray) = tray.as_ref() {
                    tray.update().await;
                }
                wake(&repaint, model.lock().map(|model| model.visible).unwrap_or(false));
            }
            _ = tick.tick() => {
                refresh(&socket, &model).await;
                let retry_resume = model
                    .lock()
                    .map(|model| {
                        model.auto_resume_pending
                            && !model.status.enabled
                            && model.link_error.is_none()
                            && !model.status.role.is_empty()
                    })
                    .unwrap_or(false);
                if retry_resume {
                    attempt_resume(&socket, &model).await;
                    refresh(&socket, &model).await;
                }
                if let Some(tray) = tray.as_ref() {
                    tray.update().await;
                }
                if let Ok(ctx) = repaint.lock() {
                    if let Some(ctx) = ctx.as_ref() {
                        ctx.request_repaint_after(Duration::from_millis(900));
                    }
                }
            }
        }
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
