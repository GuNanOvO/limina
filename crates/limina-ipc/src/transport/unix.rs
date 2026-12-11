//! Unix-domain socket transport.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};

use super::{BoxStream, ControlConnection, PeerIdentity};

/// Listening control endpoint backed by a Unix-domain socket.
pub struct ControlListener {
    listener: UnixListener,
    path: PathBuf,
}

impl ControlListener {
    pub(super) async fn bind(path: &Path) -> io::Result<Self> {
        let listener = UnixListener::bind(path)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// Accept a connection and capture the peer credentials.
    pub async fn accept(&mut self) -> io::Result<ControlConnection> {
        let (stream, _) = self.listener.accept().await?;
        let peer = peer_identity(&stream);
        Ok(ControlConnection::new(Box::new(stream), peer))
    }

    /// Endpoint path this listener was bound to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub(super) async fn connect_stream(path: &Path) -> io::Result<BoxStream> {
    let stream = UnixStream::connect(path).await?;
    Ok(Box::new(stream))
}

fn peer_identity(stream: &UnixStream) -> PeerIdentity {
    let credentials = stream.peer_cred().ok();
    let uid = credentials.as_ref().map(|cred| cred.uid());
    let pid = credentials
        .as_ref()
        .and_then(|cred| cred.pid())
        .and_then(|pid| u32::try_from(pid).ok());
    let exe = pid.and_then(peer_exe);
    PeerIdentity {
        pid,
        uid,
        exe,
        session_id: None,
    }
}

fn peer_exe(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::canonicalize(Path::new("/proc").join(pid.to_string()).join("exe")).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Blocking Unix stream with read and write timeouts applied.
pub(super) struct BlockingStream {
    stream: std::os::unix::net::UnixStream,
}

impl BlockingStream {
    pub(super) fn connect(path: &Path, timeout: Duration) -> io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Self { stream })
    }

    pub(super) fn set_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.set_write_timeout(Some(timeout))
    }

    pub(super) fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buffer)
    }

    pub(super) fn write_all(&mut self, buffer: &[u8]) -> io::Result<()> {
        self.stream.write_all(buffer)
    }
}
