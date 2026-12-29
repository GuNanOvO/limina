//! Explicit direct file/folder send and receive helpers over daemon IPC.
//!
//! These paths are intentionally independent of clipboard announcements,
//! clipboard mode, and clipboard pending/transfer projections.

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

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use limina_ipc::{
    BulkStreamRole, Command, ControlClient, ControlReadHalf, ControlWriteHalf, DirectFileEvent,
    DirectFileReceiveEvent, PendingDirectOffer, Reply,
};
use limina_proto::FileOfferSummary;
use limina_proto::wire::{self as lw, BulkFetchHeader, BulkFetchMode};

use crate::direct_export::{ExportReport, cleanup_received_offer, export_received_offer};
use crate::file_transfer::{
    FileTransferProgress, Lane4ServeProgress, LocalFileOffer, manifest_matches_summary,
    receive_offer_with_progress, serve_lane4_request_with_progress,
};
use crate::ipc_client::{
    BulkStreamClient, COMMAND_TIMEOUT, open_bulk_connection, open_handshaken, random_offer_id,
    read_reply,
};

const DEFAULT_DECISION_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct DirectSendTiming {
    pub decision_timeout: Duration,
    pub idle_timeout: Duration,
}

impl Default for DirectSendTiming {
    fn default() -> Self {
        Self {
            decision_timeout: DEFAULT_DECISION_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectSendOutcome {
    Sent { served_streams: usize },
    Declined { reason: Option<String> },
}

struct DirectClientInner {
    socket: PathBuf,
    app_version: String,
    command: tokio::sync::Mutex<Option<ControlClient>>,
}

#[derive(Clone)]
pub struct DirectFileClient {
    inner: Arc<DirectClientInner>,
}

impl DirectFileClient {
    pub fn connect(socket: &Path, app_version: &str) -> Self {
        Self {
            inner: Arc::new(DirectClientInner {
                socket: socket.to_path_buf(),
                app_version: app_version.to_owned(),
                command: tokio::sync::Mutex::new(None),
            }),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.inner.socket
    }

    pub async fn send_command(&self, command: &Command) -> io::Result<Reply> {
        let inner = self.inner.clone();
        let command = command.clone();
        let result = tokio::time::timeout(COMMAND_TIMEOUT, async move {
            let mut guard = inner.command.lock().await;
            if guard.is_none() {
                *guard = Some(open_handshaken(&inner.socket, &inner.app_version).await?);
            }
            let client = guard
                .as_mut()
                .ok_or_else(|| io::Error::other("control connection unavailable"))?;
            if let Err(err) = client.write_json_line(&command).await {
                *guard = None;
                return Err(err);
            }
            match read_reply(client).await {
                Ok(reply) => Ok(reply),
                Err(err) => {
                    *guard = None;
                    Err(err)
                }
            }
        })
        .await;
        match result {
            Ok(reply) => reply,
            Err(_) => {
                *self.inner.command.lock().await = None;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "control command timed out",
                ))
            }
        }
    }

    pub async fn respond_offer(
        &self,
        offer_id: [u8; 16],
        accepted: bool,
        reason: Option<String>,
    ) -> io::Result<Reply> {
        self.send_command(&Command::RespondDirectFileOffer {
            offer_id,
            accepted,
            reason,
        })
        .await
    }

    pub async fn subscribe_offer(
        &self,
        target_peer: String,
        offer_id: [u8; 16],
        file_summary: FileOfferSummary,
    ) -> io::Result<DirectOfferStream> {
        let mut client = open_handshaken(&self.inner.socket, &self.inner.app_version).await?;
        client
            .write_json_line(&Command::DirectFileOfferSubscribe {
                target_peer,
                offer_id,
                file_summary,
            })
            .await?;
        let ack = tokio::time::timeout(COMMAND_TIMEOUT, read_reply(&mut client))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "offer subscribe timed out"))??;
        if !ack.ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("direct file subscription rejected: {}", ack.message),
            ));
        }
        let (read, _write) = client.into_split();
        Ok(DirectOfferStream { read })
    }

    pub async fn subscribe_receive(&self) -> io::Result<DirectReceiveStream> {
        let mut client = open_handshaken(&self.inner.socket, &self.inner.app_version).await?;
        client
            .write_json_line(&Command::DirectFileReceiveSubscribe)
            .await?;
        let ack = tokio::time::timeout(COMMAND_TIMEOUT, read_reply(&mut client))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "receive subscribe timed out")
            })??;
        if !ack.ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("direct file receive subscription rejected: {}", ack.message),
            ));
        }
        let (read, _write) = client.into_split();
        Ok(DirectReceiveStream { read })
    }
}

impl BulkStreamClient for DirectFileClient {
    fn open_bulk_stream(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    ) -> impl std::future::Future<Output = io::Result<(ControlReadHalf, ControlWriteHalf)>> + Send
    {
        let socket = self.inner.socket.clone();
        let app_version = self.inner.app_version.clone();
        async move { open_bulk_connection(&socket, &app_version, transfer_id, role, max_bytes).await }
    }
}

pub struct DirectOfferStream {
    read: ControlReadHalf,
}

impl DirectOfferStream {
    pub async fn next_event(&mut self) -> io::Result<Option<DirectFileEvent>> {
        read_event(&mut self.read).await
    }
}

pub struct DirectReceiveStream {
    read: ControlReadHalf,
}

impl DirectReceiveStream {
    pub async fn next_event(&mut self) -> io::Result<Option<DirectFileReceiveEvent>> {
        read_event(&mut self.read).await
    }
}

async fn read_event<T: serde::de::DeserializeOwned>(
    read: &mut ControlReadHalf,
) -> io::Result<Option<T>> {
    let mut line = String::new();
    loop {
        line.clear();
        let count = read.read_line(&mut line).await?;
        if count == 0 {
            return Ok(None);
        }
        match serde_json::from_str::<T>(line.trim()) {
            Ok(event) => return Ok(Some(event)),
            Err(_) => continue,
        }
    }
}

pub fn new_offer_id() -> io::Result<[u8; 16]> {
    random_offer_id()
}

pub fn max_bytes_for_mib(max_file_mib: u32) -> u64 {
    let mib = if max_file_mib == 0 {
        limina_proto::CLIPBOARD_MAX_FILE_MIB_DEFAULT
    } else {
        max_file_mib
    };
    u64::from(mib).saturating_mul(1024 * 1024)
}

pub fn default_direct_downloads_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(|home| home.join("Downloads").join("Limina"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(|home| home.join("Downloads").join("Limina"))
    }
}

pub async fn send_direct_offer<F>(
    client: &DirectFileClient,
    target_peer: String,
    offer: &LocalFileOffer,
    timing: DirectSendTiming,
    mut on_progress: F,
) -> Result<DirectSendOutcome, String>
where
    F: FnMut(Lane4ServeProgress),
{
    let offer_id = offer.manifest.offer_id;
    let summary = offer.summary();
    if offer_id == [0u8; 16] {
        return Err("offer id must be non-zero".to_owned());
    }
    if !summary.validate() {
        return Err("file offer summary is invalid".to_owned());
    }
    let mut stream = client
        .subscribe_offer(target_peer, offer_id, summary)
        .await
        .map_err(|err| err.to_string())?;
    let expected_files: BTreeSet<u32> = offer
        .manifest
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.entry_kind == lw::BulkEntryKind::File)
        .filter_map(|(index, _)| u32::try_from(index).ok())
        .collect();
    let mut served_files = BTreeSet::new();
    let mut manifest_served = false;
    let mut served_streams = 0usize;
    let mut accepted = false;
    loop {
        let timeout = if accepted {
            timing.idle_timeout
        } else {
            timing.decision_timeout
        };
        let event = match tokio::time::timeout(timeout, stream.next_event()).await {
            Err(_) => {
                return Err(if accepted {
                    "direct file transfer timed out".to_owned()
                } else {
                    "timed out waiting for a file decision".to_owned()
                });
            }
            Ok(Err(err)) => return Err(format!("direct file event stream failed: {err}")),
            Ok(Ok(None)) => {
                if accepted
                    && manifest_served
                    && expected_files
                        .iter()
                        .all(|index| served_files.contains(index))
                {
                    return Ok(DirectSendOutcome::Sent { served_streams });
                }
                return Err(if accepted {
                    "direct file event stream closed before every file was sent".to_owned()
                } else {
                    "direct file event stream closed before a decision".to_owned()
                });
            }
            Ok(Ok(Some(event))) => event,
        };
        match event {
            DirectFileEvent::Decision {
                offer_id: got,
                accepted: decision_accepted,
                reason,
            } => {
                if got != offer_id {
                    continue;
                }
                if !decision_accepted {
                    return Ok(DirectSendOutcome::Declined { reason });
                }
                accepted = true;
            }
            DirectFileEvent::ServeStream {
                transfer_id,
                offer_id: got,
                lane,
                meta_cbor,
                lz4_allowed,
            } => {
                if got != offer_id {
                    continue;
                }
                if lane != 4 {
                    return Err("direct file request used an unsupported lane".to_owned());
                }
                let header = BulkFetchHeader::decode_meta(&meta_cbor)
                    .map_err(|_| "invalid direct file request".to_owned())?;
                let file_index = match header.mode {
                    BulkFetchMode::ManifestOnly => None,
                    BulkFetchMode::FileRange { file_index, .. } => Some(file_index),
                };
                serve_lane4_request_with_progress(
                    client,
                    transfer_id,
                    &meta_cbor,
                    offer,
                    lz4_allowed,
                    &mut on_progress,
                )
                .await?;
                served_streams = served_streams.saturating_add(1);
                if let Some(index) = file_index {
                    served_files.insert(index);
                } else {
                    manifest_served = true;
                }
                if accepted
                    && manifest_served
                    && expected_files
                        .iter()
                        .all(|index| served_files.contains(index))
                {
                    return Ok(DirectSendOutcome::Sent { served_streams });
                }
            }
            DirectFileEvent::TransferCancelled { .. } => {
                return Err("direct file transfer cancelled".to_owned());
            }
            DirectFileEvent::Shutdown => return Err("daemon shut down".to_owned()),
        }
    }
}

pub async fn receive_and_export_direct<F>(
    client: &DirectFileClient,
    cache_root: &Path,
    downloads_root: &Path,
    offer: &PendingDirectOffer,
    max_total_bytes: u64,
    on_progress: F,
) -> Result<ExportReport, String>
where
    F: FnMut(FileTransferProgress),
{
    if offer.total_bytes > max_total_bytes {
        return Err("file offer exceeds the maximum transfer size".to_owned());
    }
    let received = match receive_offer_with_progress(
        client,
        cache_root,
        offer.peer_id,
        offer.offer_id,
        offer.total_bytes,
        max_total_bytes,
        on_progress,
    )
    .await
    {
        Ok(received) => received,
        Err(err) => {
            let _ = crate::cache::remove_offer_parts_in(cache_root, &offer.offer_id);
            let _ = crate::cache::remove_offer_dir_in(cache_root, &offer.offer_id);
            return Err(err.to_string());
        }
    };
    let summary = FileOfferSummary {
        entries: offer.entries,
        total_bytes: offer.total_bytes,
        skipped_symlinks: offer.skipped_symlinks,
        preview_names: offer.names.clone(),
    };
    if !manifest_matches_summary(&received.manifest, &summary) {
        let cleanup = received.clone();
        let _ = tokio::task::spawn_blocking(move || cleanup_received_offer(&cleanup)).await;
        return Err("received manifest does not match the offer summary".to_owned());
    }
    let export_input = received.clone();
    let downloads = downloads_root.to_path_buf();
    let export =
        tokio::task::spawn_blocking(move || export_received_offer(&export_input, &downloads))
            .await
            .map_err(|_| "file export task failed".to_owned())?;
    let _ = tokio::task::spawn_blocking(move || cleanup_received_offer(&received)).await;
    export.map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache;
    use crate::file_transfer::capture_files;
    use limina_ipc::{BulkStreamRole, ControlConnection, Reply};
    use limina_proto::PeerId;
    use limina_proto::wire::{BulkEntry, BulkEntryKind, BulkManifest, FileRangeChunk};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn accept_hello(listener: &mut limina_ipc::ControlListener) -> ControlConnection {
        let mut connection = listener.accept().await.expect("accept");
        let mut line = String::new();
        assert!(connection.read_line(&mut line).await.expect("read hello") > 0);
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
            panic!("expected serve bulk stream");
        };
        connection
            .write_json_line(&Reply::ok("ready", None))
            .await
            .expect("bulk ready");
        connection
    }

    async fn accept_fetch(
        listener: &mut limina_ipc::ControlListener,
    ) -> (BulkFetchHeader, ControlConnection) {
        let mut connection = accept_hello(listener).await;
        let Some(Command::OpenBulkStream {
            role:
                BulkStreamRole::FetchFromPeer {
                    lane: 4, meta_cbor, ..
                },
            ..
        }) = read_command(&mut connection).await
        else {
            panic!("expected fetch bulk stream");
        };
        let header = BulkFetchHeader::decode_meta(&meta_cbor).expect("header");
        connection
            .write_json_line(&Reply::ok("ready", None))
            .await
            .expect("bulk ready");
        (header, connection)
    }

    fn file_entry(rel_path: &str, size: u64) -> BulkEntry {
        BulkEntry {
            rel_path: rel_path.to_owned(),
            entry_kind: BulkEntryKind::File,
            size,
            mtime_unix: 0,
            executable: false,
        }
    }

    #[tokio::test]
    async fn send_direct_offer_serves_manifest_and_file_streams() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("hello.txt");
        std::fs::write(&file, b"hello world").expect("write file");
        let offer_id = [0x41u8; 16];
        let offer =
            capture_files(offer_id, std::slice::from_ref(&file), 1024 * 1024).expect("capture");
        let socket = temp.path().join("direct-send.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let expected_offer_id = offer_id;
        let expected_entries = offer.manifest.entries.len();
        let server = tokio::spawn(async move {
            let mut subscription = accept_hello(&mut listener).await;
            let Some(Command::DirectFileOfferSubscribe {
                target_peer,
                offer_id,
                file_summary,
            }) = read_command(&mut subscription).await
            else {
                panic!("expected offer subscription");
            };
            assert_eq!(target_peer, "desk");
            assert_eq!(offer_id, expected_offer_id);
            assert_eq!(file_summary.entries, 1);
            assert_eq!(file_summary.total_bytes, 11);
            subscription
                .write_json_line(&Reply::ok("subscribed", None))
                .await
                .expect("subscribe ack");
            subscription
                .write_json_line(&DirectFileEvent::Decision {
                    offer_id,
                    accepted: true,
                    reason: None,
                })
                .await
                .expect("decision");
            let manifest = BulkManifest {
                offer_id,
                entries: vec![file_entry("hello.txt", 11)],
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
                    transfer_id: [0x51u8; 16],
                    offer_id,
                    lane: 4,
                    meta_cbor: manifest_meta,
                    lz4_allowed: false,
                })
                .await
                .expect("manifest stream event");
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
                    transfer_id: [0x52u8; 16],
                    offer_id,
                    lane: 4,
                    meta_cbor: file_meta,
                    lz4_allowed: false,
                })
                .await
                .expect("file stream event");
            let bulk = accept_serve(&mut listener).await;
            let (mut read, _write) = bulk.into_split();
            let mut manifest_bytes = Vec::new();
            read.read_to_end(&mut manifest_bytes)
                .await
                .expect("read manifest stream");
            assert!(!manifest_bytes.is_empty());
            let bulk = accept_serve(&mut listener).await;
            let (mut read, _write) = bulk.into_split();
            let mut file_bytes = Vec::new();
            read.read_to_end(&mut file_bytes)
                .await
                .expect("read file stream");
            assert!(!file_bytes.is_empty());
            let _ = manifest;
        });
        let client = DirectFileClient::connect(&socket, "test");
        let progress = Arc::new(Mutex::new(Vec::new()));
        let progress_cb = Arc::clone(&progress);
        let outcome = send_direct_offer(
            &client,
            "desk".to_owned(),
            &offer,
            DirectSendTiming {
                decision_timeout: Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
            },
            move |event| progress_cb.lock().expect("progress").push(event),
        )
        .await
        .expect("send");
        server.await.expect("server task");
        assert_eq!(outcome, DirectSendOutcome::Sent { served_streams: 2 });
        assert!(expected_entries >= 1);
        let progress = progress.lock().expect("progress");
        assert!(progress.iter().any(|event| event.file_index.is_none()));
        assert!(progress.iter().any(|event| event.file_index == Some(0)));
    }

    #[tokio::test]
    async fn send_direct_offer_reports_declined_without_serving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("declined.txt");
        std::fs::write(&file, b"no").expect("write");
        let offer_id = [0x42u8; 16];
        let offer = capture_files(offer_id, std::slice::from_ref(&file), 1024).expect("capture");
        let socket = temp.path().join("direct-decline.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut subscription = accept_hello(&mut listener).await;
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::DirectFileOfferSubscribe { .. })
            ));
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
                .expect("decision");
        });
        let client = DirectFileClient::connect(&socket, "test");
        let outcome = send_direct_offer(
            &client,
            "desk".to_owned(),
            &offer,
            DirectSendTiming {
                decision_timeout: Duration::from_secs(5),
                idle_timeout: Duration::from_secs(5),
            },
            |_| {},
        )
        .await
        .expect("send");
        server.await.expect("server task");
        assert_eq!(
            outcome,
            DirectSendOutcome::Declined {
                reason: Some("not now".to_owned())
            }
        );
    }

    #[tokio::test]
    async fn send_direct_offer_surfaces_unsupported_peer_message() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("unsupported.txt");
        std::fs::write(&file, b"x").expect("write");
        let offer_id = [0x43u8; 16];
        let offer = capture_files(offer_id, std::slice::from_ref(&file), 1024).expect("capture");
        let socket = temp.path().join("direct-unsupported.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut subscription = accept_hello(&mut listener).await;
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::DirectFileOfferSubscribe { .. })
            ));
            subscription
                .write_json_line(&Reply::error("peer does not support direct file offers"))
                .await
                .expect("deny");
        });
        let client = DirectFileClient::connect(&socket, "test");
        let err = send_direct_offer(
            &client,
            "desk".to_owned(),
            &offer,
            DirectSendTiming::default(),
            |_| {},
        )
        .await
        .expect_err("unsupported peer must fail");
        server.await.expect("server task");
        assert!(err.contains("peer does not support direct file offers"));
    }

    #[tokio::test]
    async fn receive_and_export_direct_fetches_files_and_cleans_staging() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_root = temp.path().join("cache");
        let downloads_root = temp.path().join("Downloads").join("Limina");
        std::fs::create_dir_all(&downloads_root).expect("downloads dir");
        let offer_id = [0x44u8; 16];
        let content = b"hello".to_vec();
        let manifest = BulkManifest {
            offer_id,
            entries: vec![file_entry("hello.txt", 5)],
            skipped_symlinks: 0,
        };
        let socket = temp.path().join("direct-receive.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let server_manifest = manifest.clone();
        let server_content = content.clone();
        let server = tokio::spawn(async move {
            let (header, bulk) = accept_fetch(&mut listener).await;
            assert_eq!(header.mode, BulkFetchMode::ManifestOnly);
            let encoded = lw::encode_manifest_only(&server_manifest, false).expect("manifest");
            let total_bytes = u64::from(encoded.uncompressed_len);
            let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, &header)
                .expect("reply");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            write.write_all(&reply).await.expect("reply");
            write.write_all(&encoded.bytes).await.expect("manifest");
            write.flush().await.expect("flush");

            let (header, bulk) = accept_fetch(&mut listener).await;
            let BulkFetchMode::FileRange {
                file_index,
                start_offset,
            } = header.mode
            else {
                panic!("expected file range");
            };
            assert_eq!(file_index, 0);
            assert_eq!(start_offset, 0);
            let total_bytes = u64::try_from(server_content.len()).expect("len");
            let reply = lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes }, &header)
                .expect("reply");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            write.write_all(&reply).await.expect("reply");
            let digest = lw::blake3_digest(&server_content);
            let chunk = FileRangeChunk::from_data(&server_content, true, Some(digest), false)
                .expect("chunk");
            let bytes = lw::encode_file_range_chunk(&chunk).expect("chunk encode");
            write.write_all(&bytes).await.expect("chunk");
            write.flush().await.expect("flush");
        });
        let offer = PendingDirectOffer {
            offer_id,
            peer_id: PeerId([7u8; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            names: vec!["hello.txt".to_owned()],
        };
        let client = DirectFileClient::connect(&socket, "test");
        let progress = Arc::new(Mutex::new(Vec::new()));
        let progress_cb = Arc::clone(&progress);
        let report = receive_and_export_direct(
            &client,
            &cache_root,
            &downloads_root,
            &offer,
            1024 * 1024,
            move |event| progress_cb.lock().expect("progress").push(event),
        )
        .await
        .expect("receive and export");
        server.await.expect("server task");
        assert_eq!(report.total_bytes, 5);
        let exported = downloads_root.join("hello.txt");
        assert_eq!(std::fs::read(&exported).expect("exported"), content);
        let staged = cache::offer_dir(&cache_root, &offer_id);
        assert!(!staged.exists(), "staging directory must be cleaned up");
        assert!(!progress.lock().expect("progress").is_empty());
    }

    #[tokio::test]
    async fn dropping_send_direct_offer_closes_the_subscription() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("cancel.txt");
        std::fs::write(&file, b"cancel").expect("write");
        let offer_id = [0x46u8; 16];
        let offer = capture_files(offer_id, std::slice::from_ref(&file), 1024).expect("capture");
        let socket = temp.path().join("direct-cancel.sock");
        let mut listener = limina_ipc::bind(&socket).await.expect("bind");
        let (decision_seen_tx, decision_seen_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut subscription = accept_hello(&mut listener).await;
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::DirectFileOfferSubscribe { .. })
            ));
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
                .expect("decision");
            let _ = decision_seen_tx.send(());
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(3), subscription.read_line(&mut line))
                    .await
                    .expect("subscription close timeout")
                    .expect("read close");
            assert_eq!(read, 0, "dropped sender must close its subscription");
        });
        let client = DirectFileClient::connect(&socket, "test");
        let task = tokio::spawn(async move {
            let _ = send_direct_offer(
                &client,
                "desk".to_owned(),
                &offer,
                DirectSendTiming {
                    decision_timeout: Duration::from_secs(5),
                    idle_timeout: Duration::from_secs(5),
                },
                |_| {},
            )
            .await;
        });
        decision_seen_rx.await.expect("decision sent");
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        let _ = task.await;
        server.await.expect("server task");
    }

    #[tokio::test]
    async fn receive_and_export_direct_rejects_oversized_offer_before_network() {
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("unused.sock");
        let client = DirectFileClient::connect(&socket, "test");
        let offer = PendingDirectOffer {
            offer_id: [0x45u8; 16],
            peer_id: PeerId([7u8; 16]),
            peer_name: "Desk".to_owned(),
            entries: 1,
            total_bytes: 2048,
            skipped_symlinks: 0,
            names: vec!["big.bin".to_owned()],
        };
        let err = receive_and_export_direct(
            &client,
            &temp.path().join("cache"),
            &temp.path().join("downloads"),
            &offer,
            1024,
            |_| {},
        )
        .await
        .expect_err("oversized offer must fail");
        assert!(err.contains("maximum"));
    }
}
