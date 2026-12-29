//! Single ordered daemon control connection plus Lane 3 clipboard helpers.
//!
//! The control command connection is persistent and serialized through an
//! async mutex so concurrent callers cannot interleave command/reply frames.
//! Clipboard events arrive on a dedicated subscription connection. Lane 3
//! fetches and serve responses use short-lived upgraded connections because
//! the daemon converts each of those into a binary stream.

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

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_ipc::{
    BulkStreamRole, ClipboardEvent, ClipboardPendingOfferView, ClipboardTransferView, Command,
    ControlClient, ControlReadHalf, ControlWriteHalf, Reply, SettingsPatch, Status,
};
use limina_proto::wire as lw;
use limina_proto::{ClipboardAnnounce, ClipboardMode, ClipboardRevoke, PeerId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
pub const BULK_IO_TIMEOUT: Duration = Duration::from_secs(20);
const EVENT_CAPACITY: usize = 256;

#[derive(Debug)]
pub enum FetchError {
    Rejected(String),
    Protocol(&'static str),
    Io(io::Error),
}

impl fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(detail) => write!(formatter, "clipboard fetch rejected: {detail}"),
            Self::Protocol(detail) => write!(formatter, "clipboard fetch protocol: {detail}"),
            Self::Io(err) => write!(formatter, "clipboard fetch I/O: {err}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<io::Error> for FetchError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// What a local worker should return for one inbound Lane 3 request.
pub enum ServePayload {
    Ok(Vec<u8>),
    Rejected {
        code: lw::ClipboardRejectCode,
        detail: String,
    },
}

impl ServePayload {
    pub fn rejected(code: lw::ClipboardRejectCode, detail: impl Into<String>) -> Self {
        Self::Rejected {
            code,
            detail: detail.into(),
        }
    }
}

struct ClientInner {
    socket: PathBuf,
    app_version: String,
    command: tokio::sync::Mutex<Option<ControlClient>>,
    events_tx: broadcast::Sender<ClipboardEvent>,
    initial_events: Mutex<Option<broadcast::Receiver<ClipboardEvent>>>,
    subscription: Mutex<Option<JoinHandle<()>>>,
    status_tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        if let Ok(mut task) = self.subscription.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        if let Ok(mut tasks) = self.status_tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

#[derive(Clone)]
pub struct ClipboardClient {
    inner: Arc<ClientInner>,
}

/// Client-side access to one daemon bulk-stream connection.
pub trait BulkStreamClient {
    fn open_bulk_stream(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    ) -> impl std::future::Future<Output = io::Result<(ControlReadHalf, ControlWriteHalf)>> + Send;
}

pub(crate) async fn open_handshaken(socket: &Path, app_version: &str) -> io::Result<ControlClient> {
    let mut client = limina_ipc::connect(socket).await?;
    let reply = tokio::time::timeout(COMMAND_TIMEOUT, client.handshake(app_version))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "control handshake timed out"))??;
    if !reply.ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("control handshake rejected: {}", reply.message),
        ));
    }
    Ok(client)
}

pub(crate) async fn read_reply(client: &mut ControlClient) -> io::Result<Reply> {
    let mut line = String::new();
    let count = client.read_line(&mut line).await?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed the control connection",
        ));
    }
    serde_json::from_str::<Reply>(line.trim()).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control reply: {err}"),
        )
    })
}

pub(crate) fn random_transfer_id() -> io::Result<[u8; 16]> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).map_err(|_| io::Error::other("random source unavailable"))?;
    Ok(id)
}

pub fn random_offer_id() -> io::Result<[u8; 16]> {
    for _ in 0..8 {
        let id = random_transfer_id()?;
        if id != [0u8; 16] {
            return Ok(id);
        }
    }
    Err(io::Error::other("random offer id was zero"))
}

pub(crate) async fn open_bulk_connection(
    socket: &Path,
    app_version: &str,
    transfer_id: [u8; 16],
    role: BulkStreamRole,
    max_bytes: u64,
) -> io::Result<(ControlReadHalf, ControlWriteHalf)> {
    let mut client = open_handshaken(socket, app_version).await?;
    client
        .write_json_line(&Command::OpenBulkStream {
            transfer_id,
            role,
            max_bytes,
        })
        .await?;
    let reply = tokio::time::timeout(BULK_IO_TIMEOUT, read_reply(&mut client))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bulk open reply timed out"))??;
    if !reply.ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("bulk stream rejected: {}", reply.message),
        ));
    }
    Ok(client.into_split())
}

fn spawn_subscription(
    client: ControlClient,
    events_tx: broadcast::Sender<ClipboardEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (mut read, _write) = client.into_split();
        let mut line = String::new();
        loop {
            line.clear();
            match read.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => match serde_json::from_str::<ClipboardEvent>(line.trim()) {
                    Ok(event) => {
                        let shutdown = matches!(event, ClipboardEvent::Shutdown);
                        let _ = events_tx.send(event);
                        if shutdown {
                            break;
                        }
                    }
                    Err(_) => continue,
                },
            }
        }
    })
}

fn spawn_status_subscription(
    mut read: ControlReadHalf,
    status_tx: broadcast::Sender<Status>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            match read.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(status) = serde_json::from_str::<Status>(line.trim()) {
                        let _ = status_tx.send(status);
                    }
                }
            }
        }
    })
}

impl ClipboardClient {
    /// Connect command and clipboard-subscription channels to the daemon.
    pub async fn connect(socket: &Path, app_version: &str) -> io::Result<Self> {
        let command = open_handshaken(socket, app_version).await?;
        let mut subscription = open_handshaken(socket, app_version).await?;
        subscription
            .write_json_line(&Command::ClipboardSubscribe)
            .await?;
        let ack = tokio::time::timeout(COMMAND_TIMEOUT, read_reply(&mut subscription))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "subscribe ack timed out"))??;
        if !ack.ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("clipboard subscription rejected: {}", ack.message),
            ));
        }
        let (events_tx, events_rx) = broadcast::channel(EVENT_CAPACITY);
        let task = spawn_subscription(subscription, events_tx.clone());
        Ok(Self {
            inner: Arc::new(ClientInner {
                socket: socket.to_path_buf(),
                app_version: app_version.to_owned(),
                command: tokio::sync::Mutex::new(Some(command)),
                events_tx,
                initial_events: Mutex::new(Some(events_rx)),
                subscription: Mutex::new(Some(task)),
                status_tasks: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Open a status subscription and return its initial snapshot plus a
    /// receiver for future snapshots. Only clipboard workers need this.
    pub async fn subscribe_status(&self) -> io::Result<(Status, broadcast::Receiver<Status>)> {
        let mut client = open_handshaken(&self.inner.socket, &self.inner.app_version).await?;
        client.write_json_line(&Command::StatusSubscribe).await?;
        let ack = tokio::time::timeout(COMMAND_TIMEOUT, read_reply(&mut client))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "status subscribe timed out"))??;
        if !ack.ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("status subscription rejected: {}", ack.message),
            ));
        }
        let initial = ack.status.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "status ack lacks snapshot")
        })?;
        let (read, _write) = client.into_split();
        let (status_tx, receiver) = broadcast::channel(EVENT_CAPACITY);
        let task = spawn_status_subscription(read, status_tx);
        if let Ok(mut tasks) = self.inner.status_tasks.lock() {
            tasks.push(task);
        } else {
            // The mutex is only poisoned on panic; keep the task detached.
        }
        Ok((initial, receiver))
    }

    pub fn socket(&self) -> &Path {
        &self.inner.socket
    }

    /// Subscribe to daemon clipboard events. The first call returns the
    /// receiver opened before any event could be forwarded.
    pub fn subscribe(&self) -> broadcast::Receiver<ClipboardEvent> {
        if let Ok(mut initial) = self.inner.initial_events.lock()
            && let Some(receiver) = initial.take()
        {
            return receiver;
        }
        self.inner.events_tx.subscribe()
    }

    /// Send one command on the ordered persistent control connection.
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

    pub async fn announce(&self, announce: ClipboardAnnounce) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardAnnounce { announce })
            .await
    }

    pub async fn revoke(&self, revoke: ClipboardRevoke) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardRevoke { revoke })
            .await
    }

    pub async fn pending_offer(
        &self,
        pending: Option<ClipboardPendingOfferView>,
    ) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardPendingOffer { pending })
            .await
    }

    pub async fn accept_offer(&self, offer_id: Option<[u8; 16]>) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardAcceptOffer { offer_id })
            .await
    }

    pub async fn decline_offer(&self, offer_id: Option<[u8; 16]>) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardDeclineOffer { offer_id })
            .await
    }

    pub async fn transfer_progress(
        &self,
        progress: Option<ClipboardTransferView>,
    ) -> io::Result<Reply> {
        self.send_command(&Command::ClipboardTransferProgress { progress })
            .await
    }

    pub async fn cancel_transfer(&self, transfer_id: [u8; 16]) -> io::Result<Reply> {
        self.send_command(&Command::CancelTransfer { transfer_id })
            .await
    }

    pub async fn set_clipboard_mode(&self, mode: ClipboardMode) -> io::Result<Reply> {
        self.send_command(&Command::UpdateSettings {
            patch: SettingsPatch {
                clipboard_mode: Some(mode),
                ..SettingsPatch::default()
            },
        })
        .await
    }

    async fn open_bulk(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    ) -> io::Result<(ControlReadHalf, ControlWriteHalf)> {
        open_bulk_connection(
            &self.inner.socket,
            &self.inner.app_version,
            transfer_id,
            role,
            max_bytes,
        )
        .await
    }

    /// Fetch one representation from a remote peer through Lane 3.
    pub async fn fetch_lane3(
        &self,
        peer_id: PeerId,
        offer_id: [u8; 16],
        requested_mime: &str,
        max_bytes: u64,
    ) -> Result<Zeroizing<Vec<u8>>, FetchError> {
        let header = lw::ClipboardFetchHeader {
            offer_id,
            requested_mime: requested_mime.to_owned(),
            max_bytes,
            prefetch: false,
        };
        let meta = header
            .encode_meta()
            .map_err(|_| FetchError::Protocol("invalid fetch header"))?;
        let transfer_id = random_transfer_id()?;
        let (mut read, _write) = self
            .open_bulk(
                transfer_id,
                BulkStreamRole::FetchFromPeer {
                    peer_id,
                    offer_id,
                    lane: 3,
                    meta_cbor: meta,
                },
                max_bytes,
            )
            .await?;
        let exchange = async {
            let frame = read_binary_reply_frame(&mut read).await?;
            let (reply, rest) = lw::decode_clipboard_reply(&frame, &header)
                .map_err(|_| FetchError::Protocol("invalid fetch reply"))?;
            if !rest.is_empty() {
                return Err(FetchError::Protocol("trailing reply bytes"));
            }
            match reply {
                lw::ClipboardFetchReply::Rejected { code, detail } => {
                    Err(FetchError::Rejected(format!("{code:?}: {detail}")))
                }
                lw::ClipboardFetchReply::Ok { total_bytes } => {
                    if total_bytes == 0 {
                        return Err(FetchError::Protocol("empty clipboard payload"));
                    }
                    if total_bytes > max_bytes.min(lw::MAX_CLIPBOARD_STREAM_BYTES) {
                        return Err(FetchError::Protocol("payload exceeds requested limit"));
                    }
                    let total = usize::try_from(total_bytes)
                        .map_err(|_| FetchError::Protocol("payload size overflow"))?;
                    let mut data = Zeroizing::new(vec![0u8; total]);
                    read.read_exact(data.as_mut_slice()).await?;
                    let mut digest = [0u8; 32];
                    read.read_exact(&mut digest).await?;
                    let mut hasher = lw::StreamHasher::new(total_bytes);
                    hasher
                        .update(data.as_slice())
                        .map_err(|_| FetchError::Protocol("invalid payload"))?;
                    hasher
                        .verify(&digest)
                        .map_err(|_| FetchError::Protocol("payload digest mismatch"))?;
                    Ok(data)
                }
            }
        };
        match tokio::time::timeout(BULK_IO_TIMEOUT, exchange).await {
            Ok(result) => result,
            Err(_) => Err(FetchError::Protocol("bulk fetch timed out")),
        }
    }

    /// Open a Lane 4 bulk fetch and consume its reply header. The returned
    /// stream yields one manifest frame or a sequence of file-range chunks.
    pub async fn open_lane4_fetch(
        &self,
        peer_id: PeerId,
        offer_id: [u8; 16],
        transfer_id: [u8; 16],
        mode: lw::BulkFetchMode,
        max_bytes: u64,
    ) -> Result<Lane4Fetch, FetchError> {
        open_lane4_fetch_with(self, peer_id, offer_id, transfer_id, mode, max_bytes).await
    }

    /// Open the IPC side of an inbound Lane 4 serve response for a local file
    /// offer. The caller writes the encoded reply frame followed by manifest
    /// or chunk frames and flushes before closing.
    pub async fn open_lane4_serve(
        &self,
        transfer_id: [u8; 16],
        offer_id: [u8; 16],
        max_bytes: u64,
    ) -> io::Result<(ControlReadHalf, ControlWriteHalf)> {
        self.open_bulk(
            transfer_id,
            BulkStreamRole::ServeOffer { offer_id },
            max_bytes,
        )
        .await
    }

    /// Serve one inbound Lane 3 request from an in-memory payload. The reply
    /// bytes are validated and encoded before touching the upgraded stream.
    pub async fn serve_lane3(
        &self,
        transfer_id: [u8; 16],
        offer_id: [u8; 16],
        meta_cbor: Vec<u8>,
        payload: ServePayload,
    ) -> io::Result<()> {
        let header = lw::ClipboardFetchHeader::decode_meta(&meta_cbor)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid fetch metadata"))?;
        if header.offer_id != offer_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fetch offer id mismatch",
            ));
        }
        let (reply, body): (lw::ClipboardFetchReply, Zeroizing<Vec<u8>>) = match payload {
            ServePayload::Rejected { code, detail } => (
                lw::ClipboardFetchReply::Rejected { code, detail },
                Zeroizing::new(Vec::new()),
            ),
            ServePayload::Ok(data) => {
                if data.is_empty() {
                    (
                        lw::ClipboardFetchReply::Rejected {
                            code: lw::ClipboardRejectCode::FormatUnavailable,
                            detail: "empty clipboard payload".to_owned(),
                        },
                        Zeroizing::new(Vec::new()),
                    )
                } else if u64::try_from(data.len()).unwrap_or(u64::MAX) > header.max_bytes {
                    (
                        lw::ClipboardFetchReply::Rejected {
                            code: lw::ClipboardRejectCode::TooLarge,
                            detail: "clipboard payload exceeds request limit".to_owned(),
                        },
                        Zeroizing::new(Vec::new()),
                    )
                } else {
                    let total_bytes = u64::try_from(data.len()).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "clipboard payload too large")
                    })?;
                    (
                        lw::ClipboardFetchReply::Ok { total_bytes },
                        Zeroizing::new(data),
                    )
                }
            }
        };
        let frame = lw::encode_clipboard_reply(&reply, &header)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot encode fetch reply"))?;
        let (read, mut write) = self
            .open_bulk(transfer_id, BulkStreamRole::ServeOffer { offer_id }, 0)
            .await?;
        let _ = read;
        let exchange = async {
            write.write_all(&frame).await?;
            if let lw::ClipboardFetchReply::Ok { .. } = reply {
                write.write_all(body.as_slice()).await?;
                let digest = lw::blake3_digest(body.as_slice());
                write.write_all(&digest).await?;
            }
            write.flush().await?;
            Ok::<(), io::Error>(())
        };
        match tokio::time::timeout(BULK_IO_TIMEOUT, exchange).await {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bulk serve timed out",
            )),
        }
    }
}

impl BulkStreamClient for ClipboardClient {
    async fn open_bulk_stream(
        &self,
        transfer_id: [u8; 16],
        role: BulkStreamRole,
        max_bytes: u64,
    ) -> io::Result<(ControlReadHalf, ControlWriteHalf)> {
        self.open_bulk(transfer_id, role, max_bytes).await
    }
}

pub(crate) async fn open_lane4_fetch_with<C: BulkStreamClient + ?Sized>(
    client: &C,
    peer_id: PeerId,
    offer_id: [u8; 16],
    transfer_id: [u8; 16],
    mode: lw::BulkFetchMode,
    max_bytes: u64,
) -> Result<Lane4Fetch, FetchError> {
    let header = lw::BulkFetchHeader { offer_id, mode };
    let meta = header
        .encode_meta()
        .map_err(|_| FetchError::Protocol("invalid bulk fetch header"))?;
    let (mut read, _write) = client
        .open_bulk_stream(
            transfer_id,
            BulkStreamRole::FetchFromPeer {
                peer_id,
                offer_id,
                lane: 4,
                meta_cbor: meta,
            },
            max_bytes,
        )
        .await?;
    let frame = tokio::time::timeout(BULK_IO_TIMEOUT, read_binary_reply_frame(&mut read))
        .await
        .map_err(|_| FetchError::Protocol("bulk fetch reply timed out"))??;
    let (reply, rest) = lw::decode_bulk_reply(&frame, &header)
        .map_err(|_| FetchError::Protocol("invalid bulk fetch reply"))?;
    if !rest.is_empty() {
        return Err(FetchError::Protocol("trailing bulk reply bytes"));
    }
    let total_bytes = match reply {
        lw::BulkFetchReply::Rejected { code, detail } => {
            return Err(FetchError::Rejected(format!("{code:?}: {detail}")));
        }
        lw::BulkFetchReply::Ok { total_bytes } => total_bytes,
    };
    match mode {
        lw::BulkFetchMode::ManifestOnly => {
            if total_bytes == 0 {
                return Err(FetchError::Protocol("empty manifest"));
            }
            if total_bytes > u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES) {
                return Err(FetchError::Protocol("manifest exceeds limit"));
            }
            if max_bytes != 0 && total_bytes > max_bytes {
                return Err(FetchError::Protocol("manifest exceeds requested limit"));
            }
        }
        lw::BulkFetchMode::FileRange { start_offset, .. } => {
            let remaining = total_bytes
                .checked_sub(start_offset)
                .ok_or(FetchError::Protocol("file size is below start offset"))?;
            if max_bytes != 0 && remaining > max_bytes {
                return Err(FetchError::Protocol("file range exceeds requested limit"));
            }
        }
    }
    Ok(Lane4Fetch {
        read,
        header,
        total_bytes,
    })
}

/// Lane 4 response stream after the reply header has been validated.
pub struct Lane4Fetch {
    read: ControlReadHalf,
    header: lw::BulkFetchHeader,
    total_bytes: u64,
}

impl Lane4Fetch {
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn header(&self) -> lw::BulkFetchHeader {
        self.header
    }

    async fn read_exact(&mut self, buffer: &mut [u8]) -> Result<(), FetchError> {
        tokio::time::timeout(BULK_IO_TIMEOUT, self.read.read_exact(buffer))
            .await
            .map_err(|_| FetchError::Protocol("bulk stream read timed out"))??;
        Ok(())
    }

    /// Decode the single manifest frame of a `ManifestOnly` stream.
    pub async fn read_manifest(&mut self) -> Result<lw::BulkManifest, FetchError> {
        if self.header.mode != lw::BulkFetchMode::ManifestOnly {
            return Err(FetchError::Protocol("stream is not a manifest fetch"));
        }
        let mut head = [0u8; 9];
        self.read_exact(&mut head).await?;
        let flags = *head
            .first()
            .ok_or(FetchError::Protocol("missing manifest flags"))?;
        if flags & !0x01 != 0 {
            return Err(FetchError::Protocol("unknown manifest flags"));
        }
        let uncompressed_len = read_be_u32(&head, 1)?;
        let payload_len = read_be_u32(&head, 5)?;
        if uncompressed_len == 0
            || uncompressed_len > lw::MAX_MANIFEST_UNCOMPRESSED_BYTES
            || payload_len == 0
            || payload_len > lw::MAX_MANIFEST_COMPRESSED_BYTES
        {
            return Err(FetchError::Protocol("manifest header out of range"));
        }
        if u64::from(uncompressed_len) != self.total_bytes {
            return Err(FetchError::Protocol("manifest length mismatch"));
        }
        let payload_len = usize::try_from(payload_len)
            .map_err(|_| FetchError::Protocol("manifest length overflow"))?;
        let total_len = 9usize
            .checked_add(payload_len)
            .and_then(|value| value.checked_add(32))
            .ok_or(FetchError::Protocol("manifest length overflow"))?;
        let mut frame = vec![0u8; total_len];
        let head_slot = frame
            .get_mut(..9)
            .ok_or(FetchError::Protocol("manifest frame overflow"))?;
        head_slot.copy_from_slice(&head);
        let body = frame
            .get_mut(9..)
            .ok_or(FetchError::Protocol("manifest frame overflow"))?;
        self.read_exact(body).await?;
        let (manifest, _) = lw::decode_manifest_only(&frame)
            .map_err(|_| FetchError::Protocol("invalid manifest"))?;
        if manifest.offer_id != self.header.offer_id {
            return Err(FetchError::Protocol("manifest offer mismatch"));
        }
        Ok(manifest)
    }

    /// Decode the next file-range chunk. The final chunk carries the whole
    /// file digest; callers must stop after receiving it.
    pub async fn read_chunk(&mut self) -> Result<lw::FileRangeChunk, FetchError> {
        if !matches!(self.header.mode, lw::BulkFetchMode::FileRange { .. }) {
            return Err(FetchError::Protocol("stream is not a file range fetch"));
        }
        let mut head = [0u8; 9];
        self.read_exact(&mut head).await?;
        let payload_len = read_be_u32(&head, 0)?;
        let flags = *head
            .get(4)
            .ok_or(FetchError::Protocol("missing chunk flags"))?;
        if flags & !0x03 != 0 {
            return Err(FetchError::Protocol("unknown chunk flags"));
        }
        let uncompressed_len = read_be_u32(&head, 5)?;
        if payload_len > lw::MAX_FILE_CHUNK_BYTES || uncompressed_len > lw::MAX_FILE_CHUNK_BYTES {
            return Err(FetchError::Protocol("chunk exceeds limit"));
        }
        let final_chunk = flags & 0x02 != 0;
        let payload_len = usize::try_from(payload_len)
            .map_err(|_| FetchError::Protocol("chunk length overflow"))?;
        let total_len = 9usize
            .checked_add(payload_len)
            .and_then(|value| value.checked_add(if final_chunk { 32 } else { 0 }))
            .ok_or(FetchError::Protocol("chunk length overflow"))?;
        let mut frame = vec![0u8; total_len];
        let head_slot = frame
            .get_mut(..9)
            .ok_or(FetchError::Protocol("chunk frame overflow"))?;
        head_slot.copy_from_slice(&head);
        let body = frame
            .get_mut(9..)
            .ok_or(FetchError::Protocol("chunk frame overflow"))?;
        self.read_exact(body).await?;
        lw::decode_file_range_chunk(&frame)
            .map_err(|_| FetchError::Protocol("invalid file range chunk"))
    }
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32, FetchError> {
    let end = offset
        .checked_add(4)
        .ok_or(FetchError::Protocol("integer offset overflow"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or(FetchError::Protocol("truncated integer"))?;
    let array: [u8; 4] = slice
        .try_into()
        .map_err(|_| FetchError::Protocol("truncated integer"))?;
    Ok(u32::from_be_bytes(array))
}

async fn read_binary_reply_frame(read: &mut ControlReadHalf) -> Result<Vec<u8>, FetchError> {
    let mut length_bytes = [0u8; 2];
    read.read_exact(&mut length_bytes).await?;
    let length = usize::from(u16::from_be_bytes(length_bytes));
    if length == 0 || length > lw::MAX_REPLY_HEADER_BYTES {
        return Err(FetchError::Protocol("invalid reply frame length"));
    }
    let mut frame = vec![0u8; length + 2];
    if let Some(prefix) = frame.get_mut(..2) {
        prefix.copy_from_slice(&length_bytes);
    }
    let body = frame
        .get_mut(2..)
        .ok_or(FetchError::Protocol("reply frame allocation failed"))?;
    read.read_exact(body).await?;
    Ok(frame)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use limina_ipc::{Command, ControlConnection, Reply};
    use limina_proto::{CLIPBOARD_HAS_TEXT, ClipboardAnnounce, ClipboardMode, PeerId};
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;

    async fn read_command(connection: &mut ControlConnection) -> Option<Command> {
        let mut line = String::new();
        match connection.read_line(&mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => serde_json::from_str(line.trim()).ok(),
        }
    }

    async fn accept_hello(
        listener: &mut limina_ipc::ControlListener,
    ) -> io::Result<ControlConnection> {
        let mut connection = listener.accept().await?;
        match read_command(&mut connection).await {
            Some(Command::Hello { .. }) => {
                connection
                    .write_json_line(&Reply::ok("hello", None))
                    .await?;
                Ok(connection)
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "missing hello")),
        }
    }

    struct FakeDaemon {
        _dir: TempDir,
        path: PathBuf,
        listener: limina_ipc::ControlListener,
    }

    async fn fake_daemon() -> FakeDaemon {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("control.sock");
        let listener = limina_ipc::bind(&path).await.expect("bind control");
        FakeDaemon {
            _dir: dir,
            path,
            listener,
        }
    }

    #[tokio::test]
    async fn connect_subscribes_and_announce_uses_single_ordered_channel() {
        let mut daemon = fake_daemon().await;
        let (command_seen_tx, mut command_seen_rx) = mpsc::channel(2);
        let server = tokio::spawn(async move {
            let mut command = accept_hello(&mut daemon.listener)
                .await
                .expect("command hello");
            let mut subscription = accept_hello(&mut daemon.listener)
                .await
                .expect("subscription hello");
            match read_command(&mut subscription).await {
                Some(Command::ClipboardSubscribe) => subscription
                    .write_json_line(&Reply::ok("clipboard subscribed", None))
                    .await
                    .expect("ack"),
                _ => panic!("missing subscribe"),
            }
            for _ in 0..2 {
                match read_command(&mut command).await {
                    Some(Command::ClipboardAnnounce { announce }) => {
                        command_seen_tx
                            .send(announce)
                            .await
                            .expect("record announce");
                        command
                            .write_json_line(&Reply::ok("clipboard announced", None))
                            .await
                            .expect("announce reply");
                    }
                    _ => panic!("missing announce"),
                }
            }
            subscription
                .write_json_line(&ClipboardEvent::Shutdown)
                .await
                .expect("shutdown event");
        });
        let client = ClipboardClient::connect(&daemon.path, "test")
            .await
            .expect("connect");
        let mut events = client.subscribe();
        for seq in 1..=2u8 {
            let reply = client
                .announce(ClipboardAnnounce {
                    offer_id: [seq; 16],
                    origin: PeerId([9; 16]),
                    seq: u64::from(seq),
                    content_hash: [seq; 32],
                    total_bytes: 3,
                    kind_flags: CLIPBOARD_HAS_TEXT,
                    formats: vec!["text/plain;charset=utf-8".to_owned()],
                    file_summary: None,
                })
                .await
                .expect("announce");
            assert!(reply.ok);
        }
        assert_eq!(command_seen_rx.recv().await.expect("first").seq, 1);
        assert_eq!(command_seen_rx.recv().await.expect("second").seq, 2);
        let event = events.recv().await.expect("shutdown event");
        assert!(matches!(event, ClipboardEvent::Shutdown));
        server.await.expect("server");
        assert_eq!(ClipboardMode::All, ClipboardMode::All);
    }

    #[tokio::test]
    async fn lane4_fetch_decodes_manifest_and_file_range_chunks() {
        let mut daemon = fake_daemon().await;
        let offer_id = [9u8; 16];
        let manifest = lw::BulkManifest {
            offer_id,
            entries: vec![lw::BulkEntry {
                rel_path: "a.txt".to_owned(),
                entry_kind: lw::BulkEntryKind::File,
                size: 5,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        let encoded_manifest = lw::encode_manifest_only(&manifest, false).expect("encode manifest");
        let manifest_len = u64::from(encoded_manifest.uncompressed_len);
        let manifest_bytes = encoded_manifest.bytes;
        let chunk =
            lw::FileRangeChunk::from_data(b"hello", true, Some(lw::blake3_digest(b"hello")), false)
                .expect("chunk");
        let chunk_bytes = lw::encode_file_range_chunk(&chunk).expect("encode chunk");
        let server = tokio::spawn(async move {
            let _command = accept_hello(&mut daemon.listener).await.expect("command");
            let mut subscription = accept_hello(&mut daemon.listener)
                .await
                .expect("subscription");
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("clipboard subscribed", None))
                .await
                .expect("subscribe ack");
            for request in 0..2u8 {
                let mut bulk = accept_hello(&mut daemon.listener)
                    .await
                    .expect("bulk hello");
                let Command::OpenBulkStream {
                    role:
                        BulkStreamRole::FetchFromPeer {
                            lane: 4, meta_cbor, ..
                        },
                    ..
                } = read_command(&mut bulk).await.expect("open bulk")
                else {
                    panic!("unexpected command");
                };
                let header = lw::BulkFetchHeader::decode_meta(&meta_cbor).expect("header");
                bulk.write_json_line(&Reply::ok("bulk stream ready", None))
                    .await
                    .expect("bulk ack");
                let (mut read, mut write) = bulk.into_split();
                let _ = &mut read;
                if request == 0 {
                    let reply = lw::encode_bulk_reply(
                        &lw::BulkFetchReply::Ok {
                            total_bytes: manifest_len,
                        },
                        &header,
                    )
                    .expect("manifest reply");
                    write.write_all(&reply).await.expect("reply write");
                    write
                        .write_all(&manifest_bytes)
                        .await
                        .expect("manifest write");
                } else {
                    let reply =
                        lw::encode_bulk_reply(&lw::BulkFetchReply::Ok { total_bytes: 5 }, &header)
                            .expect("range reply");
                    write.write_all(&reply).await.expect("reply write");
                    write.write_all(&chunk_bytes).await.expect("chunk write");
                }
                write.flush().await.expect("flush");
            }
        });
        let client = ClipboardClient::connect(&daemon.path, "test")
            .await
            .expect("connect");
        let mut manifest_fetch = client
            .open_lane4_fetch(
                PeerId([6u8; 16]),
                offer_id,
                [1u8; 16],
                lw::BulkFetchMode::ManifestOnly,
                u64::from(lw::MAX_MANIFEST_UNCOMPRESSED_BYTES),
            )
            .await
            .expect("open manifest");
        assert_eq!(
            manifest_fetch.read_manifest().await.expect("manifest"),
            manifest
        );
        let mut range_fetch = client
            .open_lane4_fetch(
                PeerId([6u8; 16]),
                offer_id,
                [2u8; 16],
                lw::BulkFetchMode::FileRange {
                    file_index: 0,
                    start_offset: 0,
                },
                1024,
            )
            .await
            .expect("open range");
        let decoded = range_fetch.read_chunk().await.expect("chunk");
        assert!(decoded.final_chunk);
        assert_eq!(decoded.decoded_payload().expect("payload"), b"hello");
        server.await.expect("server");
    }

    #[tokio::test]
    async fn fetch_lane3_reads_reply_body_and_digest() {
        let mut daemon = fake_daemon().await;
        let payload = b"copy value".to_vec();
        let expected_payload = payload.clone();
        let offer_id = [5u8; 16];
        let peer = PeerId([6u8; 16]);
        let server = tokio::spawn(async move {
            let _command = accept_hello(&mut daemon.listener).await.expect("command");
            let mut subscription = accept_hello(&mut daemon.listener)
                .await
                .expect("subscription");
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("clipboard subscribed", None))
                .await
                .expect("subscribe ack");
            let mut bulk = accept_hello(&mut daemon.listener)
                .await
                .expect("bulk hello");
            let command = read_command(&mut bulk).await.expect("open bulk");
            let Command::OpenBulkStream {
                role:
                    BulkStreamRole::FetchFromPeer {
                        lane: 3, meta_cbor, ..
                    },
                max_bytes,
                ..
            } = command
            else {
                panic!("unexpected command");
            };
            let header = lw::ClipboardFetchHeader::decode_meta(&meta_cbor).expect("header");
            assert_eq!(max_bytes, 1024);
            bulk.write_json_line(&Reply::ok("bulk stream ready", None))
                .await
                .expect("bulk ack");
            let (mut read, mut write) = bulk.into_split();
            let _ = &mut read;
            let frame = lw::encode_clipboard_reply(
                &lw::ClipboardFetchReply::Ok {
                    total_bytes: expected_payload.len() as u64,
                },
                &header,
            )
            .expect("frame");
            write.write_all(&frame).await.expect("frame write");
            write
                .write_all(&expected_payload)
                .await
                .expect("body write");
            write
                .write_all(&lw::blake3_digest(&expected_payload))
                .await
                .expect("digest write");
            write.flush().await.expect("flush");
        });
        let client = ClipboardClient::connect(&daemon.path, "test")
            .await
            .expect("connect");
        let data = client
            .fetch_lane3(peer, offer_id, "text/plain;charset=utf-8", 1024)
            .await
            .expect("fetch");
        assert_eq!(data.as_slice(), payload.as_slice());
        server.await.expect("server");
        let _ = expected_payload;
    }

    #[tokio::test]
    async fn serve_lane3_writes_memory_bytes_without_empty_payload() {
        let mut daemon = fake_daemon().await;
        let offer_id = [8u8; 16];
        let transfer_id = [7u8; 16];
        let header = lw::ClipboardFetchHeader {
            offer_id,
            requested_mime: "text/plain;charset=utf-8".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let _command = accept_hello(&mut daemon.listener).await.expect("command");
            let mut subscription = accept_hello(&mut daemon.listener)
                .await
                .expect("subscription");
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("clipboard subscribed", None))
                .await
                .expect("subscribe ack");
            let mut bulk = accept_hello(&mut daemon.listener)
                .await
                .expect("bulk hello");
            let command = read_command(&mut bulk).await.expect("open bulk");
            assert!(matches!(
                command,
                Command::OpenBulkStream {
                    transfer_id: got,
                    role: BulkStreamRole::ServeOffer { offer_id: got_offer },
                    ..
                } if got == transfer_id && got_offer == offer_id
            ));
            bulk.write_json_line(&Reply::ok("bulk stream ready", None))
                .await
                .expect("bulk ack");
            let (mut read, _write) = bulk.into_split();
            let frame = read_binary_reply_frame(&mut read)
                .await
                .expect("reply frame");
            let (reply, _) = lw::decode_clipboard_reply(&frame, &header).expect("reply");
            assert_eq!(
                reply,
                lw::ClipboardFetchReply::Ok {
                    total_bytes: "serve me".len() as u64
                }
            );
            let mut body = vec![0u8; "serve me".len()];
            read.read_exact(&mut body).await.expect("body");
            let mut digest = [0u8; 32];
            read.read_exact(&mut digest).await.expect("digest");
            assert_eq!(body, b"serve me");
            assert_eq!(digest, lw::blake3_digest(b"serve me"));
            done_tx.send(()).expect("done");
        });
        let client = ClipboardClient::connect(&daemon.path, "test")
            .await
            .expect("connect");
        client
            .serve_lane3(
                transfer_id,
                offer_id,
                meta,
                ServePayload::Ok(b"serve me".to_vec()),
            )
            .await
            .expect("serve");
        done_rx.await.expect("server done");
        server.await.expect("server");
    }

    #[tokio::test]
    async fn serve_lane3_rejects_empty_payload_without_ok() {
        let mut daemon = fake_daemon().await;
        let offer_id = [8u8; 16];
        let header = lw::ClipboardFetchHeader {
            offer_id,
            requested_mime: "text/plain;charset=utf-8".to_owned(),
            max_bytes: 1024,
            prefetch: false,
        };
        let meta = header.encode_meta().expect("meta");
        let server = tokio::spawn(async move {
            let _command = accept_hello(&mut daemon.listener).await.expect("command");
            let mut subscription = accept_hello(&mut daemon.listener)
                .await
                .expect("subscription");
            assert!(matches!(
                read_command(&mut subscription).await,
                Some(Command::ClipboardSubscribe)
            ));
            subscription
                .write_json_line(&Reply::ok("clipboard subscribed", None))
                .await
                .expect("subscribe ack");
            let mut bulk = accept_hello(&mut daemon.listener)
                .await
                .expect("bulk hello");
            let _ = read_command(&mut bulk).await.expect("open bulk");
            bulk.write_json_line(&Reply::ok("bulk stream ready", None))
                .await
                .expect("bulk ack");
            let (mut read, _write) = bulk.into_split();
            let frame = read_binary_reply_frame(&mut read)
                .await
                .expect("reply frame");
            let (reply, _) = lw::decode_clipboard_reply(&frame, &header).expect("reply");
            assert!(matches!(reply, lw::ClipboardFetchReply::Rejected { .. }));
        });
        let client = ClipboardClient::connect(&daemon.path, "test")
            .await
            .expect("connect");
        client
            .serve_lane3([7u8; 16], offer_id, meta, ServePayload::Ok(Vec::new()))
            .await
            .expect("serve");
        server.await.expect("server");
    }
}
