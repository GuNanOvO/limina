//! Symmetric Limina node daemon.
//! There is no controller/controlled role. Every node captures its local
//! physical keyboard and pointer, joins the full mesh, and sends input to the
//! node currently holding the logical focus. The focus node injects that input
//! and is the only node whose cursor moves.

// The only unsafe code is Windows socket hardening for the pairing listener;
// every other target keeps the daemon unsafe-free.
#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

mod cli;
mod consts;
mod control;
mod events;
mod helper_bridge;
mod layout_store;
mod pairing;
mod platform;
mod runtime;
mod status_view;
#[cfg(target_os = "windows")]
mod windows_service;

use clap::Parser;

#[cfg(windows)]
fn init_tracing() {
    if let Some(path) = std::env::var_os("LIMINA_LOG_FILE") {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(file) => {
                let writer = std::sync::Mutex::new(file);
                tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::INFO)
                    .with_writer(writer)
                    .init();
                return;
            }
            Err(err) => eprintln!("cannot open LIMINA_LOG_FILE={path:?}: {err}"),
        }
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
}

#[cfg(not(windows))]
fn init_tracing() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();
    let args = cli::Args::parse();
    #[cfg(target_os = "windows")]
    if args.service {
        return windows_service::run(args).map_err(Into::into);
    }
    runtime::run(args).await
}
