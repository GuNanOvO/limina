//! Limina daemon: loopback session, control socket, and safety gates.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use limina_config::{BootPermit, ConfigError, Identity, Paths, PeerRecord, PeerStore, boot_id};
use limina_helper::HelperClient;
use limina_input::{Capture, EV_SYN, Injector, SYN_REPORT, discover};
use limina_ipc::{Command, PairingInfo, PeerView, Reply, Status};
use limina_net::read_frame;
use limina_pair::{PairingCode, pair_controlled, pair_controller};
use limina_proto::{
    Bounds, Capabilities, DeviceClass, Hello, InputEvent, Message, PROTOCOL_VERSION, PeerId, Role,
    Side,
};
use limina_session::{Effect, InputSink, NoInput, Session};
use limina_tls::{
    accept, client_config, client_peer_fingerprint, connect, fingerprint, server_config,
    server_peer_fingerprint,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const DEFAULT_ADDR: &str = "127.0.0.1:7381";
const CONTROL_CHANNEL: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum RoleArg {
    Controlling,
    Controlled,
}

impl RoleArg {
    fn role(self) -> Role {
        match self {
            Self::Controlling => Role::Controlling,
            Self::Controlled => Role::Controlled,
        }
    }
}

impl fmt::Display for RoleArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Controlling => f.write_str("controlling"),
            Self::Controlled => f.write_str("controlled"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "liminad", version, about = "Limina session daemon")]
struct Args {
    #[arg(long, value_enum)]
    role: RoleArg,
    /// Controller peer address. TLS is used unless --insecure-loopback.
    #[arg(long, default_value = DEFAULT_ADDR)]
    connect: String,
    /// Controlled listen address. TLS is used unless --insecure-loopback.
    #[arg(long, default_value = DEFAULT_ADDR)]
    listen: String,
    /// Skip TLS for a loopback-only test session.
    #[arg(long)]
    insecure_loopback: bool,
    /// Pinned peer id to dial (hex). Defaults to the only stored peer.
    #[arg(long)]
    peer_id: Option<String>,
    #[arg(long)]
    config_dir: Option<PathBuf>,
    #[arg(long)]
    runtime_dir: Option<PathBuf>,
    #[arg(long)]
    control_socket: Option<PathBuf>,
    /// Do not open /dev/uinput; useful for protocol tests.
    #[arg(long)]
    dry_run_input: bool,
    /// Privileged helper socket. When set, capture and injection go through it.
    #[arg(long)]
    helper_socket: Option<PathBuf>,
    /// Treat the local session as unlocked; for headless tests only.
    #[arg(long)]
    assume_unlocked: bool,
    /// Allow the controlled side to keep receiving while the login session is locked.
    #[arg(long)]
    allow_remote_unlock: bool,
    /// Maximum key/button events accepted during one locked remote-unlock episode; 0 disables the budget.
    #[arg(long, default_value_t = 200)]
    remote_unlock_budget: u32,
    /// Allow starting without a per-boot enable token.
    #[arg(long)]
    allow_unenabled: bool,
    /// Allow a peer that is not in the pinned store.
    #[arg(long)]
    allow_unpaired: bool,
    /// Controlled side: require an explicit local arm before remote focus.
    #[arg(long)]
    require_arm: bool,
    /// Controller side: dial every pinned peer with a session endpoint.
    #[arg(long)]
    multi: bool,
    /// Generate a one-time code, accept one pairing, pin it, and exit.
    #[arg(long)]
    pair: bool,
    /// Pairing listen address. Use 0.0.0.0:7382 for LAN pairing.
    #[arg(long, default_value = "127.0.0.1:7382")]
    pair_listen: String,
    /// Desktop user whose login session is observed. Defaults to the daemon uid.
    #[arg(long)]
    target_uid: Option<u32>,
    /// Allow this group to access the control socket (mode 0660).
    #[arg(long)]
    control_group: Option<String>,
    /// logind seat whose lock state is authoritative for a system daemon.
    #[arg(long, default_value = "seat0")]
    seat: String,
    /// Answer UDP discovery queries on port 7384.
    #[arg(long)]
    discovery: bool,
    /// Name shown to LAN discovery.
    #[arg(long)]
    discovery_name: Option<String>,
    /// Enforce packaged executables for sensitive control commands.
    #[arg(long)]
    restrict_control_exe: bool,
    /// Agent executable allowed to pair and enable/disable.
    #[arg(long, default_value = "/usr/local/bin/limina-agent")]
    control_agent_exe: PathBuf,
    /// Bridge executable allowed to submit edge hints.
    #[arg(long, default_value = "/usr/local/bin/limina-bridge")]
    control_bridge_exe: PathBuf,
    /// CLI executable allowed to enter a pairing code.
    #[arg(long, default_value = "/usr/local/bin/limina")]
    control_cli_exe: PathBuf,
}

enum Sink {
    Dry(NoInput),
    Real(Injector),
    Helper(HelperClient),
}

#[allow(clippy::manual_async_fn)]
impl InputSink for Sink {
    fn apply<'a>(
        &'a mut self,
        batch: &'a limina_proto::InputBatch,
    ) -> impl Future<Output = io::Result<()>> + Send + 'a {
        async move {
            match self {
                Self::Dry(_) => Ok(()),
                Self::Real(injector) => injector.apply(&batch.events),
                Self::Helper(helper) => helper.apply(batch).await,
            }
        }
    }

    fn release_all(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        async move {
            match self {
                Self::Dry(_) => Ok(()),
                Self::Real(injector) => injector.release_all(),
                Self::Helper(helper) => helper.release_all().await,
            }
        }
    }
}

enum PeerStream {
    Plain(TcpStream),
    Client(tokio_rustls::client::TlsStream<TcpStream>),
    Server(tokio_rustls::server::TlsStream<TcpStream>),
}

impl AsyncRead for PeerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Client(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Server(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for PeerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Client(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Server(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Client(stream) => Pin::new(stream).poll_flush(cx),
            Self::Server(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Client(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Server(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

#[derive(Clone)]
struct PairingService {
    role: RoleArg,
    default_listen: String,
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    status: Arc<Mutex<Status>>,
    uid: u32,
    session_port: u16,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    op: Arc<tokio::sync::Mutex<()>>,
}

impl PairingService {
    fn new(
        role: RoleArg,
        default_listen: String,
        identity: Arc<Identity>,
        store: Arc<Mutex<PeerStore>>,
        status: Arc<Mutex<Status>>,
        uid: u32,
        session_port: u16,
    ) -> Self {
        Self {
            role,
            default_listen,
            identity,
            store,
            status,
            uid,
            session_port,
            task: Arc::new(Mutex::new(None)),
            op: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    async fn start(&self, listen: Option<&str>) -> Reply {
        if self.role != RoleArg::Controlled {
            return Reply::error("only the controlled side can display a pairing code");
        }
        let _operation = self.op.lock().await;
        self.abort_task().await;
        let address_text = listen.unwrap_or(&self.default_listen);
        let address: SocketAddr = match address_text.parse() {
            Ok(address) => address,
            Err(err) => return Reply::error(format!("invalid pairing address: {err}")),
        };
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(err) => return Reply::error(format!("pairing listen failed: {err}")),
        };
        let actual = match listener.local_addr() {
            Ok(address) => address,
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
        let uid = self.uid;
        let session_port = self.session_port;
        let code_display = code.to_string();
        let task = tokio::spawn(async move {
            let accepted = tokio::time::timeout(Duration::from_secs(120), listener.accept()).await;
            let result = match accepted {
                Ok(Ok((mut stream, _peer))) => {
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
                                Some(uid),
                                Some(paired.cert),
                            );
                            match record {
                                Ok(record) => {
                                    let mut store = store.lock().expect("peer store mutex");
                                    match store.upsert_reloading(record) {
                                        Ok(()) => Ok(paired.peer_id),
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
            match &result {
                Ok(peer) => tracing::info!(peer = %hex(&peer.0), "pairing completed"),
                Err(err) => tracing::warn!(%err, "pairing failed"),
            }
            if let Ok(mut status) = status.lock() {
                status.pairing = None;
                status.pairing_active = false;
                match &result {
                    Ok(peer) => {
                        status.pairing_result = Some(format!("paired peer {}", hex(&peer.0)));
                        status.pairing_error = None;
                    }
                    Err(err) => {
                        status.pairing_error = Some(err.clone());
                    }
                }
            }
        });
        if let Ok(mut slot) = self.task.lock() {
            *slot = Some(task);
        }
        let reply = Reply::ok(format!("pairing code {code_display}"), self.snapshot());
        // The code is only returned to the PairStart caller; a status poll must not
        // become a side channel for a pending secret.
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
        }
        reply
    }

    async fn connect(&self, address: &str, code: &str, name: Option<&str>) -> Reply {
        if self.role != RoleArg::Controlling {
            return Reply::error("only the controlling side can enter a pairing code");
        }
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
            pair_controller(
                &mut stream,
                &code,
                self.identity.peer_id(),
                cert,
                self.identity.public_key(),
                |message| self.identity.sign(message),
            ),
        )
        .await;
        match handshake {
            Ok(Ok(paired)) => {
                let name = name.unwrap_or("paired");
                let session_port = paired.session_port;
                let host = address
                    .rsplit_once(':')
                    .map(|(host, _)| host)
                    .unwrap_or(address);
                let record =
                    PeerRecord::new_with_cert(paired.peer_id, name, None, Some(paired.cert))
                        .and_then(|record| record.with_address(format!("{host}:{session_port}")));
                match record {
                    Ok(record) => {
                        let mut store = self.store.lock().expect("peer store mutex");
                        if let Err(err) = store.upsert_reloading(record) {
                            return Reply::error(format!("pin failed: {err}"));
                        }
                        tracing::info!(peer = %hex(&paired.peer_id.0), "pairing completed");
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

    async fn abort_task(&self) {
        let task = self.task.lock().ok().and_then(|mut slot| slot.take());
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn cancel(&self) {
        let _operation = self.op.lock().await;
        self.abort_task().await;
        if let Ok(mut status) = self.status.lock() {
            status.pairing = None;
            status.pairing_active = false;
            status.pairing_error = None;
            status.pairing_result = None;
        }
    }

    fn snapshot(&self) -> Option<Status> {
        self.status.lock().ok().map(|status| status.clone())
    }
}

enum Event {
    Enable(oneshot::Sender<Reply>),
    Disable(oneshot::Sender<Reply>),
    Edge {
        side: Side,
        along: u16,
        reply: oneshot::Sender<Reply>,
    },
    Arm(oneshot::Sender<Reply>),
    ReloadPeers,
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
        _ => return Err("--config-dir and --runtime-dir must be supplied together".into()),
    };
    fs::create_dir_all(&paths.config_dir)?;
    fs::set_permissions(&paths.config_dir, fs::Permissions::from_mode(0o700))?;
    fs::create_dir_all(&paths.runtime_dir)?;
    if let Err(err) = fs::set_permissions(&paths.runtime_dir, fs::Permissions::from_mode(0o755)) {
        if err.kind() != io::ErrorKind::PermissionDenied {
            return Err(err.into());
        }
        tracing::warn!(%err, "runtime directory is not owned by the daemon");
    }

    let identity = Arc::new(Identity::load_or_create(&paths.config_dir)?);
    let store = Arc::new(Mutex::new(PeerStore::load(paths.peers_path())?));
    let permit = BootPermit::new(paths.runtime_dir.clone());
    let layout_path = paths.layout_path();
    let layout = Arc::new(Mutex::new(load_layout(&layout_path)));
    let daemon_uid = rustix::process::getuid().as_raw();
    let uid = args.target_uid.unwrap_or(daemon_uid);

    if args.pair {
        let address: std::net::SocketAddr = args.pair_listen.parse()?;
        let listener = TcpListener::bind(address).await?;
        let code = PairingCode::generate()?;
        println!("pairing code: {code}");
        use std::io::Write as _;
        std::io::stdout().flush()?;
        tracing::info!(code = %code, "pairing code generated");
        let (mut stream, _peer) = listener.accept().await?;
        let cert = identity.tls().cert_der().to_vec();
        let paired = pair_controlled(
            &mut stream,
            &code,
            identity.peer_id(),
            cert,
            identity.public_key(),
            args.listen
                .parse::<std::net::SocketAddr>()
                .map(|address| address.port())
                .unwrap_or(7381),
            |message| identity.sign(message),
        )
        .await?;
        let record =
            PeerRecord::new_with_cert(paired.peer_id, "paired", Some(uid), Some(paired.cert))?;
        store.lock().expect("peer store mutex").upsert(record)?;
        println!("paired peer {}", hex(&paired.peer_id.0));
        return Ok(());
    }
    let boot = boot_id().unwrap_or_else(|err| {
        tracing::warn!(%err, "boot id unavailable; per-boot permit disabled");
        String::new()
    });
    let enabled = args.allow_unenabled || (!boot.is_empty() && permit.is_enabled(uid, &boot));
    let initial_peers = peer_views(&store.lock().expect("peer store mutex"));
    let initial_layout = layout.lock().expect("layout mutex").announcement();

    let status = Arc::new(Mutex::new(Status {
        role: args.role.to_string(),
        mode: "Waiting".to_owned(),
        lock: "Unknown".to_owned(),
        peer: None,
        epoch: 0,
        enabled,
        connected: false,
        armed: false,
        arm_required: false,
        layout_revision: Some(initial_layout.revision),
        session_target: Some(match args.role {
            RoleArg::Controlling => args.connect.clone(),
            RoleArg::Controlled => args.listen.clone(),
        }),
        auto_enable: args.allow_unenabled,
        remote_unlock: args.allow_remote_unlock,
        require_arm: args.require_arm,
        seat: args.seat.clone(),
        peers: initial_peers,
        layout: Some(initial_layout),
        pairing_active: false,
        pairing: None,
        pairing_error: None,
        pairing_result: None,
    }));

    let pairing = PairingService::new(
        args.role,
        args.pair_listen.clone(),
        identity.clone(),
        store.clone(),
        status.clone(),
        uid,
        args.listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(7381),
    );
    let socket = args
        .control_socket
        .clone()
        .unwrap_or_else(|| paths.runtime_dir.join("control.sock"));
    let (event_tx, event_rx) = mpsc::channel(CONTROL_CHANNEL);
    tokio::spawn(serve_control(
        socket.clone(),
        args.control_group.clone(),
        uid,
        ControlPolicy {
            strict: args.restrict_control_exe,
            agent_exe: args.control_agent_exe.clone(),
            bridge_exe: args.control_bridge_exe.clone(),
            cli_exe: args.control_cli_exe.clone(),
        },
        layout.clone(),
        layout_path.clone(),
        event_tx,
        status.clone(),
        pairing.clone(),
        store.clone(),
    ));

    if args.discovery {
        let port = match args.role {
            RoleArg::Controlling => args
                .connect
                .parse::<std::net::SocketAddr>()
                .map(|a| a.port())
                .unwrap_or(7381),
            RoleArg::Controlled => args
                .listen
                .parse::<std::net::SocketAddr>()
                .map(|a| a.port())
                .unwrap_or(7381),
        };
        let pair_port = args
            .pair_listen
            .parse::<std::net::SocketAddr>()
            .map(|address| address.port())
            .unwrap_or(7382);
        let name = args
            .discovery_name
            .clone()
            .or_else(|| std::env::var("HOSTNAME").ok())
            .unwrap_or_else(|| "limina".to_owned());
        let announcement = limina_discovery::Announcement::new(
            identity.peer_id(),
            match args.role {
                RoleArg::Controlling => Role::Controlling,
                RoleArg::Controlled => Role::Controlled,
            },
            name,
            port,
        )
        .with_pair_port(pair_port);
        match limina_discovery::bind(limina_discovery::DISCOVERY_PORT).await {
            Ok(discovery_socket) => {
                tokio::spawn(async move {
                    if let Err(err) = limina_discovery::serve(discovery_socket, announcement).await
                    {
                        tracing::warn!(%err, "discovery responder stopped");
                    }
                });
            }
            Err(err) => tracing::warn!(%err, "discovery port unavailable"),
        }
    }
    tracing::info!(
        role = %args.role,
        peer = %hex(&identity.peer_id().0),
        enabled,
        socket = %socket.display(),
        "liminad starting"
    );

    let initial_lock = if args.assume_unlocked {
        limina_core::LockState::Unlocked
    } else {
        limina_core::LockState::Unknown
    };
    let mut pre_watchdog = tokio::time::interval(Duration::from_secs(5));
    pre_watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    if args.role == RoleArg::Controlling && args.multi {
        return run_multi_controller(
            args,
            identity,
            store,
            status,
            event_rx,
            uid,
            boot,
            enabled,
            initial_lock,
            layout,
        )
        .await;
    }

    let (stream, stream_fingerprint) = match args.role {
        RoleArg::Controlling => {
            let address: std::net::SocketAddr = args.connect.parse()?;
            if args.insecure_loopback && !address.ip().is_loopback() {
                return Err("--insecure-loopback requires a loopback address".into());
            }
            loop {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                let tcp = match TcpStream::connect(address).await {
                    Ok(tcp) => tcp,
                    Err(err) => {
                        tracing::warn!(%err, "peer connect failed; retrying");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                if args.insecure_loopback {
                    break (PeerStream::Plain(tcp), None);
                }
                let pin = {
                    let store = store.lock().expect("peer store mutex");
                    match select_peer(&store, args.peer_id.as_deref()) {
                        Ok(record) => record.cert.as_deref().map(fingerprint),
                        Err(err) => {
                            tracing::warn!(%err, "no pinned peer yet; waiting for pairing");
                            None
                        }
                    }
                };
                let Some(pin) = pin else {
                    tracing::warn!("peer has no pinned TLS certificate; waiting for pairing");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                };
                let config = match client_config(identity.tls(), pin) {
                    Ok(config) => config,
                    Err(err) => {
                        tracing::warn!(%err, "TLS client config failed; retrying");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                match tokio::time::timeout(Duration::from_secs(5), connect(tcp, Arc::new(config)))
                    .await
                {
                    Err(_) => {
                        tracing::warn!("TLS handshake timed out; retrying");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "TLS handshake failed; retrying");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Ok(Ok(tls)) => match client_peer_fingerprint(&tls) {
                        Ok(actual) if actual == pin => {
                            break (PeerStream::Client(tls), Some(actual));
                        }
                        Ok(_) => {
                            tracing::warn!("peer TLS certificate changed; retrying");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        Err(err) => {
                            tracing::warn!(%err, "peer TLS certificate missing; retrying");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    },
                }
            }
        }
        RoleArg::Controlled => {
            let address: std::net::SocketAddr = args.listen.parse()?;
            if args.insecure_loopback && !address.ip().is_loopback() {
                return Err("--insecure-loopback requires a loopback address".into());
            }
            let listener = TcpListener::bind(address).await?;
            tracing::info!(address = %listener.local_addr()?, "waiting for peer");
            loop {
                let (tcp, peer) = match tokio::select! {
                    _ = pre_watchdog.tick() => {
                        let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
                        continue;
                    }
                    accepted = listener.accept() => accepted,
                } {
                    Ok(accepted) => accepted,
                    Err(err) => {
                        tracing::warn!(%err, "peer accept failed; retrying");
                        continue;
                    }
                };
                if args.insecure_loopback && !peer.ip().is_loopback() {
                    tracing::warn!(%peer, "non-loopback peer rejected without TLS");
                    continue;
                }
                if args.insecure_loopback {
                    break (PeerStream::Plain(tcp), None);
                }
                let pins: Vec<[u8; 32]> = {
                    let store = store.lock().expect("peer store mutex");
                    store
                        .iter()
                        .filter_map(|record| record.cert.as_deref().map(fingerprint))
                        .collect()
                };
                if pins.is_empty() {
                    tracing::warn!("no pinned clients yet; waiting for pairing");
                    continue;
                }
                let config = match server_config(identity.tls(), &pins) {
                    Ok(config) => config,
                    Err(err) => {
                        tracing::warn!(%err, "TLS server config failed; retrying");
                        continue;
                    }
                };
                match tokio::time::timeout(Duration::from_secs(5), accept(tcp, Arc::new(config)))
                    .await
                {
                    Err(_) => tracing::warn!("TLS accept timed out; retrying"),
                    Ok(Err(err)) => tracing::warn!(%err, "TLS accept failed; retrying"),
                    Ok(Ok(tls)) => match server_peer_fingerprint(&tls) {
                        Ok(actual) => break (PeerStream::Server(tls), Some(actual)),
                        Err(err) => tracing::warn!(%err, "peer TLS certificate missing; retrying"),
                    },
                }
            }
        }
    };

    let sink = if args.dry_run_input || args.role == RoleArg::Controlling {
        Sink::Dry(NoInput)
    } else if let Some(path) = args.helper_socket.as_ref() {
        let mut helper = HelperClient::connect(path).await?;
        helper.warmup().await?;
        Sink::Helper(helper)
    } else {
        Sink::Real(Injector::new()?)
    };
    let mut capabilities = Capabilities::EDGE_SWITCH;
    if args.allow_remote_unlock {
        capabilities = capabilities.union(Capabilities::REMOTE_UNLOCK);
    }
    let hello = make_hello(args.role.role(), &identity, capabilities)?;
    let session_future = async {
        match args.role {
            RoleArg::Controlling => Session::controller_with_sink(stream, hello, sink).await,
            RoleArg::Controlled => Session::controlled(stream, hello, 1, sink).await,
        }
    };
    let mut session = tokio::time::timeout(Duration::from_secs(5), session_future)
        .await
        .map_err(|_| "peer handshake timed out")??;

    if let Some(bound_uid) = store
        .lock()
        .expect("peer store mutex")
        .get(session.peer())
        .and_then(|record| record.uid)
    {
        if bound_uid != uid {
            return Err(
                format!("peer is pinned to uid {bound_uid}, daemon runs as uid {uid}").into(),
            );
        }
    }
    if args.role == RoleArg::Controlled && args.allow_remote_unlock {
        if session.common_caps().contains(Capabilities::REMOTE_UNLOCK) {
            session.set_remote_unlock(true);
            session.set_remote_unlock_budget(args.remote_unlock_budget);
        } else {
            tracing::warn!("peer did not negotiate remote unlock; keeping it disabled");
        }
    }
    if !args.insecure_loopback {
        let store = store.lock().expect("peer store mutex");
        let record = store
            .get(session.peer())
            .ok_or("peer is not pinned; pair it first")?;
        let expected = record
            .cert
            .as_deref()
            .map(fingerprint)
            .ok_or("peer has no pinned TLS certificate; pair it again")?;
        if stream_fingerprint != Some(expected) {
            return Err("authenticated peer certificate does not match pin".into());
        }
    }

    if !args.allow_unpaired
        && !store
            .lock()
            .expect("peer store mutex")
            .contains(session.peer())
    {
        return Err(format!(
            "peer {} is not pinned; pair it first",
            hex(&session.peer().0)
        )
        .into());
    }

    {
        let mut status = status.lock().expect("status mutex");
        status.peer = Some(hex(&session.peer().0));
        status.connected = true;
    }
    tracing::info!(peer = %hex(&session.peer().0), "peer connected");

    session.observe_lock(initial_lock).await?;
    if enabled
        && (args.role == RoleArg::Controlled || initial_lock == limina_core::LockState::Unlocked)
    {
        session.enable()?;
    }

    run_session(
        session,
        args.role,
        event_rx,
        status,
        permit,
        uid,
        boot,
        args.assume_unlocked,
        args.seat.clone(),
        args.require_arm,
        layout.clone(),
        enabled,
        args.dry_run_input,
        args.helper_socket.clone(),
    )
    .await?;
    Ok(())
}

struct MultiLink {
    session: Session<ReadHalf<PeerStream>, WriteHalf<PeerStream>, Sink>,
    last_seen: Instant,
}

enum ControllerCapture {
    Helper(HelperClient),
    Direct(Capture),
}

impl ControllerCapture {
    async fn stop(&mut self) {
        match self {
            Self::Helper(helper) => {
                let _ = helper.release().await;
            }
            Self::Direct(capture) => capture.stop(),
        }
    }
}

async fn start_controller_capture(
    args: &Args,
) -> Result<Option<(ControllerCapture, mpsc::Receiver<InputEvent>)>, Box<dyn std::error::Error>> {
    if args.dry_run_input {
        return Ok(None);
    }
    if let Some(path) = args.helper_socket.as_ref() {
        let mut helper = HelperClient::connect(path).await?;
        helper.grab().await?;
        let events = helper
            .take_events()
            .ok_or("helper event stream unavailable")?;
        return Ok(Some((ControllerCapture::Helper(helper), events)));
    }
    let devices = tokio::task::spawn_blocking(discover).await??;
    if devices.is_empty() {
        return Err("no keyboard or pointer devices found".into());
    }
    let mut capture = Capture::start(&devices).await?;
    let events = capture
        .take_events()
        .ok_or("capture event stream unavailable")?;
    Ok(Some((ControllerCapture::Direct(capture), events)))
}

async fn connect_multi_peer(
    args: &Args,
    identity: &Identity,
    record: &PeerRecord,
) -> Result<MultiLink, Box<dyn std::error::Error>> {
    let address_text = record
        .address
        .as_deref()
        .ok_or("peer has no session address")?;
    let address: std::net::SocketAddr = address_text.parse()?;
    let pin = record
        .cert
        .as_deref()
        .map(fingerprint)
        .ok_or("peer has no pinned certificate")?;
    let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address)).await??;
    let config = client_config(identity.tls(), pin)?;
    let tls =
        tokio::time::timeout(Duration::from_secs(5), connect(tcp, Arc::new(config))).await??;
    let actual = client_peer_fingerprint(&tls)?;
    if actual != pin {
        return Err("peer certificate changed".into());
    }
    let capabilities = if args.allow_remote_unlock {
        Capabilities::EDGE_SWITCH.union(Capabilities::REMOTE_UNLOCK)
    } else {
        Capabilities::EDGE_SWITCH
    };
    let hello = make_hello(Role::Controlling, identity, capabilities)?;
    let session = tokio::time::timeout(
        Duration::from_secs(5),
        Session::controller_with_sink(PeerStream::Client(tls), hello, Sink::Dry(NoInput)),
    )
    .await??;
    Ok(MultiLink {
        session,
        last_seen: Instant::now(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn try_add_multi_link(
    record: &PeerRecord,
    links: &mut HashMap<PeerId, MultiLink>,
    retry: &mut HashSet<PeerId>,
    inbound_tx: &mpsc::Sender<(PeerId, Message)>,
    args: &Args,
    identity: &Identity,
    initial_lock: limina_core::LockState,
    enabled: bool,
) -> bool {
    let peer = record.peer_id;
    match connect_multi_peer(args, identity, record).await {
        Ok(mut link) => {
            if let Some(mut reader) = link.session.take_reader() {
                let tx = inbound_tx.clone();
                tokio::spawn(async move {
                    loop {
                        match read_frame(&mut reader).await {
                            Ok(message) => {
                                if tx.send((peer, message)).await.is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                tracing::info!(%err, peer = %hex(&peer.0), "multi peer reader stopped");
                                break;
                            }
                        }
                    }
                });
            }
            if let Err(err) = link.session.observe_lock(initial_lock).await {
                tracing::warn!(%err, "multi peer lock seed failed");
            }
            if enabled && initial_lock == limina_core::LockState::Unlocked {
                if let Err(err) = link.session.enable() {
                    tracing::warn!(%err, "multi peer enable failed");
                }
            }
            links.insert(peer, link);
            retry.remove(&peer);
            true
        }
        Err(err) => {
            tracing::warn!(%err, peer = %hex(&peer.0), "multi peer connect failed");
            retry.insert(peer);
            false
        }
    }
}

fn load_layout(path: &std::path::Path) -> limina_layout::Layout {
    let mut layout = limina_layout::Layout::new();
    let Ok(text) = fs::read_to_string(path) else {
        return layout;
    };
    match serde_json::from_str::<limina_proto::LayoutAnnounce>(&text) {
        Ok(announce) => {
            if let Err(err) = layout.apply(announce) {
                tracing::warn!(?err, "persisted layout rejected");
            }
        }
        Err(err) => tracing::warn!(%err, "persisted layout parse failed"),
    }
    layout
}

fn persist_layout(
    path: &std::path::Path,
    announce: &limina_proto::LayoutAnnounce,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let encoded = serde_json::to_vec_pretty(announce).map_err(io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, encoded)?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn refresh_multi_status(
    status: &Arc<Mutex<Status>>,
    links: &HashMap<PeerId, MultiLink>,
    owner: Option<PeerId>,
    enabled: bool,
    layout: &limina_layout::Layout,
) {
    if let Ok(mut status) = status.lock() {
        status.connected = !links.is_empty();
        status.enabled = enabled;
        status.layout_revision = Some(layout.revision());
        status.layout = Some(layout.announcement());
        for view in &mut status.peers {
            view.connected = links.keys().any(|peer| hex(&peer.0) == view.peer_id);
        }
        if let Some(owner) = owner.and_then(|peer| links.get(&peer)) {
            status.mode = format!("{:?}", owner.session.state().mode());
            status.lock = format!("{:?}", owner.session.state().lock());
            status.peer = Some(hex(&owner.session.peer().0));
            status.epoch = owner.session.state().epoch();
            status.armed = owner.session.is_armed();
            status.arm_required = owner.session.requires_arm();
        } else {
            status.mode = if links.is_empty() {
                "Waiting"
            } else {
                "Disarmed"
            }
            .to_owned();
            status.peer = None;
            status.epoch = 0;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_multi_controller(
    args: Args,
    identity: Arc<Identity>,
    store: Arc<Mutex<PeerStore>>,
    status: Arc<Mutex<Status>>,
    mut events: mpsc::Receiver<Event>,
    uid: u32,
    _boot: String,
    mut enabled: bool,
    initial_lock: limina_core::LockState,
    layout: Arc<Mutex<limina_layout::Layout>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut target_records: HashMap<PeerId, PeerRecord> = store
        .lock()
        .expect("peer store mutex")
        .targets()
        .cloned()
        .map(|record| (record.peer_id, record))
        .collect();
    if target_records.is_empty() {
        return Err("--multi needs at least one pinned peer with a session address".into());
    }
    let (inbound_tx, mut inbound) = mpsc::channel(CONTROL_CHANNEL);
    let mut links: HashMap<PeerId, MultiLink> = HashMap::new();
    let mut retry: HashSet<PeerId> = HashSet::new();
    for record in target_records.values() {
        let _ = try_add_multi_link(
            record,
            &mut links,
            &mut retry,
            &inbound_tx,
            &args,
            &identity,
            initial_lock,
            enabled,
        )
        .await;
    }
    let (lock_tx, mut lock_rx) = mpsc::channel(4);
    let lock_task = if args.assume_unlocked {
        None
    } else {
        let seat = args.seat.clone();
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(750));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if lock_tx.send(query_lock(uid, &seat).await).await.is_err() {
                    break;
                }
            }
        }))
    };

    let mut owner: Option<PeerId> = None;
    let mut pending: Option<(PeerId, Instant)> = None;
    let mut capture: Option<ControllerCapture> = None;
    let mut input_events: Option<mpsc::Receiver<InputEvent>> = None;
    let mut input_pending: Vec<InputEvent> = Vec::new();
    let mut heartbeat_tick = tokio::time::interval(Duration::from_millis(500));
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut retry_tick = tokio::time::interval(Duration::from_secs(2));
    retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watchdog_tick = tokio::time::interval(Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    refresh_multi_status(
        &status,
        &links,
        owner,
        enabled,
        &layout.lock().expect("layout mutex"),
    );

    loop {
        let input_future = async {
            match input_events.as_mut() {
                Some(events) => events.recv().await,
                None => std::future::pending::<Option<InputEvent>>().await,
            }
        };
        tokio::select! {
            message = inbound.recv() => {
                let Some((peer, message)) = message else { break; };
                let Some(link) = links.get_mut(&peer) else { continue; };
                link.last_seen = Instant::now();
                let grant = if let Message::FocusGranted(grant) = &message {
                    Some((grant.epoch, grant.applied_seq))
                } else { None };
                match link.session.handle(message).await {
                    Ok(effects) => {
                        log_effects(&effects);
                        for effect in &effects {
                            match effect {
                                Effect::EnterHeld => {
                                    let expected = grant.is_some_and(|(_, seq)| {
                                        pending.is_some_and(|(target, _)| target == peer)
                                            && link.session.state().epoch() > 0
                                            && seq > 0
                                    });
                                    if expected {
                                        owner = Some(peer);
                                        pending = None;
                                        match start_controller_capture(&args).await {
                                            Ok(Some((new_capture, events))) => {
                                                capture = Some(new_capture);
                                                input_events = Some(events);
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                tracing::warn!(%err, "multi capture start failed");
                                                let _ = link.session.release(limina_core::LeaveReason::LinkLost).await;
                                                owner = None;
                                            }
                                        }
                                        tracing::info!(peer = %hex(&peer.0), "multi owner acquired");
                                    } else {
                                        tracing::warn!(peer = %hex(&peer.0), "unexpected multi grant");
                                        let _ = link.session.release(limina_core::LeaveReason::LinkLost).await;
                                    }
                                }
                                Effect::LeftHeld(_) | Effect::HandoffCancelled | Effect::SafeLocal(_) | Effect::Disarmed => {
                                    if owner == Some(peer) {
                                        if let Some(mut cap) = capture.take() {
                                            cap.stop().await;
                                        }
                                        input_events = None;
                                        input_pending.clear();
                                        owner = None;
                                    }
                                    if pending.is_some_and(|(target, _)| target == peer) {
                                        pending = None;
                                    }
                                }
                                _ => {}
                            }
                        }
                        refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
                    }
                    Err(err) => {
                        tracing::warn!(%err, peer = %hex(&peer.0), "multi peer message failed");
                        if let Some(mut cap) = capture.take() { cap.stop().await; }
                        input_events = None;
                        input_pending.clear();
                        if owner == Some(peer) { owner = None; }
                        if pending.is_some_and(|(target, _)| target == peer) { pending = None; }
                        links.remove(&peer);
                        retry.insert(peer);
                        refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
                    }
                }
            }
            event = events.recv() => {
                let Some(event) = event else { break; };
                match event {
                    Event::Enable(reply) => {
                        enabled = true;
                        for link in links.values_mut() {
                            if let Err(err) = link.session.enable() {
                                tracing::warn!(%err, "multi enable failed");
                            }
                        }
                        let _ = reply.send(Reply::ok("enabled", None));
                    }
                    Event::Disable(reply) => {
                        if let Some(mut cap) = capture.take() { cap.stop().await; }
                        input_events = None;
                        input_pending.clear();
                        owner = None;
                        pending = None;
                        for link in links.values_mut() { let _ = link.session.disable().await; }
                        enabled = false;
                        let _ = reply.send(Reply::ok("disabled", None));
                    }
                    Event::Edge { side, along, reply } => {
                        if !enabled || pending.is_some() {
                            let _ = reply.send(Reply::error("focus busy or disabled"));
                            continue;
                        }
                        // A local edge while another peer owns the slot is a
                        // switch: release the old owner before granting the new one.
                        if let Some(previous) = owner.take() {
                            if let Some(mut cap) = capture.take() {
                                cap.stop().await;
                            }
                            input_events = None;
                            input_pending.clear();
                            if let Some(link) = links.get_mut(&previous) {
                                let _ = link
                                    .session
                                    .release(limina_core::LeaveReason::UserRelease)
                                    .await;
                            }
                        }
                        let target = {
                            let graph = layout.lock().expect("layout mutex");
                            graph.resolve(0, side).map(|(peer, _)| peer).or_else(|| {
                                if links.len() == 1 {
                                    links.keys().next().copied()
                                } else {
                                    None
                                }
                            })
                        };
                        let Some(target) = target else {
                            let _ = reply.send(Reply::error("no layout target for edge"));
                            continue;
                        };
                        let Some(link) = links.get_mut(&target) else {
                            let _ = reply.send(Reply::error("layout target is not connected"));
                            continue;
                        };
                        match link.session.on_edge(side, along).await {
                            Ok(_) => {
                                let seq = link.session.state().pending_seq().unwrap_or(0);
                                pending = Some((target, Instant::now() + Duration::from_secs(2)));
                                tracing::info!(peer = %hex(&target.0), seq, "multi handoff started");
                                let _ = reply.send(Reply::ok("edge accepted", None));
                            }
                            Err(err) => { let _ = reply.send(Reply::error(format!("edge rejected: {err}"))); }
                        }
                    }
                    Event::ReloadPeers => {
                        let fresh: Vec<PeerRecord> = store
                            .lock()
                            .expect("peer store mutex")
                            .targets()
                            .cloned()
                            .collect();
                        for record in fresh {
                            let peer = record.peer_id;
                            target_records.insert(peer, record.clone());
                            if links.contains_key(&peer) {
                                retry.remove(&peer);
                                continue;
                            }
                            let _ = try_add_multi_link(
                                &record,
                                &mut links,
                                &mut retry,
                                &inbound_tx,
                                &args,
                                &identity,
                                initial_lock,
                                enabled,
                            )
                            .await;
                        }
                    }
                    Event::Arm(reply) => { let _ = reply.send(Reply::error("controller cannot arm")); }
                }
                refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
            }
            lock = async {
                match lock_rx.recv().await {
                    Some(lock) => lock,
                    None => std::future::pending::<limina_core::LockState>().await,
                }
            } => {
                for link in links.values_mut() {
                    if let Ok(effects) = link.session.observe_lock(lock).await {
                        log_effects(&effects);
                    }
                }
                if !matches!(lock, limina_core::LockState::Unlocked) && owner.is_some() {
                    if let Some(mut cap) = capture.take() { cap.stop().await; }
                    input_events = None;
                    input_pending.clear();
                    owner = None;
                }
                refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
            }
            event = input_future => {
                let Some(event) = event else {
                    if let Some(mut cap) = capture.take() { cap.stop().await; }
                    input_events = None;
                    input_pending.clear();
                    if let Some(owner_peer) = owner.take() {
                        if let Some(link) = links.get_mut(&owner_peer) {
                            let _ = link.session.release(limina_core::LeaveReason::LinkLost).await;
                        }
                    }
                    continue;
                };
                input_pending.push(event);
                if !input_pending.last().is_some_and(|event| event.kind == limina_input::EV_SYN && event.code == limina_input::SYN_REPORT) {
                    continue;
                }
                let batch_events = std::mem::take(&mut input_pending);
                let Some(owner_peer) = owner else { continue; };
                let Some(link) = links.get_mut(&owner_peer) else { owner = None; continue; };
                if let Some(batch) = link.session.input_batch(batch_events) {
                    if let Err(err) = link.session.send_input(batch).await {
                        tracing::warn!(%err, "multi input send failed");
                        if let Some(mut cap) = capture.take() { cap.stop().await; }
                        input_events = None;
                        owner = None;
                        let _ = link.session.release(limina_core::LeaveReason::LinkLost).await;
                    }
                }
            }
            _ = retry_tick.tick(), if !retry.is_empty() => {
                let pending_retry: Vec<PeerId> = retry.iter().copied().collect();
                for peer in pending_retry {
                    if let Some(record) = target_records.get(&peer) {
                        let _ = try_add_multi_link(
                            record,
                            &mut links,
                            &mut retry,
                            &inbound_tx,
                            &args,
                            &identity,
                            initial_lock,
                            enabled,
                        )
                        .await;
                    } else {
                        retry.remove(&peer);
                    }
                }
                refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
            }
            _ = heartbeat_tick.tick() => {
                let mut dead = Vec::new();
                for (peer, link) in links.iter_mut() {
                    if link.last_seen.elapsed() > Duration::from_secs(2) {
                        dead.push(*peer);
                        continue;
                    }
                    if let Err(err) = link.session.send_heartbeat().await {
                        tracing::warn!(%err, "multi heartbeat failed");
                        dead.push(*peer);
                    }
                }
                for peer in dead {
                    if owner == Some(peer) {
                        if let Some(mut cap) = capture.take() { cap.stop().await; }
                        input_events = None;
                        input_pending.clear();
                        owner = None;
                    }
                    if pending.is_some_and(|(target, _)| target == peer) { pending = None; }
                    links.remove(&peer);
                    retry.insert(peer);
                }
                if let Some((peer, deadline)) = pending {
                    if Instant::now() >= deadline {
                        if let Some(link) = links.get_mut(&peer) {
                            let _ = link.session.release(limina_core::LeaveReason::LinkLost).await;
                        }
                        pending = None;
                    }
                }
                refresh_multi_status(&status, &links, owner, enabled, &layout.lock().expect("layout mutex"));
            }
            _ = watchdog_tick.tick() => { let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]); }
        }
    }
    if let Some(mut cap) = capture.take() {
        cap.stop().await;
    }
    if let Some(task) = lock_task {
        task.abort();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    mut session: Session<ReadHalf<PeerStream>, WriteHalf<PeerStream>, Sink>,
    role: RoleArg,
    mut events: mpsc::Receiver<Event>,
    status: Arc<Mutex<Status>>,
    permit: BootPermit,
    uid: u32,
    boot: String,
    assume_unlocked: bool,
    seat: String,
    require_arm: bool,
    layout: Arc<Mutex<limina_layout::Layout>>,
    mut enabled: bool,
    dry_run_input: bool,
    helper_socket: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    if session.state().role() == limina_proto::Role::Controlled {
        session.require_arm(require_arm);
    }
    let mut reader = session.take_reader().ok_or("session reader unavailable")?;
    let (message_tx, mut messages) = mpsc::channel(CONTROL_CHANNEL);
    let reader_task = tokio::spawn(async move {
        loop {
            match read_frame(&mut reader).await {
                Ok(message) => {
                    if message_tx.send(message).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::info!(%err, "peer reader stopped");
                    break;
                }
            }
        }
    });

    let (lock_tx, mut lock_rx) = mpsc::channel(4);
    let lock_task = if !assume_unlocked {
        let lock_seat = seat.clone();
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(750));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let lock = query_lock(uid, &lock_seat).await;
                if lock_tx.send(lock).await.is_err() {
                    break;
                }
            }
        }))
    } else {
        None
    };
    let mut heartbeat_tick = tokio::time::interval(Duration::from_millis(500));
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut helper_tick = tokio::time::interval(Duration::from_secs(2));
    helper_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut monitor_retry = tokio::time::interval(Duration::from_secs(3));
    monitor_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_seen = tokio::time::Instant::now();
    let mut capture: Option<Capture> = None;
    let mut capture_helper: Option<HelperClient> = None;
    let mut input_events: Option<mpsc::Receiver<InputEvent>> = None;
    let mut pending_input: Vec<InputEvent> = Vec::new();
    let mut local_monitor: Option<HelperClient> = None;
    let mut local_activity: Option<mpsc::Receiver<()>> = None;
    let mut local_lost: Option<mpsc::Receiver<()>> = None;
    if role == RoleArg::Controlled && !dry_run_input {
        if let Some(path) = helper_socket.as_ref() {
            match HelperClient::connect(path).await {
                Ok(mut monitor) => match monitor.monitor_local().await {
                    Ok(()) => {
                        local_activity = monitor.take_local_activity();
                        local_lost = monitor.take_monitor_lost();
                        local_monitor = Some(monitor);
                        tracing::info!("watching local input for preemption");
                    }
                    Err(err) => {
                        tracing::warn!(%err, "local monitor setup failed; will retry");
                        local_monitor = Some(monitor);
                    }
                },
                Err(err) => tracing::warn!(%err, "local monitor connection failed"),
            }
        }
    }
    if session.state().remote_unlock() && local_monitor.is_none() && !dry_run_input {
        return Err("--allow-remote-unlock requires an active local input monitor".into());
    }
    refresh_status(&status, &session, enabled, true);
    let mut watchdog_tick = tokio::time::interval(Duration::from_secs(5));
    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            message = messages.recv() => {
                let Some(message) = message else { break; };
                last_seen = tokio::time::Instant::now();
                match session.handle(message).await {
                    Ok(effects) => {
                        log_effects(&effects);
                        apply_effects(
                            &effects,
                            &mut session,
                            &mut capture,
                            &mut capture_helper,
                            &mut input_events,
                            &mut pending_input,
                            dry_run_input,
                            helper_socket.as_ref(),
                        )
                        .await;
                        if effects.iter().any(|effect| {
                            !matches!(
                                effect,
                                Effect::InputApplied(_) | Effect::InputAcknowledged(_)
                            )
                        }) {
                            refresh_status(&status, &session, enabled, true);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "session message failed");
                        break;
                    }
                }
            }
            event = events.recv() => {
                let Some(event) = event else { break; };
                let effects =
                    handle_event(
                        event,
                        &mut session,
                        role,
                        &mut enabled,
                        &permit,
                        uid,
                        &boot,
                        &layout,
                    )
                    .await;
                apply_effects(
                    &effects,
                    &mut session,
                    &mut capture,
                    &mut capture_helper,
                    &mut input_events,
                    &mut pending_input,
                    dry_run_input,
                    helper_socket.as_ref(),
                )
                .await;
                refresh_status(&status, &session, enabled, true);
            }
            lock = async {
                match lock_rx.recv().await {
                    Some(lock) => lock,
                    None => std::future::pending::<limina_core::LockState>().await,
                }
            } => {
                match session.observe_lock(lock).await {
                    Ok(effects) => {
                        log_effects(&effects);
                        apply_effects(
                            &effects,
                            &mut session,
                            &mut capture,
                            &mut capture_helper,
                            &mut input_events,
                            &mut pending_input,
                            dry_run_input,
                            helper_socket.as_ref(),
                        )
                        .await;
                        if enabled
                            && lock == limina_core::LockState::Unlocked
                            && session.state().mode() == limina_core::Mode::Waiting
                        {
                            if let Err(err) = session.enable() {
                                tracing::warn!(%err, "enable after unlock failed");
                            }
                        }
                        refresh_status(&status, &session, enabled, true);
                    }
                    Err(err) => tracing::warn!(%err, "lock observation failed"),
                }
            }
            _ = watchdog_tick.tick() => {
                let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
            }
            _ = heartbeat_tick.tick() => {
                if last_seen.elapsed() > Duration::from_secs(2) {
                    tracing::warn!("peer heartbeat timed out");
                    if let Ok(effects) = session
                        .release(limina_core::LeaveReason::LinkLost)
                        .await
                    {
                        log_effects(&effects);
                        apply_effects(
                            &effects,
                            &mut session,
                            &mut capture,
                            &mut capture_helper,
                            &mut input_events,
                            &mut pending_input,
                            dry_run_input,
                            helper_socket.as_ref(),
                        )
                        .await;
                    }
                    break;
                }
                if let Err(err) = session.send_heartbeat().await {
                    tracing::warn!(%err, "heartbeat send failed");
                    break;
                }
            }
            _ = helper_tick.tick(), if capture_helper.is_some() => {
                let mut helper = capture_helper.take().expect("capture helper present");
                let healthy = matches!(
                    tokio::time::timeout(Duration::from_secs(1), helper.ping()).await,
                    Ok(Ok(()))
                );
                if healthy {
                    capture_helper = Some(helper);
                } else {
                    tracing::warn!("helper heartbeat failed; releasing input");
                    if let Ok(effects) = session
                        .release(limina_core::LeaveReason::LinkLost)
                        .await
                    {
                        log_effects(&effects);
                        apply_effects(
                            &effects,
                            &mut session,
                            &mut capture,
                            &mut capture_helper,
                            &mut input_events,
                            &mut pending_input,
                            dry_run_input,
                            helper_socket.as_ref(),
                        )
                        .await;
                        if effects.iter().any(|effect| {
                            !matches!(
                                effect,
                                Effect::InputApplied(_) | Effect::InputAcknowledged(_)
                            )
                        }) {
                            refresh_status(&status, &session, enabled, true);
                        }
                    }
                }
            }
            _ = monitor_retry.tick(), if role == RoleArg::Controlled
                && local_activity.is_none()
                && (local_monitor.is_some() || helper_socket.is_some()) =>
            {
                if local_monitor.is_none() {
                    if let Some(path) = helper_socket.as_ref() {
                        match HelperClient::connect(path).await {
                            Ok(monitor) => local_monitor = Some(monitor),
                            Err(err) => tracing::warn!(%err, "local monitor reconnect failed"),
                        }
                    }
                }
                if let Some(mut monitor) = local_monitor.take() {
                    match tokio::time::timeout(
                        Duration::from_secs(2),
                        monitor.monitor_local(),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            local_activity = monitor.take_local_activity();
                            local_lost = monitor.take_monitor_lost();
                            local_monitor = Some(monitor);
                        }
                        _ => local_monitor = None,
                    }
                }
            }
            lost = async {
                match local_lost.as_mut() {
                    Some(lost) => lost.recv().await,
                    None => std::future::pending::<Option<()>>().await,
                }
            } => {
                match lost {
                    Some(()) => {
                        tracing::warn!("local monitor lost; disabling remote unlock");
                        session.set_remote_unlock(false);
                        if session.state().mode() == limina_core::Mode::Receiving {
                            if let Ok(effects) = session
                                .release(limina_core::LeaveReason::LinkLost)
                                .await
                            {
                                log_effects(&effects);
                                apply_effects(
                                    &effects,
                                    &mut session,
                                    &mut capture,
                                    &mut capture_helper,
                                    &mut input_events,
                                    &mut pending_input,
                                    dry_run_input,
                                    helper_socket.as_ref(),
                                )
                                .await;
                                refresh_status(&status, &session, enabled, true);
                            }
                        }
                    }
                    None => local_lost = None,
                }
            }
            activity = async {
                match local_activity.as_mut() {
                    Some(activity) => activity.recv().await,
                    None => std::future::pending::<Option<()>>().await,
                }
            } => {
                match activity {
                    Some(()) => {
                        if session.state().mode() == limina_core::Mode::Receiving {
                            tracing::info!("local input preempted remote control");
                            session.delay_remote_focus(Duration::from_secs(2));
                            if let Ok(effects) = session
                                .release(limina_core::LeaveReason::LocalInput)
                                .await
                            {
                                log_effects(&effects);
                                apply_effects(
                                    &effects,
                                    &mut session,
                                    &mut capture,
                                    &mut capture_helper,
                                    &mut input_events,
                                    &mut pending_input,
                                    dry_run_input,
                                    helper_socket.as_ref(),
                                )
                                .await;
                                refresh_status(&status, &session, enabled, true);
                            }
                        }
                    }
                    None => {
                        local_activity = None;
                        local_monitor = None;
                        session.set_remote_unlock(false);
                        if session.state().mode() == limina_core::Mode::Receiving {
                            tracing::warn!("local monitor ended; releasing remote input");
                            if let Ok(effects) = session
                                .release(limina_core::LeaveReason::LinkLost)
                                .await
                            {
                                log_effects(&effects);
                                apply_effects(
                                    &effects,
                                    &mut session,
                                    &mut capture,
                                    &mut capture_helper,
                                    &mut input_events,
                                    &mut pending_input,
                                    dry_run_input,
                                    helper_socket.as_ref(),
                                )
                                .await;
                                refresh_status(&status, &session, enabled, true);
                            }
                        }
                    }
                }
            }
            event = async {
                match input_events.as_mut() {
                    Some(events) => events.recv().await,
                    None => std::future::pending::<Option<InputEvent>>().await,
                }
            } => {
                match event {
                    Some(event) => {
                        pending_input.push(event);
                        let frame_end = pending_input.last().is_some_and(|event| {
                            event.kind == EV_SYN && event.code == SYN_REPORT
                        });
                        if frame_end {
                            let events = std::mem::take(&mut pending_input);
                            if let Some(batch) = session.input_batch(events) {
                                if let Err(err) = session.send_input(batch).await {
                                    tracing::warn!(%err, "input forward failed");
                                    let effects = session
                                        .release(limina_core::LeaveReason::LinkLost)
                                        .await
                                        .unwrap_or_default();
                                    apply_effects(
                                        &effects,
                                        &mut session,
                                        &mut capture,
                                        &mut capture_helper,
                                        &mut input_events,
                                        &mut pending_input,
                                        dry_run_input,
                                        helper_socket.as_ref(),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                    None => {
                        input_events = None;
                        if matches!(session.state().role(), limina_proto::Role::Controlling) {
                            tracing::warn!("input capture ended; releasing focus");
                            if let Ok(effects) = session
                                .release(limina_core::LeaveReason::LinkLost)
                                .await
                            {
                                log_effects(&effects);
                                apply_effects(
                                    &effects,
                                    &mut session,
                                    &mut capture,
                                    &mut capture_helper,
                                    &mut input_events,
                                    &mut pending_input,
                                    dry_run_input,
                                    helper_socket.as_ref(),
                                )
                                .await;
                                refresh_status(&status, &session, enabled, true);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Ok(effects) = session.release(limina_core::LeaveReason::LinkLost).await {
        log_effects(&effects);
        apply_effects(
            &effects,
            &mut session,
            &mut capture,
            &mut capture_helper,
            &mut input_events,
            &mut pending_input,
            dry_run_input,
            helper_socket.as_ref(),
        )
        .await;
    }
    drop(local_monitor);
    if let Some(task) = lock_task {
        task.abort();
    }
    reader_task.abort();
    if let Ok(mut status) = status.lock() {
        status.connected = false;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_event(
    event: Event,
    session: &mut Session<ReadHalf<PeerStream>, WriteHalf<PeerStream>, Sink>,
    role: RoleArg,
    enabled: &mut bool,
    permit: &BootPermit,
    uid: u32,
    boot: &str,
    layout: &Arc<Mutex<limina_layout::Layout>>,
) -> Vec<Effect> {
    match event {
        Event::Enable(reply) => {
            if boot.is_empty() {
                let _ = reply.send(Reply::error("boot id unavailable; cannot enable"));
                return Vec::new();
            }
            if let Err(err) = permit.enable(uid, boot) {
                let _ = reply.send(Reply::error(format!("enable failed: {err}")));
                return Vec::new();
            }
            *enabled = true;
            let message = match session.enable() {
                Ok(_) => "enabled".to_owned(),
                Err(err) => format!("enabled, waiting for unlock ({err})"),
            };
            let _ = reply.send(Reply::ok(message, None));
            Vec::new()
        }
        Event::Disable(reply) => {
            *enabled = false;
            let permit_result = permit.disable();
            let session_result = session.disable().await;
            let effects = session_result.unwrap_or_default();
            log_effects(&effects);
            let message = match permit_result {
                Ok(()) => "disabled".to_owned(),
                Err(err) => format!("session released; permit disable failed: {err}"),
            };
            let _ = reply.send(Reply::ok(message, None));
            effects
        }
        Event::ReloadPeers => Vec::new(),
        Event::Arm(reply) => {
            if session.state().role() == limina_proto::Role::Controlled {
                session.arm_for(Duration::from_secs(30));
                let _ = reply.send(Reply::ok("remote focus armed for 30s", None));
            } else {
                let _ = reply.send(Reply::error("only the controlled side can arm"));
            }
            Vec::new()
        }
        Event::Edge { side, along, reply } => {
            if let Some((target, _output)) = layout.lock().expect("layout mutex").resolve(0, side) {
                if target != session.peer() {
                    let _ = reply.send(Reply::error("layout target is not the connected peer"));
                    return Vec::new();
                }
            }
            let (reply_value, effects) = match role {
                RoleArg::Controlling => match session.on_edge(side, along).await {
                    Ok(effects) => {
                        log_effects(&effects);
                        (Reply::ok("edge accepted", None), effects)
                    }
                    Err(err) => (Reply::error(format!("edge rejected: {err}")), Vec::new()),
                },
                RoleArg::Controlled => match session.send_edge(side, along).await {
                    Ok(()) => (Reply::ok("edge accepted", None), Vec::new()),
                    Err(err) => (Reply::error(format!("edge rejected: {err}")), Vec::new()),
                },
            };
            let _ = reply.send(reply_value);
            effects
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_effects(
    effects: &[Effect],
    session: &mut Session<ReadHalf<PeerStream>, WriteHalf<PeerStream>, Sink>,
    capture: &mut Option<Capture>,
    capture_helper: &mut Option<HelperClient>,
    input_events: &mut Option<mpsc::Receiver<InputEvent>>,
    pending_input: &mut Vec<InputEvent>,
    dry_run_input: bool,
    helper_socket: Option<&PathBuf>,
) {
    for effect in effects {
        match effect {
            Effect::EnterHeld if !dry_run_input => {
                if capture.is_some() || capture_helper.is_some() {
                    continue;
                }
                if let Some(path) = helper_socket {
                    match HelperClient::connect(path).await {
                        Ok(mut helper) => match helper.grab().await {
                            Ok(()) => {
                                *input_events = helper.take_events();
                                *capture_helper = Some(helper);
                                tracing::info!("controller grabbing input via helper");
                            }
                            Err(err) => {
                                tracing::warn!(%err, "helper grab failed");
                                if let Ok(release_effects) =
                                    session.release(limina_core::LeaveReason::LinkLost).await
                                {
                                    log_effects(&release_effects);
                                }
                            }
                        },
                        Err(err) => {
                            tracing::warn!(%err, "helper connection failed");
                            if let Ok(release_effects) =
                                session.release(limina_core::LeaveReason::LinkLost).await
                            {
                                log_effects(&release_effects);
                            }
                        }
                    }
                    continue;
                }
                let devices = match discover() {
                    Ok(devices) => devices,
                    Err(err) => {
                        tracing::warn!(%err, "input discovery failed");
                        if let Ok(release_effects) =
                            session.release(limina_core::LeaveReason::LinkLost).await
                        {
                            log_effects(&release_effects);
                        }
                        continue;
                    }
                };
                if devices.is_empty() {
                    tracing::warn!("no keyboard or pointer found to grab");
                    if let Ok(release_effects) =
                        session.release(limina_core::LeaveReason::LinkLost).await
                    {
                        log_effects(&release_effects);
                    }
                    continue;
                }
                match Capture::start(&devices).await {
                    Ok(mut new_capture) => {
                        *input_events = new_capture.take_events();
                        *capture = Some(new_capture);
                        tracing::info!(devices = devices.len(), "controller grabbing input");
                    }
                    Err(err) => {
                        tracing::warn!(%err, "input grab failed");
                        if let Ok(release_effects) =
                            session.release(limina_core::LeaveReason::LinkLost).await
                        {
                            log_effects(&release_effects);
                        }
                    }
                }
            }
            Effect::LeftHeld(_)
            | Effect::SafeLocal(_)
            | Effect::HandoffCancelled
            | Effect::Disarmed => {
                if let Some(mut capture) = capture.take() {
                    capture.stop();
                    tracing::info!("controller released input");
                }
                if let Some(mut helper) = capture_helper.take() {
                    if let Err(err) = helper.release().await {
                        tracing::warn!(%err, "helper release failed");
                    }
                    tracing::info!("controller released helper input");
                }
                *input_events = None;
                pending_input.clear();
            }
            _ => {}
        }
    }
}

fn log_effects(effects: &[Effect]) {
    for effect in effects {
        match effect {
            Effect::InputApplied(_) | Effect::InputAcknowledged(_) => {
                tracing::trace!(?effect, "session effect");
            }
            _ => tracing::info!(?effect, "session effect"),
        }
    }
}

fn peer_views(store: &PeerStore) -> Vec<PeerView> {
    store
        .iter()
        .map(|record| PeerView {
            peer_id: hex(&record.peer_id.0),
            name: record.name.clone(),
            address: record.address.clone(),
            connected: false,
        })
        .collect()
}

fn refresh_peer_views(status: &Arc<Mutex<Status>>, store: &Arc<Mutex<PeerStore>>) {
    let views = peer_views(&store.lock().expect("peer store mutex"));
    if let Ok(mut status) = status.lock() {
        status.peers = views;
    }
}

fn refresh_status(
    status: &Arc<Mutex<Status>>,
    session: &Session<ReadHalf<PeerStream>, WriteHalf<PeerStream>, Sink>,
    enabled: bool,
    connected: bool,
) {
    let state = session.state();
    if let Ok(mut status) = status.lock() {
        status.mode = format!("{:?}", state.mode());
        status.lock = format!("{:?}", state.lock());
        status.peer = Some(hex(&session.peer().0));
        status.epoch = state.epoch();
        status.enabled = enabled;
        status.connected = connected;
        status.armed = session.is_armed();
        status.arm_required = session.requires_arm();
        let peer = hex(&session.peer().0);
        for view in &mut status.peers {
            view.connected = view.peer_id == peer;
        }
    }
}

fn client_exe(pid: i32) -> Option<PathBuf> {
    fs::canonicalize(format!("/proc/{pid}/exe")).ok()
}

fn control_command_allowed(
    command: &Command,
    policy: &ControlPolicy,
    is_root: bool,
    exe: Option<&std::path::Path>,
) -> bool {
    if !policy.strict || is_root {
        return true;
    }
    if matches!(command, Command::Status) {
        return true;
    }
    let Some(exe) = exe else {
        return false;
    };
    match command {
        Command::Status => true,
        Command::Edge { .. } => exe == policy.bridge_exe,
        Command::Enable
        | Command::Disable
        | Command::PairStart { .. }
        | Command::PairCancel
        | Command::Arm
        | Command::Layout { .. } => exe == policy.agent_exe,
        Command::PairConnect { .. } => exe == policy.agent_exe || exe == policy.cli_exe,
    }
}

#[derive(Clone)]
struct ControlPolicy {
    strict: bool,
    agent_exe: PathBuf,
    bridge_exe: PathBuf,
    cli_exe: PathBuf,
}

#[allow(clippy::too_many_arguments)]
async fn serve_control(
    socket: PathBuf,
    control_group: Option<String>,
    allowed_uid: u32,
    policy: ControlPolicy,
    layout: Arc<Mutex<limina_layout::Layout>>,
    layout_path: PathBuf,
    events: mpsc::Sender<Event>,
    status: Arc<Mutex<Status>>,
    pairing: PairingService,
    store: Arc<Mutex<PeerStore>>,
) {
    if let Some(parent) = socket.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            tracing::error!(%err, "control socket directory failed");
            return;
        }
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
    if let Err(err) = fs::set_permissions(&socket, fs::Permissions::from_mode(mode)) {
        tracing::warn!(%err, "control socket permissions failed");
    }
    if let Some(group) = control_group.as_deref() {
        match gid_for_name(group) {
            Some(gid) => {
                if let Err(err) = std::os::unix::fs::chown(&socket, None, Some(gid)) {
                    tracing::warn!(%err, group, "control socket group failed");
                }
            }
            None => tracing::warn!(group, "control socket group not found"),
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    let permission_path = socket.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Some(parent) = permission_path.parent() {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
            }
        }
    });
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            tracing::warn!("control connection limit reached");
            continue;
        };
        let (is_root, client_exe) = match stream.peer_cred() {
            Ok(cred) if cred.uid() == 0 || cred.uid() == allowed_uid => {
                let is_root = cred.uid() == 0;
                let client_exe = cred.pid().and_then(client_exe);
                (is_root, client_exe)
            }
            Ok(cred) => {
                tracing::warn!(uid = cred.uid(), "control client uid rejected");
                continue;
            }
            Err(err) => {
                tracing::warn!(%err, "control client credentials unavailable");
                continue;
            }
        };
        let events = events.clone();
        let status = status.clone();
        let pairing = pairing.clone();
        let policy = policy.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let store = store.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(err) = handle_control(
                stream,
                events,
                status,
                pairing,
                policy,
                layout,
                layout_path,
                store,
                is_root,
                client_exe,
            )
            .await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_control(
    mut stream: UnixStream,
    events: mpsc::Sender<Event>,
    status: Arc<Mutex<Status>>,
    pairing: PairingService,
    policy: ControlPolicy,
    layout: Arc<Mutex<limina_layout::Layout>>,
    layout_path: PathBuf,
    store: Arc<Mutex<PeerStore>>,
    is_root: bool,
    client_exe: Option<PathBuf>,
) -> io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut line = String::new();
    {
        let mut reader = BufReader::new(&mut stream);
        let mut limited = (&mut reader).take(64 * 1024);
        match tokio::time::timeout(Duration::from_secs(5), limited.read_line(&mut line)).await {
            Ok(Ok(0)) | Err(_) => return Ok(()),
            Ok(Ok(_)) => {}
            Ok(Err(err)) => return Err(err),
        }
    }
    if line.len() >= 64 * 1024 {
        let reply = Reply::error("control command too large");
        write_reply(&mut stream, &reply).await?;
        return Ok(());
    }
    let command: Command = match serde_json::from_str(line.trim()) {
        Ok(command) => command,
        Err(err) => {
            let reply = Reply::error(format!("invalid command: {err}"));
            write_reply(&mut stream, &reply).await?;
            return Ok(());
        }
    };
    if !control_command_allowed(&command, &policy, is_root, client_exe.as_deref()) {
        let reply = Reply::error("control command requires the packaged agent or bridge");
        write_reply(&mut stream, &reply).await?;
        return Ok(());
    }
    let reply = match command {
        Command::Status => {
            let snapshot = status.lock().ok().map(|status| status.clone());
            Reply::ok("status", snapshot)
        }
        Command::Enable => request(&events, Event::Enable).await,
        Command::Disable => request(&events, Event::Disable).await,
        Command::PairStart { listen } => pairing.start(listen.as_deref()).await,
        Command::PairConnect {
            connect,
            code,
            name,
        } => {
            let reply = pairing.connect(&connect, &code, name.as_deref()).await;
            if reply.ok {
                refresh_peer_views(&status, &store);
                let _ = events.send(Event::ReloadPeers).await;
            }
            reply
        }
        Command::PairCancel => {
            pairing.cancel().await;
            Reply::ok("pairing cancelled", pairing.snapshot())
        }
        Command::Arm => request(&events, Event::Arm).await,
        Command::Layout { announce } => {
            let mut graph = layout.lock().expect("layout mutex");
            match graph.set(announce.outputs, announce.edges) {
                Ok(()) => {
                    let announcement = graph.announcement();
                    if let Err(err) = persist_layout(&layout_path, &announcement) {
                        Reply::error(format!("layout saved in memory but not persisted: {err}"))
                    } else {
                        if let Ok(mut status) = status.lock() {
                            status.layout_revision = Some(graph.revision());
                            status.layout = Some(announcement);
                        }
                        Reply::ok(format!("layout revision {}", graph.revision()), None)
                    }
                }
                Err(err) => Reply::error(format!("layout rejected: {err:?}")),
            }
        }
        command @ Command::Edge { .. } => {
            let (Some(side), Some(along)) = (command.side(), command.along()) else {
                let reply = Reply::error("invalid edge hint");
                write_reply(&mut stream, &reply).await?;
                return Ok(());
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if events
                .send(Event::Edge {
                    side,
                    along,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                Reply::error("daemon stopped")
            } else {
                reply_rx
                    .await
                    .unwrap_or_else(|_| Reply::error("daemon stopped"))
            }
        }
    };
    write_reply(&mut stream, &reply).await
}

async fn request<F>(events: &mpsc::Sender<Event>, make: F) -> Reply
where
    F: FnOnce(oneshot::Sender<Reply>) -> Event,
{
    let (reply_tx, reply_rx) = oneshot::channel();
    if events.send(make(reply_tx)).await.is_err() {
        return Reply::error("daemon stopped");
    }
    reply_rx
        .await
        .unwrap_or_else(|_| Reply::error("daemon stopped"))
}

async fn write_reply(stream: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await
}

fn select_peer(
    store: &PeerStore,
    peer_id: Option<&str>,
) -> Result<PeerRecord, Box<dyn std::error::Error>> {
    if let Some(text) = peer_id {
        let id = parse_peer_id(text)?;
        return store
            .get(id)
            .cloned()
            .ok_or_else(|| format!("peer {text} is not pinned").into());
    }
    let mut peers = store.iter();
    let first = peers.next().ok_or("no pinned peers; pair first")?.clone();
    if peers.next().is_some() {
        return Err("multiple pinned peers; pass --peer-id".into());
    }
    Ok(first)
}

fn parse_peer_id(text: &str) -> Result<PeerId, Box<dyn std::error::Error>> {
    if text.len() != 32 {
        return Err("peer id must be 32 hex characters".into());
    }
    let mut bytes = [0u8; 16];
    for (index, chunk) in text.as_bytes().chunks_exact(2).enumerate() {
        let high = hex_nibble(chunk[0])?;
        let low = hex_nibble(chunk[1])?;
        bytes[index] = (high << 4) | low;
    }
    Ok(PeerId(bytes))
}

fn hex_nibble(byte: u8) -> Result<u8, Box<dyn std::error::Error>> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("invalid hex digit".into()),
    }
}

fn make_hello(
    role: Role,
    identity: &Identity,
    capabilities: Capabilities,
) -> Result<Hello, ConfigError> {
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| ConfigError::Random)?;
    Ok(Hello {
        protocol_version: PROTOCOL_VERSION,
        role,
        peer_id: identity.peer_id(),
        nonce,
        bounds: Bounds::default(),
        scale_milli: 1000,
        capabilities,
        device_class: DeviceClass::RelativePointer,
    })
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

async fn query_lock(target_uid: u32, seat: &str) -> limina_core::LockState {
    match tokio::time::timeout(Duration::from_secs(1), query_lock_inner(target_uid, seat)).await {
        Ok(lock) => lock,
        Err(_) => limina_core::LockState::Unknown,
    }
}

async fn query_lock_inner(target_uid: u32, seat: &str) -> limina_core::LockState {
    let Ok(connection) = zbus::Connection::system().await else {
        return limina_core::LockState::Unknown;
    };
    let current_uid = rustix::process::getuid().as_raw();
    if target_uid == current_uid {
        return query_session_lock(&connection, "/org/freedesktop/login1/session/self").await;
    }
    let Ok(manager) = zbus::Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    else {
        return limina_core::LockState::Unknown;
    };
    let sessions = match manager
        .call::<_, (), Vec<(String, u32, String, String, zbus::zvariant::OwnedObjectPath)>>(
            "ListSessions",
            &(),
        )
        .await
    {
        Ok(sessions) => sessions,
        Err(err) => {
            tracing::debug!(%err, "logind ListSessions failed");
            return limina_core::LockState::Unknown;
        }
    };
    let mut active = Vec::new();
    for (_, uid, _, session_seat, path) in sessions {
        if uid != target_uid || session_seat != seat {
            continue;
        }
        let path = path.as_str().to_owned();
        let lock = query_session_lock(&connection, &path).await;
        if lock != limina_core::LockState::Unknown {
            active.push(lock);
        }
    }
    if active.is_empty() {
        return limina_core::LockState::Unknown;
    }
    if active
        .iter()
        .all(|state| *state == limina_core::LockState::Locked)
    {
        limina_core::LockState::Locked
    } else if active
        .iter()
        .all(|state| *state == limina_core::LockState::Unlocked)
    {
        limina_core::LockState::Unlocked
    } else {
        limina_core::LockState::Unknown
    }
}

async fn query_session_lock(connection: &zbus::Connection, path: &str) -> limina_core::LockState {
    let Ok(proxy) = zbus::Proxy::new(
        connection,
        "org.freedesktop.login1",
        path,
        "org.freedesktop.login1.Session",
    )
    .await
    else {
        return limina_core::LockState::Unknown;
    };
    match proxy.get_property::<bool>("Active").await {
        Ok(true) => {}
        Ok(false) | Err(_) => return limina_core::LockState::Unknown,
    }
    match proxy.get_property::<bool>("LockedHint").await {
        Ok(true) => limina_core::LockState::Locked,
        Ok(false) => limina_core::LockState::Unlocked,
        Err(_) => limina_core::LockState::Unknown,
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}
