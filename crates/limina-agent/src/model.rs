use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{Command, PairingInfo, Reply, ReplyCode, SettingsPatch, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::i18n::{self, Key, t};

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
}

/// Editable copy of the receiver-local preferences shown in Settings.
/// The daemon's status is authoritative, but the periodic refresh must not
/// overwrite a value while it is being edited, so the view works on this
/// buffer and the worker re-syncs it after updates settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverSettings {
    pub blocked_shortcuts: String,
    pub corner_deadzone_px: u16,
    pub edge_dwell_ms: u64,
    pub pointer_scale_milli: u16,
    pub focus_lock: bool,
    pub remote_unlock: bool,
}

impl Default for ReceiverSettings {
    fn default() -> Self {
        Self {
            blocked_shortcuts: String::new(),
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
            blocked_shortcuts: status.blocked_shortcuts.join(", "),
            corner_deadzone_px: status.corner_deadzone_px,
            edge_dwell_ms: status.edge_dwell_ms,
            pointer_scale_milli: status.pointer_scale_milli,
            focus_lock: status.focus_lock,
            remote_unlock: status.remote_unlock,
        }
    }
}

/// Split the comma-separated shortcuts field into the names the daemon expects.
pub fn parse_shortcuts(text: &str) -> Vec<String> {
    text.split(&[',', ';', '，', '、'][..])
        .map(str::trim)
        .filter(|shortcut| !shortcut.is_empty())
        .map(str::to_owned)
        .collect()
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
        }
    }
}

impl Model {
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
    Submit { address: String, code: String },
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

async fn control(socket: &Path, command: &Command) -> Result<Reply, String> {
    let timeout = match command {
        Command::Status => Duration::from_secs(2),
        _ => Duration::from_secs(40),
    };
    tokio::time::timeout(timeout, control_inner(socket, command))
        .await
        .map_err(|_| t(Key::ErrorDaemonTimeout).to_owned())?
}

async fn control_inner(socket: &Path, command: &Command) -> Result<Reply, String> {
    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|err| i18n::format(Key::ErrorDaemonUnavailable, &[("error", &err.to_string())]))?;
    let mut line = serde_json::to_vec(command).map_err(|err| err.to_string())?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .await
        .map_err(|err| i18n::format(Key::ErrorControlWrite, &[("error", &err.to_string())]))?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader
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
    if control(socket, &Command::PairCancel).await.is_ok() {
        if let Ok(mut model) = model.lock() {
            model.pairing = None;
            model.notice = Some(t(Key::NoticePairingCancelled).to_owned());
        }
    }
}

async fn update_settings(socket: &Path, model: &Arc<Mutex<Model>>, patch: SettingsPatch) {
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
            model.receiver = ReceiverSettings::from_status(&model.status);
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
    tray: Option<ksni::Handle<crate::tray::AgentTray>>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(900));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
                            let setup = "/usr/bin/limina-setup";
                            let askpass = "/usr/lib/limina/limina-askpass";
                            let mut failures = Vec::new();

                            // Prefer sudo's native askpass integration; pkexec is
                            // a fallback for systems without a working sudo
                            // askpass or without sudo rights.
                            if std::path::Path::new("/usr/bin/sudo").exists() {
                                let output = tokio::process::Command::new("/usr/bin/sudo")
                                    .arg("-A")
                                    .env("SUDO_ASKPASS", askpass)
                                    .env("SUDO_ASKPASS_REQUIRE", "force")
                                    .arg(setup)
                                    .output()
                                    .await;
                                match output {
                                    Ok(output) if output.status.success() => {
                                        let message = String::from_utf8_lossy(&output.stdout)
                                            .trim()
                                            .to_owned();
                                        tracing::info!(%message, "sudo setup completed");
                                        let _ = actions_tx.send(Action::Initialized(Ok(message)));
                                        return;
                                    }
                                    Ok(output) => {
                                        let error = String::from_utf8_lossy(&output.stderr)
                                            .trim()
                                            .to_owned();
                                        tracing::warn!(%error, "sudo setup failed");
                                        failures.push(i18n::format(Key::SetupSudoFailed, &[("error", &error)]));
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "could not launch sudo askpass");
                                        failures.push(i18n::format(Key::SetupSudoFailed, &[("error", &err.to_string())]));
                                    }
                                }
                            }

                            if std::path::Path::new("/usr/bin/pkexec").exists() {
                                let output = tokio::process::Command::new("/usr/bin/pkexec")
                                    .arg(setup)
                                    .output()
                                    .await;
                                match output {
                                    Ok(output) if output.status.success() => {
                                        let message = String::from_utf8_lossy(&output.stdout)
                                            .trim()
                                            .to_owned();
                                        tracing::info!(%message, "pkexec setup completed");
                                        let _ = actions_tx.send(Action::Initialized(Ok(message)));
                                        return;
                                    }
                                    Ok(output) => {
                                        let error = String::from_utf8_lossy(&output.stderr)
                                            .trim()
                                            .to_owned();
                                        tracing::warn!(%error, "pkexec setup failed");
                                        failures.push(i18n::format(Key::SetupPkexecFailed, &[("error", &error)]));
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "could not launch pkexec");
                                        failures.push(i18n::format(Key::SetupPkexecFailed, &[("error", &err.to_string())]));
                                    }
                                }
                            }

                            let result = if failures.is_empty() {
                                Err(t(Key::SetupHelperMissing).to_owned())
                            } else {
                                Err(failures.join("\n"))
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
                            let _ = tray.update(|_| {}).await;
                        }
                    }
                    Action::StartPairing => start_pairing(&socket, &model).await,
                    Action::ShowSettings => {
                        refresh(&socket, &model).await;
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Settings;
                            model.error = None;
                            if !model.status.role.is_empty() {
                                model.receiver = ReceiverSettings::from_status(&model.status);
                            }
                        }
                    }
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
                    Action::Cancel => cancel(&socket, &model).await,
                    Action::Submit { address, code } => {
                        if let Ok(mut model) = model.lock() {
                            model.busy = true;
                            model.error = None;
                        }
                        let reply = control(
                            &socket,
                            &Command::PairConnect {
                                connect: address,
                                code,
                                name: None,
                            },
                        )
                        .await;
                        match reply {
                            Ok(reply) => {
                                if reply.code == Some(ReplyCode::PairingCancelled) {
                                    if let Ok(mut model) = model.lock() {
                                        model.busy = false;
                                        model.notice =
                                            Some(t(Key::NoticePairingCancelled).to_owned());
                                    }
                                    return;
                                }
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
                            Err(err) => {
                                if let Ok(mut model) = model.lock() {
                                    model.busy = false;
                                    model.error = Some(err);
                                }
                            }
                        }
                    }
                    Action::Quit => {
                        // A tray Quit stops capture and tears down the daemon
                        // and helper, so no privileged process is left behind.
                        let _ = control(&socket, &Command::Shutdown).await;
                        let _ = std::process::Command::new("systemctl")
                            .args(["--user", "stop", "limina-bridge.service"])
                            .status();
                        std::process::exit(0);
                    }
                }
                if let Some(tray) = tray.as_ref() {
                    let _ = tray.update(|_| {}).await;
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
                    let _ = tray.update(|_| {}).await;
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
}
