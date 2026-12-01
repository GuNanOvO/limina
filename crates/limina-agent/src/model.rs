use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{Command, PairingInfo, Reply, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Status,
    Pairing,
    Layout,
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
    pub layout_text: String,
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
            layout_text: String::new(),
        }
    }
}

impl Model {
    pub fn controlled(&self) -> bool {
        self.status.role == "controlled"
    }

    pub fn mode_line(&self) -> String {
        if self.status.role.is_empty() {
            "Waiting for daemon".to_owned()
        } else {
            format!("{} · {}", self.status.role, self.status.mode)
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Show,
    Hide,
    Pair,
    ShowLayout,
    ApplyLayout(Vec<String>),
    Enable,
    Disable,
    Arm,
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
            return format!("port {port} (enter this host's address)");
        }
    }
    address.to_owned()
}

pub fn peer_short(peer: Option<&str>) -> String {
    match peer {
        Some(peer) if peer.len() > 8 => format!("{}…", &peer[..8]),
        Some(peer) => peer.to_owned(),
        None => "none".to_owned(),
    }
}

async fn control(socket: &Path, command: &Command) -> Result<Reply, String> {
    let timeout = match command {
        Command::Status => Duration::from_secs(2),
        _ => Duration::from_secs(40),
    };
    tokio::time::timeout(timeout, control_inner(socket, command))
        .await
        .map_err(|_| "daemon control timed out".to_owned())?
}

async fn control_inner(socket: &Path, command: &Command) -> Result<Reply, String> {
    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|err| format!("daemon unavailable: {err}"))?;
    let mut line = serde_json::to_vec(command).map_err(|err| err.to_string())?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .await
        .map_err(|err| format!("control write failed: {err}"))?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader
        .read_line(&mut reply)
        .await
        .map_err(|err| format!("control read failed: {err}"))?;
    serde_json::from_str(reply.trim()).map_err(|err| format!("invalid daemon reply: {err}"))
}

fn apply_reply(model: &Arc<Mutex<Model>>, reply: Reply) {
    if let Ok(mut model) = model.lock() {
        if let Some(status) = reply.status {
            model.status = status;
        }
        model.busy = false;
        if reply.ok {
            model.error = None;
            model.notice = Some(reply.message);
        } else {
            model.error = Some(reply.message);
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
                        model.notice = Some(result.clone());
                        model.view = View::Status;
                        model.last_pairing_result = Some(result);
                    }
                    model.pairing = pairing;
                } else if model.status.pairing_active {
                    if pairing.is_some() {
                        model.pairing = pairing;
                    }
                } else {
                    if pairing.is_none() && model.pairing.is_some() {
                        model.notice = Some("pairing ended".to_owned());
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
        model.view = View::Pairing;
        model.error = None;
    }
    refresh(socket, model).await;
    let controlled = model.lock().map(|m| m.controlled()).unwrap_or(false);
    if !controlled {
        return;
    }
    let already_pairing = model
        .lock()
        .map(|model| model.pairing.is_some())
        .unwrap_or(false);
    if already_pairing {
        return;
    }
    if let Ok(mut model) = model.lock() {
        model.busy = true;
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
    let controlled = model.lock().map(|m| m.controlled()).unwrap_or(false);
    if controlled {
        if let Ok(reply) = control(socket, &Command::PairCancel).await {
            if let Ok(mut model) = model.lock() {
                model.pairing = None;
                model.notice = Some(reply.message);
            }
        }
    }
    if let Ok(mut model) = model.lock() {
        model.view = View::Status;
        if model.tray_available {
            model.visible = false;
        }
        model.error = None;
        model.last_pairing_result = None;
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
                    Action::Hide => {
                        if !model.lock().map(|model| model.tray_available).unwrap_or(false) {
                            std::process::exit(0);
                        }
                        set_visible(&model, false);
                    }
                    Action::Pair => show_pair(&socket, &model).await,
                    Action::ShowLayout => {
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Layout;
                            model.error = None;
                        }
                    }
                    Action::ApplyLayout(specs) => {
                        match limina_layout::parse_edge_specs(&specs) {
                            Ok(edges) => {
                                let command = Command::Layout {
                                    announce: limina_proto::LayoutAnnounce {
                                        revision: 1,
                                        outputs: vec![limina_proto::OutputAnnounce {
                                            id: 0,
                                            width: 1920,
                                            height: 1080,
                                            scale_milli: 1000,
                                            seat: "seat0".to_owned(),
                                        }],
                                        edges,
                                    },
                                };
                                match control(&socket, &command).await {
                                    Ok(reply) => apply_reply(&model, reply),
                                    Err(err) => set_error(&model, err),
                                }
                            }
                            Err(err) => set_error(&model, err),
                        }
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
                            .map_err(|err| format!("discovery failed: {err}"));
                            let _ = actions_tx.send(Action::Discovered(result));
                        });
                    }
                    Action::Discovered(result) => {
                        if let Ok(mut model) = model.lock() {
                            model.discovery_busy = false;
                            match result {
                                Ok(peers) => model.discovered = peers,
                                Err(err) => model.error = Some(err),
                            }
                        }
                    }
                    Action::Enable => match control(&socket, &Command::Enable).await {
                        Ok(reply) => apply_reply(&model, reply),
                        Err(err) => set_error(&model, err),
                    },
                    Action::Arm => match control(&socket, &Command::Arm).await {
                        Ok(reply) => {
                            apply_reply(&model, reply);
                            refresh(&socket, &model).await;
                        }
                        Err(err) => set_error(&model, err),
                    },
                    Action::Disable => {
                        match control(&socket, &Command::Disable).await {
                            Ok(reply) => apply_reply(&model, reply),
                            Err(err) => set_error(&model, err),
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
                                let ok = reply.ok;
                                apply_reply(&model, reply);
                                if ok {
                                    if let Ok(mut model) = model.lock() {
                                        model.view = View::Status;
                                        model.code.clear();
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
                    Action::Quit => std::process::exit(0),
                }
                if let Some(tray) = tray.as_ref() {
                    let _ = tray.update(|_| {}).await;
                }
                wake(&repaint, model.lock().map(|model| model.visible).unwrap_or(false));
            }
            _ = tick.tick() => {
                refresh(&socket, &model).await;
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

    #[test]
    fn code_is_grouped_for_display() {
        assert_eq!(grouped_code("12345678"), "1234 5678");
        assert_eq!(grouped_code("123"), "123");
    }

    #[test]
    fn wildcard_bind_address_is_not_shown_as_connectable() {
        assert_eq!(
            bind_address("0.0.0.0:7382"),
            "port 7382 (enter this host's address)"
        );
        assert_eq!(bind_address("127.0.0.1:7382"), "127.0.0.1:7382");
    }

    #[test]
    fn peer_is_shortened() {
        assert_eq!(peer_short(Some("0123456789abcdef")), "01234567…");
        assert_eq!(peer_short(None), "none");
    }

    #[test]
    fn default_model_is_hidden_status() {
        let model = Model::default();
        assert!(!model.visible);
        assert_eq!(model.view, View::Status);
        assert!(!model.controlled());
    }
}
