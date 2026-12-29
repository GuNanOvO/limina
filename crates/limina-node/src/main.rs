//! Symmetric Limina node daemon.
//! There is no controller/controlled role. Every node captures its local
//! physical keyboard and pointer, joins the full mesh, and sends input to the
//! node currently holding the logical focus. The focus node injects that input
//! and is the only node whose cursor moves.

// The only unsafe code is Windows socket hardening for the pairing listener;
// every other target keeps the daemon unsafe-free.
#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]

mod action_hotkeys;
mod alignment_store;
mod audit;
mod bulk;
mod calibration_state;
mod cli;
mod clipboard;
mod clipboard_runtime;
mod consts;
mod control;
mod direct_send;
mod edge_position;
mod events;
mod game_mode;
mod helper_bridge;
mod input_telemetry;
mod layout_projection;
mod locate_cursor;
mod mdns_discovery;
mod pairing;
mod peer_endpoints;
mod platform;
mod runtime;
mod runtime_support;
mod settings_apply;
mod status_feed;
mod status_view;
mod touchpad_prefs;
#[cfg(target_os = "windows")]
mod windows_service;

use clap::Parser;

#[cfg(windows)]
pub(crate) fn init_tracing() {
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

#[cfg(not(windows))]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    init_tracing();
    let args = cli::Args::parse();
    report_completion(runtime::run(args).await)
}

/// On Windows the service entry builds its own Tokio runtime inside
/// `windows_service::run`; a portable node builds one here for `runtime::run`.
/// Building an unused runtime before `--service` dispatch was wasted work.
#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let args = cli::Args::parse();
    if args.service {
        return report_completion(windows_service::run(args).map_err(Into::into));
    }
    init_tracing();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return report_completion(Err(err.into())),
    };
    report_completion(runtime.block_on(runtime::run(args)))
}

fn report_completion(result: Result<(), Box<dyn std::error::Error>>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("limina-node: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}
