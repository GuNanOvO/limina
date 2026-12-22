//! Daemon control-socket client shared by the X11 and Wayland backends.
//! Every request is one compact JSON line. Reads and writes use bounded socket
//! timeouts so a stopped or wedged daemon can never stall a backend forever.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use limina_ipc::{Reply, Status};
use serde_json::Value;

use crate::{STATUS_FRAME, encode_frame, parse_reply};

/// Timeout for a status probe. Status polls happen on a cadence, so keep this
/// short enough that the desktop event loop stays responsive.
pub const STATUS_TIMEOUT: Duration = Duration::from_millis(100);

/// Timeout for an edge or output-report request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(1_500);

/// A long-lived control connection. The connection is dropped after any
/// failure so the next request reconnects from scratch.
pub type StatusConnection = BufReader<UnixStream>;

pub struct ControlLink {
    socket: PathBuf,
    stream: Option<StatusConnection>,
    timeout: Duration,
}

impl ControlLink {
    pub fn new(socket: PathBuf) -> Self {
        Self::with_timeout(socket, REQUEST_TIMEOUT)
    }

    pub fn with_timeout(socket: PathBuf, timeout: Duration) -> Self {
        Self {
            socket,
            stream: None,
            timeout,
        }
    }

    pub fn request(&mut self, payload: &Value) -> Option<Reply> {
        let result = self.try_request(payload);
        if result.is_none() {
            self.stream = None;
        }
        result
    }

    fn try_request(&mut self, payload: &Value) -> Option<Reply> {
        let line = encode_frame(payload).ok()?;
        if self.stream.is_none() {
            self.stream = connect(&self.socket, self.timeout);
        }
        let stream = self.stream.as_mut()?;
        stream.get_mut().write_all(&line).ok()?;
        let mut reply = String::new();
        if stream.read_line(&mut reply).ok()? == 0 {
            return None;
        }
        parse_reply(&reply)
    }
}

fn connect(socket: &Path, timeout: Duration) -> Option<StatusConnection> {
    let stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let mut reader = BufReader::new(stream);
    let hello = crate::hello_frame().ok()?;
    reader.get_mut().write_all(&hello).ok()?;
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    if !parse_reply(&line)?.ok {
        return None;
    }
    Some(reader)
}

/// Send one edge hint on a worker thread so the compositor loop keeps
/// polling the pointer while the daemon holds the reply for a push barrier or
/// dwell. The receiver yields the reply, or `None` on timeout/failure.
pub fn spawn_edge_request(
    socket: PathBuf,
    payload: Value,
) -> std::sync::mpsc::Receiver<Option<Reply>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut link = ControlLink::new(socket);
        let _ = sender.send(link.request(&payload));
    });
    receiver
}

/// Poll daemon status on a dedicated connection. `None` means the daemon was
/// unreachable or sent an unreadable reply.
pub fn read_status(socket: &Path, connection: &mut Option<StatusConnection>) -> Option<Status> {
    let result = read_status_inner(socket, connection);
    if result.is_none() {
        *connection = None;
    }
    result
}

fn read_status_inner(socket: &Path, connection: &mut Option<StatusConnection>) -> Option<Status> {
    if connection.is_none() {
        *connection = connect(socket, STATUS_TIMEOUT);
    }
    let stream = connection.as_mut()?;
    stream.get_mut().write_all(STATUS_FRAME).ok()?;
    let mut line = String::new();
    if stream.read_line(&mut line).ok()? == 0 {
        return None;
    }
    parse_reply(&line)?.status
}
