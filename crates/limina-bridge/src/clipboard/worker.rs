//! Clipboard worker lifecycle and daemon control connections. The worker owns
//! the Wayland connection and both daemon sockets: it forwards local clipboard
//! messages as `clipboard_local` commands and feeds subscribed remote messages
//! into the Wayland state.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use limina_ipc::{ClipboardEvent, Command, Reply};
use limina_proto::ClipboardMessage;
use smithay_client_toolkit::reexports::calloop;
use smithay_client_toolkit::reexports::calloop::channel::Event as ChannelEvent;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use wayland_client::Connection;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_seat::WlSeat;

use super::wayland::{
    CaptureResult, ClipboardState, DeviceHandle, ExtManager, ManagerHandle, WlrManager,
};

const REMOTE_QUEUE_CAPACITY: usize = 4096;
const CAPTURE_QUEUE_CAPACITY: usize = 4;
const OUTBOUND_QUEUE_CAPACITY: usize = 4096;
const EVENT_TICK: Duration = Duration::from_millis(100);
pub(super) const READ_POLL: Duration = Duration::from_millis(100);
const DAEMON_POLL: Duration = Duration::from_millis(250);
const DAEMON_TIMEOUT: Duration = Duration::from_millis(500);
const REMOTE_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_ENQUEUE_POLL: Duration = Duration::from_millis(1);
const SUBSCRIBE_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_CONTROL_LINE: usize = 8 * 1024;
const MAX_EVENT_LINE: usize = 1024 * 1024;
const SUBSCRIBE_FRAME: &[u8] = b"{\"cmd\":\"clipboard_subscribe\"}\n";

/// Handle to the opt-in clipboard worker.
/// The Wayland connection and both daemon control connections live on their
/// own threads. Dropping or stopping the handle shuts them down within roughly
/// one event-loop tick.
#[must_use = "the clipboard worker stops when the handle is dropped"]
pub struct Clipboard {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Clipboard {
    /// Start the clipboard worker. Wayland or protocol failures are logged
    /// once and leave the edge bridge running.
    pub fn spawn(socket: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = match thread::Builder::new()
            .name("limina-clipboard".to_owned())
            .spawn(move || run_worker(socket, worker_stop))
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                eprintln!("limina-bridge: clipboard thread failed to start: {err}");
                None
            }
        };
        Self { stop, worker }
    }

    /// Stop the worker and wait for its thread to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_worker(socket: PathBuf, stop: Arc<AtomicBool>) {
    if let Err(err) = run_worker_inner(&socket, &stop) {
        eprintln!("limina-bridge: clipboard unavailable: {err}");
    }
}

#[allow(clippy::too_many_lines)]
fn run_worker_inner(socket: &Path, stop: &Arc<AtomicBool>) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|err| format!("cannot connect to the Wayland display: {err}"))?;
    let (globals, queue) = registry_queue_init::<ClipboardState>(&connection)
        .map_err(|err| format!("Wayland registry failed: {err}"))?;
    let qh = queue.handle();

    let seat = globals
        .bind::<WlSeat, ClipboardState, ()>(&qh, 1..=1, ())
        .map_err(|err| format!("wl_seat unavailable: {err}"))?;
    let manager =
        if let Ok(manager) = globals.bind::<ExtManager, ClipboardState, ()>(&qh, 1..=1, ()) {
            ManagerHandle::Ext(manager)
        } else if let Ok(manager) = globals.bind::<WlrManager, ClipboardState, ()>(&qh, 1..=2, ()) {
            ManagerHandle::Wlr(manager)
        } else {
            return Err(
                "no ext_data_control_manager_v1 or zwlr_data_control_manager_v1 global".to_owned(),
            );
        };
    let device = match &manager {
        ManagerHandle::Ext(manager) => DeviceHandle::Ext(manager.get_data_device(&seat, &qh, ())),
        ManagerHandle::Wlr(manager) => DeviceHandle::Wlr(manager.get_data_device(&seat, &qh, ())),
    };
    println!(
        "limina-bridge: clipboard via {}",
        match &manager {
            ManagerHandle::Ext(_) => "ext_data_control_manager_v1",
            ManagerHandle::Wlr(_) => "zwlr_data_control_manager_v1",
        }
    );

    let mut event_loop: calloop::EventLoop<ClipboardState> =
        calloop::EventLoop::try_new().map_err(|err| format!("event loop failed: {err}"))?;
    let loop_handle = event_loop.handle();

    let (remote_tx, remote_rx) =
        calloop::channel::sync_channel::<ClipboardMessage>(REMOTE_QUEUE_CAPACITY);
    let (capture_tx, capture_rx) =
        calloop::channel::sync_channel::<CaptureResult>(CAPTURE_QUEUE_CAPACITY);
    let (outbound_tx, outbound_rx) =
        mpsc::sync_channel::<ClipboardMessage>(OUTBOUND_QUEUE_CAPACITY);

    let writer = thread::Builder::new()
        .name("limina-clipboard-send".to_owned())
        .spawn({
            let socket = socket.to_owned();
            let stop = stop.clone();
            move || sender_loop(&socket, &outbound_rx, &stop)
        })
        .map_err(|err| format!("clipboard sender thread failed: {err}"))?;

    let subscriber = match thread::Builder::new()
        .name("limina-clipboard-subscribe".to_owned())
        .spawn({
            let socket = socket.to_owned();
            let stop = stop.clone();
            move || subscription_loop(&socket, &remote_tx, &stop)
        }) {
        Ok(handle) => handle,
        Err(err) => {
            stop.store(true, Ordering::SeqCst);
            drop(outbound_tx);
            let _ = writer.join();
            return Err(format!("clipboard subscriber thread failed: {err}"));
        }
    };

    let mut state = ClipboardState::new(
        stop.clone(),
        qh,
        manager,
        device,
        capture_tx,
        outbound_tx,
        clipboard_runtime_root(),
    );

    let setup = WaylandSource::new(connection, queue)
        .insert(loop_handle.clone())
        .map(|_| ())
        .map_err(|err| format!("Wayland event source failed: {}", err.error))
        .and_then(|()| {
            loop_handle
                .insert_source(
                    remote_rx,
                    |event, _, state: &mut ClipboardState| match event {
                        ChannelEvent::Msg(message) => state.on_remote(message),
                        ChannelEvent::Closed => state.stop_requested = true,
                    },
                )
                .map(|_| ())
                .map_err(|err| format!("clipboard event source failed: {}", err.error))
        })
        .and_then(|()| {
            loop_handle
                .insert_source(capture_rx, |event, _, state: &mut ClipboardState| {
                    if let ChannelEvent::Msg(result) = event {
                        state.on_captured(result);
                    }
                })
                .map(|_| ())
                .map_err(|err| format!("capture event source failed: {}", err.error))
        });

    if setup.is_ok() {
        while !state.stop_requested && !stop.load(Ordering::Relaxed) {
            if let Err(err) = event_loop.dispatch(Some(EVENT_TICK), &mut state) {
                eprintln!("limina-bridge: clipboard event loop stopped: {err}");
                break;
            }
            state.tick();
        }
    }

    state.shutdown();
    drop(state);
    drop(event_loop);
    let _ = subscriber.join();
    let _ = writer.join();
    setup
}

fn clipboard_runtime_root() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value).join("limina").join("clipboard"))
}

// Daemon control connections
// ---------------------------------------------------------------------------

fn subscription_loop(
    socket: &Path,
    tx: &calloop::channel::SyncSender<ClipboardMessage>,
    stop: &AtomicBool,
) {
    let mut reported = false;
    while !stop.load(Ordering::Relaxed) {
        match subscribe_once(socket, tx, stop) {
            Ok(true) => {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            Ok(false) => reported = false,
            Err(err) => {
                if !reported {
                    eprintln!(
                        "limina-bridge: clipboard subscription failed: {err}; retrying in the background"
                    );
                    reported = true;
                }
            }
        }
        sleep_interruptible(stop, RECONNECT_DELAY);
    }
}

fn handshake(stream: &mut UnixStream, pending: &mut Vec<u8>) -> io::Result<()> {
    let hello =
        crate::hello_frame().map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    stream.write_all(&hello)?;
    let deadline = Instant::now() + DAEMON_TIMEOUT;
    loop {
        match read_control_line(stream, pending, MAX_CONTROL_LINE) {
            Ok(Some(line)) => {
                let reply: Reply = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if !reply.ok {
                    return Err(io::Error::other(format!(
                        "daemon rejected version handshake: {}",
                        reply.message
                    )));
                }
                return Ok(());
            }
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed during version handshake",
                ));
            }
            Err(err) if is_timeout(&err) => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "daemon did not answer version handshake",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn subscribe_once(
    socket: &Path,
    tx: &calloop::channel::SyncSender<ClipboardMessage>,
    stop: &AtomicBool,
) -> io::Result<bool> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(DAEMON_TIMEOUT))?;
    stream.set_read_timeout(Some(READ_POLL))?;
    let mut pending = Vec::new();
    handshake(&mut stream, &mut pending)?;
    stream.write_all(SUBSCRIBE_FRAME)?;

    let deadline = Instant::now() + SUBSCRIBE_ACK_TIMEOUT;
    let ack = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match read_control_line(&mut stream, &mut pending, MAX_CONTROL_LINE) {
            Ok(Some(line)) => break line,
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the subscription",
                ));
            }
            Err(err) if is_timeout(&err) => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "daemon did not acknowledge clipboard subscription",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    };
    let reply: Reply = serde_json::from_slice(&ack)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "daemon rejected clipboard subscription: {}",
            reply.message
        )));
    }

    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match read_control_line(&mut stream, &mut pending, MAX_EVENT_LINE) {
            Ok(Some(line)) => {
                let event: ClipboardEvent = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                match event {
                    ClipboardEvent::Legacy { message } => {
                        if !message.validate() {
                            continue;
                        }
                        enqueue_remote(tx, message, stop)?;
                    }
                    ClipboardEvent::BulkServeRequest { transfer_id, .. } => {
                        let _ = decline_bulk_request(socket, transfer_id);
                    }
                    ClipboardEvent::Shutdown => return Ok(true),
                }
                if stop.load(Ordering::Relaxed) {
                    return Ok(false);
                }
            }
            Ok(None) => return Ok(false),
            Err(err) if is_timeout(&err) => {}
            Err(err) => return Err(err),
        }
    }
}

fn decline_bulk_request(socket: &Path, transfer_id: [u8; 16]) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(DAEMON_TIMEOUT))?;
    stream.set_read_timeout(Some(DAEMON_TIMEOUT))?;
    let mut pending = Vec::new();
    handshake(&mut stream, &mut pending)?;
    let mut frame =
        serde_json::to_vec(&Command::CancelTransfer { transfer_id }).map_err(io::Error::other)?;
    frame.push(b'\n');
    stream.write_all(&frame)?;
    let _ = read_control_line(&mut stream, &mut pending, MAX_CONTROL_LINE)?;
    Ok(())
}

fn enqueue_remote(
    tx: &calloop::channel::SyncSender<ClipboardMessage>,
    mut message: ClipboardMessage,
    stop: &AtomicBool,
) -> io::Result<()> {
    let deadline = Instant::now() + REMOTE_ENQUEUE_TIMEOUT;
    loop {
        match tx.try_send(message) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "clipboard event receiver closed",
                ));
            }
            Err(TrySendError::Full(returned)) => {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "clipboard event queue remained full",
                    ));
                }
                message = returned;
                sleep_interruptible(stop, REMOTE_ENQUEUE_POLL.min(deadline - now));
            }
        }
    }
}

fn sender_loop(socket: &Path, rx: &Receiver<ClipboardMessage>, stop: &AtomicBool) {
    let mut connection: Option<UnixStream> = None;
    let mut reported = false;
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(DAEMON_POLL) {
            Ok(message) => match send_local(&mut connection, socket, &message) {
                Ok(()) => {
                    reported = false;
                    if matches!(message, ClipboardMessage::Chunk(_)) {
                        // Clipboard shares the mesh control queue with key
                        // and button events. Pace chunks so a large paste
                        // cannot starve the realtime input path.
                        sleep_interruptible(stop, Duration::from_millis(1));
                    }
                }
                Err(err) => {
                    connection = None;
                    if !reported {
                        eprintln!(
                            "limina-bridge: clipboard send failed: {err}; dropping this update"
                        );
                        reported = true;
                    }
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn send_local(
    connection: &mut Option<UnixStream>,
    socket: &Path,
    message: &ClipboardMessage,
) -> io::Result<()> {
    if connection.is_none() {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_write_timeout(Some(DAEMON_TIMEOUT))?;
        stream.set_read_timeout(Some(DAEMON_TIMEOUT))?;
        let mut pending = Vec::new();
        handshake(&mut stream, &mut pending)?;
        *connection = Some(stream);
    }
    let Some(stream) = connection.as_mut() else {
        return Err(io::Error::other("clipboard control connection missing"));
    };
    let frame = local_frame(message)?;
    stream.write_all(&frame)?;
    let mut pending = Vec::new();
    let deadline = Instant::now() + DAEMON_TIMEOUT;
    loop {
        match read_control_line(stream, &mut pending, MAX_CONTROL_LINE) {
            Ok(Some(line)) => {
                let reply: Reply = serde_json::from_slice(&line)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if !reply.ok {
                    return Err(io::Error::other(format!(
                        "daemon rejected clipboard message: {}",
                        reply.message
                    )));
                }
                return Ok(());
            }
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed the control connection",
                ));
            }
            Err(err) if is_timeout(&err) => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "daemon did not answer clipboard message",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// Encode one `clipboard_local` command exactly as the daemon expects it.
pub(super) fn local_frame(message: &ClipboardMessage) -> io::Result<Vec<u8>> {
    let payload = serde_json::json!({
        "cmd": "clipboard_local",
        "message": message,
    });
    crate::encode_frame(&payload).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub(super) fn read_control_line(
    stream: &mut UnixStream,
    pending: &mut Vec<u8>,
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    loop {
        if let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
            if position > max {
                pending.clear();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "clipboard control line too long",
                ));
            }
            let mut line: Vec<u8> = pending.drain(..=position).collect();
            line.pop();
            return Ok(Some(line));
        }
        if pending.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard control line too long",
            ));
        }
        let mut buffer = [0u8; 8192];
        match stream.read(&mut buffer) {
            Ok(0) => {
                if pending.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(std::mem::take(pending)));
            }
            Ok(count) => pending.extend_from_slice(&buffer[..count]),
            Err(err) if is_interrupted(&err) => {}
            Err(err) => return Err(err),
        }
    }
}

pub(super) fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub(super) fn is_interrupted(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Interrupted
}

fn sleep_interruptible(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    use super::{REMOTE_QUEUE_CAPACITY, calloop, enqueue_remote, sleep_interruptible};
    use limina_proto::{CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardMessage};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    fn cancel(id: [u8; 16]) -> ClipboardMessage {
        ClipboardMessage::Cancel {
            transfer_id: id,
            reason: "test".to_owned(),
        }
    }

    fn cancel_id(message: &ClipboardMessage) -> [u8; 16] {
        match message {
            ClipboardMessage::Cancel { transfer_id, .. } => *transfer_id,
            other => panic!("expected cancel, got {other:?}"),
        }
    }

    #[test]
    fn remote_queue_holds_a_full_clipboard_transfer() {
        assert!(REMOTE_QUEUE_CAPACITY >= CLIPBOARD_MAX_BYTES.div_ceil(CLIPBOARD_CHUNK_BYTES) + 2);
    }

    #[test]
    fn sleep_interruptible_honors_short_durations() {
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        sleep_interruptible(&stop, Duration::from_millis(1));
        assert!(
            started.elapsed() < Duration::from_millis(10),
            "1ms sleep took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn sleep_interruptible_returns_immediately_when_stopped() {
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        sleep_interruptible(&stop, Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn remote_enqueue_waits_for_space_instead_of_dropping() {
        let (tx, rx) = calloop::channel::sync_channel::<ClipboardMessage>(1);
        tx.try_send(cancel([1; 16])).expect("prefill queue");
        let drain = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let first = rx.recv().expect("first message");
            let second = rx.recv().expect("second message");
            (cancel_id(&first), cancel_id(&second))
        });
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        enqueue_remote(&tx, cancel([2; 16]), &stop).expect("enqueue after wait");
        assert!(started.elapsed() >= Duration::from_millis(10));
        assert_eq!(drain.join().expect("drain thread"), ([1; 16], [2; 16]));
    }

    #[test]
    fn remote_enqueue_stops_waiting_when_stop_is_set() {
        let (tx, rx) = calloop::channel::sync_channel::<ClipboardMessage>(1);
        tx.try_send(cancel([3; 16])).expect("prefill queue");
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        enqueue_remote(&tx, cancel([4; 16]), &stop).expect("stop cancels wait");
        assert!(started.elapsed() < Duration::from_millis(50));
        assert!(rx.try_recv().is_ok());
        assert!(stop.load(std::sync::atomic::Ordering::Relaxed));
    }
}
