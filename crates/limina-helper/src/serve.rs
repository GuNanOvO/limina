//! Platform-neutral connection loop for the privileged helpers.
//!
//! One helper connection is a stream of newline-delimited [`Request`] frames
//! plus a platform backend that owns capture, injection, and monitor state.
//! This module reads requests, routes them through [`dispatch`], and
//! interleaves the backend's own device events and timer ticks. Transports,
//! fairness between requests and events, and device teardown stay in the
//! platform modules behind [`RequestReader`] and [`Session`].

use std::io;

use limina_helper::Request;
use limina_helper::dispatch::{self, HelperBackend, Reply};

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

    /// Best-effort capture, monitor, and injector teardown after the peer
    /// leaves. Write errors return before this runs, matching the historical
    /// per-platform disconnect paths.
    async fn finish(&mut self);
}

/// Serve one accepted helper connection until the peer or the platform stops
/// it.
pub(crate) async fn serve<R: RequestReader, S: Session>(
    reader: &mut R,
    session: &mut S,
) -> io::Result<()> {
    let mut line = String::new();
    while next_step(reader, &mut line, session).await? == Step::Continue {}
    session.finish().await;
    Ok(())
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
