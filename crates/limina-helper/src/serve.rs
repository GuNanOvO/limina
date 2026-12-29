//! Platform-neutral connection loop for the privileged helpers.
//!
//! One helper connection is a stream of newline-delimited [`Request`] frames
//! plus a platform backend that owns capture, injection, and monitor state.
//! This module reads requests, routes them through [`dispatch`], and
//! interleaves the backend's own device events and timer ticks. Transports,
//! fairness between requests and events, and device teardown stay in the
//! platform modules behind [`RequestReader`] and [`Session`].

#[cfg(any(windows, test))]
use std::collections::VecDeque;
use std::io;
#[cfg(any(windows, test))]
use std::sync::Arc;
#[cfg(any(windows, test))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(windows, test))]
use limina_helper::WireMessage;
use limina_helper::dispatch::{self, HelperBackend, Reply};
use limina_helper::{MAX_HELPER_LINE_BYTES, Request};
use limina_ipc::{BoundedLine, read_bounded_line};
use tokio::io::AsyncBufRead;
use tokio::sync::mpsc;

#[cfg(any(windows, test))]
pub(crate) struct PendingFrames(VecDeque<WireMessage>);

#[cfg(any(windows, test))]
impl PendingFrames {
    pub(crate) fn new() -> Self {
        Self(VecDeque::new())
    }

    pub(crate) fn push_back(&mut self, message: WireMessage) {
        self.0.push_back(message);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn front(&self) -> Option<&WireMessage> {
        self.0.front()
    }

    pub(crate) fn pop_front(&mut self) {
        self.0.pop_front();
    }
}

/// Exclusive occupancy of the helper's single capture backend.
///
/// Windows accepts helper connections on multiple pipe instances, but the
/// input hooks and Raw Input registration are process-global. Only the
/// connection holding this slot may start `Capture`; a loser must never reach
/// `Capture::start` (whose failure cleanup would call `RIDEV_REMOVE` and
/// unregister the winner's mouse).
#[cfg(any(windows, test))]
#[derive(Debug, Default)]
pub(crate) struct ClientSlot {
    active: AtomicBool,
}

#[cfg(any(windows, test))]
impl ClientSlot {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Claim the slot for one authenticated client, or `None` while another
    /// client holds it.
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<ActiveClient> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ActiveClient {
                slot: Arc::clone(self),
            })
    }

    #[cfg(windows)]
    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

/// RAII occupancy of [`ClientSlot`]; released on every exit path, including
/// EOF, errors, and panics.
#[cfg(any(windows, test))]
#[derive(Debug)]
pub(crate) struct ActiveClient {
    slot: Arc<ClientSlot>,
}

#[cfg(any(windows, test))]
impl Drop for ActiveClient {
    fn drop(&mut self) {
        self.slot.active.store(false, Ordering::Release);
    }
}

/// Whether the connection keeps serving after one step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    Continue,
    Stop,
}

/// Newline-delimited request source for one helper connection.
#[allow(async_fn_in_trait)]
pub(crate) trait RequestReader {
    /// Read one request line, clearing `line` first. `None` means the peer
    /// closed the connection. The returned slice is the exact text the
    /// protocol parses; the platform decides whether it trims the line.
    async fn read_request_line<'a>(
        &'a mut self,
        line: &'a mut String,
    ) -> io::Result<Option<&'a str>>;
}

/// Cancel-safe request reader.
///
/// `AsyncBufReadExt::read_line` is not cancel safe: `serve` polls it inside a
/// `select!`, so a partially received frame would lose its prefix. A
/// dedicated task owns the actual read and forwards complete lines over a
/// channel; the `select!` branch only awaits the channel.
pub(crate) struct LineReader {
    lines: mpsc::Receiver<io::Result<Option<String>>>,
    task: tokio::task::JoinHandle<()>,
    prefetched: Option<String>,
}

impl LineReader {
    pub(crate) fn spawn<R>(reader: R) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
    {
        Self::spawn_limited(reader, MAX_HELPER_LINE_BYTES)
    }

    fn spawn_limited<R>(mut reader: R, limit: usize) -> Self
    where
        R: AsyncBufRead + Unpin + Send + 'static,
    {
        let (tx, lines) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match read_bounded_line(&mut reader, &mut line, limit).await {
                    Ok(BoundedLine::Eof) => {
                        let _ = tx.send(Ok(None)).await;
                        return;
                    }
                    Ok(BoundedLine::Line(_)) => {
                        let text = line.trim_end_matches(['\r', '\n']).to_owned();
                        if tx.send(Ok(Some(text))).await.is_err() {
                            return;
                        }
                    }
                    Ok(BoundedLine::TooLarge) => {
                        let _ = tx
                            .send(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "helper line too large",
                            )))
                            .await;
                        return;
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                }
            }
        });
        Self {
            lines,
            task,
            prefetched: None,
        }
    }

    /// Put back a line already consumed by connection admission so the
    /// normal serve loop sees it in order.
    #[cfg(any(windows, test))]
    pub(crate) fn prepend_line(&mut self, line: String) {
        self.prefetched = Some(line);
    }
}

impl Drop for LineReader {
    fn drop(&mut self) {
        // The detached read task owns the pipe read half. Without this abort
        // the named-pipe server would stay open after a hook-loss Stop, so
        // the node would never observe EOF and never reconnect to reinstall
        // capture.
        self.task.abort();
    }
}

impl RequestReader for LineReader {
    async fn read_request_line<'a>(
        &'a mut self,
        line: &'a mut String,
    ) -> io::Result<Option<&'a str>> {
        if let Some(text) = self.prefetched.take() {
            line.clear();
            *line = text;
            return Ok(Some(line.as_str()));
        }
        match self.lines.recv().await {
            Some(Ok(Some(text))) => {
                line.clear();
                *line = text;
                Ok(Some(line.as_str()))
            }
            Some(Ok(None)) | None => Ok(None),
            Some(Err(err)) => Err(err),
        }
    }
}

/// Platform half of one helper connection.
#[allow(async_fn_in_trait)]
pub(crate) trait Session: HelperBackend {
    /// Wait for and handle the backend's next device event or timer tick.
    async fn next_event(&mut self) -> io::Result<Step>;

    /// Write the reply frame for a routed request.
    async fn write_reply(&mut self, reply: Reply) -> io::Result<()>;

    /// Write the protocol error for a request that was not valid JSON.
    async fn write_invalid_request(&mut self, err: &serde_json::Error) -> io::Result<()>;

    /// Whether `Shutdown` ended this session. Windows ends the client loop;
    /// Unix exits the process from its shutdown handler instead.
    fn stopping(&self) -> bool {
        false
    }

    /// Best-effort capture, monitor, and injector teardown before the
    /// connection ends. Runs after every exit path, including read and write
    /// errors; it must never be relied on to run from `Drop`.
    async fn finish(&mut self);
}

/// Serve one accepted helper connection until the peer or the platform stops
/// it. `finish` runs even when a read or write error ends the loop, so hooks
/// are released on every disconnect path.
pub(crate) async fn serve<R: RequestReader, S: Session>(
    reader: &mut R,
    session: &mut S,
) -> io::Result<()> {
    let mut line = String::new();
    let result = loop {
        match next_step(reader, &mut line, session).await {
            Ok(Step::Continue) => {}
            Ok(Step::Stop) => break Ok(()),
            Err(err) => break Err(err),
        }
    };
    session.finish().await;
    result
}

/// Unix keeps requests ahead of device events so a pending release or warp is
/// not queued behind capture traffic.
#[cfg(unix)]
async fn next_step<R: RequestReader, S: Session>(
    reader: &mut R,
    line: &mut String,
    session: &mut S,
) -> io::Result<Step> {
    tokio::select! {
        biased;
        read = reader.read_request_line(line) => {
            let Some(request_line) = read? else {
                return Ok(Step::Stop);
            };
            route(request_line, session).await
        }
        step = session.next_event() => step,
    }
}

/// Windows keeps its historical unbiased fairness between requests and input
/// events so a request burst cannot starve capture forwarding.
#[cfg(windows)]
async fn next_step<R: RequestReader, S: Session>(
    reader: &mut R,
    line: &mut String,
    session: &mut S,
) -> io::Result<Step> {
    tokio::select! {
        read = reader.read_request_line(line) => {
            let Some(request_line) = read? else {
                return Ok(Step::Stop);
            };
            route(request_line, session).await
        }
        step = session.next_event() => step,
    }
}

async fn route<S: Session>(line: &str, session: &mut S) -> io::Result<Step> {
    let request = match serde_json::from_str::<Request>(line) {
        Ok(request) => request,
        Err(err) => {
            session.write_invalid_request(&err).await?;
            return Ok(Step::Continue);
        }
    };
    if let Some(reply) = dispatch::handle(request, session).await {
        session.write_reply(reply).await?;
    }
    Ok(if session.stopping() {
        Step::Stop
    } else {
        Step::Continue
    })
}

#[cfg(test)]
mod tests {
    use super::{ClientSlot, PendingFrames, RequestReader};
    use limina_helper::WireMessage;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn line_reader_rejects_an_oversized_request_at_the_limit() {
        let reader = tokio::io::BufReader::new(tokio::io::repeat(b'x'));
        let mut reader = super::LineReader::spawn_limited(reader, 32);
        let mut line = String::new();
        let err = reader
            .read_request_line(&mut line)
            .await
            .expect_err("oversized request must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(line.len() <= 32);
    }

    #[tokio::test]
    async fn cancelled_flush_keeps_ordered_pending_frames() {
        let mut pending = PendingFrames::new();
        pending.push_back(WireMessage::MonitorReady);
        pending.push_back(WireMessage::InputPresence { present: true });
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(WireMessage::EdgeCancel)
            .expect("prefill the channel");
        let flush = tokio::time::timeout(Duration::from_millis(20), async {
            while let Some(message) = pending.front().cloned() {
                if tx.send(message).await.is_err() {
                    break;
                }
                pending.pop_front();
            }
        });
        flush
            .await
            .expect_err("the first frame must block on a full channel");
        assert!(!pending.is_empty());
        assert_eq!(pending.front(), Some(&WireMessage::MonitorReady));
        let mut received = Vec::new();
        while let Some(message) = pending.front().cloned() {
            received.push(message);
            pending.pop_front();
        }
        assert_eq!(
            received,
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: true }
            ]
        );
        assert_eq!(rx.recv().await, Some(WireMessage::EdgeCancel));
    }

    #[test]
    fn client_slot_is_exclusive_and_releases_on_drop() {
        let slot = Arc::new(ClientSlot::new());
        let first = slot.try_acquire().expect("first client acquires the slot");
        assert!(
            slot.try_acquire().is_none(),
            "a second concurrent client must not start a capture"
        );
        drop(first);
        assert!(
            slot.try_acquire().is_some(),
            "the slot must be reusable after the client leaves"
        );
    }

    struct StopSession;

    impl limina_helper::dispatch::HelperBackend for StopSession {
        async fn warmup(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn prepare(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn grab(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn release(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn release_keep_keys(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn release_all(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn monitor_local(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn monitor_stop(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn push_track(&mut self, _enabled: bool) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn query_cursor_position(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::error("cursor position unavailable")
        }
        async fn set_shake_tracking(&mut self, _enabled: bool) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn set_action_side_buttons(
            &mut self,
            _mouse_back: bool,
            _mouse_forward: bool,
        ) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn configure_touchpad(
            &mut self,
            _enabled: bool,
            _tap_to_click: bool,
            _natural_scroll: bool,
        ) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn apply(
            &mut self,
            _batch: &limina_proto::InputBatch,
        ) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
        async fn apply_fast(
            &mut self,
            _batch: &limina_proto::InputBatch,
        ) -> Option<limina_helper::dispatch::Reply> {
            None
        }
        async fn shutdown(&mut self) -> limina_helper::dispatch::Reply {
            limina_helper::dispatch::Reply::ok("ok")
        }
    }

    impl super::Session for StopSession {
        async fn next_event(&mut self) -> std::io::Result<super::Step> {
            Ok(super::Step::Stop)
        }

        async fn write_reply(
            &mut self,
            _reply: limina_helper::dispatch::Reply,
        ) -> std::io::Result<()> {
            Ok(())
        }

        async fn write_invalid_request(&mut self, _err: &serde_json::Error) -> std::io::Result<()> {
            Ok(())
        }

        async fn finish(&mut self) {}
    }

    #[tokio::test]
    async fn serve_stop_drops_read_task_and_closes_the_peer_pipe() {
        let (helper_io, peer_io) = tokio::io::duplex(64);
        let (helper_read, helper_write) = tokio::io::split(helper_io);
        let mut reader = super::LineReader::spawn(tokio::io::BufReader::new(helper_read));
        // Let the reader task enter its blocking read.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut session = StopSession;
        super::serve(&mut reader, &mut session)
            .await
            .expect("stop step ends cleanly");
        drop(reader);
        drop(helper_write);

        // The split duplex stream shares one handle, so EOF only arrives once
        // both helper halves are really dropped (no detached read task holds
        // the read half open).
        let (mut peer_read, _peer_write) = tokio::io::split(peer_io);
        let mut buffer = [0u8; 8];
        let read = tokio::time::timeout(Duration::from_secs(1), peer_read.read(&mut buffer))
            .await
            .expect("peer must observe EOF promptly after Step::Stop")
            .expect("peer read succeeds");
        assert_eq!(read, 0);
    }

    #[tokio::test]
    async fn line_reader_prepended_line_is_delivered_before_channel_data() {
        let (helper_io, mut peer_io) = tokio::io::duplex(64);
        let (helper_read, _helper_write) = tokio::io::split(helper_io);
        let mut reader = super::LineReader::spawn(tokio::io::BufReader::new(helper_read));
        reader.prepend_line("{\"cmd\":\"shutdown\"}".to_owned());
        peer_io
            .write_all(b"{\"cmd\":\"ping\"}\n")
            .await
            .expect("write peer request");
        let mut line = String::new();
        let first = reader
            .read_request_line(&mut line)
            .await
            .expect("read first")
            .expect("first line");
        assert_eq!(first, "{\"cmd\":\"shutdown\"}");
        let second =
            tokio::time::timeout(Duration::from_secs(1), reader.read_request_line(&mut line))
                .await
                .expect("second line timeout")
                .expect("read second")
                .expect("second line");
        assert_eq!(second, "{\"cmd\":\"ping\"}");
    }
}
