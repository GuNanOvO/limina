//! Cross-platform control transport.
//! The wire format is unchanged from the original Unix-only implementation:
//! one compact JSON object per line, terminated by `\n`. This module only
//! moves the socket plumbing out of the daemon, CLI, bridge, and agent.
//! On Unix the transport uses Tokio's [`UnixListener`]/[`UnixStream`]. On
//! Windows it uses byte-mode named pipes. The daemon control listener applies
//! a DACL that grants interactive logon SIDs client access and LocalSystem
//! instance-creation access; per-session helper pipes and per-user portable
//! daemon pipes use the current user and LocalSystem. If the security
//! descriptor cannot be built, binding fails
//! instead of falling back to an accessible default descriptor. Windows
//! clients of the service control pipe reject a daemon server that is not
//! LocalSystem; clients of a per-user pipe verify the server image instead.
//! [`UnixListener`]: tokio::net::UnixListener
//! [`UnixStream`]: tokio::net::UnixStream

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
    ReadHalf, WriteHalf,
};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::ControlListener;
#[cfg(unix)]
use unix::{BlockingStream, connect_stream};

#[cfg(any(windows, test))]
mod command_line;
#[cfg(any(windows, test))]
mod sddl;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{BlockingStream, connect_privileged_stream, connect_stream, connect_user_stream};
#[cfg(windows)]
pub use windows::{
    CLIPBOARD_WORKER_DUPLICATE_EXIT_CODE, ControlListener, HelperJob, SessionHelper,
    active_session_id, active_sessions, bind_current_user, bind_system_only, current_session_id,
    process_alive, process_is_elevated, process_is_local_system, send_clipboard_shutdown,
    session_locked, spawn_privileged_session_helper, spawn_session_helper, terminate_process,
    verify_authenticode,
};

#[cfg(not(any(unix, windows)))]
compile_error!("limina-ipc control transport supports only Unix and Windows");

/// Default Windows named-pipe name for the LocalSystem service control
/// endpoint.
pub const WINDOWS_PIPE_PATH: &str = r"\\.\pipe\limina-control";

/// Default Windows named-pipe name for a portable, per-user daemon control
/// endpoint. It lives next to [`WINDOWS_PIPE_PATH`] so the service and a
/// portable node can run at the same time without fighting over one name.
pub const WINDOWS_USER_PIPE_PATH: &str = r"\\.\pipe\limina-control-user";

/// Control pipe a Windows daemon uses for service mode (`true`) or portable
/// mode (`false`).
pub const fn windows_control_pipe_path(service: bool) -> &'static str {
    if service {
        WINDOWS_PIPE_PATH
    } else {
        WINDOWS_USER_PIPE_PATH
    }
}

/// Named pipe for a portable node's self-launched input helper. The node PID
/// keeps concurrent/restarted nodes from sharing a helper endpoint.
pub fn portable_helper_pipe_path(pid: u32) -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\limina-helper-user-{pid}"))
}

/// Timeout used by [`BlockingControlClient::connect`] when the caller does
/// not pick one. Individual reads and writes are bounded by the same value.
pub const DEFAULT_BLOCKING_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum bytes accepted for one control-protocol request or reply line,
/// including its trailing newline.
pub const MAX_CONTROL_LINE_BYTES: usize = 512 * 1024;

/// Outcome of a bounded line read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedLine {
    /// The peer closed the stream before the next line began.
    Eof,
    /// One complete line (or an EOF-terminated partial line) was appended.
    Line(usize),
    /// The next line would exceed the caller's byte limit.
    TooLarge,
}

/// Read one newline-terminated line without ever buffering more than
/// `limit` bytes. The bytes are appended to `line`, matching
/// `AsyncBufReadExt::read_line` for callers that reuse their buffer.
pub async fn read_bounded_line<R>(
    reader: &mut R,
    line: &mut String,
    limit: usize,
) -> io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    let mut appended = 0usize;
    let mut pending = [0u8; 4];
    let mut pending_len = 0usize;
    let mut needed = 0usize;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if pending_len != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete UTF-8 line",
                ));
            }
            return Ok(if appended == 0 {
                BoundedLine::Eof
            } else {
                BoundedLine::Line(appended)
            });
        }

        if pending_len > 0 {
            let take = (needed - pending_len).min(available.len());
            if appended.saturating_add(take) > limit {
                return Ok(BoundedLine::TooLarge);
            }
            pending[pending_len..pending_len + take].copy_from_slice(&available[..take]);
            pending_len += take;
            reader.consume(take);
            appended += take;
            if pending_len == needed {
                let text = std::str::from_utf8(&pending[..needed])
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                line.push_str(text);
                pending_len = 0;
                needed = 0;
            }
            continue;
        }

        let newline = available.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if appended.saturating_add(take) > limit {
            return Ok(BoundedLine::TooLarge);
        }
        let chunk = &available[..take];
        match std::str::from_utf8(chunk) {
            Ok(text) => {
                line.push_str(text);
                reader.consume(take);
                appended += take;
                if newline.is_some() {
                    return Ok(BoundedLine::Line(appended));
                }
            }
            Err(err) if err.error_len().is_none() && newline.is_none() => {
                let valid = err.valid_up_to();
                let tail = &chunk[valid..];
                if tail.len() >= 4 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                }
                let prefix = std::str::from_utf8(&chunk[..valid])
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                line.push_str(prefix);
                pending[..tail.len()].copy_from_slice(tail);
                pending_len = tail.len();
                let expected = match pending[0] {
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF4 => 4,
                    _ => 0,
                };
                if expected <= pending_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid UTF-8 line",
                    ));
                }
                needed = expected;
                reader.consume(take);
                appended += take;
            }
            Err(err) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, err));
            }
        }
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

type BoxStream = Box<dyn AsyncStream>;

/// Best-effort identity of the process on the other end of a control
/// connection.
/// The daemon allowlists peer executables, so consumers must fail closed when
/// the fields they need are [`None`]. On Unix `uid`, `pid`, and (on Linux) the
/// canonical `/proc/<pid>/exe` path are reported. On Windows `pid` comes from
/// `GetNamedPipeClientProcessId` and `exe` from `QueryFullProcessImageNameW`,
/// canonicalized so it compares directly with a `std::fs::canonicalize`d
/// allowlist; Windows has no Unix uid, so `uid` is always [`None`] there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerIdentity {
    pub pid: Option<u32>,
    pub uid: Option<u32>,
    pub exe: Option<PathBuf>,
    pub session_id: Option<u32>,
}

impl PeerIdentity {
    /// Whether the process id and executable path required by an executable
    /// allowlist are both present.
    pub fn has_process_identity(&self) -> bool {
        self.pid.is_some() && self.exe.is_some()
    }
}

/// Create a control endpoint at `path`.
/// On Unix this binds a Unix-domain socket; callers keep their existing stale
/// socket cleanup and permission policy. On Windows `path` must be a named
/// pipe path such as [`WINDOWS_PIPE_PATH`].
pub async fn bind(path: &Path) -> io::Result<ControlListener> {
    ControlListener::bind(path).await
}

/// Connect to the control endpoint at `path`.
pub async fn connect(path: &Path) -> io::Result<ControlClient> {
    let stream = connect_stream(path).await?;
    Ok(ControlClient::new(stream))
}

/// Connect to a per-user pipe (a session helper or portable node) and verify
/// its server executable and, when supplied, its Windows session. Unlike the
/// service control pipe the server is intentionally not LocalSystem.
#[cfg(windows)]
pub async fn connect_user(
    path: &Path,
    expected_exe: &Path,
    expected_session: Option<u32>,
) -> io::Result<ControlClient> {
    let stream = connect_user_stream(path, expected_exe, expected_session).await?;
    Ok(ControlClient::new(stream))
}

/// Connect to a privileged helper pipe, verifying LocalSystem identity,
/// session, expected helper image, and (when requested) its signature.
#[cfg(windows)]
pub async fn connect_privileged(
    path: &Path,
    expected_exe: &Path,
    expected_session: Option<u32>,
    require_signature: bool,
) -> io::Result<ControlClient> {
    let stream =
        connect_privileged_stream(path, expected_exe, expected_session, require_signature).await?;
    Ok(ControlClient::new(stream))
}

/// One line-oriented control connection accepted by [`ControlListener`].
/// Reads and writes are sequential through `&mut self` (request/reply use).
/// For simultaneous reading and writing, such as the daemon's clipboard
/// subscription stream, call [`ControlConnection::into_split`].
pub struct ControlConnection {
    read: ControlReadHalf,
    write: ControlWriteHalf,
    peer: PeerIdentity,
}

impl ControlConnection {
    fn new(stream: BoxStream, peer: PeerIdentity) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            read: ControlReadHalf {
                inner: BufReader::new(read),
                peer: Some(peer.clone()),
            },
            write: ControlWriteHalf { inner: write },
            peer,
        }
    }

    /// Identity of the connecting process, captured when the connection was
    /// accepted.
    pub fn peer_identity(&self) -> &PeerIdentity {
        &self.peer
    }

    /// Read one `\n`-terminated line into `line`, returning the number of
    /// bytes appended. `Ok(0)` means the peer closed the connection.
    pub async fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        self.read.read_line(line).await
    }

    /// Read one line with an explicit byte cap, preserving the distinction
    /// between EOF and an oversized line.
    pub async fn read_line_limited(
        &mut self,
        line: &mut String,
        limit: usize,
    ) -> io::Result<BoundedLine> {
        self.read.read_line_limited(line, limit).await
    }

    /// Write one line. A trailing `\n` is appended when `line` does not
    /// already end with one, then the stream is flushed.
    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.write.write_line(line).await
    }

    /// Serialize `value` as compact JSON and write it followed by `\n`.
    pub async fn write_json_line<T>(&mut self, value: &T) -> io::Result<()>
    where
        T: Serialize + ?Sized,
    {
        self.write.write_json_line(value).await
    }

    /// Split the connection into independently driveable read and write
    /// halves. The read half keeps the peer identity.
    pub fn into_split(self) -> (ControlReadHalf, ControlWriteHalf) {
        (self.read, self.write)
    }
}

/// One line-oriented control connection opened by [`connect`].
pub struct ControlClient {
    read: ControlReadHalf,
    write: ControlWriteHalf,
}

impl ControlClient {
    fn new(stream: BoxStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            read: ControlReadHalf {
                inner: BufReader::new(read),
                peer: None,
            },
            write: ControlWriteHalf { inner: write },
        }
    }

    /// Read one `\n`-terminated line into `line`, returning the number of
    /// bytes appended. `Ok(0)` means the daemon closed the connection.
    pub async fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        self.read.read_line(line).await
    }

    /// Read one line with an explicit byte cap, preserving the distinction
    /// between EOF and an oversized line.
    pub async fn read_line_limited(
        &mut self,
        line: &mut String,
        limit: usize,
    ) -> io::Result<BoundedLine> {
        self.read.read_line_limited(line, limit).await
    }

    /// Write one line. A trailing `\n` is appended when `line` does not
    /// already end with one, then the stream is flushed.
    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.write.write_line(line).await
    }

    /// Serialize `value` as compact JSON and write it followed by `\n`.
    pub async fn write_json_line<T>(&mut self, value: &T) -> io::Result<()>
    where
        T: Serialize + ?Sized,
    {
        self.write.write_json_line(value).await
    }

    /// Send the mandatory IPC version greeting and parse the daemon reply.
    pub async fn handshake(&mut self, app_version: &str) -> io::Result<crate::Reply> {
        self.write_json_line(&crate::hello_command(app_version))
            .await?;
        let mut line = String::new();
        if self.read_line(&mut line).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed the control socket during handshake",
            ));
        }
        serde_json::from_str::<crate::Reply>(line.trim()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid handshake reply: {err}"),
            )
        })
    }

    /// Split the client into independently driveable read and write halves.
    pub fn into_split(self) -> (ControlReadHalf, ControlWriteHalf) {
        (self.read, self.write)
    }
}

/// Read half of a control connection, optionally carrying the accepted
/// peer's identity.
pub struct ControlReadHalf {
    inner: BufReader<ReadHalf<BoxStream>>,
    peer: Option<PeerIdentity>,
}

impl ControlReadHalf {
    /// Read one `\n`-terminated line into `line`, returning the number of
    /// bytes appended. `Ok(0)` means the peer closed the connection.
    pub async fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        match self.read_line_limited(line, MAX_CONTROL_LINE_BYTES).await? {
            BoundedLine::Eof => Ok(0),
            BoundedLine::Line(bytes) => Ok(bytes),
            BoundedLine::TooLarge => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control line too large",
            )),
        }
    }

    /// Read one line with an explicit byte cap, preserving the distinction
    /// between EOF and an oversized line.
    pub async fn read_line_limited(
        &mut self,
        line: &mut String,
        limit: usize,
    ) -> io::Result<BoundedLine> {
        read_bounded_line(&mut self.inner, line, limit).await
    }

    /// Peer identity when this half came from [`ControlConnection`].
    pub fn peer_identity(&self) -> Option<&PeerIdentity> {
        self.peer.as_ref()
    }
}

impl AsyncRead for ControlReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buffer)
    }
}

impl AsyncBufRead for ControlReadHalf {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        Pin::new(&mut self.get_mut().inner).poll_fill_buf(cx)
    }

    fn consume(self: Pin<&mut Self>, amount: usize) {
        Pin::new(&mut self.get_mut().inner).consume(amount);
    }
}

/// Write half of a control connection.
pub struct ControlWriteHalf {
    inner: WriteHalf<BoxStream>,
}

impl AsyncWrite for ControlWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buffer)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl ControlWriteHalf {
    /// Write one line. A trailing `\n` is appended when `line` does not
    /// already end with one, then the stream is flushed.
    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.inner.write_all(line.as_bytes()).await?;
        if !line.ends_with('\n') {
            self.inner.write_all(b"\n").await?;
        }
        self.inner.flush().await
    }

    /// Serialize `value` as compact JSON and write it followed by `\n`.
    pub async fn write_json_line<T>(&mut self, value: &T) -> io::Result<()>
    where
        T: Serialize + ?Sized,
    {
        let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
        line.push(b'\n');
        self.inner.write_all(&line).await?;
        self.inner.flush().await
    }

    /// Close the write direction.
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.inner.shutdown().await
    }
}

/// Bounded, blocking client for the CLI and session bridge.
/// Every connect, read, and write is bounded by the client timeout, so a
/// stopped daemon can never stall the caller forever. The default timeout is
/// [`DEFAULT_BLOCKING_TIMEOUT`].
pub struct BlockingControlClient {
    stream: BlockingStream,
    buffer: Vec<u8>,
    eof: bool,
}

impl BlockingControlClient {
    /// Connect with [`DEFAULT_BLOCKING_TIMEOUT`].
    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::connect_with_timeout(path, DEFAULT_BLOCKING_TIMEOUT)
    }

    /// Connect with an explicit operation timeout. A zero timeout is
    /// rejected.
    pub fn connect_with_timeout(path: &Path, timeout: Duration) -> io::Result<Self> {
        validate_timeout(timeout)?;
        Ok(Self::from_stream(connect_blocking_stream(path, timeout)?))
    }

    fn from_stream(stream: BlockingStream) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            eof: false,
        }
    }

    /// Connect to the Windows default control endpoint: first the verified
    /// LocalSystem service pipe, then the verified per-user portable pipe when
    /// the service pipe is unavailable.
    #[cfg(windows)]
    pub fn connect_default() -> io::Result<Self> {
        Self::connect_default_with_timeout(DEFAULT_BLOCKING_TIMEOUT)
    }

    #[cfg(windows)]
    pub fn connect_default_with_timeout(timeout: Duration) -> io::Result<Self> {
        validate_timeout(timeout)?;
        let (_, stream) = connect_default_stream_with_timeout(timeout)?;
        Ok(Self::from_stream(stream))
    }

    /// Connect to a portable per-user pipe after verifying its server image
    /// and current Windows session.
    #[cfg(windows)]
    pub fn connect_user_with_timeout(
        path: &Path,
        expected_exe: &Path,
        expected_session: Option<u32>,
        timeout: Duration,
    ) -> io::Result<Self> {
        validate_timeout(timeout)?;
        let stream = BlockingStream::connect_user(path, expected_exe, expected_session, timeout)?;
        Ok(Self::from_stream(stream))
    }

    /// Change the read/write timeout of an established connection.
    pub fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        validate_timeout(timeout)?;
        self.stream.set_timeout(timeout)
    }

    /// Write one line, appending `\n` when absent.
    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.stream.write_all(line.as_bytes())?;
        if !line.ends_with('\n') {
            self.stream.write_all(b"\n")?;
        }
        Ok(())
    }

    /// Serialize `value` as compact JSON and write it followed by `\n`.
    pub fn write_json_line<T>(&mut self, value: &T) -> io::Result<()>
    where
        T: Serialize + ?Sized,
    {
        let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
        line.push(b'\n');
        self.stream.write_all(&line)
    }

    /// Read one `\n`-terminated line into `line`, returning the number of
    /// bytes appended. `Ok(0)` means the daemon closed the connection.
    pub fn read_line(&mut self, line: &mut String) -> io::Result<usize> {
        loop {
            if let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let length = index + 1;
                if length > MAX_CONTROL_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "control line too large",
                    ));
                }
                return self.take_line(line, length);
            }
            if self.eof {
                if self.buffer.is_empty() {
                    return Ok(0);
                }
                let length = self.buffer.len();
                if length > MAX_CONTROL_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "control line too large",
                    ));
                }
                return self.take_line(line, length);
            }
            if self.buffer.len() > MAX_CONTROL_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control line too large",
                ));
            }
            let mut chunk = [0u8; 8192];
            let read = self.stream.read(&mut chunk)?;
            if read == 0 {
                self.eof = true;
            } else {
                self.buffer.extend_from_slice(&chunk[..read]);
            }
        }
    }

    /// Send the mandatory IPC version greeting and parse the daemon reply.
    pub fn handshake(&mut self, app_version: &str) -> io::Result<crate::Reply> {
        let hello =
            serde_json::to_string(&crate::hello_command(app_version)).map_err(io::Error::other)?;
        let response = self.request(&hello)?;
        serde_json::from_str::<crate::Reply>(response.trim()).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid handshake reply: {err}"),
            )
        })
    }

    /// Write one request line and read one reply line.
    pub fn request(&mut self, line: &str) -> io::Result<String> {
        self.write_line(line)?;
        let mut reply = String::new();
        if self.read_line(&mut reply)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed the control socket",
            ));
        }
        Ok(reply)
    }

    fn take_line(&mut self, line: &mut String, length: usize) -> io::Result<usize> {
        let text = std::str::from_utf8(&self.buffer[..length])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        line.push_str(text);
        self.buffer.drain(..length);
        Ok(length)
    }
}

fn connect_blocking_stream(path: &Path, timeout: Duration) -> io::Result<BlockingStream> {
    #[cfg(windows)]
    {
        if windows_pipe_name_matches(path, WINDOWS_USER_PIPE_PATH) {
            return connect_blocking_portable(path, timeout);
        }
        if !windows_pipe_name_matches(path, WINDOWS_PIPE_PATH) {
            let expected_exe = portable_node_exe()?;
            let session = current_session_id();
            return BlockingStream::connect_verified(path, &expected_exe, session, timeout);
        }
    }
    BlockingStream::connect(path, timeout)
}

#[cfg(windows)]
fn windows_pipe_name_matches(path: &Path, expected: &str) -> bool {
    path.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(expected)
}

#[cfg(windows)]
fn connect_blocking_portable(path: &Path, timeout: Duration) -> io::Result<BlockingStream> {
    let expected_exe = portable_node_exe()?;
    let session = current_session_id().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "current Windows session unavailable",
        )
    })?;
    BlockingStream::connect_user(path, &expected_exe, Some(session), timeout)
}

#[cfg(windows)]
fn portable_node_exe() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    exe.parent()
        .map(|directory| directory.join("limina-node.exe"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "cannot resolve limina-node.exe"))
}

#[cfg(windows)]
fn service_control_unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
    )
}

#[cfg(windows)]
fn connect_default_stream_with_timeout(timeout: Duration) -> io::Result<(PathBuf, BlockingStream)> {
    let service_path = Path::new(WINDOWS_PIPE_PATH);
    match BlockingStream::connect(service_path, timeout) {
        Ok(stream) => Ok((service_path.to_path_buf(), stream)),
        Err(service_error) if service_control_unavailable(&service_error) => {
            let user_path = PathBuf::from(WINDOWS_USER_PIPE_PATH);
            match connect_blocking_portable(&user_path, timeout) {
                Ok(stream) => Ok((user_path, stream)),
                Err(user_error) => Err(io::Error::new(
                    user_error.kind(),
                    format!(
                        "service control pipe {WINDOWS_PIPE_PATH} unavailable ({service_error}); \
                         portable control pipe {WINDOWS_USER_PIPE_PATH} failed: {user_error}"
                    ),
                )),
            }
        }
        Err(error) => Err(error),
    }
}

/// Resolve and verify the Windows default blocking control endpoint. Used by
/// the CLI before it reconnects with the selected path; explicit paths never
/// call this resolver and therefore never fall back.
#[cfg(windows)]
pub fn resolve_default_control_socket() -> io::Result<PathBuf> {
    connect_default_stream_with_timeout(DEFAULT_BLOCKING_TIMEOUT).map(|(path, _stream)| path)
}

fn validate_timeout(timeout: Duration) -> io::Result<()> {
    if timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "control timeout must be greater than zero",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_control_pipe_path_selects_service_or_user() {
        assert_eq!(windows_control_pipe_path(true), WINDOWS_PIPE_PATH);
        assert_eq!(windows_control_pipe_path(false), WINDOWS_USER_PIPE_PATH);
        assert_ne!(WINDOWS_PIPE_PATH, WINDOWS_USER_PIPE_PATH);
    }

    #[test]
    fn portable_helper_pipe_is_scoped_to_the_node_pid() {
        assert_eq!(
            portable_helper_pipe_path(42),
            PathBuf::from(r"\\.\pipe\limina-helper-user-42")
        );
        assert_ne!(portable_helper_pipe_path(42), portable_helper_pipe_path(43));
    }

    #[cfg(windows)]
    #[test]
    fn blocking_default_falls_back_only_when_service_is_unavailable() {
        assert!(service_control_unavailable(&io::Error::new(
            io::ErrorKind::NotFound,
            "missing pipe",
        )));
        assert!(service_control_unavailable(&io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "refused",
        )));
        assert!(service_control_unavailable(&io::Error::new(
            io::ErrorKind::BrokenPipe,
            "broken pipe",
        )));
        assert!(service_control_unavailable(&io::Error::new(
            io::ErrorKind::NotConnected,
            "not connected",
        )));
        assert!(service_control_unavailable(&io::Error::new(
            io::ErrorKind::TimedOut,
            "busy pipe",
        )));
        assert!(!service_control_unavailable(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted service server",
        )));
    }

    #[cfg(windows)]
    #[test]
    fn windows_pipe_names_match_case_insensitively() {
        assert!(windows_pipe_name_matches(
            Path::new(r"\\.\pipe\LIMINA-CONTROL"),
            WINDOWS_PIPE_PATH
        ));
        assert!(windows_pipe_name_matches(
            Path::new(r"\\.\pipe\Limina-Control-User"),
            WINDOWS_USER_PIPE_PATH
        ));
        assert!(!windows_pipe_name_matches(
            Path::new(r"\\.\pipe\limina-custom"),
            WINDOWS_PIPE_PATH
        ));
    }

    #[tokio::test]
    async fn bounded_line_reader_rejects_oversized_without_unbounded_buffering() {
        let mut reader = tokio::io::BufReader::new(tokio::io::repeat(b'x'));
        let mut line = String::new();
        assert_eq!(
            read_bounded_line(&mut reader, &mut line, 32)
                .await
                .expect("bounded read"),
            BoundedLine::TooLarge
        );
        assert!(line.len() <= 32);
    }

    #[tokio::test]
    async fn bounded_line_reader_preserves_utf8_split_across_fill_buffers() {
        let mut bytes = vec![b'a'; 8191];
        bytes.extend_from_slice("é\n".as_bytes());
        let total = bytes.len();
        let mut reader = tokio::io::BufReader::new(&bytes[..]);
        let mut line = String::new();
        assert_eq!(
            read_bounded_line(&mut reader, &mut line, 16_384)
                .await
                .expect("bounded read"),
            BoundedLine::Line(total)
        );
        assert_eq!(line.len(), total);
        assert!(line.ends_with("é\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_control_read_line_limited_reports_oversized_line() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        let mut listener = bind(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert_eq!(
                connection
                    .read_line_limited(&mut line, 8)
                    .await
                    .expect("limited read"),
                BoundedLine::TooLarge
            );
            assert!(line.len() <= 8);
        });
        let mut client = connect(&path).await.expect("connect");
        client
            .write_line("123456789")
            .await
            .expect("write oversized");
        server.await.expect("server task");
    }

    #[cfg(unix)]
    fn socket_path(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().join("control.sock")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_control_round_trips_lines_and_identity() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        let mut listener = bind(&path).await.expect("bind");

        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let identity = connection.peer_identity().clone();

            let mut line = String::new();
            let first = connection.read_line(&mut line).await.expect("read long");
            assert_eq!(first, 64 * 1024 + 1);
            assert_eq!(line.len(), 64 * 1024 + 1);
            assert!(line.starts_with("framing"));
            assert!(line.ends_with('\n'));

            connection.write_line("hello").await.expect("write line");
            connection
                .write_json_line(&serde_json::json!({"ok": true, "message": "json"}))
                .await
                .expect("write json");

            let (mut read, mut write) = connection.into_split();
            let mut ping = String::new();
            assert_eq!(read.read_line(&mut ping).await.expect("read ping"), 5);
            assert_eq!(ping, "ping\n");
            write.write_line("pong").await.expect("write pong");
            assert!(read.peer_identity().is_some());
            identity
        });

        let mut client = connect(&path).await.expect("connect");
        let mut long = "framing".repeat(1024).repeat(9);
        long.push_str(&"x".repeat(1024));
        assert_eq!(long.len(), 64 * 1024);
        client.write_line(&long).await.expect("write long");

        let mut hello = String::new();
        assert_eq!(client.read_line(&mut hello).await.expect("read hello"), 6);
        assert_eq!(hello, "hello\n");

        let mut json = String::new();
        client.read_line(&mut json).await.expect("read json");
        let value: serde_json::Value = serde_json::from_str(json.trim()).expect("parse json line");
        assert_eq!(value["ok"], serde_json::Value::Bool(true));
        assert_eq!(value["message"], serde_json::Value::String("json".into()));

        let (mut read, mut write) = client.into_split();
        write.write_line("ping").await.expect("write ping");
        let mut pong = String::new();
        assert_eq!(read.read_line(&mut pong).await.expect("read pong"), 5);
        assert_eq!(pong, "pong\n");
        assert!(read.peer_identity().is_none());

        let identity = server.await.expect("server task");
        assert_eq!(identity.pid, Some(std::process::id()));
        #[cfg(target_os = "linux")]
        {
            let expected_uid = std::fs::metadata("/proc/self").expect("proc self").uid();
            assert_eq!(identity.uid, Some(expected_uid));
            let expected_exe = std::fs::canonicalize(std::env::current_exe().expect("current exe"))
                .expect("canonical exe");
            assert_eq!(identity.exe.as_deref(), Some(expected_exe.as_path()));
        }
        #[cfg(not(target_os = "linux"))]
        assert!(identity.uid.is_some());
        assert!(identity.has_process_identity());
    }

    #[cfg(unix)]
    #[test]
    fn blocking_control_client_frames_lines() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        let listener = UnixListener::bind(&path).expect("bind");

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut hello = String::new();
            reader.read_line(&mut hello).expect("read hello");
            assert_eq!(hello, "hello\n");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"hi\"}\n")
                .expect("write reply");
            stream.flush().expect("flush");
            let mut second = String::new();
            reader.read_line(&mut second).expect("read second");
            assert_eq!(second, "second\n");
        });

        let mut client =
            BlockingControlClient::connect_with_timeout(&path, std::time::Duration::from_secs(2))
                .expect("connect");
        let reply = client.request("hello").expect("request");
        assert_eq!(reply, "{\"ok\":true,\"message\":\"hi\"}\n");
        client.write_line("second").expect("write second");
        drop(client);
        server.join().expect("server thread");
    }

    #[cfg(unix)]
    #[test]
    fn blocking_control_client_rejects_zero_timeout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        let result = BlockingControlClient::connect_with_timeout(&path, Duration::ZERO);
        assert_eq!(
            result.err().expect("zero timeout rejected").kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_reports_missing_endpoint() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        assert!(connect(&path).await.is_err());
    }

    #[cfg(windows)]
    fn unique_pipe() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        PathBuf::from(format!(
            r"\\.\pipe\limina-ipc-test-{}-{nanos}",
            std::process::id()
        ))
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn async_named_pipe_round_trips_identity() {
        // Clients only trust a LocalSystem server; this test process must be
        // LocalSystem with an interactive user for the listener to bind.
        if !super::windows::can_serve_system_pipe() {
            return;
        }
        let path = unique_pipe();
        let mut listener = bind(&path).await.expect("bind");

        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let identity = connection.peer_identity().clone();
            let mut line = String::new();
            let read = connection.read_line(&mut line).await.expect("read");
            connection.write_line("pong").await.expect("write");
            (identity, read, line)
        });

        let mut client = connect(&path).await.expect("connect");
        client.write_line("ping").await.expect("write");
        let mut reply = String::new();
        assert_eq!(client.read_line(&mut reply).await.expect("read"), 5);
        assert_eq!(reply, "pong\n");

        let (identity, read, line) = server.await.expect("server task");
        assert_eq!((read, line.as_str()), (5, "ping\n"));
        assert_eq!(identity.pid, Some(std::process::id()));
        assert!(identity.exe.is_some());
        assert!(identity.uid.is_none());
        assert!(identity.has_process_identity());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn blocking_named_pipe_client_round_trips() {
        if !super::windows::can_serve_system_pipe() {
            return;
        }
        let path = unique_pipe();
        let mut listener = bind(&path).await.expect("bind");

        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            connection.read_line(&mut line).await.expect("read");
            connection.write_line(&line).await.expect("echo");
        });

        let client_path = path.clone();
        let reply = tokio::task::spawn_blocking(move || {
            let mut client = BlockingControlClient::connect_with_timeout(
                &client_path,
                std::time::Duration::from_secs(5),
            )
            .expect("connect");
            client.request("hello").expect("request")
        })
        .await
        .expect("blocking task");

        assert_eq!(reply, "hello\n");
        server.await.expect("server task");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_split_preserves_buffered_binary_bytes_and_writes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().expect("tempdir");
        let path = socket_path(&temp);
        let mut listener = bind(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            let mut connection = listener.accept().await.expect("accept");
            let mut line = String::new();
            assert_eq!(connection.read_line(&mut line).await.expect("read line"), 6);
            assert_eq!(line, "hello\n");
            let (mut read, mut write) = connection.into_split();
            let mut buffered = [0u8; 4];
            read.read_exact(&mut buffered).await.expect("read buffered");
            assert_eq!(&buffered, b"BIN!");
            write.write_all(b"reply").await.expect("write binary");
            write.flush().await.expect("flush binary");
        });
        let client = connect(&path).await.expect("connect");
        let (mut read, mut write) = client.into_split();
        write
            .write_all(b"hello\nBIN!")
            .await
            .expect("pipelined write");
        write.flush().await.expect("flush");
        let mut reply = [0u8; 5];
        read.read_exact(&mut reply).await.expect("read reply");
        assert_eq!(&reply, b"reply");
        server.await.expect("server");
    }
}
