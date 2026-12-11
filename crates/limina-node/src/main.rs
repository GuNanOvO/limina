//! Symmetric Limina node daemon.
//! There is no controller/controlled role. Every node captures its local
//! physical keyboard and pointer, joins the full mesh, and sends input to the
//! node currently holding the logical focus. The focus node injects that input
//! and is the only node whose cursor moves.

#![forbid(unsafe_code)]

mod cli;
mod control;
mod helper_bridge;
mod pairing;
mod runtime;
#[cfg(target_os = "windows")]
mod windows_service;

use clap::Parser;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let args = cli::Args::parse();
    #[cfg(target_os = "windows")]
    if args.service {
        return windows_service::run(args).map_err(Into::into);
    }
    runtime::run(args).await
}
