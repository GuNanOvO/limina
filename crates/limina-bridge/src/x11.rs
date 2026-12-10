//! X11 bridge: XRandR monitor geometry for edge hints and XFixes cursor
//! visibility.
//! The blocking poll loop runs on its own thread. A stop flag lets the async
//! dispatcher end it on SIGTERM/Ctrl-C; an RAII guard always restores the
//! cursor, including error paths.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use limina_ipc::{Reply, Status};
use serde_json::{Value, json};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, Window};

use crate::{STATUS_FRAME, edge_payload, encode_frame, parse_reply, screens_payload};

const POLL_INTERVAL: Duration = Duration::from_millis(16);
const SCREEN_POLL: Duration = Duration::from_millis(250);
const STATUS_POLL: Duration = Duration::from_millis(50);
const STATUS_TIMEOUT: Duration = Duration::from_millis(100);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(500);
const REPORT_RETRY: Duration = Duration::from_millis(1000);

/// Pixels of pointer travel that still count as resting on an edge.
const EDGE_TOLERANCE: i32 = 1;
/// RandR rectangles can round by a pixel or two on scaled outputs.
const SEAM_TOLERANCE: i32 = 2;
/// Consecutive status misses before a hidden cursor is restored.
const STATUS_MISS_LIMIT: u8 = 2;

/// A logical X11 monitor rectangle in root coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Monitor {
    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

/// One outer-edge hit, relative to the monitor that owns the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeHit {
    pub output: u16,
    pub side: &'static str,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// One-shot edge latch. A successful `edge` hint disarms that side until the
/// pointer leaves it, matching the KWin script: a parked pointer must not keep
/// handing focus back after the peer returns it. A rejected hint is retried
/// after the repeat interval.
#[derive(Debug, Default)]
pub struct EdgeGate {
    latched: Option<(u16, &'static str)>,
    rejected: Option<(Instant, u16, &'static str)>,
}

impl EdgeGate {
    /// Returns a hit only when it should be sent. Call [`accept`](Self::accept)
    /// or [`reject`](Self::reject) with the request result.
    pub fn update(&mut self, hit: Option<EdgeHit>, now: Instant) -> Option<EdgeHit> {
        let Some(hit) = hit else {
            self.latched = None;
            self.rejected = None;
            return None;
        };
        let key = (hit.output, hit.side);
        if self.latched == Some(key) {
            return None;
        }
        if let Some((until, output, side)) = self.rejected {
            if (output, side) == key && now < until {
                return None;
            }
        }
        self.rejected = None;
        Some(hit)
    }

    pub fn accept(&mut self, hit: EdgeHit) {
        self.latched = Some((hit.output, hit.side));
        self.rejected = None;
    }

    pub fn reject(&mut self, hit: EdgeHit, now: Instant, repeat: Duration) {
        self.latched = None;
        self.rejected = Some((now + repeat, hit.output, hit.side));
    }
}

/// Put monitors in the same order as the KWin script: left to right, then top
/// to bottom, then by name. The index in this order is the output id the
/// daemon sees.
pub fn sort_monitors(monitors: &mut [Monitor]) {
    monitors.sort_by(|a, b| (a.x, a.y, &a.name).cmp(&(b.x, b.y, &b.name)));
}

/// Build a `report_outputs` control frame from the sorted monitor list.
pub fn report_outputs_payload(monitors: &[Monitor]) -> Value {
    let outputs = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            json!({
                "id": output_id(index),
                "x": monitor.x,
                "y": monitor.y,
                "width": output_dimension(monitor.width),
                "height": output_dimension(monitor.height),
                "scale_milli": 1000,
                "seat": "seat0",
            })
        })
        .collect::<Vec<_>>();
    screens_payload(Value::Array(outputs))
}

/// Find the workspace outer edge at a root-coordinate pointer position.
/// A boundary shared with another monitor on the same along-range is an
/// internal seam and produces no hit. Monitor rectangles are expected to be
/// sorted by [`sort_monitors`].
pub fn edge_at(monitors: &[Monitor], root_x: i32, root_y: i32) -> Option<EdgeHit> {
    let index = monitor_at(monitors, root_x, root_y)?;
    let monitor = &monitors[index];
    for side in ["left", "right", "top", "bottom"] {
        if !on_side(monitor, side, root_x, root_y)
            || has_neighbour(monitors, index, side, root_x, root_y)
        {
            continue;
        }
        return Some(EdgeHit {
            output: output_id(index),
            side,
            x: root_x - monitor.x,
            y: root_y - monitor.y,
            width: monitor.width,
            height: monitor.height,
        });
    }
    None
}

fn monitor_at(monitors: &[Monitor], x: i32, y: i32) -> Option<usize> {
    monitors.iter().position(|monitor| {
        x >= monitor.x && x < monitor.right() && y >= monitor.y && y < monitor.bottom()
    })
}

fn on_side(monitor: &Monitor, side: &str, x: i32, y: i32) -> bool {
    match side {
        "left" => x <= monitor.x + EDGE_TOLERANCE,
        "right" => x >= monitor.right() - 1 - EDGE_TOLERANCE,
        "top" => y <= monitor.y + EDGE_TOLERANCE,
        "bottom" => y >= monitor.bottom() - 1 - EDGE_TOLERANCE,
        _ => false,
    }
}

fn has_neighbour(monitors: &[Monitor], index: usize, side: &str, x: i32, y: i32) -> bool {
    let monitor = &monitors[index];
    monitors.iter().enumerate().any(|(other_index, other)| {
        if other_index == index || same_rect(monitor, other) {
            return false;
        }
        let adjacent = match side {
            "left" => (monitor.x - other.right()).abs() <= SEAM_TOLERANCE,
            "right" => (other.x - monitor.right()).abs() <= SEAM_TOLERANCE,
            "top" => (monitor.y - other.bottom()).abs() <= SEAM_TOLERANCE,
            "bottom" => (other.y - monitor.bottom()).abs() <= SEAM_TOLERANCE,
            _ => return false,
        };
        if !adjacent {
            return false;
        }
        match side {
            "left" | "right" => {
                y >= other.y - SEAM_TOLERANCE && y <= other.bottom() + SEAM_TOLERANCE
            }
            _ => x >= other.x - SEAM_TOLERANCE && x <= other.right() + SEAM_TOLERANCE,
        }
    })
}

fn same_rect(a: &Monitor, b: &Monitor) -> bool {
    a.x == b.x && a.y == b.y && a.width == b.width && a.height == b.height
}

fn output_id(index: usize) -> u16 {
    u16::try_from(index).unwrap_or(u16::MAX)
}

fn output_dimension(value: i32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Cursor state derived from daemon status polling.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CursorVisibility {
    hidden: bool,
    status_misses: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorAction {
    Hide,
    Show,
    None,
}

impl CursorVisibility {
    /// Feed one status poll. `Some(remote)` means the status was read and
    /// reports whether a remote peer owns focus; `None` means the daemon was
    /// unavailable.
    pub fn update(&mut self, remote: Option<bool>) -> CursorAction {
        match remote {
            Some(remote) => {
                self.status_misses = 0;
                match (remote, self.hidden) {
                    (true, false) => {
                        self.hidden = true;
                        CursorAction::Hide
                    }
                    (false, true) => {
                        self.hidden = false;
                        CursorAction::Show
                    }
                    _ => CursorAction::None,
                }
            }
            None => {
                self.status_misses = self.status_misses.saturating_add(1);
                if self.hidden && self.status_misses >= STATUS_MISS_LIMIT {
                    self.hidden = false;
                    CursorAction::Show
                } else {
                    CursorAction::None
                }
            }
        }
    }

    /// Record the real cursor state after a failed XFixes request so the next
    /// poll retries in the right direction.
    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    #[cfg(test)]
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }
}

struct HiddenCursor<'a, C: Connection + ?Sized> {
    connection: &'a C,
    window: Window,
    hidden: bool,
}

impl<'a, C: Connection + ?Sized> HiddenCursor<'a, C> {
    fn new(connection: &'a C, window: Window) -> Self {
        Self {
            connection,
            window,
            hidden: false,
        }
    }

    fn hide(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.hidden {
            return Ok(());
        }
        x11rb::protocol::xfixes::hide_cursor(self.connection, self.window)?.check()?;
        self.connection.flush()?;
        self.hidden = true;
        Ok(())
    }

    fn show(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !self.hidden {
            return Ok(());
        }
        x11rb::protocol::xfixes::show_cursor(self.connection, self.window)?.check()?;
        self.connection.flush()?;
        self.hidden = false;
        Ok(())
    }

    fn is_hidden(&self) -> bool {
        self.hidden
    }
}

impl<C: Connection + ?Sized> Drop for HiddenCursor<'_, C> {
    fn drop(&mut self) {
        // Every hide path (normal exit, daemon loss, signal, error) funnels
        // through here, so a visible cursor is never left behind.
        if self.hidden {
            let _ = x11rb::protocol::xfixes::show_cursor(self.connection, self.window);
            let _ = self.connection.flush();
        }
    }
}

struct ControlLink {
    socket: PathBuf,
    stream: Option<BufReader<UnixStream>>,
}

impl ControlLink {
    fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            stream: None,
        }
    }

    fn request(&mut self, payload: &Value) -> Option<Reply> {
        let result = self.try_request(payload);
        if result.is_none() {
            self.stream = None;
        }
        result
    }

    fn try_request(&mut self, payload: &Value) -> Option<Reply> {
        let line = encode_frame(payload).ok()?;
        if self.stream.is_none() {
            self.stream = connect(&self.socket, REQUEST_TIMEOUT);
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

fn connect(socket: &Path, timeout: Duration) -> Option<BufReader<UnixStream>> {
    let stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    Some(BufReader::new(stream))
}

fn read_status(socket: &Path, connection: &mut Option<BufReader<UnixStream>>) -> Option<Status> {
    let result = read_status_inner(socket, connection);
    if result.is_none() {
        *connection = None;
    }
    result
}

fn read_status_inner(
    socket: &Path,
    connection: &mut Option<BufReader<UnixStream>>,
) -> Option<Status> {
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

fn query_monitors<C: Connection>(
    connection: &C,
    root: Window,
) -> Result<Vec<Monitor>, Box<dyn std::error::Error + Send + Sync>> {
    let reply = connection.randr_get_monitors(root, true)?.reply()?;
    let mut monitors = Vec::with_capacity(reply.monitors.len());
    for info in reply.monitors {
        let name = match connection.get_atom_name(info.name)?.reply() {
            Ok(reply) => String::from_utf8_lossy(&reply.name).into_owned(),
            Err(_) => String::new(),
        };
        monitors.push(Monitor {
            name,
            x: i32::from(info.x),
            y: i32::from(info.y),
            width: i32::from(info.width),
            height: i32::from(info.height),
        });
    }
    sort_monitors(&mut monitors);
    Ok(monitors)
}

/// Run the X11 backend until a shutdown signal arrives.
pub async fn run(
    socket: PathBuf,
    repeat: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let mut worker = tokio::task::spawn_blocking(move || run_loop(socket, repeat, worker_stop));
    let signal = tokio::select! {
        result = &mut worker => {
            result??;
            return Ok(());
        }
        signal = crate::shutdown_signal() => signal,
    };
    stop.store(true, Ordering::SeqCst);
    worker.await??;
    signal?;
    Ok(())
}

fn run_loop(
    socket: PathBuf,
    repeat: Duration,
    stop: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (connection, screen_num) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen_num].root;
    let randr_version = connection
        .randr_query_version(1, 5)?
        .reply()
        .map_err(|err| format!("XRandR 1.5 unavailable: {err}"))?;
    if randr_version.major_version < 1
        || (randr_version.major_version == 1 && randr_version.minor_version < 5)
    {
        return Err(format!(
            "XRandR 1.5 required for monitor geometry (server reports {}.{})",
            randr_version.major_version, randr_version.minor_version
        )
        .into());
    }
    // Missing XFixes is not fatal: only cursor hiding needs it, and the edge
    // bridge must keep running. The extension check itself can fail before a
    // cookie is returned, so handle both layers.
    let cursor_control = match connection.xfixes_query_version(5, 0) {
        Ok(cookie) => match cookie.reply() {
            Ok(_) => true,
            Err(err) => {
                eprintln!("limina-bridge: XFixes unavailable, cursor hiding disabled: {err}");
                false
            }
        },
        Err(err) => {
            eprintln!("limina-bridge: XFixes unavailable, cursor hiding disabled: {err}");
            false
        }
    };

    let mut monitors = query_monitors(&connection, root)?;
    if monitors.is_empty() {
        return Err("XRandR reported no active monitors".into());
    }

    let mut link = ControlLink::new(socket.clone());
    let mut last_reported: Option<Vec<Monitor>> = None;
    let mut report_retry_at = Instant::now();
    let mut report_error_logged = false;
    let mut monitor_error_logged = false;
    let mut edge_gate = EdgeGate::default();
    let mut status_connection: Option<BufReader<UnixStream>> = None;
    let mut next_status = Instant::now();
    let mut next_screens = Instant::now() + SCREEN_POLL;
    let mut visibility = CursorVisibility::default();
    let mut cursor = HiddenCursor::new(&connection, root);
    let mut cursor_error_logged = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();

        if now >= next_screens {
            match query_monitors(&connection, root) {
                Ok(current) if !current.is_empty() => {
                    monitors = current;
                    monitor_error_logged = false;
                }
                Ok(_) => {}
                Err(err) => {
                    if !monitor_error_logged {
                        eprintln!("limina-bridge: monitor query failed: {err}");
                        monitor_error_logged = true;
                    }
                }
            }
            next_screens = now + SCREEN_POLL;
        }

        let needs_report = last_reported.as_ref() != Some(&monitors);
        if needs_report && now >= report_retry_at {
            if link
                .request(&report_outputs_payload(&monitors))
                .is_some_and(|reply| reply.ok)
            {
                last_reported = Some(monitors.clone());
                report_error_logged = false;
            } else {
                report_retry_at = Instant::now() + REPORT_RETRY;
                if !report_error_logged {
                    eprintln!("limina-bridge: could not report outputs to the daemon");
                    report_error_logged = true;
                }
            }
        }

        let pointer = connection.query_pointer(root)?.reply()?;
        let hit = if pointer.same_screen {
            edge_at(
                &monitors,
                i32::from(pointer.root_x),
                i32::from(pointer.root_y),
            )
        } else {
            None
        };
        if let Some(hit) = edge_gate.update(hit, Instant::now()) {
            let accepted = link
                .request(&edge_payload(
                    hit.output, hit.side, hit.x, hit.y, hit.width, hit.height,
                ))
                .is_some_and(|reply| reply.ok);
            let now = Instant::now();
            if accepted {
                edge_gate.accept(hit);
            } else {
                edge_gate.reject(hit, now, repeat);
            }
        }

        if now >= next_status {
            next_status = now + STATUS_POLL;
            let remote = read_status(&socket, &mut status_connection)
                .map(|status| status.enabled && status.peer.is_some());
            if cursor_control {
                match visibility.update(remote) {
                    CursorAction::Hide => {
                        if let Err(err) = cursor.hide() {
                            visibility.set_hidden(false);
                            if !cursor_error_logged {
                                eprintln!("limina-bridge: could not hide cursor: {err}");
                                cursor_error_logged = true;
                            }
                        } else {
                            cursor_error_logged = false;
                        }
                    }
                    CursorAction::Show => {
                        if let Err(err) = cursor.show() {
                            visibility.set_hidden(true);
                            if !cursor_error_logged {
                                eprintln!("limina-bridge: could not show cursor: {err}");
                                cursor_error_logged = true;
                            }
                        } else {
                            cursor_error_logged = false;
                        }
                    }
                    CursorAction::None => {}
                }
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }

    if cursor.is_hidden() {
        if let Err(err) = cursor.show() {
            eprintln!("limina-bridge: failed to restore cursor: {err}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: i32, height: i32) -> Monitor {
        Monitor {
            name: name.to_owned(),
            x,
            y,
            width,
            height,
        }
    }

    fn sorted(mut monitors: Vec<Monitor>) -> Vec<Monitor> {
        sort_monitors(&mut monitors);
        monitors
    }

    fn hit(output: u16, side: &'static str, x: i32, y: i32, width: i32, height: i32) -> EdgeHit {
        EdgeHit {
            output,
            side,
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn output_payload_sorts_monitors_and_assigns_stable_ids() {
        let monitors = sorted(vec![
            monitor("DP-1", 2560, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 2560, 1440),
        ]);
        assert_eq!(
            report_outputs_payload(&monitors),
            json!({
                "cmd": "report_outputs",
                "outputs": [
                    {
                        "id": 0,
                        "x": 0,
                        "y": 0,
                        "width": 2560,
                        "height": 1440,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                    {
                        "id": 1,
                        "x": 2560,
                        "y": 0,
                        "width": 1920,
                        "height": 1080,
                        "scale_milli": 1000,
                        "seat": "seat0",
                    },
                ],
            })
        );
    }

    #[test]
    fn output_payload_preserves_negative_offsets() {
        let monitors = sorted(vec![
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("DP-2", -2560, 120, 2560, 1440),
        ]);
        let payload = report_outputs_payload(&monitors);
        let outputs = payload["outputs"].as_array().expect("outputs array");
        assert_eq!(outputs[0]["x"], -2560);
        assert_eq!(outputs[0]["y"], 120);
        assert_eq!(outputs[1]["x"], 0);
    }

    #[test]
    fn single_monitor_reports_each_outer_edge_relative_to_the_monitor() {
        let monitors = [monitor("eDP-1", 0, 0, 1920, 1080)];
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 1919, 500),
            Some(hit(0, "right", 1919, 500, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 500, 0),
            Some(hit(0, "top", 500, 0, 1920, 1080))
        );
        assert_eq!(
            edge_at(&monitors, 500, 1079),
            Some(hit(0, "bottom", 500, 1079, 1920, 1080))
        );
        assert_eq!(edge_at(&monitors, 500, 500), None);
    }

    #[test]
    fn horizontal_neighbour_is_an_internal_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 0, 2560, 1440),
        ]);
        assert_eq!(edge_at(&monitors, 1919, 700), None);
        assert_eq!(edge_at(&monitors, 1920, 700), None);
    }

    #[test]
    fn vertical_neighbour_is_an_internal_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 0, 1080, 1920, 1080),
        ]);
        assert_eq!(edge_at(&monitors, 500, 1079), None);
        assert_eq!(edge_at(&monitors, 500, 1080), None);
        assert_eq!(
            edge_at(&monitors, 500, 2159),
            Some(hit(1, "bottom", 500, 1079, 1920, 1080))
        );
    }

    #[test]
    fn diagonal_neighbour_does_not_cover_the_seam() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 1080, 1920, 1080),
        ]);
        assert_eq!(
            edge_at(&monitors, 1919, 500),
            Some(hit(0, "right", 1919, 500, 1920, 1080))
        );
    }

    #[test]
    fn multi_output_offsets_produce_output_relative_coordinates() {
        let monitors = sorted(vec![
            monitor("HDMI-1", 0, 0, 1920, 1080),
            monitor("DP-1", 1920, 1080, 2560, 1440),
        ]);
        assert_eq!(
            edge_at(&monitors, 4479, 2000),
            Some(hit(1, "right", 2559, 920, 2560, 1440))
        );
        assert_eq!(
            edge_at(&monitors, 3000, 2519),
            Some(hit(1, "bottom", 1080, 1439, 2560, 1440))
        );
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
    }

    #[test]
    fn mirrored_monitors_do_not_create_a_seam() {
        let monitors = [
            monitor("eDP-1", 0, 0, 1920, 1080),
            monitor("HDMI-1", 0, 0, 1920, 1080),
        ];
        assert_eq!(
            edge_at(&monitors, 0, 500),
            Some(hit(0, "left", 0, 500, 1920, 1080))
        );
    }

    #[test]
    fn cursor_starts_visible_and_follows_remote_focus() {
        let mut cursor = CursorVisibility::default();
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert!(cursor.is_hidden());
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(Some(false)), CursorAction::None);
    }

    #[test]
    fn cursor_restores_after_consecutive_status_misses() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert!(cursor.is_hidden());
        assert_eq!(cursor.update(None), CursorAction::Show);
        assert!(!cursor.is_hidden());
        assert_eq!(cursor.update(None), CursorAction::None);
    }

    #[test]
    fn status_recovery_resets_the_miss_counter() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert_eq!(cursor.update(Some(true)), CursorAction::None);
        assert_eq!(cursor.update(None), CursorAction::None);
        assert_eq!(cursor.update(None), CursorAction::Show);
    }

    #[test]
    fn failed_hide_retries_on_the_next_remote_poll() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        cursor.set_hidden(false);
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
    }

    #[test]
    fn failed_show_retries_on_the_next_local_poll() {
        let mut cursor = CursorVisibility::default();
        assert_eq!(cursor.update(Some(true)), CursorAction::Hide);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
        cursor.set_hidden(true);
        assert_eq!(cursor.update(Some(false)), CursorAction::Show);
    }

    #[test]
    fn accepted_edge_is_latched_until_the_pointer_leaves() {
        let mut gate = EdgeGate::default();
        let edge = hit(0, "right", 1919, 500, 1920, 1080);
        let now = Instant::now();
        assert_eq!(gate.update(Some(edge), now), Some(edge));
        gate.accept(edge);
        assert_eq!(gate.update(Some(edge), now + Duration::from_secs(1)), None);
        assert_eq!(gate.update(None, now + Duration::from_secs(2)), None);
        assert_eq!(
            gate.update(Some(edge), now + Duration::from_secs(2)),
            Some(edge)
        );
    }

    #[test]
    fn rejected_edge_retries_after_the_repeat_interval() {
        let mut gate = EdgeGate::default();
        let edge = hit(0, "right", 1919, 500, 1920, 1080);
        let now = Instant::now();
        let repeat = Duration::from_millis(40);
        assert_eq!(gate.update(Some(edge), now), Some(edge));
        gate.reject(edge, now, repeat);
        assert_eq!(
            gate.update(Some(edge), now + Duration::from_millis(10)),
            None
        );
        assert_eq!(
            gate.update(Some(edge), now + repeat),
            Some(edge),
            "a rejected hint must be retried"
        );
    }

    #[test]
    fn a_different_edge_is_not_blocked_by_the_previous_latch() {
        let mut gate = EdgeGate::default();
        let right = hit(0, "right", 1919, 500, 1920, 1080);
        let top = hit(0, "top", 500, 0, 1920, 1080);
        let now = Instant::now();
        assert_eq!(gate.update(Some(right), now), Some(right));
        gate.accept(right);
        assert_eq!(
            gate.update(Some(top), now + Duration::from_millis(1)),
            Some(top)
        );
    }
}
