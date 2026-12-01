//! Symmetric Limina node daemon.
//! There is no controller/controlled role. Every node captures its local
//! physical keyboard and pointer, joins the full mesh, and sends input to the
//! node currently holding the logical focus. The focus node injects that input
//! and is the only node whose cursor moves.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use limina_config::{Identity, Paths, PeerRecord, PeerStore};
use limina_helper::HelperClient;
use limina_ipc::{Command, PairingInfo, PeerView, Reply, Status};
use limina_layout::Layout;
use limina_mesh::{MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_pair::{PairingCode, pair_controlled, pair_controller_with_port};
use limina_proto::Role;
use limina_proto::{
    InputBatch, InputEvent, LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const CONTROL_CHANNEL: usize = 64;
const SESSION_PORT: u16 = 7381;

#[derive(Debug, Parser)]
#[command(name = "liminad", version, about = "Limina symmetric node daemon")]
struct Args {
    /// Mesh listener address.
    #[arg(long, default_value = "0.0.0.0:7381")]
    listen: String,
    /// Pairing listener address.
    #[arg(long, default_value = "0.0.0.0:7382")]
    pair_listen: String,
    #[arg(long)]
    config_dir: Option<PathBuf>,
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[arg(long)]
    control_socket: Option<PathBuf>,
    #[arg(long)]
    helper_socket: Option<PathBuf>,
    #[arg(long)]
    target_uid: Option<u32>,
    /// Accepted for systemd unit compatibility; the symmetric node has no
    /// per-seat role yet.
    #[arg(long, default_value = "seat0")]
    seat: String,
    #[arg(long)]
    control_group: Option<String>,
    #[arg(long)]
    dry_run_input: bool,
    /// Stable display name used by discovery and pairing.
    #[arg(long)]
    name: Option<String>,
    /// Answer UDP discovery queries on port 7384.
    #[arg(long)]
    discovery: bool,
}

enum Event {
    Edge {
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
    },
    PairDone,
    TakeFocus {
        reply: oneshot::Sender<Reply>,
    },
    Reconnect {
        reply: oneshot::Sender<Reply>,
    },
    Suspend {
        reply: oneshot::Sender<Reply>,
    },
    Resume {
        reply: oneshot::Sender<Reply>,
    },
}

/// Local escape hatch for a single-keyboard setup: this chord is consumed by
/// the daemon on every node, including a non-focus source, and reclaims focus
/// locally with an explicit takeover.
#[derive(Default)]
struct FocusHotkey {
    ctrl: bool,
    alt: bool,
    shift: bool,
    f12_down: bool,
}

impl FocusHotkey {
    fn feed(&mut self, events: &[InputEvent]) -> bool {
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

struct PairingService {
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    local: PeerId,
    default_listen: String,
    session_port: u16,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    events: mpsc::Sender<Event>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

fn flip_layout_side(
    layout: &Arc<Mutex<Layout>>,
    layout_path: &std::path::Path,
    status: &Arc<Mutex<Status>>,
    peer: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    let mut edges = graph.edges().to_vec();
    let Some(edge) = edges
        .iter_mut()
        .find(|edge| edge.from_output == 0 && edge.to_peer == peer)
    else {
        return;
    };
    edge.side = match edge.side {
        Side::Left => Side::Right,
        Side::Right => Side::Left,
        Side::Top => Side::Bottom,
        Side::Bottom => Side::Top,
    };
    let outputs = graph.outputs().to_vec();
    if let Err(err) = graph.set(outputs, edges) {
        tracing::warn!(?err, "layout flip rejected");
        return;
    }
    let announcement = graph.announcement();
    if let Err(err) = persist_layout(layout_path, &announcement) {
        tracing::warn!(%err, "layout flip not persisted");
    }
    if let Ok(mut status) = status.lock() {
        status.layout_revision = Some(announcement.revision);
        status.layout = Some(announcement);
    }
}

fn apply_default_layout(
    layout: &Arc<Mutex<Layout>>,
    layout_path: &std::path::Path,
    status: &Arc<Mutex<Status>>,
    local: PeerId,
    peer: PeerId,
) {
    let mut graph = layout.lock().expect("layout mutex");
    if !graph.edges().is_empty() {
        return;
    }
    let side = if local.0 < peer.0 {
        Side::Right
    } else {
        Side::Left
    };
    let outputs = vec![OutputAnnounce {
        id: 0,
        width: 1920,
        height: 1080,
        scale_milli: 1000,
        seat: "seat0".to_owned(),
    }];
    let edges = vec![LayoutEdge {
        from_output: 0,
        side,
        to_peer: peer,
        to_output: 0,
    }];
    if let Err(err) = graph.set(outputs, edges) {
        tracing::warn!(?err, "default layout rejected");
        return;
    }
    let announcement = graph.announcement();
    if let Err(err) = persist_layout(layout_path, &announcement) {
        tracing::warn!(%err, "default layout not persisted");
    }
    if let Ok(mut status) = status.lock() {
        status.layout_revision = Some(announcement.revision);
        status.layout = Some(announcement);
    }
}

impl PairingService {
    fn snapshot(&self) -> Option<Status> {
        self.status.lock().ok().map(|status| status.clone())
    }

    async fn abort(&self) {
        let task = self.task.lock().ok().and_then(|mut slot| slot.take());
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn start(&self, listen: Option<&str>) -> Reply {
        let _operation = self.operation.lock().await;
        self.abort().await;
        let address: std::net::SocketAddr = match (listen.unwrap_or(&self.default_listen)).parse() {
            Ok(address) => address,
            Err(err) => return Reply::error(format!("invalid pairing address: {err}")),
        };
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(err) => return Reply::error(format!("pairing listen failed: {err}")),
        };
        let actual = match listener.local_addr() {
            Ok(actual) => actual,
            Err(err) => return Reply::error(format!("pairing address failed: {err}")),
        };
        let code = match PairingCode::generate() {
            Ok(code) => code,
            Err(err) => return Reply::error(format!("pairing code failed: {err}")),
        };
        let info = PairingInfo {
            code: code.to_string(),
            address: actual.to_string(),
        };
        if let Ok(mut status) = self.status.lock() {
            status.pairing = Some(info.clone());
            status.pairing_active = true;
            status.pairing_error = None;
            status.pairing_result = None;
        }
        let identity = self.identity.clone();
        let store = self.store.clone();
        let status = self.status.clone();
        let layout = self.layout.clone();
        let layout_path = self.layout_path.clone();
        let local = self.local;
        let events = self.events.clone();
        let session_port = self.session_port;
        let code_display = code.to_string();
        let task = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_secs(120), listener.accept()).await;
            let result = match accepted {
                Ok(Ok((mut stream, peer))) => {
                    let cert = identity.tls().cert_der().to_vec();
                    let handshake = tokio::time::timeout(
                        Duration::from_secs(15),
                        pair_controlled(
                            &mut stream,
                            &code,
                            identity.peer_id(),
                            cert,
                            identity.public_key(),
                            session_port,
                            |message| identity.sign(message),
                        ),
                    )
                    .await;
                    match handshake {
                        Ok(Ok(paired)) => {
                            let record = PeerRecord::new_with_cert(
                                paired.peer_id,
                                "paired",
                                None,
                                Some(paired.cert),
                            )
                            .and_then(|record| {
                                let port = if paired.session_port == 0 {
                                    SESSION_PORT
                                } else {
                                    paired.session_port
                                };
                                record.with_address(format!("{}:{port}", peer.ip()))
                            });
                            match record {
                                Ok(record) => {
                                    let mut store = store.lock().expect("peer store mutex");
                                    match store.upsert_reloading(record) {
                                        Ok(()) => {
                                            refresh_peer_views(&status, &store);
                                            drop(store);
                                            apply_default_layout(
                                                &layout,
                                                &layout_path,
                                                &status,
                                                local,
                                                paired.peer_id,
                                            );
                                            Ok(paired.peer_id)
                                        }
                                        Err(err) => Err(err.to_string()),
                                    }
                                }
                                Err(err) => Err(err.to_string()),
                            }
                        }
                        Ok(Err(err)) => Err(err.to_string()),
                        Err(_) => Err("pairing handshake timed out".to_owned()),
                    }
                }
                Ok(Err(err)) => Err(format!("pairing accept failed: {err}")),
                Err(_) => Err("pairing code expired".to_owned()),
            };
            if let Ok(mut status) = status.lock() {
                status.pairing = None;
                status.pairing_active = false;
                match &result {
                    Ok(peer) => {
                        status.pairing_result = Some(format!("paired peer {}", hex(&peer.0)));
                        status.pairing_error = None;
                    }
                    Err(err) => status.pairing_error = Some(err.clone()),
                }
            }
            let _ = events.send(Event::PairDone).await;
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task);
        }
        Reply::ok(format!("pairing code {code_display}"), self.snapshot())
    }

    async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
        let code = match PairingCode::new(code) {
            Ok(code) => code,
            Err(err) => return Reply::error(err.to_string()),
        };
        let mut stream = match tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect(address),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => return Reply::error(format!("connect failed: {err}")),
            Err(_) => return Reply::error("pairing connection timed out"),
        };
        let cert = self.identity.tls().cert_der().to_vec();
        let handshake = tokio::time::timeout(
            Duration::from_secs(15),
            pair_controller_with_port(
                &mut stream,
                &code,
                self.identity.peer_id(),
                cert,
                self.identity.public_key(),
                self.session_port,
                |message| self.identity.sign(message),
            ),
        )
        .await;
        match handshake {
            Ok(Ok(paired)) => {
                let host = address
                    .rsplit_once(':')
                    .map(|(host, _)| host)
                    .unwrap_or(address);
                let record = PeerRecord::new_with_cert(
                    paired.peer_id,
                    name.unwrap_or("paired"),
                    None,
                    Some(paired.cert),
                )
                .and_then(|record| {
                    record.with_address(format!(
                        "{host}:{}",
                        if paired.session_port == 0 {
                            SESSION_PORT
                        } else {
                            paired.session_port
                        }
                    ))
                });
                match record {
                    Ok(record) => {
                        {
                            let mut store = self.store.lock().expect("peer store mutex");
                            if let Err(err) = store.upsert_reloading(record) {
                                return Reply::error(format!("pin failed: {err}"));
                            }
                        }
                        {
                            let store = self.store.lock().expect("peer store mutex");
                            refresh_peer_views(&self.status, &store);
                        }
                        if let Ok(mut status) = self.status.lock() {
                            status.pairing_error = None;
                            status.pairing_result =
                                Some(format!("paired peer {}", hex(&paired.peer_id.0)));
                        }
                        apply_default_layout(
                            &self.layout,
                            &self.layout_path,
                            &self.status,
                            self.local,
                            paired.peer_id,
                        );
                        let _ = self.events.send(Event::PairDone).await;
                        Reply::ok(
                            format!("paired peer {}", hex(&paired.peer_id.0)),
                            self.snapshot(),
                        )
                    }
                    Err(err) => Reply::error(err.to_string()),
                }
            }
            Ok(Err(err)) => Reply::error(format!("pairing failed: {err}")),
            Err(_) => Reply::error("pairing handshake timed out"),
        }
    }

    async fn cancel(&self) {
        let _operation = self.operation.lock().await;
        self.abort().await;
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn peer_views(store: &PeerStore, connected: &HashSet<PeerId>) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| PeerView {
            peer_id: hex(&record.peer_id.0),
            name: record.name.clone(),
            address: record.address.clone(),
            connected: connected.contains(&record.peer_id),
        })
        .collect()
}

fn refresh_peer_views(status: &Arc<Mutex<Status>>, store: &PeerStore) {
    if let Ok(mut status) = status.lock() {
        let previous = status.peers.clone();
        status.peers = store
            .iter()
            .map(|record| PeerView {
                peer_id: hex(&record.peer_id.0),
                name: record.name.clone(),
                address: record.address.clone(),
                connected: previous
                    .iter()
                    .find(|view| view.peer_id == hex(&record.peer_id.0))
                    .is_some_and(|view| view.connected),
            })
            .collect();
    }
}

fn load_layout(path: &std::path::Path) -> Layout {
    let mut layout = Layout::new();
    let Ok(text) = fs::read_to_string(path) else {
        return layout;
    };
    if let Ok(announce) = serde_json::from_str::<LayoutAnnounce>(&text) {
        if let Err(err) = layout.apply(announce) {
            tracing::warn!(?err, "persisted layout rejected");
        }
    }
    layout
}

fn persist_layout(path: &std::path::Path, announce: &LayoutAnnounce) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(announce).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, data)?;
    fs::rename(temporary, path)
}

fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

fn set_focus(
    status: &Arc<Mutex<Status>>,
    focus: PeerId,
    generation: u64,
    self_id: PeerId,
    persist: &Path,
) {
    if let Ok(mut status) = status.lock() {
        status.epoch = generation as u32;
        status.peer = (focus != self_id).then(|| hex(&focus.0));
        status.mode = if focus == self_id {
            "Focus: self".to_owned()
        } else {
            format!("Focus: {}", &hex(&focus.0)[..8])
        };
    }
    // Persist the logical clock so a restart can outvote a peer whose wall
    // clock is ahead instead of adopting its older focus claim.
    let _ = fs::write(persist, generation.to_string());
}

/// A fresh claim must outrun a peer whose wall clock is ahead. The generation
/// is only a logical ordering token; the margin is deliberately large enough
/// for normal NTP skew.
const FOCUS_TAKEOVER_MARGIN_MS: u64 = 600_000;

fn takeover_generation(current: u64) -> u64 {
    next_generation(current.saturating_add(FOCUS_TAKEOVER_MARGIN_MS))
}

fn focus_message(focus: PeerId, generation: u64, side: Option<Side>, along: u16) -> MeshMessage {
    focus_message_with(focus, generation, side, along, false)
}

fn focus_message_with(
    focus: PeerId,
    generation: u64,
    side: Option<Side>,
    along: u16,
    takeover: bool,
) -> MeshMessage {
    MeshMessage::Focus {
        owner: hex(&focus.0),
        generation,
        side: side.map(|side| match side {
            Side::Left => "left".to_owned(),
            Side::Right => "right".to_owned(),
            Side::Top => "top".to_owned(),
            Side::Bottom => "bottom".to_owned(),
        }),
        along,
        takeover,
    }
}

#[derive(Debug)]
enum HelperCommand {
    Apply(InputBatch),
    ReleaseAll,
    ReleaseLocal,
    GrabLocal,
    Warp { side: String, along: u16 },
}

#[derive(Clone)]
struct HelperHandle {
    apply: mpsc::Sender<HelperCommand>,
    critical: mpsc::UnboundedSender<HelperCommand>,
}

fn helper_has_no_devices(err: &io::Error) -> bool {
    err.to_string().contains("no keyboard or pointer found")
}

async fn helper_loop(
    path: PathBuf,
    input_tx: mpsc::Sender<InputEvent>,
    mut commands: mpsc::Receiver<HelperCommand>,
    mut critical: mpsc::UnboundedReceiver<HelperCommand>,
) {
    loop {
        let mut helper = match HelperClient::connect(&path).await {
            Ok(helper) => helper,
            Err(err) => {
                tracing::warn!(%err, "helper connect failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if let Err(err) = helper.warmup().await {
            tracing::warn!(%err, "helper warmup failed; retrying");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        // A node may legitimately have no local keyboard or pointer: the
        // laptop owns the only set, while this node still needs to inject
        // remote input. Keep the helper connection alive in injection-only
        // mode instead of dropping it forever on Grab(NoDevices).
        let mut events: Option<mpsc::Receiver<InputEvent>> = None;
        match helper.grab().await {
            Ok(()) => {
                events = helper.take_events();
                if events.is_none() {
                    tracing::warn!("helper did not expose capture events; retrying");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                tracing::info!("helper connected and grabbing local input");
            }
            Err(err) if helper_has_no_devices(&err) => {
                tracing::info!("helper connected in injection-only mode (no local devices)");
            }
            Err(err) => {
                tracing::warn!(%err, "helper grab failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        }
        let mut regrab = tokio::time::interval(Duration::from_secs(5));
        regrab.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                event = async {
                    match events.as_mut() {
                        Some(events) => events.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match event {
                        Some(event) => {
                            if input_tx.send(event).await.is_err() {
                                return;
                            }
                        }
                        None => break,
                    }
                }
                command = commands.recv() => {
                    match command {
                        Some(HelperCommand::Apply(batch)) => {
                            if helper.apply(&batch).await.is_err() {
                                break;
                            }
                        }
                        Some(HelperCommand::ReleaseAll) => {
                            if helper.release_all().await.is_err() {
                                break;
                            }
                        }
                        Some(HelperCommand::ReleaseLocal) => {
                            if helper.release().await.is_err() {
                                break;
                            }
                        }
                        Some(HelperCommand::GrabLocal) => {
                            match helper.grab().await {
                                Ok(()) => {
                                    if events.is_none() {
                                        events = helper.take_events();
                                    }
                                }
                                Err(err) if helper_has_no_devices(&err) => {
                                    events = None;
                                }
                                Err(_) => break,
                            }
                        }
                        Some(HelperCommand::Warp { side, along }) => {
                            if helper_warp(&mut helper, &side, along).await.is_err() {
                                break;
                            }
                        }
                        None => return,
                    }
                }
                command = critical.recv() => {
                    let Some(command) = command else { return; };
                    let ok = match command {
                        HelperCommand::ReleaseAll => helper.release_all().await.is_ok(),
                        HelperCommand::ReleaseLocal => helper.release().await.is_ok(),
                        HelperCommand::GrabLocal => match helper.grab().await {
                            Ok(()) => {
                                if events.is_none() {
                                    events = helper.take_events();
                                }
                                true
                            }
                            Err(err) if helper_has_no_devices(&err) => {
                                events = None;
                                true
                            }
                            Err(_) => false,
                        },
                        HelperCommand::Warp { side, along } => {
                            helper_warp(&mut helper, &side, along).await.is_ok()
                        }
                        HelperCommand::Apply(_) => true,
                    };
                    if !ok {
                        break;
                    }
                }
                _ = regrab.tick(), if events.is_none() => {
                    match helper.grab().await {
                        Ok(()) => {
                            if let Some(capture) = helper.take_events() {
                                tracing::info!("local input devices appeared; grabbing");
                                events = Some(capture);
                            }
                        }
                        Err(err) if helper_has_no_devices(&err) => {}
                        Err(err) => tracing::warn!(%err, "helper re-grab failed"),
                    }
                }
            }
        }
        tracing::warn!("helper connection lost; reconnecting");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn helper_warp(helper: &mut HelperClient, side: &str, along: u16) -> std::io::Result<()> {
    // `side` is the edge crossed on the old focus node; enter the target from
    // the opposite edge and move a few pixels inward so the target's KWin
    // script does not immediately report the entry edge again.
    let (code, direction, inward) = match side {
        "right" => (0, -1_000_000, 48),
        "left" => (0, 1_000_000, -48),
        "top" => (1, 1_000_000, -48),
        "bottom" => (1, -1_000_000, 48),
        _ => return Ok(()),
    };
    let _ = along;
    // REL axes are coalesced per SYN frame. Sending the large jump and the
    // inward nudge in one frame would sum them and leave the target cursor
    // pinned to the edge; deliver them as two distinct frames instead.
    for events in [
        vec![
            InputEvent {
                kind: 2,
                code,
                value: direction,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ],
        vec![
            InputEvent {
                kind: 2,
                code,
                value: inward,
            },
            InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            },
        ],
    ] {
        helper
            .apply(&InputBatch {
                epoch: 0,
                seq: 0,
                events,
            })
            .await?;
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    Ok(())
}

async fn send_helper(helper: &Option<HelperHandle>, command: HelperCommand) {
    if let Some(helper) = helper {
        // The main loop must never block on a full helper queue: a helper
        // restart or a burst of input would otherwise stall focus handling.
        // Focus/edge commands use an unbounded critical queue; input batches
        // are droppable and must never delay those commands.
        match command {
            HelperCommand::Apply(batch) => {
                if helper.apply.try_send(HelperCommand::Apply(batch)).is_err() {
                    // A dropped frame can leave a key or button logically
                    // down; release everything before dropping input.
                    let _ = helper.critical.send(HelperCommand::ReleaseAll);
                }
            }
            command => {
                let _ = helper.critical.send(command);
            }
        }
    }
}

fn next_generation(current: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    current.max(now).saturating_add(1)
}

fn parse_peer(text: &str) -> Option<PeerId> {
    if text.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (index, slot) in id.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(PeerId(id))
}

#[allow(clippy::too_many_arguments)]
async fn serve_control(
    socket: PathBuf,
    control_group: Option<String>,
    allowed_uid: u32,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) {
    if let Some(parent) = socket.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "control socket bind failed");
            return;
        }
    };
    let mode = if control_group.is_some() {
        0o660
    } else {
        0o600
    };
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(mode));
    if let Some(group) = control_group.as_deref() {
        if let Some(gid) = gid_for_name(group) {
            let _ = std::os::unix::fs::chown(&socket, None, Some(gid));
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        if cred.uid() != 0 && cred.uid() != allowed_uid {
            tracing::warn!(uid = cred.uid(), "control uid rejected");
            continue;
        }
        let status = status.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(err) =
                handle_control(stream, status, layout, layout_path, pairing, events).await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

async fn handle_control(
    mut stream: UnixStream,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
) -> io::Result<()> {
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        let mut limited = (&mut reader).take(64 * 1024);
        limited.read_line(&mut line).await?;
    }
    let command: Command = match serde_json::from_str(line.trim()) {
        Ok(command) => command,
        Err(err) => {
            write_reply(
                &mut stream,
                &Reply::error(format!("invalid command: {err}")),
            )
            .await?;
            return Ok(());
        }
    };
    let reply = match command {
        Command::Status => Reply::ok("status", status.lock().ok().map(|status| status.clone())),
        Command::PairStart { listen } => pairing.start(listen.as_deref()).await,
        Command::PairConnect {
            connect,
            code,
            name,
        } => pairing.connect(&connect, &code, name.as_deref()).await,
        Command::PairCancel => {
            pairing.cancel().await;
            Reply::ok("pairing cancelled", pairing.snapshot())
        }
        Command::Layout { announce } => {
            let mut graph = layout.lock().expect("layout mutex");
            match graph.set(announce.outputs, announce.edges) {
                Ok(()) => {
                    let announcement = graph.announcement();
                    if let Err(err) = persist_layout(&layout_path, &announcement) {
                        Reply::error(format!("layout not persisted: {err}"))
                    } else {
                        if let Ok(mut status) = status.lock() {
                            status.layout_revision = Some(announcement.revision);
                            status.layout = Some(announcement);
                        }
                        Reply::ok(format!("layout revision {}", graph.revision()), None)
                    }
                }
                Err(err) => Reply::error(format!("layout rejected: {err:?}")),
            }
        }
        Command::TakeFocus => {
            let (tx, rx) = oneshot::channel();
            if events.send(Event::TakeFocus { reply: tx }).await.is_err() {
                Reply::error("daemon stopped")
            } else {
                rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
        Command::Reconnect => {
            let (tx, rx) = oneshot::channel();
            if events.send(Event::Reconnect { reply: tx }).await.is_err() {
                Reply::error("daemon stopped")
            } else {
                rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
        Command::Suspend => {
            let (tx, rx) = oneshot::channel();
            if events.send(Event::Suspend { reply: tx }).await.is_err() {
                Reply::error("daemon stopped")
            } else {
                rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
        Command::Resume => {
            let (tx, rx) = oneshot::channel();
            if events.send(Event::Resume { reply: tx }).await.is_err() {
                Reply::error("daemon stopped")
            } else {
                rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
        command @ Command::Edge { .. } => {
            let (side, along) = match (command.side(), command.along()) {
                (Some(side), Some(along)) => (side, along),
                _ => {
                    write_reply(&mut stream, &Reply::error("invalid edge hint")).await?;
                    return Ok(());
                }
            };
            let (tx, rx) = oneshot::channel();
            if events
                .send(Event::Edge {
                    side,
                    along,
                    reply: tx,
                })
                .await
                .is_err()
            {
                Reply::error("daemon stopped")
            } else {
                rx.await.unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
    };
    write_reply(&mut stream, &reply).await
}

async fn write_reply(stream: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.flush().await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = Args::parse();
    run(args).await
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let paths = match (&args.config_dir, &args.runtime_dir) {
        (Some(config), Some(runtime)) => Paths::from_dirs(config, runtime),
        (None, None) => Paths::from_env()?,
        _ => return Err("--config-dir and --runtime-dir must be used together".into()),
    };
    fs::create_dir_all(&paths.config_dir)?;
    let _ = fs::set_permissions(&paths.config_dir, fs::Permissions::from_mode(0o700));
    fs::create_dir_all(&paths.runtime_dir)?;
    let identity = Arc::new(Identity::load_or_create(&paths.config_dir)?);
    let store = Arc::new(Mutex::new(PeerStore::load(paths.peers_path())?));
    let layout_path = paths.layout_path();
    let layout = Arc::new(Mutex::new(load_layout(&layout_path)));
    let local = identity.peer_id();
    let daemon_uid = libc_getuid();
    let uid = args.target_uid.unwrap_or(daemon_uid);
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "limina".to_owned()));
    let initial_peers = peer_views(&store.lock().expect("peer store mutex"), &HashSet::new());
    let initial_layout = layout.lock().expect("layout mutex").announcement();
    let status = Arc::new(Mutex::new(Status {
        role: "node".to_owned(),
        local_peer_id: hex(&local.0),
        mode: "Focus: self".to_owned(),
        lock: "Unknown".to_owned(),
        peer: None,
        epoch: 0,
        enabled: true,
        connected: false,
        armed: false,
        arm_required: false,
        layout_revision: Some(initial_layout.revision),
        session_target: None,
        auto_enable: true,
        remote_unlock: false,
        require_arm: false,
        seat: "seat0".to_owned(),
        peers: initial_peers,
        layout: Some(initial_layout),
        pairing_active: false,
        pairing: None,
        pairing_error: None,
        pairing_result: None,
    }));
    let (events_tx, mut events_rx) = mpsc::channel::<Event>(CONTROL_CHANNEL);
    let pairing = Arc::new(PairingService {
        identity: identity.clone(),
        store: store.clone(),
        status: status.clone(),
        layout: layout.clone(),
        layout_path: layout_path.clone(),
        local,
        default_listen: args.pair_listen.clone(),
        session_port: args
            .listen
            .parse::<std::net::SocketAddr>()
            .map(|a| a.port())
            .unwrap_or(SESSION_PORT),
        task: Arc::new(Mutex::new(None)),
        events: events_tx.clone(),
        operation: Arc::new(tokio::sync::Mutex::new(())),
    });
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| paths.runtime_dir.join("control.sock"));
    tokio::spawn(serve_control(
        socket,
        args.control_group.clone(),
        uid,
        status.clone(),
        layout.clone(),
        layout_path.clone(),
        pairing.clone(),
        events_tx.clone(),
    ));

    let listen: std::net::SocketAddr = args.listen.parse()?;
    if args.discovery {
        let pair_port = args
            .pair_listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(7382);
        let announcement = limina_discovery::Announcement::new(
            identity.peer_id(),
            Role::Controlled,
            name.clone(),
            listen.port(),
        )
        .with_pair_port(pair_port);
        match limina_discovery::bind(limina_discovery::DISCOVERY_PORT).await {
            Ok(socket) => {
                tokio::spawn(async move {
                    if let Err(err) = limina_discovery::serve(socket, announcement).await {
                        tracing::warn!(%err, "discovery responder stopped");
                    }
                });
            }
            Err(err) => tracing::warn!(%err, "discovery port unavailable"),
        }
    }
    let (mesh_tx, mut mesh_rx) = mpsc::channel::<MeshEvent>(256);
    let mesh: MeshHandle =
        start_mesh(identity.clone(), name, store.clone(), listen, mesh_tx).await?;

    let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(1024);
    let (helper_tx, helper_rx) = mpsc::channel::<HelperCommand>(256);
    let (helper_critical_tx, helper_critical_rx) = mpsc::unbounded_channel::<HelperCommand>();
    let helper = if args.dry_run_input {
        None
    } else if let Some(path) = args.helper_socket.clone() {
        let input_tx = input_tx.clone();
        tokio::spawn(helper_loop(path, input_tx, helper_rx, helper_critical_rx));
        Some(HelperHandle {
            apply: helper_tx,
            critical: helper_critical_tx,
        })
    } else {
        None
    };

    // Keep the input sender alive even with no helper; otherwise the receiver
    // becomes permanently ready with None and can starve the focus timers.
    let _input_keepalive = input_tx;
    let mut focus = local;
    let focus_generation_path = paths.config_dir.join("focus.generation");
    let mut generation = fs::read_to_string(&focus_generation_path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0u64);
    let mut focus_initialized = false;
    let mut connected: HashSet<PeerId> = HashSet::new();
    let mut seq = 0u32;
    let mut pending: Vec<InputEvent> = Vec::new();
    let mut watchdog = tokio::time::interval(Duration::from_secs(5));
    let mut focus_announce = tokio::time::interval(Duration::from_secs(1));
    let mut edge_suppressed_until: Option<Instant> = None;
    let mut focus_guard_until: Option<Instant> = None;
    let mut focus_hotkey = FocusHotkey::default();
    let mut session_enabled = true;

    loop {
        tokio::select! {
            _ = watchdog.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            _ = focus_announce.tick() => {
                mesh.broadcast(focus_message(focus, generation, None, 0)).await;
                let placements: Vec<(PeerId, String)> = {
                    let graph = layout.lock().expect("layout mutex");
                    graph
                        .edges()
                        .iter()
                        .filter(|edge| edge.from_output == 0)
                        .map(|edge| {
                            let side = match edge.side {
                                Side::Left => "left",
                                Side::Right => "right",
                                Side::Top => "top",
                                Side::Bottom => "bottom",
                            };
                            (edge.to_peer, side.to_owned())
                        })
                        .collect()
                };
                for (peer, side) in placements {
                    mesh.send(peer, MeshMessage::Placement {
                        from: hex(&local.0),
                        side,
                    })
                    .await;
                }
            }
            event = events_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    Event::Edge { side, along, reply } => {
                        if !session_enabled {
                            let _ = reply.send(Reply::error("capture is suspended"));
                            continue;
                        }
                        if edge_suppressed_until.is_some_and(|until| Instant::now() < until) {
                            let _ = reply.send(Reply::error("entry edge suppressed"));
                            continue;
                        }
                        if focus != local {
                            let _ = reply.send(Reply::error("this node does not hold focus"));
                            continue;
                        }
                        let target = layout.lock().expect("layout mutex").resolve(0, side).map(|(peer, _)| peer);
                        let Some(target) = target else {
                            let _ = reply.send(Reply::error("no peer on that edge"));
                            continue;
                        };
                        if target == local || !connected.contains(&target) {
                            let _ = reply.send(Reply::error("edge peer is not connected"));
                            continue;
                        }
                        focus = target;
                        generation = next_generation(generation);
                        focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                        let message = focus_message(focus, generation, Some(side), along);
                        mesh.broadcast(message).await;
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        set_focus(&status, focus, generation, local, &focus_generation_path);
                        let _ = reply.send(Reply::ok("focus moved", None));
                    }
                    Event::PairDone => mesh.reload(),
                    Event::Reconnect { reply } => {
                        mesh.reconnect();
                        let _ = reply.send(Reply::ok("mesh reconnect requested", None));
                    }
                    Event::Suspend { reply } => {
                        if !session_enabled {
                            let _ = reply.send(Reply::ok("capture already suspended", None));
                            continue;
                        }
                        session_enabled = false;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = false;
                        }
                        send_helper(&helper, HelperCommand::ReleaseLocal).await;
                        focus = local;
                        generation = takeover_generation(generation);
                        focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                        mesh.broadcast(focus_message_with(local, generation, None, 0, true))
                            .await;
                        set_focus(&status, local, generation, local, &focus_generation_path);
                        let _ = reply.send(Reply::ok("capture suspended", None));
                    }
                    Event::Resume { reply } => {
                        session_enabled = true;
                        if let Ok(mut status) = status.lock() {
                            status.enabled = true;
                        }
                        send_helper(&helper, HelperCommand::GrabLocal).await;
                        let _ = reply.send(Reply::ok("capture resumed", None));
                    }
                    Event::TakeFocus { reply } => {
                        focus = local;
                        generation = takeover_generation(generation);
                        focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        let message = focus_message_with(focus, generation, None, 0, true);
                        mesh.broadcast(message).await;
                        set_focus(&status, focus, generation, local, &focus_generation_path);
                        let _ = reply.send(Reply::ok("focus claimed", None));
                    }
                }
            }
            event = mesh_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    MeshEvent::Connected { peer, .. } => {
                        connected.insert(peer);
                        let views = peer_views(
                            &store.lock().expect("peer store mutex"),
                            &connected,
                        );
                        if let Ok(mut status) = status.lock() {
                            status.connected = true;
                            status.peers = views;
                        }
                        if !focus_initialized {
                            focus_initialized = true;
                            let mut lowest = local;
                            for peer in &connected {
                                if peer.0 < lowest.0 {
                                    lowest = *peer;
                                }
                            }
                            let owner_changed = lowest != focus;
                            focus = lowest;
                            // Always stamp the first claim after a daemon start.
                            // Sending generation 0 lets a peer with an older claim
                            // keep focus indefinitely across restarts.
                            generation = takeover_generation(generation);
                            focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                            if owner_changed {
                                send_helper(&helper, HelperCommand::ReleaseAll).await;
                            }
                            let message = focus_message(focus, generation, None, 0);
                            mesh.broadcast(message).await;
                            set_focus(&status, focus, generation, local, &focus_generation_path);
                        } else {
                            mesh.send(peer, focus_message(focus, generation, None, 0)).await;
                        }
                    }
                    MeshEvent::Disconnected { peer } => {
                        connected.remove(&peer);
                        let views = peer_views(
                            &store.lock().expect("peer store mutex"),
                            &connected,
                        );
                        if let Ok(mut status) = status.lock() {
                            status.connected = !connected.is_empty();
                            status.peers = views;
                        }
                        // A source that disappears can leave a held key or
                        // button in the local injector; always release them.
                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                        if focus == peer {
                            let mut lowest = local;
                            for peer in &connected {
                                if peer.0 < lowest.0 {
                                    lowest = *peer;
                                }
                            }
                            focus = lowest;
                            generation = next_generation(generation);
                            focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                            mesh.broadcast(focus_message(focus, generation, None, 0)).await;
                            send_helper(&helper, HelperCommand::ReleaseAll).await;
                            set_focus(&status, focus, generation, local, &focus_generation_path);
                        }
                    }
                    MeshEvent::Message { peer, message } => {
                        match message {
                            MeshMessage::Input { source, epoch, seq, events } => {
                                let Some(source) = parse_peer(&source) else { continue; };
                                let _ = (epoch, generation);
                                if source != peer || focus != local || !session_enabled {
                                    continue;
                                }
                                send_helper(&helper, HelperCommand::Apply(InputBatch { epoch, seq, events })).await;
                            }
                            MeshMessage::Focus { owner, generation: incoming, side, along, takeover } => {
                                let Some(owner) = parse_peer(&owner) else { continue; };
                                let guarded = focus_guard_until
                                    .is_some_and(|until| Instant::now() < until);
                                // The focus owner is the only node whose edge
                                // script may originate a handoff. A non-owner
                                // can keep reporting a stale edge for a few
                                // frames after losing focus; accepting those
                                // claims causes a ping-pong loop.
                                let stale_owner_claim =
                                    focus == local && owner != local && !takeover;
                                // A handoff from the peer that currently owns
                                // focus is authoritative even when clock skew
                                // makes its generation look older. Without
                                // this, source and target can both believe they
                                // are the owner and inputs stop crossing.
                                // An explicit takeover bypasses both the
                                // stale-owner and guard checks; it is how the
                                // operator recovers when both sides disagree.
                                let from_current_owner = peer == focus;
                                let adopt = (takeover || !guarded)
                                    && !stale_owner_claim
                                    && (takeover
                                        || from_current_owner
                                        || incoming > generation
                                        || (incoming == generation
                                            && owner != focus
                                            && owner.0 < focus.0));
                                if incoming > generation {
                                    generation = incoming;
                                }
                                if adopt {
                                    let owner_changed = focus != owner;
                                    focus = owner;
                                    if owner_changed {
                                        send_helper(&helper, HelperCommand::ReleaseAll).await;
                                        focus_guard_until =
                                            Some(Instant::now() + Duration::from_millis(300));
                                    }
                                    set_focus(&status, focus, generation, local, &focus_generation_path);
                                    if owner_changed && focus == local {
                                        if let Some(side) = side.as_deref() {
                                            edge_suppressed_until =
                                                Some(Instant::now() + Duration::from_millis(150));
                                            send_helper(&helper, HelperCommand::Warp { side: side.to_owned(), along }).await;
                                        }
                                    }
                                }
                            }
                            MeshMessage::Placement { from, side } => {
                                let Some(from) = parse_peer(&from) else { continue; };
                                let local_side = {
                                    let graph = layout.lock().expect("layout mutex");
                                    graph
                                        .edges()
                                        .iter()
                                        .find(|edge| {
                                            edge.from_output == 0 && edge.to_peer == from
                                        })
                                        .map(|edge| match edge.side {
                                            Side::Left => "left",
                                            Side::Right => "right",
                                            Side::Top => "top",
                                            Side::Bottom => "bottom",
                                        })
                                };
                                if local_side == Some(side.as_str()) && local.0 > from.0 {
                                    flip_layout_side(&layout, &layout_path, &status, from);
                                }
                            }
                            MeshMessage::Ping | MeshMessage::Hello { .. } => {}
                        }
                    }
                }
            }
            event = input_rx.recv() => {
                let Some(event) = event else {
                    continue;
                };
                pending.push(event);
                // EV_SYN(0)/SYN_REPORT(0) ends an input frame.
                let frame_end = pending.last().is_some_and(|event| event.kind == 0 && event.code == 0);
                if !frame_end { continue; }
                let events = std::mem::take(&mut pending);
                seq = seq.wrapping_add(1);
                if !session_enabled {
                    continue;
                }
                if focus != local && focus_hotkey.feed(&events) {
                    // The source is non-focus, so its helper is already
                    // forwarding this frame. Consume the chord locally and
                    // take focus back with an explicit takeover.
                    focus = local;
                    generation = takeover_generation(generation);
                    focus_guard_until = Some(Instant::now() + Duration::from_millis(300));
                    send_helper(&helper, HelperCommand::ReleaseAll).await;
                    mesh.broadcast(focus_message_with(local, generation, None, 0, true))
                        .await;
                    set_focus(&status, local, generation, local, &focus_generation_path);
                    continue;
                }
                if focus == local {
                    send_helper(&helper, HelperCommand::Apply(InputBatch { epoch: generation as u32, seq, events })).await;
                } else {
                    mesh.send(focus, MeshMessage::Input {
                        source: hex(&local.0),
                        epoch: generation as u32,
                        seq,
                        events,
                    }).await;
                }
            }
        }
    }
    Ok(())
}

// `#![forbid(unsafe_code)]` is deliberate for the daemon; fetch the uid through
// a safe helper instead of introducing raw libc calls.
fn libc_getuid() -> u32 {
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|fields| fields.split_whitespace().next())
                .and_then(|uid| uid.parse().ok())
        });
    uid.unwrap_or(0)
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
