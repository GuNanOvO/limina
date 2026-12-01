//! Session-bus bridge from the KWin script to the daemon control socket.
//! The bridge forwards cursor hints only. It has no input device access and
//! cannot grant focus.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

#[derive(Debug, Parser)]
#[command(name = "limina-bridge", version, about = "Limina KWin D-Bus bridge")]
struct Args {
    /// Daemon control socket.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Session-bus service name.
    #[arg(long, default_value = "org.limina.Bridge")]
    bus_name: String,
    /// Use X11 pointer polling instead of the KWin D-Bus script.
    #[arg(long)]
    x11: bool,
    /// X11 edge repeat interval in milliseconds.
    #[arg(long, default_value_t = 40)]
    edge_repeat_ms: u64,
}

#[derive(Clone)]
struct Bridge {
    socket: Arc<PathBuf>,
}

#[zbus::interface(name = "org.limina.Bridge")]
impl Bridge {
    /// Report an outer-edge cursor hint. `side` is left/right/top/bottom.
    #[allow(clippy::too_many_arguments)]
    async fn edge(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> zbus::fdo::Result<()> {
        let Some(sender) = header.sender().map(ToString::to_string) else {
            return Err(zbus::fdo::Error::AccessDenied(
                "missing D-Bus sender".to_owned(),
            ));
        };
        let bus = zbus::Proxy::new(
            connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        let pid: u32 = bus
            .call("GetConnectionUnixProcessID", &(sender))
            .await
            .map_err(|err| zbus::fdo::Error::AccessDenied(err.to_string()))?;
        let exe = std::fs::canonicalize(format!("/proc/{pid}/exe"))
            .map_err(|err| zbus::fdo::Error::AccessDenied(err.to_string()))?;
        let allowed = exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "kwin_wayland" || name == "kwin_x11");
        if !allowed {
            return Err(zbus::fdo::Error::AccessDenied(format!(
                "edge sender is not KWin: {}",
                exe.display()
            )));
        }
        let side = match side.as_str() {
            "left" | "right" | "top" | "bottom" => side,
            _ => {
                return Err(zbus::fdo::Error::InvalidArgs(format!(
                    "invalid edge side: {side}"
                )));
            }
        };
        self.forward(json!({
            "cmd": "edge",
            "side": side,
            "x": x,
            "y": y,
            "width": width,
            "height": height,
        }))
        .await;
        Ok(())
    }

    async fn hello(&self) -> String {
        eprintln!("limina-bridge: KWin bridge connected");
        "limina-bridge".to_owned()
    }
}

impl Bridge {
    async fn forward(&self, payload: serde_json::Value) {
        let mut stream = match UnixStream::connect(self.socket.as_path()).await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: control socket unavailable: {err}");
                return;
            }
        };
        let mut line = match serde_json::to_vec(&payload) {
            Ok(line) => line,
            Err(err) => {
                eprintln!("limina-bridge: encode failed: {err}");
                return;
            }
        };
        line.push(b'\n');
        if let Err(err) = stream.write_all(&line).await {
            eprintln!("limina-bridge: forward failed: {err}");
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let socket = match args.socket {
        Some(socket) => socket,
        None => limina_ipc::default_control_socket().ok_or("no control socket configured")?,
    };
    let x11 = args.x11
        || std::env::var("XDG_SESSION_TYPE")
            .map(|value| value == "x11")
            .unwrap_or(false);
    if x11 {
        println!("limina-bridge: X11 polling -> {}", socket.display());
        match tokio::task::spawn_blocking(move || {
            run_x11(socket, Duration::from_millis(args.edge_repeat_ms.max(10)))
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err.to_string().into()),
            Err(err) => return Err(err.into()),
        }
        return Ok(());
    }
    let connection = zbus::connection::Builder::session()?
        .name(args.bus_name.as_str())?
        .serve_at(
            "/org/limina/Bridge",
            Bridge {
                socket: Arc::new(socket.clone()),
            },
        )?
        .build()
        .await?;
    println!(
        "limina-bridge: {} on org.limina.Bridge -> {}",
        connection
            .unique_name()
            .map(|n| n.to_string())
            .unwrap_or_default(),
        socket.display()
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn run_x11(
    socket: PathBuf,
    repeat: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;

    let (connection, screen_num) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen_num].root;
    let mut last = Instant::now() - repeat;
    loop {
        let geometry = connection.get_geometry(root)?.reply()?;
        let pointer = connection.query_pointer(root)?.reply()?;
        if !pointer.same_screen {
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }
        let x = pointer.root_x as i32;
        let y = pointer.root_y as i32;
        let width = geometry.width as i32;
        let height = geometry.height as i32;
        let side = if x <= 0 {
            Some("left")
        } else if x >= width - 1 {
            Some("right")
        } else if y <= 0 {
            Some("top")
        } else if y >= height - 1 {
            Some("bottom")
        } else {
            None
        };
        if let Some(side) = side {
            if last.elapsed() >= repeat {
                last = Instant::now();
                let payload = json!({
                    "cmd": "edge",
                    "side": side,
                    "x": x,
                    "y": y,
                    "width": width,
                    "height": height,
                });
                if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
                    use std::io::Write as _;
                    let mut line = serde_json::to_vec(&payload)?;
                    line.push(b'\n');
                    let _ = stream.write_all(&line);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}
