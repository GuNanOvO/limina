//! GNOME Shell bridge.
//! The GNOME Shell extension owns `org.limina.GnomeShell` on the session bus.
//! It emits monitor geometry and outer-edge hints; this client validates those
//! signals, forwards them to the daemon control socket, and mirrors cursor
//! visibility through `SetCursorHidden`.
//! The extension is not a security boundary: it only reports geometry and
//! cursor hints, while the daemon still owns focus policy.

use std::fmt;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures_util::{Stream, StreamExt};
use limina_ipc::{Status, VisualCue, VisualCueKind};
use serde_json::{Map, Value, json};

use crate::control::{ControlLink, StatusConnection, read_status};
use crate::{calibration_pointer_payload, edge_payload, screens_payload};

const BUS_NAME: &str = "org.limina.GnomeShell";
const STATUS_POLL: Duration = Duration::from_millis(100);
const CALIBRATION_STATUS_POLL: Duration = Duration::from_millis(33);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(3);
const PING_TIMEOUT: Duration = Duration::from_secs(2);
const CURSOR_TIMEOUT: Duration = Duration::from_secs(1);
const VISUAL_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY_INITIAL: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const LOG_INTERVAL: Duration = Duration::from_secs(5);
const REPORT_RETRY: Duration = Duration::from_secs(1);

/// The daemon rejects graphs with more than this many outputs.
const MAX_OUTPUTS: usize = 16;
/// Upper bound for a logical output dimension in pixels.
const MAX_DIMENSION: u16 = 32_000;

#[zbus::proxy(
    interface = "org.limina.GnomeShell.Bridge",
    default_service = "org.limina.GnomeShell",
    default_path = "/org/limina/GnomeShell"
)]
trait GnomeShellBridge {
    fn set_cursor_hidden(&self, hidden: bool) -> zbus::Result<()>;

    fn show_visual_cue(
        &self,
        kind: &str,
        output: u16,
        side: &str,
        x: i32,
        y: i32,
        duration_ms: u32,
    ) -> zbus::Result<()>;

    fn show_calibration(
        &self,
        output: u16,
        side: &str,
        start: u16,
        end: u16,
        cursor: i32,
        duration_ms: u32,
    ) -> zbus::Result<()>;

    fn clear_visual_cue(&self) -> zbus::Result<()>;

    fn ping(&self) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn outputs(&self, json: String) -> zbus::Result<()>;

    #[zbus(signal)]
    fn edge(
        &self,
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    fn edge_leave(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn pointer(&self, output: u16, x: i32, y: i32) -> zbus::Result<()>;
}

/// One output rectangle as reported by the extension.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
    id: u16,
    x: i32,
    y: i32,
    width: u16,
    height: u16,
    scale_milli: u16,
    seat: String,
}

impl Output {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
            "scale_milli": self.scale_milli,
            "seat": self.seat,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OutputError {
    Json(String),
    NotArray,
    Empty,
    TooMany(usize),
    EntryNotObject(usize),
    MissingField(usize, &'static str),
    InvalidField(usize, &'static str),
    DuplicateId(u16),
}

impl fmt::Display for OutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(err) => write!(f, "invalid JSON: {err}"),
            Self::NotArray => f.write_str("payload must be an array"),
            Self::Empty => f.write_str("payload has no outputs"),
            Self::TooMany(count) => write!(
                f,
                "payload has {count} outputs; at most {MAX_OUTPUTS} are supported"
            ),
            Self::EntryNotObject(index) => write!(f, "output {index} is not an object"),
            Self::MissingField(index, field) => write!(f, "output {index} is missing {field}"),
            Self::InvalidField(index, field) => write!(f, "output {index} has an invalid {field}"),
            Self::DuplicateId(id) => write!(f, "duplicate output id {id}"),
        }
    }
}

/// Parse and validate the JSON array carried by the `Outputs` signal.
/// The array must be non-empty, contain at most [`MAX_OUTPUTS`] objects with
/// unique ids, and every rectangle must be a usable logical size.
fn parse_outputs(raw: &str) -> Result<Vec<Output>, OutputError> {
    let value: Value =
        serde_json::from_str(raw).map_err(|err| OutputError::Json(err.to_string()))?;
    let Some(array) = value.as_array() else {
        return Err(OutputError::NotArray);
    };
    if array.is_empty() {
        return Err(OutputError::Empty);
    }
    if array.len() > MAX_OUTPUTS {
        return Err(OutputError::TooMany(array.len()));
    }
    let mut outputs = Vec::with_capacity(array.len());
    for (index, value) in array.iter().enumerate() {
        let object = value
            .as_object()
            .ok_or(OutputError::EntryNotObject(index))?;
        let id = u16_field(object, index, "id")?;
        if outputs.iter().any(|output: &Output| output.id == id) {
            return Err(OutputError::DuplicateId(id));
        }
        let x = i32_field(object, index, "x")?;
        let y = i32_field(object, index, "y")?;
        let width = dimension_field(object, index, "width")?;
        let height = dimension_field(object, index, "height")?;
        let scale_milli = u16_field(object, index, "scale_milli")?;
        if scale_milli == 0 {
            return Err(OutputError::InvalidField(index, "scale_milli"));
        }
        let seat = object
            .get("seat")
            .ok_or(OutputError::MissingField(index, "seat"))?
            .as_str()
            .ok_or(OutputError::InvalidField(index, "seat"))?;
        outputs.push(Output {
            id,
            x,
            y,
            width,
            height,
            scale_milli,
            seat: seat.to_owned(),
        });
    }
    Ok(outputs)
}

fn u16_field(
    object: &Map<String, Value>,
    index: usize,
    field: &'static str,
) -> Result<u16, OutputError> {
    let value = object
        .get(field)
        .ok_or(OutputError::MissingField(index, field))?
        .as_i64()
        .ok_or(OutputError::InvalidField(index, field))?;
    u16::try_from(value).map_err(|_| OutputError::InvalidField(index, field))
}

fn i32_field(
    object: &Map<String, Value>,
    index: usize,
    field: &'static str,
) -> Result<i32, OutputError> {
    let value = object
        .get(field)
        .ok_or(OutputError::MissingField(index, field))?
        .as_i64()
        .ok_or(OutputError::InvalidField(index, field))?;
    i32::try_from(value).map_err(|_| OutputError::InvalidField(index, field))
}

fn dimension_field(
    object: &Map<String, Value>,
    index: usize,
    field: &'static str,
) -> Result<u16, OutputError> {
    let value = u16_field(object, index, field)?;
    if value == 0 || value > MAX_DIMENSION {
        return Err(OutputError::InvalidField(index, field));
    }
    Ok(value)
}

/// A validated outer-edge hit. The output id is preserved as reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EdgeHint {
    output: u16,
    side: &'static str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeError {
    Side,
    Geometry,
}

impl fmt::Display for EdgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Side => f.write_str("invalid edge side"),
            Self::Geometry => f.write_str("invalid edge geometry"),
        }
    }
}

fn edge_hint(
    output: u16,
    side: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<EdgeHint, EdgeError> {
    let side = match side {
        "left" => "left",
        "right" => "right",
        "top" => "top",
        "bottom" => "bottom",
        _ => return Err(EdgeError::Side),
    };
    if x < 0 || y < 0 || width <= 0 || height <= 0 {
        return Err(EdgeError::Geometry);
    }
    Ok(EdgeHint {
        output,
        side,
        x,
        y,
        width,
        height,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorAction {
    Hide,
    Show,
    None,
}

/// Cursor visibility as last successfully applied to the extension.
#[derive(Debug, Default, PartialEq, Eq)]
struct CursorState {
    hidden: bool,
}

impl CursorState {
    /// Feed one status poll. `None` means the daemon could not be reached, so
    /// a hidden cursor is restored rather than left hidden forever.
    fn update(&mut self, remote: Option<bool>) -> CursorAction {
        let want_hidden = remote == Some(true);
        match (want_hidden, self.hidden) {
            (true, false) => CursorAction::Hide,
            (false, true) => CursorAction::Show,
            _ => CursorAction::None,
        }
    }

    fn mark(&mut self, hidden: bool) {
        self.hidden = hidden;
    }
}

/// Suppresses repeated protocol errors so a misbehaving extension cannot flood
/// the bridge's stderr.
#[derive(Debug)]
struct RateLimit {
    interval: Duration,
    last: Option<Instant>,
}

impl RateLimit {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < self.interval => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

fn log_rate_limited(log: &mut RateLimit, message: fmt::Arguments<'_>) {
    if log.allow(Instant::now()) {
        eprintln!("limina-bridge: {message}");
    }
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(RETRY_MAX)
}

/// Reusable control connection for output reports and edge hints. The shared
/// bounded client is blocking, so each request is moved to the blocking pool.
struct Forwarder {
    socket: PathBuf,
    link: Option<ControlLink>,
}

impl Forwarder {
    fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
            link: None,
        }
    }

    async fn send(&mut self, payload: Value) -> bool {
        let socket = self.socket.clone();
        let mut link = self.link.take().unwrap_or_else(|| ControlLink::new(socket));
        match tokio::task::spawn_blocking(move || {
            let accepted = link.request(&payload).is_some_and(|reply| reply.ok);
            (link, accepted)
        })
        .await
        {
            Ok((link, accepted)) => {
                self.link = Some(link);
                accepted
            }
            Err(err) => {
                eprintln!("limina-bridge: control request task failed: {err}");
                false
            }
        }
    }
}

/// Persistent status poller. The control client uses bounded socket timeouts,
/// so a wedged daemon cannot stall the D-Bus loop indefinitely.
struct StatusPoller {
    socket: PathBuf,
    connection: Option<StatusConnection>,
}

impl StatusPoller {
    fn new(socket: &Path) -> Self {
        Self {
            socket: socket.to_path_buf(),
            connection: None,
        }
    }

    async fn poll(&mut self) -> Option<Status> {
        let socket = self.socket.clone();
        let mut connection = self.connection.take();
        match tokio::task::spawn_blocking(move || {
            let status = read_status(&socket, &mut connection);
            (connection, status)
        })
        .await
        {
            Ok((connection, status)) => {
                self.connection = connection;
                status
            }
            Err(_) => {
                self.connection = None;
                None
            }
        }
    }
}

/// Session signals are registered once and kept across retries: a SIGTERM that
/// arrives while the bridge is reconnecting is still delivered.
struct Shutdown {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn new() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    async fn wait(&mut self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Ok(()),
                _ = self.terminate.recv() => Ok(()),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await
        }
    }
}

#[derive(Debug)]
enum Aborted {
    Shutdown(std::io::Result<()>),
    Timeout,
}

async fn await_with_shutdown<T, F>(
    shutdown: &mut Shutdown,
    limit: Duration,
    future: F,
) -> Result<T, Aborted>
where
    F: Future<Output = T>,
{
    tokio::select! {
        result = future => Ok(result),
        result = shutdown.wait() => Err(Aborted::Shutdown(result)),
        () = tokio::time::sleep(limit) => Err(Aborted::Timeout),
    }
}

async fn connect_step<T, F>(
    shutdown: &mut Shutdown,
    limit: Duration,
    what: &str,
    future: F,
) -> Result<T, SessionEnd>
where
    F: Future<Output = zbus::Result<T>>,
{
    match await_with_shutdown(shutdown, limit, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(SessionEnd::unavailable(
            false,
            format!("{what} failed: {err}"),
        )),
        Err(Aborted::Shutdown(result)) => Err(SessionEnd::Shutdown(result)),
        Err(Aborted::Timeout) => Err(SessionEnd::unavailable(false, format!("{what} timed out"))),
    }
}

enum SessionEnd {
    Shutdown(std::io::Result<()>),
    Unavailable { connected: bool, error: String },
}

impl SessionEnd {
    fn unavailable(connected: bool, error: impl Into<String>) -> Self {
        Self::Unavailable {
            connected,
            error: error.into(),
        }
    }
}

/// Run the GNOME backend until SIGINT/SIGTERM.
/// Connection failures are retried with bounded backoff and a single log line
/// per outage; the bridge never crash-loops when the extension is missing.
pub async fn run(socket: PathBuf) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut shutdown = Shutdown::new()?;
    let mut backoff = RETRY_INITIAL;
    let mut outage_reported = false;
    loop {
        match connect_and_serve(&socket, &mut shutdown).await {
            SessionEnd::Shutdown(result) => {
                result?;
                return Ok(());
            }
            SessionEnd::Unavailable { connected, error } => {
                if connected {
                    backoff = RETRY_INITIAL;
                }
                if connected || !outage_reported {
                    eprintln!(
                        "limina-bridge: GNOME Shell extension unavailable: {error}; \
                         install and enable the Limina GNOME Shell extension so it owns \
                         {BUS_NAME} on the session bus (retrying)"
                    );
                    outage_reported = true;
                }
                let delay = backoff;
                backoff = next_backoff(backoff);
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    result = shutdown.wait() => {
                        result?;
                        return Ok(());
                    }
                }
            }
        }
    }
}

async fn connect_and_serve(socket: &Path, shutdown: &mut Shutdown) -> SessionEnd {
    let connection = match connect_step(
        shutdown,
        CONNECT_TIMEOUT,
        "session bus connection",
        zbus::Connection::session(),
    )
    .await
    {
        Ok(connection) => connection,
        Err(end) => return end,
    };
    let proxy = match connect_step(
        shutdown,
        CONNECT_TIMEOUT,
        "bridge proxy",
        GnomeShellBridgeProxy::new(&connection),
    )
    .await
    {
        Ok(proxy) => proxy,
        Err(end) => return end,
    };
    let mut outputs = match connect_step(
        shutdown,
        SIGNAL_TIMEOUT,
        "Outputs subscription",
        proxy.receive_outputs(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(end) => return end,
    };
    let mut edges = match connect_step(
        shutdown,
        SIGNAL_TIMEOUT,
        "Edge subscription",
        proxy.receive_edge(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(end) => return end,
    };
    let mut edge_leaves = match connect_step(
        shutdown,
        SIGNAL_TIMEOUT,
        "EdgeLeave subscription",
        proxy.receive_edge_leave(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(end) => return end,
    };
    let mut pointers = match connect_step(
        shutdown,
        SIGNAL_TIMEOUT,
        "Pointer subscription",
        proxy.receive_pointer(),
    )
    .await
    {
        Ok(stream) => stream,
        Err(end) => return end,
    };
    let mut forwarding = Forwarding::new(socket);
    if let Err(end) = wait_for_service(
        &mut forwarding,
        &proxy,
        &mut outputs,
        &mut edges,
        &mut pointers,
        shutdown,
    )
    .await
    {
        return end;
    }
    println!(
        "limina-bridge: GNOME Shell D-Bus ({BUS_NAME}) -> {}",
        socket.display()
    );
    serve(
        socket,
        &proxy,
        (&mut outputs, &mut edges, &mut edge_leaves, &mut pointers),
        shutdown,
        &mut forwarding,
    )
    .await
}

async fn serve<O, E, L, P>(
    socket: &Path,
    proxy: &GnomeShellBridgeProxy<'_>,
    signals: (&mut O, &mut E, &mut L, &mut P),
    shutdown: &mut Shutdown,
    forwarding: &mut Forwarding,
) -> SessionEnd
where
    O: Stream<Item = Outputs> + Unpin,
    E: Stream<Item = Edge> + Unpin,
    L: Stream<Item = EdgeLeave> + Unpin,
    P: Stream<Item = Pointer> + Unpin,
{
    let (outputs, edges, edge_leaves, pointers) = signals;
    let mut status = StatusPoller::new(socket);
    let mut next_status = tokio::time::Instant::now();
    let mut cursor = CursorState::default();
    let mut cursor_log = RateLimit::new(LOG_INTERVAL);
    let mut visual = VisualCueState::default();
    let mut visual_log = RateLimit::new(LOG_INTERVAL);

    loop {
        tokio::select! {
            result = shutdown.wait() => {
                restore_cursor(proxy, &mut cursor, &mut cursor_log).await;
                return SessionEnd::Shutdown(result);
            }
            _ = tokio::time::sleep_until(next_status) => {
                forwarding.retry_outputs().await;
                let status = status.poll().await;
                let remote = status
                    .as_ref()
                    .map(|status| status.enabled && status.peer.is_some());
                let action = cursor.update(remote);
                apply_cursor(proxy, &mut cursor, action, &mut cursor_log).await;
                let mut calibration = false;
                if let Some(status) = status.as_ref() {
                    calibration = status.visual_cue.as_ref().is_some_and(|cue| {
                        cue.kind == VisualCueKind::Calibration
                    });
                    let action = visual.update(status.visual_cues, status.visual_cue.as_ref());
                    apply_visual(proxy, action, &mut visual_log).await;
                }
                next_status = tokio::time::Instant::now()
                    + if calibration {
                        CALIBRATION_STATUS_POLL
                    } else {
                        STATUS_POLL
                    };
            }
            signal = outputs.next() => {
                match signal {
                    Some(signal) => {
                        // An extension re-enable/restart resets its cursor
                        // independently; resync before the next status tick.
                        cursor.mark(false);
                        forwarding.outputs(signal).await;
                    }
                    None => {
                        restore_cursor(proxy, &mut cursor, &mut cursor_log).await;
                        return SessionEnd::unavailable(true, "Outputs signal stream ended");
                    }
                }
            }
            signal = edges.next() => {
                match signal {
                    Some(signal) => forwarding.edge(signal).await,
                    None => {
                        restore_cursor(proxy, &mut cursor, &mut cursor_log).await;
                        return SessionEnd::unavailable(true, "Edge signal stream ended");
                    }
                }
            }
            signal = edge_leaves.next() => {
                match signal {
                    Some(_) => forwarding.cancel().await,
                    None => {
                        restore_cursor(proxy, &mut cursor, &mut cursor_log).await;
                        return SessionEnd::unavailable(true, "EdgeLeave signal stream ended");
                    }
                }
            }
            signal = pointers.next() => {
                match signal {
                    Some(signal) => forwarding.pointer(signal).await,
                    None => {
                        restore_cursor(proxy, &mut cursor, &mut cursor_log).await;
                        return SessionEnd::unavailable(true, "Pointer signal stream ended");
                    }
                }
            }
        }
    }
}

/// Forwarding state shared by the availability wait and the signal loop.
struct Forwarding {
    forwarder: Forwarder,
    protocol_log: RateLimit,
    forward_log: RateLimit,
    pending_outputs: Option<Value>,
    output_retry_at: Instant,
}

impl Forwarding {
    fn new(socket: &Path) -> Self {
        Self {
            forwarder: Forwarder::new(socket),
            protocol_log: RateLimit::new(LOG_INTERVAL),
            forward_log: RateLimit::new(LOG_INTERVAL),
            pending_outputs: None,
            output_retry_at: Instant::now(),
        }
    }

    async fn outputs(&mut self, signal: Outputs) {
        let args = match signal.args() {
            Ok(args) => args,
            Err(err) => {
                log_rate_limited(
                    &mut self.protocol_log,
                    format_args!("could not decode GNOME Outputs signal: {err}"),
                );
                return;
            }
        };
        match parse_outputs(&args.json) {
            Ok(outputs) => {
                let outputs = Value::Array(outputs.iter().map(Output::to_value).collect());
                let payload = screens_payload(outputs);
                if self.forwarder.send(payload.clone()).await {
                    self.pending_outputs = None;
                } else {
                    self.pending_outputs = Some(payload);
                    self.output_retry_at = Instant::now() + REPORT_RETRY;
                    log_rate_limited(
                        &mut self.forward_log,
                        format_args!("could not report GNOME outputs to the daemon; will retry"),
                    );
                }
            }
            Err(err) => {
                log_rate_limited(
                    &mut self.protocol_log,
                    format_args!("ignoring invalid GNOME Outputs signal: {err}"),
                );
            }
        }
    }

    async fn cancel(&mut self) {
        if !self.forwarder.send(json!({ "cmd": "edge_cancel" })).await {
            log_rate_limited(
                &mut self.forward_log,
                format_args!("could not cancel GNOME edge dwell"),
            );
        }
    }

    async fn pointer(&mut self, signal: Pointer) {
        let args = match signal.args() {
            Ok(args) => args,
            Err(err) => {
                log_rate_limited(
                    &mut self.protocol_log,
                    format_args!("could not decode GNOME Pointer signal: {err}"),
                );
                return;
            }
        };
        if args.x < 0 || args.y < 0 {
            return;
        }
        if !self
            .forwarder
            .send(calibration_pointer_payload(args.output, args.x, args.y))
            .await
        {
            log_rate_limited(
                &mut self.forward_log,
                format_args!("could not forward GNOME pointer to the daemon"),
            );
        }
    }

    async fn edge(&mut self, signal: Edge) {
        let args = match signal.args() {
            Ok(args) => args,
            Err(err) => {
                log_rate_limited(
                    &mut self.protocol_log,
                    format_args!("could not decode GNOME Edge signal: {err}"),
                );
                return;
            }
        };
        match edge_hint(
            args.output,
            &args.side,
            args.x,
            args.y,
            args.width,
            args.height,
        ) {
            Ok(hint) => {
                if !self
                    .forwarder
                    .send(edge_payload(
                        hint.output,
                        hint.side,
                        hint.x,
                        hint.y,
                        hint.width,
                        hint.height,
                    ))
                    .await
                {
                    log_rate_limited(
                        &mut self.forward_log,
                        format_args!("could not forward GNOME edge hint to the daemon"),
                    );
                }
            }
            Err(err) => {
                log_rate_limited(
                    &mut self.protocol_log,
                    format_args!(
                        "ignoring GNOME edge from output {}: {err} (side={}, x={}, y={}, width={}, height={})",
                        args.output, args.side, args.x, args.y, args.width, args.height,
                    ),
                );
            }
        }
    }
}

impl Forwarding {
    async fn retry_outputs(&mut self) {
        if self.pending_outputs.is_none() || Instant::now() < self.output_retry_at {
            return;
        }
        let Some(payload) = self.pending_outputs.take() else {
            return;
        };
        if self.forwarder.send(payload.clone()).await {
            self.output_retry_at = Instant::now();
        } else {
            self.pending_outputs = Some(payload);
            self.output_retry_at = Instant::now() + REPORT_RETRY;
            log_rate_limited(
                &mut self.forward_log,
                format_args!("could not report GNOME outputs to the daemon; will retry"),
            );
        }
    }
}

/// Wait for the extension while keeping both signal subscriptions alive.
/// Subscriptions can be established before the extension owns its bus name.
/// Recreating them after every failed `Ping` would lose the `Outputs` signal
/// the extension emits when it acquires the name, so the probe is retried with
/// bounded backoff while buffered signals stay deliverable.
async fn wait_for_service<O, E, P>(
    forwarding: &mut Forwarding,
    proxy: &GnomeShellBridgeProxy<'_>,
    outputs: &mut O,
    edges: &mut E,
    pointers: &mut P,
    shutdown: &mut Shutdown,
) -> Result<(), SessionEnd>
where
    O: Stream<Item = Outputs> + Unpin,
    E: Stream<Item = Edge> + Unpin,
    P: Stream<Item = Pointer> + Unpin,
{
    let mut backoff = RETRY_INITIAL;
    let mut announced = false;
    let mut next_probe = tokio::time::Instant::now();
    loop {
        tokio::select! {
            result = shutdown.wait() => return Err(SessionEnd::Shutdown(result)),
            signal = outputs.next() => {
                match signal {
                    Some(signal) => {
                        forwarding.outputs(signal).await;
                        return Ok(());
                    }
                    None => {
                        return Err(SessionEnd::unavailable(
                            false,
                            "Outputs signal stream ended before the extension was reachable",
                        ));
                    }
                }
            }
            signal = edges.next() => {
                match signal {
                    Some(signal) => {
                        forwarding.edge(signal).await;
                        return Ok(());
                    }
                    None => {
                        return Err(SessionEnd::unavailable(
                            false,
                            "Edge signal stream ended before the extension was reachable",
                        ));
                    }
                }
            }
            signal = pointers.next() => {
                match signal {
                    Some(signal) => {
                        forwarding.pointer(signal).await;
                        return Ok(());
                    }
                    None => {
                        return Err(SessionEnd::unavailable(
                            false,
                            "Pointer signal stream ended before the extension was reachable",
                        ));
                    }
                }
            }
            () = tokio::time::sleep_until(next_probe) => {
                let error = match tokio::time::timeout(PING_TIMEOUT, proxy.ping()).await {
                    Ok(Ok(_)) => return Ok(()),
                    Ok(Err(err)) => err.to_string(),
                    Err(_) => "Ping timed out".to_owned(),
                };
                if proxy.inner().connection().is_closed() {
                    return Err(SessionEnd::unavailable(
                        false,
                        format!("session bus connection closed: {error}"),
                    ));
                }
                if !announced {
                    eprintln!(
                        "limina-bridge: GNOME Shell extension unavailable: {error}; \
                         install and enable the Limina GNOME Shell extension so it owns \
                         {BUS_NAME} on the session bus (retrying)"
                    );
                    announced = true;
                }
                let delay = backoff;
                backoff = next_backoff(backoff);
                next_probe = tokio::time::Instant::now() + delay;
            }
        }
    }
}

async fn apply_cursor(
    proxy: &GnomeShellBridgeProxy<'_>,
    cursor: &mut CursorState,
    action: CursorAction,
    log: &mut RateLimit,
) {
    let (hidden, verb) = match action {
        CursorAction::Hide => (true, "hide"),
        CursorAction::Show => (false, "show"),
        CursorAction::None => return,
    };
    match tokio::time::timeout(CURSOR_TIMEOUT, proxy.set_cursor_hidden(hidden)).await {
        Ok(Ok(())) => cursor.mark(hidden),
        Ok(Err(err)) => log_rate_limited(log, format_args!("could not {verb} cursor: {err}")),
        Err(_) => log_rate_limited(log, format_args!("{verb} cursor timed out")),
    }
}

async fn restore_cursor(
    proxy: &GnomeShellBridgeProxy<'_>,
    cursor: &mut CursorState,
    log: &mut RateLimit,
) {
    // Always send the visible state on teardown: a failed or timed-out hide may
    // still have reached the extension, and a stale hidden cursor is worse than
    // one extra idempotent call.
    match tokio::time::timeout(CURSOR_TIMEOUT, proxy.set_cursor_hidden(false)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            log_rate_limited(log, format_args!("could not restore cursor: {err}"));
        }
        Err(_) => log_rate_limited(log, format_args!("restoring cursor timed out")),
    }
    cursor.mark(false);
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VisualAction {
    None,
    Show(VisualCue),
    Clear,
}

/// Tracks the last forwarded visual-cue sequence. The extension owns the
/// on-screen lifetime, so the bridge only forwards new cues and clears an
/// active one when cues are disabled or withdrawn.
#[derive(Debug, Default)]
struct VisualCueState {
    last_sequence: Option<u64>,
    showing: bool,
}

impl VisualCueState {
    fn update(&mut self, visual_cues: bool, cue: Option<&VisualCue>) -> VisualAction {
        let cue = if visual_cues || cue.is_some_and(|cue| cue.kind == VisualCueKind::Calibration) {
            cue
        } else {
            None
        };
        let Some(cue) = cue else {
            let was_showing = self.showing;
            self.showing = false;
            self.last_sequence = None;
            return if was_showing {
                VisualAction::Clear
            } else {
                VisualAction::None
            };
        };
        if !cue.valid() {
            return VisualAction::None;
        }
        if self.last_sequence.is_some_and(|last| cue.sequence <= last) {
            return VisualAction::None;
        }
        self.last_sequence = Some(cue.sequence);
        self.showing = true;
        VisualAction::Show(cue.clone())
    }
}

async fn apply_visual(
    proxy: &GnomeShellBridgeProxy<'_>,
    action: VisualAction,
    log: &mut RateLimit,
) {
    match action {
        VisualAction::None => {}
        VisualAction::Show(cue) => {
            if cue.kind == VisualCueKind::Calibration {
                let Some(calibration) = cue.calibration else {
                    return;
                };
                let side = cue.side.map(|side| side.as_str()).unwrap_or("");
                match tokio::time::timeout(
                    VISUAL_TIMEOUT,
                    proxy.show_calibration(
                        cue.output,
                        side,
                        calibration.start,
                        calibration.end,
                        calibration.cursor.map(i32::from).unwrap_or(-1),
                        cue.duration_ms,
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        log_rate_limited(log, format_args!("could not show calibration: {err}"));
                    }
                    Err(_) => log_rate_limited(log, format_args!("showing calibration timed out")),
                }
                return;
            }
            let kind = match cue.kind {
                VisualCueKind::EdgeFlash => "edge_flash",
                VisualCueKind::Enter => "enter",
                VisualCueKind::IdentifyScreen => "identify_screen",
                VisualCueKind::Calibration => unreachable!(),
            };
            let side = cue.side.map(|side| side.as_str()).unwrap_or("");
            let x = cue.x.unwrap_or(0);
            let y = cue.y.unwrap_or(0);
            match tokio::time::timeout(
                VISUAL_TIMEOUT,
                proxy.show_visual_cue(kind, cue.output, side, x, y, cue.duration_ms),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    log_rate_limited(log, format_args!("could not show visual cue: {err}"));
                }
                Err(_) => log_rate_limited(log, format_args!("showing visual cue timed out")),
            }
        }
        VisualAction::Clear => {
            match tokio::time::timeout(VISUAL_TIMEOUT, proxy.clear_visual_cue()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    log_rate_limited(log, format_args!("could not clear visual cue: {err}"));
                }
                Err(_) => log_rate_limited(log, format_args!("clearing visual cue timed out")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_OUTPUTS: &str = r#"[
        {"id":0,"x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"},
        {"id":7,"x":-1920,"y":120,"width":2560,"height":1440,"scale_milli":2000,"seat":"seat0"}
    ]"#;

    #[test]
    fn outputs_parse_valid_geometry_and_preserve_ids() {
        let outputs = parse_outputs(VALID_OUTPUTS).expect("valid outputs parse");
        assert_eq!(
            outputs,
            vec![
                Output {
                    id: 0,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                },
                Output {
                    id: 7,
                    x: -1920,
                    y: 120,
                    width: 2560,
                    height: 1440,
                    scale_milli: 2000,
                    seat: "seat0".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn outputs_forward_through_the_screens_payload() {
        let outputs = parse_outputs(VALID_OUTPUTS).expect("valid outputs parse");
        let payload = screens_payload(Value::Array(outputs.iter().map(Output::to_value).collect()));
        assert_eq!(
            payload,
            json!({
                "cmd": "report_outputs",
                "outputs": [
                    {
                        "id": 0,
                        "x": 0,
                        "y": 0,
                        "width": 1920,
                        "height": 1080,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                    {
                        "id": 7,
                        "x": -1920,
                        "y": 120,
                        "width": 2560,
                        "height": 1440,
                        "scale_milli": 2000,
                        "seat": "seat0",
                    },
                ],
            })
        );
    }

    #[test]
    fn outputs_reject_malformed_json_and_non_arrays() {
        assert!(matches!(parse_outputs("[{"), Err(OutputError::Json(_))));
        for payload in ["{}", "null", "3", "\"outputs\"", "true"] {
            assert_eq!(
                parse_outputs(payload).unwrap_err(),
                OutputError::NotArray,
                "payload {payload}"
            );
        }
    }

    #[test]
    fn outputs_reject_empty_and_oversized_lists() {
        assert_eq!(parse_outputs("[]").unwrap_err(), OutputError::Empty);

        let many = (0..(MAX_OUTPUTS + 1))
            .map(|id| {
                json!({
                    "id": id,
                    "x": 0,
                    "y": 0,
                    "width": 1920,
                    "height": 1080,
                    "scale_milli": 1000,
                    "seat": "seat0",
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            parse_outputs(&Value::Array(many).to_string()).unwrap_err(),
            OutputError::TooMany(MAX_OUTPUTS + 1)
        );
    }

    #[test]
    fn cursor_resync_requests_hide_after_extension_restart() {
        let mut cursor = CursorState::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        cursor.mark(true);
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        cursor.mark(false);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
    }

    #[test]
    fn outputs_reject_duplicate_ids() {
        let payload = r#"[
            {"id":3,"x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"},
            {"id":3,"x":1920,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"}
        ]"#;
        assert_eq!(
            parse_outputs(payload).unwrap_err(),
            OutputError::DuplicateId(3)
        );
    }

    #[test]
    fn outputs_reject_wrong_entry_shape_and_missing_fields() {
        assert_eq!(
            parse_outputs("[3]").unwrap_err(),
            OutputError::EntryNotObject(0)
        );
        for (payload, expected) in [
            (
                r#"[{"x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"}]"#,
                OutputError::MissingField(0, "id"),
            ),
            (
                r#"[{"id":0,"x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000}]"#,
                OutputError::MissingField(0, "seat"),
            ),
            (
                r#"[{"id":"0","x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":"seat0"}]"#,
                OutputError::InvalidField(0, "id"),
            ),
            (
                r#"[{"id":0,"x":0,"y":0,"width":1920,"height":1080,"scale_milli":1000,"seat":5}]"#,
                OutputError::InvalidField(0, "seat"),
            ),
        ] {
            assert_eq!(parse_outputs(payload).unwrap_err(), expected);
        }
    }

    #[test]
    fn outputs_reject_unusable_geometry() {
        for (field, value) in [
            ("id", "65536"),
            ("x", "2147483648"),
            ("width", "0"),
            ("width", "-1"),
            ("width", "32001"),
            ("height", "0"),
            ("scale_milli", "0"),
            ("scale_milli", "65536"),
        ] {
            let mut output = json!({
                "id": 0,
                "x": 0,
                "y": 0,
                "width": 1920,
                "height": 1080,
                "scale_milli": 1000,
                "seat": "seat0",
            });
            let replacement: Value = serde_json::from_str(value).expect("test number parses");
            output[field] = replacement;
            let payload = Value::Array(vec![output]).to_string();
            assert_eq!(
                parse_outputs(&payload).unwrap_err(),
                OutputError::InvalidField(0, field),
                "field {field} value {value}"
            );
        }
    }

    #[test]
    fn edge_accepts_each_outer_side_and_preserves_the_output_id() {
        for side in ["left", "right", "top", "bottom"] {
            let hint = edge_hint(65535, side, 10, 20, 1920, 1080).expect("edge is valid");
            assert_eq!(hint.output, 65535);
            assert_eq!(hint.side, side);
            assert_eq!((hint.x, hint.y), (10, 20));
            assert_eq!((hint.width, hint.height), (1920, 1080));
        }
    }

    #[test]
    fn edge_rejects_unknown_sides() {
        for side in ["Left", "LEFT", "centre", "", "right "] {
            assert_eq!(
                edge_hint(0, side, 0, 0, 1920, 1080).unwrap_err(),
                EdgeError::Side,
                "side {side:?}"
            );
        }
    }

    #[test]
    fn edge_rejects_negative_or_empty_geometry() {
        for (x, y, width, height) in [
            (-1, 0, 1920, 1080),
            (0, -1, 1920, 1080),
            (0, 0, 0, 1080),
            (0, 0, -1920, 1080),
            (0, 0, 1920, 0),
            (0, 0, 1920, -1080),
        ] {
            assert_eq!(
                edge_hint(0, "left", x, y, width, height).unwrap_err(),
                EdgeError::Geometry,
                "geometry ({x}, {y}, {width}, {height})"
            );
        }
    }

    #[test]
    fn edge_payload_matches_the_daemon_schema() {
        let hint = edge_hint(4, "bottom", 100, 1079, 1920, 1080).expect("edge is valid");
        assert_eq!(
            edge_payload(
                hint.output,
                hint.side,
                hint.x,
                hint.y,
                hint.width,
                hint.height
            ),
            json!({
                "cmd": "edge",
                "output": 4,
                "side": "bottom",
                "x": 100,
                "y": 1079,
                "width": 1920,
                "height": 1080,
            })
        );
    }

    #[test]
    fn cursor_state_follows_remote_focus_changes_only() {
        let mut cursor = CursorState::default();
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        cursor.mark(true);
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        cursor.mark(false);
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
    }

    #[test]
    fn cursor_state_restores_when_status_is_unavailable() {
        let mut cursor = CursorState::default();
        assert_eq!(cursor.update(None), CursorAction::None);
        cursor.mark(true);
        assert_eq!(cursor.update(None), CursorAction::Show);
        cursor.mark(false);
        assert_eq!(cursor.update(None), CursorAction::None);
    }

    #[test]
    fn failed_cursor_requests_are_retried_by_the_next_poll() {
        let mut cursor = CursorState::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        // The request failed, so the applied state is still visible.
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        cursor.mark(true);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
    }

    #[test]
    fn rate_limit_allows_the_first_error_then_suppresses_the_burst() {
        let mut limit = RateLimit::new(LOG_INTERVAL);
        let start = Instant::now();
        assert!(limit.allow(start));
        assert!(!limit.allow(start + Duration::from_millis(1)));
        assert!(!limit.allow(start + LOG_INTERVAL - Duration::from_millis(1)));
        assert!(limit.allow(start + LOG_INTERVAL));
        assert!(!limit.allow(start + LOG_INTERVAL + Duration::from_millis(1)));
    }

    #[test]
    fn retry_backoff_doubles_and_stays_bounded() {
        assert_eq!(next_backoff(RETRY_INITIAL), Duration::from_millis(500));
        assert_eq!(
            next_backoff(Duration::from_millis(500)),
            Duration::from_millis(1000)
        );
        assert_eq!(next_backoff(RETRY_MAX), RETRY_MAX);
        assert_eq!(
            next_backoff(Duration::from_secs(60)),
            RETRY_MAX,
            "backoff never exceeds the cap"
        );
    }

    #[test]
    fn visual_cues_gate_on_setting_and_deduplicate_sequences() {
        let mut state = VisualCueState::default();
        let first = VisualCue::edge_flash(1, 0, limina_proto::Side::Right);
        assert_eq!(state.update(false, Some(&first)), VisualAction::None);
        assert_eq!(state.update(false, None), VisualAction::None);
        assert_eq!(
            state.update(true, Some(&first)),
            VisualAction::Show(first.clone())
        );
        assert_eq!(state.update(true, Some(&first)), VisualAction::None);
        let second = VisualCue::enter(2, 1, limina_proto::Side::Left, 12, 34);
        assert_eq!(
            state.update(true, Some(&second)),
            VisualAction::Show(second.clone())
        );
        assert_eq!(state.update(true, Some(&first)), VisualAction::None);
    }

    #[test]
    fn visual_cues_clear_when_disabled_or_withdrawn_and_accept_restart() {
        let mut state = VisualCueState::default();
        let cue = VisualCue::identify_screen(5, 0);
        assert_eq!(
            state.update(true, Some(&cue)),
            VisualAction::Show(cue.clone())
        );
        assert_eq!(state.update(true, None), VisualAction::Clear);
        assert_eq!(state.update(true, None), VisualAction::None);
        let restarted = VisualCue::edge_flash(1, 0, limina_proto::Side::Top);
        assert_eq!(
            state.update(true, Some(&restarted)),
            VisualAction::Show(restarted.clone())
        );

        assert_eq!(state.update(false, Some(&restarted)), VisualAction::Clear);
        assert_eq!(state.update(false, Some(&restarted)), VisualAction::None);
        let reenabled = VisualCue::edge_flash(1, 0, limina_proto::Side::Bottom);
        assert_eq!(
            state.update(true, Some(&reenabled)),
            VisualAction::Show(reenabled)
        );
    }

    #[test]
    fn visual_cues_ignore_invalid_payloads() {
        let mut state = VisualCueState::default();
        let invalid = VisualCue {
            sequence: 1,
            kind: VisualCueKind::EdgeFlash,
            output: 0,
            side: None,
            x: None,
            y: None,
            calibration: None,
            duration_ms: 350,
        };
        assert_eq!(state.update(true, Some(&invalid)), VisualAction::None);
        let valid = VisualCue::edge_flash(2, 0, limina_proto::Side::Left);
        assert_eq!(state.update(true, Some(&valid)), VisualAction::Show(valid));
    }
}
