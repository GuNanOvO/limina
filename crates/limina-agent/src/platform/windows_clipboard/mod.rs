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

mod notify;
mod win32;
mod worker;

use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub(super) enum BackendInput {
    Local(LocalCapture),
    LocalFiles(Vec<PathBuf>),
    Sensitive,
    Ignored,
}

pub(super) struct LocalCapture {
    pub(super) html: Option<Vec<u8>>,
    pub(super) plain: Option<Vec<u8>>,
    pub(super) image: Option<(String, Vec<u8>)>,
}

pub(super) struct RemotePayload {
    pub(super) html: Option<Zeroizing<Vec<u8>>>,
    pub(super) plain: Option<Zeroizing<Vec<u8>>>,
    pub(super) png: Option<Zeroizing<Vec<u8>>>,
    pub(super) files: Vec<PathBuf>,
}

pub(super) enum UiCommand {
    Publish(RemotePayload),
    SetEnabled(bool),
    Shutdown,
}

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
    let Some(socket) = crate::platform::resolve_clipboard_worker_socket(control_socket) else {
        tracing::error!("clipboard worker could not resolve a control endpoint");
        return Ok(());
    };
    let (ui_tx, ui_rx) = std::sync::mpsc::channel();
    let (input_tx, input_rx) = mpsc::channel(32);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let ui_thread = std::thread::Builder::new()
        .name("limina-win32-clipboard".to_owned())
        .spawn(move || win32::run(ui_rx, input_tx, ready_tx))?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::error!(%err, "clipboard Win32 window failed to start");
            return Err(err.into());
        }
        Err(err) => {
            tracing::error!(%err, "clipboard Win32 window startup timed out");
            return Err(Box::new(err));
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker_ui_tx = ui_tx.clone();
    runtime.block_on(async move {
        if let Some(shutdown_pipe) = shutdown_pipe {
            super::windows::shutdown_pipe::spawn(Some(shutdown_pipe), move || {
                let _ = shutdown_tx.send(true);
            });
        }
        worker::run(socket, worker_ui_tx, input_rx, shutdown_rx).await;
    });
    let _ = ui_tx.send(UiCommand::Shutdown);
    let _ = ui_thread.join();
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
