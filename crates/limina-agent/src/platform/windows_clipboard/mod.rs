//! Headless Windows clipboard worker.
//!
//! Runs as the logged-on interactive user and owns the session-scoped worker
//! mutex and shutdown listener.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;

pub(crate) fn run(
    control_socket: Option<PathBuf>,
    shutdown_pipe: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    init_worker_logging();
    let _mutex = match crate::platform::claim_clipboard_worker_mutex()? {
        Some(mutex) => mutex,
        None => {
            let code = i32::try_from(limina_ipc::CLIPBOARD_WORKER_DUPLICATE_EXIT_CODE).unwrap_or(1);
            std::process::exit(code);
        }
    };
    if crate::platform::resolve_clipboard_worker_socket(control_socket).is_none() {
        tracing::error!("clipboard worker could not resolve a control endpoint");
        return Ok(());
    }
    let Some(shutdown_pipe) = shutdown_pipe else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let keepalive = shutdown_tx.clone();
        super::windows::shutdown_pipe::spawn(Some(shutdown_pipe), move || {
            let _ = shutdown_tx.send(true);
        });
        while !*shutdown_rx.borrow() {
            if shutdown_rx.changed().await.is_err() {
                break;
            }
        }
        drop(keepalive);
    });
    Ok(())
}

fn init_worker_logging() {
    for path in crate::platform::clipboard_log_candidates() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_target(false)
                .with_writer(file)
                .init();
            return;
        }
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_writer(io::sink)
        .init();
}
