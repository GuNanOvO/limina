use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use limina_config::{Identity, Paths, PeerRecord, PeerStore};
use limina_ipc::{Command, Reply, Status};
use limina_pair::{PairTransportError, PairingCode, pair_controller};
use limina_proto::{LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side};
use tokio::net::TcpStream;

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
struct Cli {
    /// Daemon control socket. Defaults to /run/limina/control.sock, then $XDG_RUNTIME_DIR/limina/control.sock.
    #[arg(long, global = true)]
    control_socket: Option<PathBuf>,

    #[command(subcommand)]
    command: CommandLine,
}

#[derive(Debug, Subcommand)]
enum CommandLine {
    /// Print connection and focus status.
    Status,
    /// Enable input forwarding for this boot.
    Enable,
    /// Disable input forwarding for this boot.
    Disable,
    /// Report a synthetic outer-edge hint (normally sent by KWin).
    Edge {
        #[arg(value_enum)]
        side: SideArg,
        /// Position along the edge, 0..=1000.
        #[arg(default_value = "500")]
        along: u16,
    },
    /// Pair with a controlled daemon using its one-time code.
    Pair {
        /// Controlled pairing address (loopback or LAN).
        #[arg(long, default_value = "127.0.0.1:7382")]
        connect: String,
        /// The 8-digit code shown by the controlled side.
        #[arg(long)]
        code: String,
        /// Name to store for this peer.
        #[arg(long, default_value = "paired")]
        name: String,
    },
    /// Replace the N-machine layout graph.
    Layout {
        #[arg(long, default_value_t = 1)]
        revision: u64,
        /// Edge as FROM:SIDE:PEER_HEX:TO, repeatable.
        #[arg(long = "edge", value_name = "FROM:SIDE:PEER:TO")]
        edge: Vec<String>,
    },
    /// Discover Limina peers on the local LAN.
    Discover {
        #[arg(long, default_value_t = 2)]
        timeout: u64,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SideArg {
    Left,
    Right,
    Top,
    Bottom,
}

impl SideArg {
    fn wire(self) -> Command {
        match self {
            Self::Left | Self::Right => Command::Edge {
                side: match self {
                    Self::Left => "left".to_owned(),
                    Self::Right => "right".to_owned(),
                    _ => unreachable!(),
                },
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
            },
            Self::Top | Self::Bottom => Command::Edge {
                side: match self {
                    Self::Top => "top".to_owned(),
                    Self::Bottom => "bottom".to_owned(),
                    _ => unreachable!(),
                },
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
            },
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let CommandLine::Discover { timeout } = cli.command {
        return match discover_peers(timeout).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("limina: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if let CommandLine::Layout { revision, edge } = &cli.command {
        let command = match layout_command(*revision, edge) {
            Ok(command) => command,
            Err(err) => {
                eprintln!("limina: {err}");
                return ExitCode::FAILURE;
            }
        };
        let Some(socket) = cli
            .control_socket
            .clone()
            .or_else(limina_ipc::default_control_socket)
        else {
            eprintln!("limina: no control socket configured");
            return ExitCode::FAILURE;
        };
        return match send(&socket, &command) {
            Ok(reply) => {
                print_reply(&reply);
                if reply.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("limina: {err}");
                ExitCode::FAILURE
            }
        };
    }
    let socket = match cli.control_socket {
        Some(socket) => socket,
        None => match limina_ipc::default_control_socket() {
            Some(socket) => socket,
            None => {
                eprintln!("limina: no control socket configured");
                return ExitCode::FAILURE;
            }
        },
    };
    let command = match cli.command {
        CommandLine::Status => Command::Status,
        CommandLine::Enable => Command::Enable,
        CommandLine::Disable => Command::Disable,
        CommandLine::Edge { side, along } => {
            let mut command = side.wire();
            if let Command::Edge { y, x, .. } = &mut command {
                match side {
                    SideArg::Left | SideArg::Right => *y = along.min(1000) as i32,
                    SideArg::Top | SideArg::Bottom => *x = along.min(1000) as i32,
                }
            }
            command
        }
        CommandLine::Pair {
            connect,
            code,
            name,
        } => return pair(&connect, &code, &name).await,
        CommandLine::Discover { .. } | CommandLine::Layout { .. } => {
            unreachable!("handled before control socket")
        }
    };
    match send(&socket, &command) {
        Ok(reply) => {
            print_reply(&reply);
            if reply.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("limina: {err}");
            ExitCode::FAILURE
        }
    }
}

fn layout_command(revision: u64, raw_edges: &[String]) -> Result<Command, String> {
    let mut edges = Vec::with_capacity(raw_edges.len());
    for raw in raw_edges {
        let mut fields = raw.split(':');
        let from = fields
            .next()
            .ok_or("layout edge missing from-output")?
            .parse::<u16>()
            .map_err(|_| "invalid from-output")?;
        let side = match fields.next().ok_or("layout edge missing side")? {
            "left" | "Left" => Side::Left,
            "right" | "Right" => Side::Right,
            "top" | "Top" => Side::Top,
            "bottom" | "Bottom" => Side::Bottom,
            other => return Err(format!("invalid side: {other}")),
        };
        let peer_hex = fields.next().ok_or("layout edge missing peer")?;
        if peer_hex.len() != 32 {
            return Err("peer id must be 32 hex characters".to_owned());
        }
        let mut peer = [0u8; 16];
        for (index, slot) in peer.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&peer_hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| "invalid peer id")?;
        }
        let to = fields
            .next()
            .ok_or("layout edge missing to-output")?
            .parse::<u16>()
            .map_err(|_| "invalid to-output")?;
        if fields.next().is_some() {
            return Err("too many layout edge fields".to_owned());
        }
        edges.push(LayoutEdge {
            from_output: from,
            side,
            to_peer: PeerId(peer),
            to_output: to,
        });
    }
    Ok(Command::Layout {
        announce: LayoutAnnounce {
            revision,
            outputs: vec![OutputAnnounce {
                id: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges,
        },
    })
}

async fn discover_peers(timeout: u64) -> Result<(), limina_discovery::DiscoveryError> {
    let peers = limina_discovery::discover(std::time::Duration::from_secs(timeout), None)
        .await
        .map_err(limina_discovery::DiscoveryError::Io)?;
    if peers.is_empty() {
        println!("no Limina peers found");
        return Ok(());
    }
    for peer in peers {
        println!(
            "{}  {:?}  {}  {}:{}  pair {}:{}",
            hex(&peer.announcement.peer_id.0),
            peer.announcement.role,
            peer.announcement.name,
            peer.address.ip(),
            peer.announcement.port,
            peer.address.ip(),
            peer.announcement.pair_port
        );
    }
    Ok(())
}

async fn pair(connect: &str, code: &str, name: &str) -> ExitCode {
    match pair_inner(connect, code, name).await {
        Ok(peer) => {
            println!("paired peer {peer}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("limina: pairing failed: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn pair_inner(connect: &str, code: &str, name: &str) -> Result<String, PairTransportError> {
    let code = PairingCode::new(code).map_err(PairTransportError::Pair)?;
    let address: SocketAddr = connect
        .parse()
        .map_err(|_| PairTransportError::Io(std::io::Error::other("invalid pairing address")))?;
    let paths = Paths::from_env().map_err(config_error)?;
    let identity = Identity::load_or_create(&paths.config_dir).map_err(config_error)?;
    let mut store = PeerStore::load(paths.peers_path()).map_err(config_error)?;
    let mut stream = TcpStream::connect(address)
        .await
        .map_err(PairTransportError::Io)?;
    let cert = identity.tls().cert_der().to_vec();
    let paired = pair_controller(
        &mut stream,
        &code,
        identity.peer_id(),
        cert,
        identity.public_key(),
        |message| identity.sign(message),
    )
    .await?;
    let record = PeerRecord::new_with_cert(paired.peer_id, name, None, Some(paired.cert))
        .map_err(config_error)?
        .with_address(format!(
            "{}:{}",
            connect
                .rsplit_once(':')
                .map(|(host, _)| host)
                .unwrap_or(connect),
            paired.session_port
        ))
        .map_err(config_error)?;
    store.upsert(record).map_err(config_error)?;
    Ok(hex(&paired.peer_id.0))
}

fn config_error(err: limina_config::ConfigError) -> PairTransportError {
    PairTransportError::Io(std::io::Error::other(err.to_string()))
}

fn hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn send(socket: &PathBuf, command: &Command) -> Result<Reply, Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(socket)?;
    let mut payload = serde_json::to_vec(command)?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err("daemon closed the control socket".into());
    }
    Ok(serde_json::from_str(line.trim())?)
}

fn print_reply(reply: &Reply) {
    println!("{}", reply.message);
    if let Some(status) = &reply.status {
        print_status(status);
    }
}

fn print_status(status: &Status) {
    println!("role:      {}", status.role);
    println!("mode:      {}", status.mode);
    println!("lock:      {}", status.lock);
    println!("peer:      {}", status.peer.as_deref().unwrap_or("none"));
    println!("epoch:     {}", status.epoch);
    println!("enabled:   {}", status.enabled);
    println!("connected: {}", status.connected);
    if status.arm_required {
        println!("armed:     {}", status.armed);
    }
}
