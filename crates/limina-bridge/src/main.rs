//! Session-bus bridge from the KWin script to the daemon control socket.
//! The bridge forwards cursor hints only. It has no input device access and
//! cannot grant focus.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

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
}

#[derive(Clone)]
struct Bridge {
    socket: Arc<PathBuf>,
}

#[zbus::interface(name = "org.limina.Bridge")]
impl Bridge {
    /// Report an outer-edge cursor hint. `side` is left/right/top/bottom.
    async fn edge(
        &self,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> zbus::fdo::Result<()> {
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
        None => {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .ok_or("XDG_RUNTIME_DIR is not set")?;
            runtime.join("limina/control.sock")
        }
    };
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
