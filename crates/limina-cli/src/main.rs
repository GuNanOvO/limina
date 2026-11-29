use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use limina_ipc::{Command, Reply, Status};

/// Limina control CLI.
#[derive(Debug, Parser)]
#[command(name = "limina", version, about = "The threshold between machines")]
struct Cli {
    /// Daemon control socket. Defaults to $XDG_RUNTIME_DIR/limina/control.sock.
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

fn main() -> ExitCode {
    let cli = Cli::parse();
    let socket = match cli.control_socket {
        Some(socket) => socket,
        None => match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(runtime) => PathBuf::from(runtime).join("limina/control.sock"),
            None => {
                eprintln!("limina: XDG_RUNTIME_DIR is not set");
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
}
