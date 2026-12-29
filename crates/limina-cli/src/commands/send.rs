use std::path::{Path, PathBuf};
use std::process::ExitCode;

use limina_clipboard::direct_file::{
    DirectFileClient, DirectSendOutcome, DirectSendTiming, max_bytes_for_mib, new_offer_id,
    send_direct_offer,
};
use limina_clipboard::file_transfer::{Lane4ServeProgress, capture_files, progress_percent};

use crate::support::{fail_for, fail_json_value, fetch_status_detailed, hex, resolve_send_target};

pub(crate) async fn send_command(
    socket: &Path,
    peer: String,
    paths: Vec<PathBuf>,
    json: bool,
) -> ExitCode {
    if paths.is_empty() {
        return fail_for(json, "send requires at least one file or folder");
    }
    let status_socket = socket.to_path_buf();
    let status =
        match tokio::task::spawn_blocking(move || fetch_status_detailed(&status_socket)).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => return err.exit(json),
            Err(_) => return fail_for(json, "status request task failed"),
        };
    let peer_id = match resolve_send_target(&status, &peer) {
        Ok(peer_id) => peer_id,
        Err(err) => return fail_for(json, err),
    };
    let offer_id = match new_offer_id() {
        Ok(offer_id) => offer_id,
        Err(err) => return fail_for(json, format!("cannot create file offer id: {err}")),
    };
    let max_bytes = max_bytes_for_mib(status.clipboard_max_file_mib);
    let capture_id = offer_id;
    let capture_paths = paths.clone();
    let captured =
        tokio::task::spawn_blocking(move || capture_files(capture_id, &capture_paths, max_bytes))
            .await;
    let offer = match captured {
        Ok(Ok(offer)) => offer,
        Ok(Err(err)) => return fail_for(json, err),
        Err(_) => return fail_for(json, "file capture task failed"),
    };
    let summary = offer.summary();
    let client = DirectFileClient::connect(socket, env!("CARGO_PKG_VERSION"));
    let mut last_file = None;
    let mut last_step = None;
    let mut progress_reported = false;
    let mut on_progress = |progress: Lane4ServeProgress| {
        if json {
            return;
        }
        let Some(file_index) = progress.file_index else {
            return;
        };
        let percent = progress_percent(progress.completed_bytes, progress.total_bytes);
        let step = percent / 10;
        if last_file == Some(file_index) && last_step == Some(step) && percent < 100 {
            return;
        }
        last_file = Some(file_index);
        last_step = Some(step);
        progress_reported = true;
        println!(
            "Sending: {}/{} bytes ({percent}%)",
            progress.completed_bytes, progress.total_bytes
        );
    };
    let outcome = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            if json {
                let _ = fail_json_value(&serde_json::json!({
                    "ok": false,
                    "status": "cancelled",
                    "message": "send cancelled",
                }));
            } else {
                eprintln!("Send cancelled.");
            }
            return ExitCode::from(130);
        }
        result = send_direct_offer(
            &client,
            peer_id.clone(),
            &offer,
            DirectSendTiming::default(),
            &mut on_progress,
        ) => result,
    };
    match outcome {
        Ok(DirectSendOutcome::Sent { served_streams }) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "status": "sent",
                        "peer": peer,
                        "peer_id": peer_id,
                        "offer_id": hex(&offer_id),
                        "entries": summary.entries,
                        "total_bytes": summary.total_bytes,
                        "served_streams": served_streams,
                    })
                );
            } else {
                if !progress_reported {
                    println!(
                        "Sending: {}/{} bytes (100%)",
                        summary.total_bytes, summary.total_bytes
                    );
                }
                println!(
                    "Sent {} entries ({} bytes) to {peer}.",
                    summary.entries, summary.total_bytes
                );
            }
            ExitCode::SUCCESS
        }
        Ok(DirectSendOutcome::Declined { reason }) => {
            let message = match reason
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                Some(reason) => format!("{peer} declined the file offer: {reason}"),
                None => format!("{peer} declined the file offer"),
            };
            if json {
                fail_json_value(&serde_json::json!({
                    "ok": false,
                    "status": "declined",
                    "peer": peer,
                    "peer_id": peer_id,
                    "offer_id": hex(&offer_id),
                    "message": message,
                }))
            } else {
                fail_for(false, message)
            }
        }
        Err(err) => fail_for(json, err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_ipc::{
        BulkStreamRole, Command, ControlConnection, DirectFileEvent, PeerView, Reply, Status,
    };
    use limina_proto::wire::{
        self as lw, BulkEntry, BulkEntryKind, BulkFetchHeader, BulkFetchMode,
    };
    use tokio::io::AsyncReadExt;

    fn test_socket_path(dir: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let _ = dir;
            PathBuf::from(format!(
                r"\\.\pipe\limina-cli-send-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        }
        #[cfg(not(windows))]
        {
            dir.join("cli-send.sock")
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ServerMode {
        Accepted,
        Declined,
        Unsupported,
    }

    fn test_status() -> Status {
        Status {
            local_peer_id: "11".repeat(16),
            peers: vec![PeerView {
                peer_id: "22".repeat(16),
                name: "Desk".to_owned(),
                address: None,
                pinned_address: None,
                connected: true,
                app_version: Some("test".to_owned()),
                rtt_ms: None,
                rttvar_ms: None,
            }],
            clipboard_max_file_mib: 1,
            ..Status::default()
        }
    }

    async fn accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
        let mut connection = listener.accept().await.expect("accept");
        let mut line = String::new();
        assert!(connection.read_line(&mut line).await.expect("hello") > 0);
        assert!(matches!(
            serde_json::from_str::<Command>(line.trim()),
            Ok(Command::Hello { .. })
        ));
        connection
            .write_json_line(&Reply::ok("hello", None))
            .await
            .expect("hello reply");
        connection
    }

    async fn read_command(connection: &mut ControlConnection) -> Option<Command> {
        let mut line = String::new();
        match connection.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => serde_json::from_str(line.trim()).ok(),
        }
    }

    async fn accept_serve(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
        let mut connection = accept_hello(listener).await;
        let Some(Command::OpenBulkStream {
            role: BulkStreamRole::ServeOffer { .. },
            ..
        }) = read_command(&mut connection).await
        else {
            panic!("expected serve bulk connection");
        };
        connection
            .write_json_line(&Reply::ok("ready", None))
            .await
            .expect("bulk ready");
        connection
    }

    async fn run_fake_server(
        mut listener: limina_ipc::ControlListener,
        status: Status,
        mode: ServerMode,
        file_name: String,
        file_size: u64,
    ) {
        let mut status_connection = accept_hello(&mut listener).await;
        assert!(matches!(
            read_command(&mut status_connection).await,
            Some(Command::Status)
        ));
        status_connection
            .write_json_line(&Reply::ok("status", Some(status)))
            .await
            .expect("status reply");

        let mut subscription = accept_hello(&mut listener).await;
        let Some(Command::DirectFileOfferSubscribe {
            target_peer,
            offer_id,
            ..
        }) = read_command(&mut subscription).await
        else {
            panic!("expected direct offer subscribe");
        };
        assert_eq!(target_peer, "22".repeat(16));
        match mode {
            ServerMode::Unsupported => {
                subscription
                    .write_json_line(&Reply::error("peer does not support direct file offers"))
                    .await
                    .expect("unsupported reply");
                return;
            }
            ServerMode::Declined => {
                subscription
                    .write_json_line(&Reply::ok("subscribed", None))
                    .await
                    .expect("ack");
                subscription
                    .write_json_line(&DirectFileEvent::Decision {
                        offer_id,
                        accepted: false,
                        reason: Some("not now".to_owned()),
                    })
                    .await
                    .expect("decline");
                return;
            }
            ServerMode::Accepted => {}
        }
        subscription
            .write_json_line(&Reply::ok("subscribed", None))
            .await
            .expect("ack");
        subscription
            .write_json_line(&DirectFileEvent::Decision {
                offer_id,
                accepted: true,
                reason: None,
            })
            .await
            .expect("accept");
        let manifest = lw::BulkManifest {
            offer_id,
            entries: vec![BulkEntry {
                rel_path: file_name,
                entry_kind: BulkEntryKind::File,
                size: file_size,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let manifest_meta = BulkFetchHeader {
            offer_id,
            mode: BulkFetchMode::ManifestOnly,
        }
        .encode_meta()
        .expect("manifest meta");
        subscription
            .write_json_line(&DirectFileEvent::ServeStream {
                transfer_id: [0x61u8; 16],
                offer_id,
                lane: 4,
                meta_cbor: manifest_meta,
                lz4_allowed: false,
            })
            .await
            .expect("manifest event");
        let file_meta = BulkFetchHeader {
            offer_id,
            mode: BulkFetchMode::FileRange {
                file_index: 0,
                start_offset: 0,
            },
        }
        .encode_meta()
        .expect("file meta");
        subscription
            .write_json_line(&DirectFileEvent::ServeStream {
                transfer_id: [0x62u8; 16],
                offer_id,
                lane: 4,
                meta_cbor: file_meta,
                lz4_allowed: false,
            })
            .await
            .expect("file event");
        for transfer_id in [[0x61u8; 16], [0x62u8; 16]] {
            let bulk = accept_serve(&mut listener).await;
            let (mut read, _write) = bulk.into_split();
            let mut bytes = Vec::new();
            read.read_to_end(&mut bytes).await.expect("bulk read");
            assert!(!bytes.is_empty());
            subscription
                .write_json_line(&DirectFileEvent::StreamFinished {
                    transfer_id,
                    ok: true,
                })
                .await
                .expect("stream finished");
        }
        let _ = manifest;
    }

    async fn send_to_fake(server: ServerMode, json: bool) -> (ExitCode, String) {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("send.txt");
        std::fs::write(&file, b"payload").expect("write file");
        let socket = test_socket_path(temp.path());
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let server_task = tokio::spawn(run_fake_server(
            listener,
            test_status(),
            server,
            "send.txt".to_owned(),
            7,
        ));
        let code = send_command(&socket, "Desk".to_owned(), vec![file], json).await;
        server_task.await.expect("server");
        (code, String::new())
    }

    #[tokio::test]
    async fn send_command_sends_files_after_accept() {
        let (code, _) = send_to_fake(ServerMode::Accepted, false).await;
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[tokio::test]
    async fn send_command_reports_declined_offer() {
        let (code, _) = send_to_fake(ServerMode::Declined, false).await;
        assert_ne!(code, ExitCode::SUCCESS);
    }

    #[tokio::test]
    async fn send_command_reports_unsupported_peer() {
        let (code, _) = send_to_fake(ServerMode::Unsupported, false).await;
        assert_ne!(code, ExitCode::SUCCESS);
    }

    #[tokio::test]
    async fn send_command_rejects_unknown_device_before_capture() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = test_socket_path(temp.path());
        let listener = limina_ipc::bind(&socket).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut listener = listener;
            let mut status_connection = accept_hello(&mut listener).await;
            assert!(matches!(
                read_command(&mut status_connection).await,
                Some(Command::Status)
            ));
            status_connection
                .write_json_line(&Reply::ok("status", Some(test_status())))
                .await
                .expect("status reply");
        });
        let file = temp.path().join("unused.txt");
        std::fs::write(&file, b"x").expect("write");
        let code = send_command(&socket, "Missing".to_owned(), vec![file], true).await;
        server.await.expect("server");
        assert_ne!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn send_cli_parses_peer_and_paths() {
        let parsed = crate::test_support::parse_cli(&[
            "limina",
            "send",
            "Desk",
            "./one.txt",
            "/tmp/two",
            "--json",
        ]);
        let crate::cli::CommandLine::Send { peer, paths, json } = parsed else {
            panic!("send command");
        };
        assert_eq!(peer, "Desk");
        assert_eq!(
            paths,
            vec![PathBuf::from("./one.txt"), PathBuf::from("/tmp/two")]
        );
        assert!(json);
        assert!(
            <crate::cli::Cli as clap::Parser>::try_parse_from(["limina", "send", "Desk"]).is_err(),
            "send requires at least one path"
        );
    }
}
