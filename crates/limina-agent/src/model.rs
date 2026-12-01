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
    pub layout_sides: Vec<(String, String)>,
    pub layout_seeded: bool,
    pub layout_revision_seen: u64,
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
            layout_sides: Vec::new(),
            layout_seeded: false,
            layout_revision_seen: 0,
        }
    }
}

impl Model {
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
    Refresh,
    Reconnect,
    Suspend,
    Resume,
    Initialize,
    Initialized(Result<String, String>),
    Pair,
    StartPairing,
    ShowLayout,
    ApplyLayout(Vec<String>),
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
        None => "none".to_owned(),
    }
}

pub fn side_name(side: limina_proto::Side) -> &'static str {
    match side {
        limina_proto::Side::Left => "left",
        limina_proto::Side::Right => "right",
        limina_proto::Side::Top => "top",
        limina_proto::Side::Bottom => "bottom",
    }
}

fn edge_for_peer(
    layout: Option<&limina_proto::LayoutAnnounce>,
    peer_id: &str,
) -> Option<limina_proto::Side> {
    layout?
        .edges
        .iter()
        .find(|edge| edge.from_output == 0 && hex(&edge.to_peer.0) == peer_id)
        .map(|edge| edge.side)
}

pub fn seed_layout(model: &mut Model) {
    let mut sides = Vec::with_capacity(model.status.peers.len());
    for peer in &model.status.peers {
        let side = edge_for_peer(model.status.layout.as_ref(), &peer.peer_id)
            .map(side_name)
            .unwrap_or("")
            .to_owned();
        sides.push((peer.peer_id.clone(), side));
    }
    if sides.len() == 1 && sides[0].1.is_empty() {
        let local = model.status.local_peer_id.as_str();
        let peer = sides[0].0.as_str();
        sides[0].1 = if !local.is_empty() && local > peer {
            "left".to_owned()
        } else {
            "right".to_owned()
        };
    }
    model.layout_sides = sides;
    model.layout_seeded = true;
    model.layout_revision_seen = model.status.layout_revision.unwrap_or(0);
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
                if !model.status.role.is_empty() {
                    // A previous launch/setup error is no longer actionable once
                    // the daemon answers with a real status.
                    model.error = None;
                }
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
    if let Ok(reply) = control(socket, &Command::PairCancel).await {
        if let Ok(mut model) = model.lock() {
            model.pairing = None;
            model.notice = Some(reply.message);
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
                    Action::Refresh => refresh(&socket, &model).await,
                    Action::Reconnect => {
                        let result = control(&socket, &Command::Reconnect).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply.message),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Suspend => {
                        let result = control(&socket, &Command::Suspend).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply.message),
                                Err(err) => model.error = Some(err),
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Resume => {
                        let result = control(&socket, &Command::Resume).await;
                        if let Ok(mut model) = model.lock() {
                            match result {
                                Ok(reply) if reply.ok => model.error = None,
                                Ok(reply) => model.error = Some(reply.message),
                                Err(err) => model.error = Some(err),
                            }
                        }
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
                                        failures.push(format!("sudo: {error}"));
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "could not launch sudo askpass");
                                        failures.push(format!("sudo: {err}"));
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
                                        failures.push(format!("pkexec: {error}"));
                                    }
                                    Err(err) => {
                                        tracing::warn!(%err, "could not launch pkexec");
                                        failures.push(format!("pkexec: {err}"));
                                    }
                                }
                            }

                            let result = if failures.is_empty() {
                                Err("no sudo or pkexec authentication helper is available".to_owned())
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
                                        "daemon initialized".to_owned()
                                    } else {
                                        message
                                    });
                                }
                                Err(message) => {
                                    model.error = Some(if message.is_empty() {
                                        "administrator setup failed".to_owned()
                                    } else {
                                        message
                                    });
                                }
                            }
                        }
                        refresh(&socket, &model).await;
                    }
                    Action::Pair => show_pair(&socket, &model).await,
                    Action::StartPairing => start_pairing(&socket, &model).await,
                    Action::ShowLayout => {
                        refresh(&socket, &model).await;
                        if let Ok(mut model) = model.lock() {
                            model.visible = true;
                            model.view = View::Layout;
                            model.error = None;
                            model.layout_seeded = false;
                            seed_layout(&mut model);
                        }
                    }
                    Action::ApplyLayout(specs) => {
                        match limina_layout::parse_edge_specs(&specs) {
                            Ok(edges) => {
                                let (revision, outputs) = model
                                    .lock()
                                    .map(|model| {
                                        (
                                            model.status.layout_revision.unwrap_or(0) + 1,
                                            model
                                                .status
                                                .layout
                                                .as_ref()
                                                .map(|layout| layout.outputs.clone())
                                                .unwrap_or_else(|| {
                                                    vec![limina_proto::OutputAnnounce {
                                                        id: 0,
                                                        width: 1920,
                                                        height: 1080,
                                                        scale_milli: 1000,
                                                        seat: "seat0".to_owned(),
                                                    }]
                                                }),
                                        )
                                    })
                                    .unwrap_or((1, Vec::new()));
                                let command = Command::Layout {
                                    announce: limina_proto::LayoutAnnounce {
                                        revision,
                                        outputs,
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
                    Action::Quit => {
                        // Quitting the agent is a local stop, not merely a UI
                        // exit: release the helper's grabs first.
                        let _ = control(&socket, &Command::Suspend).await;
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
    }

    #[test]
    fn layout_seed_uses_persisted_edges_and_defaults_one_peer_right() {
        let peer_a = limina_proto::PeerId([0x11; 16]);
        let peer_b = limina_proto::PeerId([0x22; 16]);
        let mut model = Model::default();
        model.status.peers = vec![
            limina_ipc::PeerView {
                peer_id: "11111111111111111111111111111111".to_owned(),
                name: "left".to_owned(),
                address: None,
                connected: true,
            },
            limina_ipc::PeerView {
                peer_id: "22222222222222222222222222222222".to_owned(),
                name: "right".to_owned(),
                address: None,
                connected: false,
            },
        ];
        model.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 2,
            outputs: Vec::new(),
            edges: vec![limina_proto::LayoutEdge {
                from_output: 0,
                side: limina_proto::Side::Left,
                to_peer: peer_a,
                to_output: 0,
            }],
        });
        seed_layout(&mut model);
        assert_eq!(model.layout_sides[0].1, "left");
        assert_eq!(model.layout_sides[1].1, "");

        let mut single = Model::default();
        single.status.peers = vec![limina_ipc::PeerView {
            peer_id: "22222222222222222222222222222222".to_owned(),
            name: "only".to_owned(),
            address: None,
            connected: false,
        }];
        single.status.layout = Some(limina_proto::LayoutAnnounce {
            revision: 1,
            outputs: Vec::new(),
            edges: vec![limina_proto::LayoutEdge {
                from_output: 0,
                side: limina_proto::Side::Right,
                to_peer: peer_b,
                to_output: 0,
            }],
        });
        seed_layout(&mut single);
        assert_eq!(single.layout_sides[0].1, "right");
    }
}
