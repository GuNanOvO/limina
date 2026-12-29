//! Follow status stream changes as NDJSON or human-readable lines.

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
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use limina_ipc::{BlockingControlClient, Command, Reply, ReplyCode};
use serde::Serialize;
use serde_json::Value;

use crate::support::{control_connection_error, fail_for, fail_reply_for};

const RECONNECT_MIN_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FocusView {
    peer: Option<String>,
    mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CaptureView {
    capture: String,
    capture_effective: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PeerState {
    peer_id: String,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SnapshotState {
    focus: FocusView,
    capture: CaptureView,
    game_mode_active: bool,
    edge_suppressed: bool,
    connected_peers: Vec<PeerState>,
}

impl SnapshotState {
    fn from_status(status: &Value) -> Self {
        Self {
            focus: FocusView {
                peer: optional_string(status, "peer"),
                mode: string_at(status, "mode"),
            },
            capture: CaptureView {
                capture: string_at(status, "capture"),
                capture_effective: bool_at(status, "capture_effective"),
            },
            game_mode_active: bool_from_any(status, &["game_mode_active", "game_mode"]),
            edge_suppressed: bool_at(status, "edge_suppressed"),
            connected_peers: connected_peers(status),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum WatchEvent {
    InitialSnapshot { snapshot: SnapshotState },
    FocusChanged { from: FocusView, to: FocusView },
    PeerConnected { peer_id: String, name: String },
    PeerDisconnected { peer_id: String, name: String },
    CaptureChanged { from: CaptureView, to: CaptureView },
    GameModeChanged { previous: bool, active: bool },
    EdgeSuppressChanged { previous: bool, suppressed: bool },
    Reconnected { attempts: u32 },
}

impl WatchEvent {
    fn human_line(&self) -> String {
        match self {
            Self::InitialSnapshot { snapshot } => format!(
                "initial snapshot: focus {}, capture {}, game mode {}, edge suppress {}, {} connected peer(s)",
                focus_label(&snapshot.focus),
                capture_label(&snapshot.capture),
                on_off(snapshot.game_mode_active),
                on_off(snapshot.edge_suppressed),
                snapshot.connected_peers.len()
            ),
            Self::FocusChanged { from, to } => {
                format!("focus: {} -> {}", focus_label(from), focus_label(to))
            }
            Self::PeerConnected { peer_id, name } => {
                format!("peer connected: {} ({peer_id})", display_peer_name(name))
            }
            Self::PeerDisconnected { peer_id, name } => {
                format!("peer disconnected: {} ({peer_id})", display_peer_name(name))
            }
            Self::CaptureChanged { from, to } => {
                format!("capture: {} -> {}", capture_label(from), capture_label(to))
            }
            Self::GameModeChanged { previous, active } => {
                format!("game mode: {} -> {}", on_off(*previous), on_off(*active))
            }
            Self::EdgeSuppressChanged {
                previous,
                suppressed,
            } => format!(
                "edge suppress: {} -> {}",
                on_off(*previous),
                on_off(*suppressed)
            ),
            Self::Reconnected { attempts } => {
                format!("reconnected after {attempts} attempt(s)")
            }
        }
    }
}

fn focus_label(focus: &FocusView) -> &str {
    focus.peer.as_deref().unwrap_or("self")
}

fn capture_label(capture: &CaptureView) -> String {
    if capture.capture_effective {
        format!("{} (active)", capture.capture)
    } else {
        format!("{} (inactive)", capture.capture)
    }
}

fn display_peer_name(name: &str) -> &str {
    let name = name.trim();
    if name.is_empty() {
        "unnamed peer"
    } else {
        name
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn optional_string(status: &Value, key: &str) -> Option<String> {
    status
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn string_at(status: &Value, key: &str) -> String {
    status
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn bool_at(status: &Value, key: &str) -> bool {
    status.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn bool_from_any(status: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .find_map(|key| status.get(*key).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn connected_peers(status: &Value) -> Vec<PeerState> {
    let Some(items) = status.get("peers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut peers = std::collections::BTreeMap::new();
    for item in items {
        if !bool_at(item, "connected") {
            continue;
        }
        let Some(peer_id) = optional_string(item, "peer_id") else {
            continue;
        };
        peers.insert(peer_id, string_at(item, "name"));
    }
    peers
        .into_iter()
        .map(|(peer_id, name)| PeerState { peer_id, name })
        .collect()
}

fn diff_snapshots(previous: &SnapshotState, current: &SnapshotState) -> Vec<WatchEvent> {
    let mut events = Vec::new();
    if previous.focus != current.focus {
        events.push(WatchEvent::FocusChanged {
            from: previous.focus.clone(),
            to: current.focus.clone(),
        });
    }
    let previous_peers: BTreeSet<&str> = previous
        .connected_peers
        .iter()
        .map(|peer| peer.peer_id.as_str())
        .collect();
    let current_peers: BTreeSet<&str> = current
        .connected_peers
        .iter()
        .map(|peer| peer.peer_id.as_str())
        .collect();
    for peer in &current.connected_peers {
        if !previous_peers.contains(peer.peer_id.as_str()) {
            events.push(WatchEvent::PeerConnected {
                peer_id: peer.peer_id.clone(),
                name: peer.name.clone(),
            });
        }
    }
    for peer in &previous.connected_peers {
        if !current_peers.contains(peer.peer_id.as_str()) {
            events.push(WatchEvent::PeerDisconnected {
                peer_id: peer.peer_id.clone(),
                name: peer.name.clone(),
            });
        }
    }
    if previous.capture != current.capture {
        events.push(WatchEvent::CaptureChanged {
            from: previous.capture.clone(),
            to: current.capture.clone(),
        });
    }
    if previous.game_mode_active != current.game_mode_active {
        events.push(WatchEvent::GameModeChanged {
            previous: previous.game_mode_active,
            active: current.game_mode_active,
        });
    }
    if previous.edge_suppressed != current.edge_suppressed {
        events.push(WatchEvent::EdgeSuppressChanged {
            previous: previous.edge_suppressed,
            suppressed: current.edge_suppressed,
        });
    }
    events
}

#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Backoff {
    fn new() -> Self {
        Self {
            next: RECONNECT_MIN_DELAY,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(RECONNECT_MAX_DELAY);
        delay
    }

    fn reset(&mut self) {
        self.next = RECONNECT_MIN_DELAY;
    }
}

struct Snapshot {
    value: Value,
    raw: String,
}

enum ReadOutcome {
    Snapshot(Snapshot),
    Idle,
    Closed,
    Invalid(String),
    Failed(io::Error),
}

#[derive(Debug)]
enum WatchFailure {
    Reply(Box<Reply>),
    Retryable(String),
    Message(String),
    ClosedPipe,
}

impl WatchFailure {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
}

pub(crate) fn watch_command(socket: &Path, json: bool, raw: bool, reconnect: bool) -> ExitCode {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match watch(socket, json, raw, reconnect, &mut out) {
        Ok(()) | Err(WatchFailure::ClosedPipe) => ExitCode::SUCCESS,
        Err(WatchFailure::Reply(reply)) => fail_reply_for(reply.as_ref(), json),
        Err(WatchFailure::Retryable(message) | WatchFailure::Message(message)) => {
            fail_for(json, message)
        }
    }
}

fn watch(
    socket: &Path,
    json: bool,
    raw: bool,
    reconnect: bool,
    out: &mut impl Write,
) -> Result<(), WatchFailure> {
    let (mut client, initial) = open_subscription(socket)?;
    let mut previous = None;
    emit_snapshot(out, &initial, &mut previous, json, raw)?;
    let mut backoff = Backoff::new();
    let mut line = String::new();
    loop {
        match read_snapshot(&mut client, &mut line) {
            ReadOutcome::Snapshot(snapshot) => {
                emit_snapshot(out, &snapshot, &mut previous, json, raw)?;
            }
            ReadOutcome::Idle => {}
            ReadOutcome::Closed => {
                if !reconnect {
                    return Err(WatchFailure::Message(
                        "status stream closed by the Limina service. Rerun with --reconnect to keep watching."
                            .to_owned(),
                    ));
                }
                client = reconnect_and_emit(socket, &mut backoff, json, raw, out, &mut previous)?;
            }
            ReadOutcome::Invalid(message) => {
                return Err(WatchFailure::Message(message));
            }
            ReadOutcome::Failed(err) => {
                if !reconnect {
                    return Err(WatchFailure::Message(format!(
                        "status stream from Limina at {} failed: {err}",
                        socket.display()
                    )));
                }
                client = reconnect_and_emit(socket, &mut backoff, json, raw, out, &mut previous)?;
            }
        }
    }
}

fn reconnect_and_emit(
    socket: &Path,
    backoff: &mut Backoff,
    json: bool,
    raw: bool,
    out: &mut impl Write,
    previous: &mut Option<SnapshotState>,
) -> Result<BlockingControlClient, WatchFailure> {
    let (client, snapshot) = reconnect_subscription(socket, backoff, json, raw, out)?;
    emit_snapshot(out, &snapshot, previous, json, raw)?;
    Ok(client)
}

/// Reopen the status stream. Diff mode emits a `reconnected` event; raw mode
/// stays snapshot-only so every output line remains a complete Status object.
fn reconnect_subscription(
    socket: &Path,
    backoff: &mut Backoff,
    json: bool,
    raw: bool,
    out: &mut impl Write,
) -> Result<(BlockingControlClient, Snapshot), WatchFailure> {
    let mut attempts: u32 = 0;
    loop {
        std::thread::sleep(backoff.next_delay());
        attempts = attempts.saturating_add(1);
        match open_subscription(socket) {
            Ok((client, snapshot)) => {
                backoff.reset();
                if !raw {
                    write_event(out, &WatchEvent::Reconnected { attempts }, json)?;
                }
                return Ok((client, snapshot));
            }
            Err(error) if error.is_retryable() => continue,
            Err(error) => return Err(error),
        }
    }
}

fn open_subscription(socket: &Path) -> Result<(BlockingControlClient, Snapshot), WatchFailure> {
    let mut client = BlockingControlClient::connect(socket)
        .map_err(|err| WatchFailure::Retryable(control_connection_error(socket, &err)))?;
    let hello = client
        .handshake(env!("CARGO_PKG_VERSION"))
        .map_err(|err| WatchFailure::Retryable(control_connection_error(socket, &err)))?;
    if !hello.ok {
        return Err(WatchFailure::Message(
            if hello.code == Some(ReplyCode::VersionMismatch) {
                hello.message
            } else {
                format!("Limina version handshake failed: {}", hello.message)
            },
        ));
    }
    let request = serde_json::to_string(&Command::StatusSubscribe)
        .map_err(|err| WatchFailure::Message(format!("cannot encode Limina command: {err}")))?;
    let response = client
        .request(&request)
        .map_err(|err| WatchFailure::Retryable(control_connection_error(socket, &err)))?;
    let trimmed = response.trim();
    let reply: Reply = serde_json::from_str(trimmed).map_err(|err| invalid_reply(socket, &err))?;
    if !reply.ok {
        return Err(WatchFailure::Reply(Box::new(reply)));
    }
    let envelope: Value =
        serde_json::from_str(trimmed).map_err(|err| invalid_reply(socket, &err))?;
    let status = envelope
        .get("status")
        .filter(|status| status.is_object())
        .cloned()
        .ok_or_else(|| WatchFailure::Message("daemon returned no status".to_owned()))?;
    let raw = serde_json::to_string(&status)
        .map_err(|err| WatchFailure::Message(format!("cannot encode status snapshot: {err}")))?;
    Ok((client, Snapshot { value: status, raw }))
}

fn invalid_reply(socket: &Path, err: &impl std::fmt::Display) -> WatchFailure {
    WatchFailure::Message(format!(
        "invalid reply from Limina at {}: {err}; run `limina diag` for details.",
        socket.display()
    ))
}

fn read_snapshot(client: &mut BlockingControlClient, line: &mut String) -> ReadOutcome {
    line.clear();
    match client.read_line(line) {
        Ok(0) => ReadOutcome::Closed,
        Ok(_) => {
            let trimmed = line.trim();
            match serde_json::from_str::<Value>(trimmed) {
                Ok(value) if value.is_object() => ReadOutcome::Snapshot(Snapshot {
                    value,
                    raw: trimmed.to_owned(),
                }),
                Ok(_) => ReadOutcome::Invalid(
                    "daemon sent a status snapshot that is not a JSON object".to_owned(),
                ),
                Err(err) => {
                    ReadOutcome::Invalid(format!("invalid status snapshot from Limina: {err}"))
                }
            }
        }
        Err(err) if is_idle_read_error(&err) => ReadOutcome::Idle,
        Err(err) => ReadOutcome::Failed(err),
    }
}

fn is_idle_read_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn emit_snapshot(
    out: &mut impl Write,
    snapshot: &Snapshot,
    previous: &mut Option<SnapshotState>,
    json: bool,
    raw: bool,
) -> Result<(), WatchFailure> {
    if raw {
        return write_line(out, snapshot.raw.trim_end_matches(['\r', '\n']));
    }
    let current = SnapshotState::from_status(&snapshot.value);
    match previous.as_ref() {
        Some(previous) => {
            for event in diff_snapshots(previous, &current) {
                write_event(out, &event, json)?;
            }
        }
        None => {
            write_event(
                out,
                &WatchEvent::InitialSnapshot {
                    snapshot: current.clone(),
                },
                json,
            )?;
        }
    }
    *previous = Some(current);
    Ok(())
}

fn write_event(out: &mut impl Write, event: &WatchEvent, json: bool) -> Result<(), WatchFailure> {
    if json {
        let line = serde_json::to_string(event)
            .map_err(|err| WatchFailure::Message(format!("watch JSON: {err}")))?;
        write_line(out, &line)
    } else {
        write_line(out, &event.human_line())
    }
}

fn write_line(out: &mut impl Write, line: &str) -> Result<(), WatchFailure> {
    let result = out
        .write_all(line.as_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Err(WatchFailure::ClosedPipe),
        Err(err) => Err(WatchFailure::Message(format!(
            "cannot write watch output: {err}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::indexing_slicing,
        reason = "test assertions index fixture JSON and output lines"
    )]
    use super::*;
    use crate::cli::{Cli, CommandLine};
    use crate::test_support::parse_cli;
    use clap::Parser;
    use serde_json::json;

    fn peer(peer_id: &str, name: &str, connected: bool) -> Value {
        json!({"peer_id": peer_id, "name": name, "connected": connected})
    }

    fn base_snapshot() -> SnapshotState {
        SnapshotState::from_status(&json!({
            "local_peer_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "mode": "Focus: self",
            "peer": null,
            "capture": "on",
            "capture_effective": true,
            "game_mode_active": false,
            "edge_suppressed": false,
            "peers": [
                peer("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "Desk", true),
                peer("cccccccccccccccccccccccccccccccc", "Tablet", false)
            ]
        }))
    }

    fn event_name(value: &Value) -> &str {
        value
            .get("event")
            .and_then(Value::as_str)
            .expect("event name")
    }

    #[test]
    fn diff_emits_every_snapshot_event_type() {
        let before = base_snapshot();
        let after = SnapshotState::from_status(&json!({
            "mode": "Focus: dddddddd",
            "peer": "dddddddddddddddddddddddddddddddd",
            "capture": "off",
            "capture_effective": false,
            "game_mode_active": true,
            "edge_suppressed": true,
            "peers": [
                peer("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "Desk", false),
                peer("cccccccccccccccccccccccccccccccc", "Tablet", true)
            ]
        }));
        let events: Vec<Value> = diff_snapshots(&before, &after)
            .iter()
            .map(|event| serde_json::to_value(event).expect("encode event"))
            .collect();
        let names: Vec<&str> = events.iter().map(event_name).collect();
        assert_eq!(
            names,
            vec![
                "focus_changed",
                "peer_connected",
                "peer_disconnected",
                "capture_changed",
                "game_mode_changed",
                "edge_suppress_changed"
            ]
        );
        assert_eq!(events[0]["to"]["peer"], "dddddddddddddddddddddddddddddddd");
        assert_eq!(events[1]["peer_id"], "cccccccccccccccccccccccccccccccc");
        assert_eq!(events[1]["name"], "Tablet");
        assert_eq!(events[2]["peer_id"], "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(events[2]["name"], "Desk");
        assert_eq!(events[3]["from"]["capture"], "on");
        assert_eq!(events[3]["to"]["capture_effective"], false);
        assert_eq!(events[4]["previous"], false);
        assert_eq!(events[4]["active"], true);
        assert_eq!(events[5]["previous"], false);
        assert_eq!(events[5]["suppressed"], true);
    }

    #[test]
    fn initial_snapshot_event_contains_projected_state() {
        let snapshot = base_snapshot();
        let event = WatchEvent::InitialSnapshot { snapshot };
        let value = serde_json::to_value(&event).expect("encode initial snapshot");
        assert_eq!(event_name(&value), "initial_snapshot");
        let state = &value["snapshot"];
        assert_eq!(state["focus"]["peer"], Value::Null);
        assert_eq!(state["focus"]["mode"], "Focus: self");
        assert_eq!(state["capture"]["capture"], "on");
        assert_eq!(state["capture"]["capture_effective"], true);
        assert_eq!(state["game_mode_active"], false);
        assert_eq!(state["edge_suppressed"], false);
        assert_eq!(state["connected_peers"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            state["connected_peers"][0]["peer_id"],
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
    }

    #[test]
    fn events_serialize_as_valid_single_line_ndjson() {
        let snapshot = base_snapshot();
        let events = vec![
            WatchEvent::InitialSnapshot { snapshot },
            WatchEvent::FocusChanged {
                from: FocusView {
                    peer: None,
                    mode: "Focus: self".to_owned(),
                },
                to: FocusView {
                    peer: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
                    mode: "Focus: bbbbbbbb".to_owned(),
                },
            },
            WatchEvent::PeerConnected {
                peer_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                name: "Desk".to_owned(),
            },
            WatchEvent::PeerDisconnected {
                peer_id: "cccccccccccccccccccccccccccccccc".to_owned(),
                name: "Tablet".to_owned(),
            },
            WatchEvent::CaptureChanged {
                from: CaptureView {
                    capture: "on".to_owned(),
                    capture_effective: true,
                },
                to: CaptureView {
                    capture: "off".to_owned(),
                    capture_effective: false,
                },
            },
            WatchEvent::GameModeChanged {
                previous: false,
                active: true,
            },
            WatchEvent::EdgeSuppressChanged {
                previous: false,
                suppressed: true,
            },
            WatchEvent::Reconnected { attempts: 2 },
        ];
        let mut stream = String::new();
        for event in &events {
            let line = serde_json::to_string(event).expect("serialize event");
            assert!(!line.contains('\n'), "event line contains newline: {line}");
            stream.push_str(&line);
            stream.push('\n');
        }
        let lines: Vec<&str> = stream.lines().collect();
        assert_eq!(lines.len(), events.len());
        for (line, event) in lines.iter().zip(&events) {
            let value: Value = serde_json::from_str(line).expect("parse NDJSON line");
            assert_eq!(
                event_name(&value),
                serde_json::to_value(event).expect("event value")["event"]
                    .as_str()
                    .expect("event name")
            );
        }
        assert_eq!(
            event_name(&serde_json::from_str::<Value>(lines[7]).expect("line")),
            "reconnected"
        );
    }

    #[test]
    fn focus_changed_tracks_mode_even_when_peer_is_unchanged() {
        let before = base_snapshot();
        let mut after = before.clone();
        after.focus.mode = "Focus: away".to_owned();
        let events = diff_snapshots(&before, &after);
        assert_eq!(events.len(), 1);
        let value = serde_json::to_value(&events[0]).expect("encode event");
        assert_eq!(event_name(&value), "focus_changed");
        assert_eq!(value["from"]["mode"], "Focus: self");
        assert_eq!(value["to"]["mode"], "Focus: away");
    }

    #[test]
    fn snapshot_diff_ignores_unrelated_fields_and_handles_missing_fields() {
        let before = base_snapshot();
        let after = SnapshotState::from_status(&json!({
            "local_peer_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "mode": "Focus: self",
            "peer": null,
            "capture": "on",
            "capture_effective": true,
            "game_mode_active": false,
            "edge_suppressed": false,
            "peers": [
                peer("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "Desk", true),
                peer("cccccccccccccccccccccccccccccccc", "Tablet", false)
            ],
            "epoch": 9,
            "session": "allowed",
            "clipboard_mode": "off",
            "listen_port": 29381
        }));
        let events: Vec<Value> = diff_snapshots(&before, &after)
            .iter()
            .map(|event| serde_json::to_value(event).expect("encode event"))
            .collect();
        assert!(events.is_empty(), "unrelated changes emitted {events:?}");

        let empty = SnapshotState::from_status(&json!({}));
        assert_eq!(empty.focus.peer, None);
        assert_eq!(empty.focus.mode, "");
        assert_eq!(empty.capture.capture, "");
        assert!(!empty.capture.capture_effective);
        assert!(!empty.game_mode_active);
        assert!(!empty.edge_suppressed);
        assert!(empty.connected_peers.is_empty());

        let future = SnapshotState::from_status(&json!({
            "game_mode_active": true,
            "future_unknown_field": {"nested": [1, 2, 3]}
        }));
        assert!(future.game_mode_active);
        assert!(!future.edge_suppressed);
    }

    #[test]
    fn watch_events_never_include_sensitive_snapshot_payloads() {
        let clipboard_secret = "clipboard-body-secret-marker";
        let key_secret = "keystroke-secret-marker";
        let shell_secret = "shell-command-secret-marker";
        let before = SnapshotState::from_status(&json!({
            "mode": "Focus: self",
            "peer": null,
            "capture": "on",
            "capture_effective": true,
            "game_mode_active": false,
            "edge_suppressed": false,
            "peers": [],
            "clipboard_body": clipboard_secret,
            "recent_keys": [key_secret],
            "shell_command": shell_secret,
            "clipboard_pending_offer": {"name": clipboard_secret}
        }));
        let after = SnapshotState::from_status(&json!({
            "mode": "Focus: remote",
            "peer": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "capture": "off",
            "capture_effective": false,
            "game_mode_active": true,
            "edge_suppressed": true,
            "peers": [{"peer_id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "name": "Desk", "connected": true}],
            "clipboard_body": "other-clipboard-secret-marker",
            "recent_keys": ["other-keystroke-secret-marker"],
            "shell_command": "other-shell-command-secret-marker",
            "clipboard_pending_offer": {"name": "other-clipboard-secret-marker"}
        }));
        let mut output = String::new();
        output.push_str(
            &serde_json::to_string(&WatchEvent::InitialSnapshot {
                snapshot: before.clone(),
            })
            .expect("encode initial"),
        );
        output.push('\n');
        for event in diff_snapshots(&before, &after) {
            output.push_str(&serde_json::to_string(&event).expect("encode event"));
            output.push('\n');
        }
        for forbidden in [
            clipboard_secret,
            key_secret,
            shell_secret,
            "other-clipboard-secret-marker",
            "other-keystroke-secret-marker",
            "other-shell-command-secret-marker",
            "clipboard_body",
            "recent_keys",
            "shell_command",
            "clipboard_pending_offer",
        ] {
            assert!(
                !output.contains(forbidden),
                "watch output leaked {forbidden:?}:\n{output}"
            );
        }
    }

    #[test]
    fn reconnect_backoff_starts_at_500ms_caps_at_5s_and_resets() {
        let mut backoff = Backoff::new();
        let delays: Vec<u128> = (0..7).map(|_| backoff.next_delay().as_millis()).collect();
        assert_eq!(delays, vec![500, 1000, 2000, 4000, 5000, 5000, 5000]);
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
    }

    #[cfg(unix)]
    fn read_test_line(reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>) -> String {
        use std::io::BufRead as _;
        let mut line = String::new();
        let read = reader.read_line(&mut line).expect("read test line");
        assert!(read > 0, "mock server closed before request");
        line
    }

    #[cfg(unix)]
    fn write_test_line(stream: &mut std::os::unix::net::UnixStream, line: &str) {
        use std::io::Write as _;
        stream
            .write_all(line.as_bytes())
            .expect("write test line bytes");
        stream.write_all(b"\n").expect("write test newline");
        stream.flush().expect("flush test line");
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_version_mismatch_is_fatal_without_retry_loop() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("watch-version.sock");
        let listener = UnixListener::bind(&path).expect("bind mock socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader =
                std::io::BufReader::new(stream.try_clone().expect("clone mock stream"));
            let hello = read_test_line(&mut reader);
            let hello: Value = serde_json::from_str(hello.trim()).expect("hello json");
            assert_eq!(hello["cmd"], "hello");
            let reply = limina_ipc::version_mismatch_reply(Some(1));
            write_test_line(
                &mut stream,
                &serde_json::to_string(&reply).expect("encode version reply"),
            );
        });
        let path_for_worker = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut backoff = Backoff::new();
            let mut out = Vec::new();
            let result =
                reconnect_subscription(&path_for_worker, &mut backoff, true, false, &mut out);
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("fatal version mismatch must not loop");
        match result {
            Err(WatchFailure::Message(message)) => {
                assert!(message.to_lowercase().contains("version"), "{message}");
            }
            Err(WatchFailure::Reply(reply)) => {
                panic!("unexpected reply error: {}", reply.message);
            }
            Err(WatchFailure::Retryable(message)) => {
                panic!("version mismatch must not be retryable: {message}");
            }
            Err(WatchFailure::ClosedPipe) => panic!("unexpected closed pipe"),
            Ok(_) => panic!("unexpected success"),
        }
        server.join().expect("mock server");
        worker.join().expect("mock worker");
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_reply_rejection_is_fatal_without_retry_loop() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("watch-reject.sock");
        let listener = UnixListener::bind(&path).expect("bind mock socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader =
                std::io::BufReader::new(stream.try_clone().expect("clone mock stream"));
            let _hello = read_test_line(&mut reader);
            write_test_line(
                &mut stream,
                &serde_json::to_string(&Reply::ok("hello", None)).expect("encode hello reply"),
            );
            let subscribe = read_test_line(&mut reader);
            let subscribe: Value = serde_json::from_str(subscribe.trim()).expect("subscribe json");
            assert_eq!(subscribe["cmd"], "status_subscribe");
            let rejection = Reply::error("status subscribe rejected");
            write_test_line(
                &mut stream,
                &serde_json::to_string(&rejection).expect("encode rejection"),
            );
        });
        let path_for_worker = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut backoff = Backoff::new();
            let mut out = Vec::new();
            let result =
                reconnect_subscription(&path_for_worker, &mut backoff, true, false, &mut out);
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("rejected subscription must not loop");
        match result {
            Err(WatchFailure::Reply(reply)) => {
                assert!(!reply.ok);
                assert!(reply.message.contains("rejected"));
            }
            Err(WatchFailure::Message(message)) => {
                panic!("expected reply rejection, got message: {message}");
            }
            Err(WatchFailure::Retryable(message)) => {
                panic!("reply rejection must not be retryable: {message}");
            }
            Err(WatchFailure::ClosedPipe) => panic!("unexpected closed pipe"),
            Ok(_) => panic!("unexpected success"),
        }
        server.join().expect("mock server");
        worker.join().expect("mock worker");
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_raw_mode_omits_reconnected_envelope() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("watch-raw.sock");
        let listener = UnixListener::bind(&path).expect("bind mock socket");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader =
                std::io::BufReader::new(stream.try_clone().expect("clone mock stream"));
            let _hello = read_test_line(&mut reader);
            write_test_line(
                &mut stream,
                &serde_json::to_string(&Reply::ok("hello", None)).expect("encode hello reply"),
            );
            let _subscribe = read_test_line(&mut reader);
            let reply = Reply::ok("status subscribed", Some(limina_ipc::Status::default()));
            write_test_line(
                &mut stream,
                &serde_json::to_string(&reply).expect("encode subscribe reply"),
            );
        });
        let mut out = Vec::new();
        let mut backoff = Backoff::new();
        let mut previous = None;
        reconnect_and_emit(&path, &mut backoff, true, true, &mut out, &mut previous)
            .expect("raw reconnect snapshot");
        let text = String::from_utf8(out).expect("utf8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(!text.contains("\"reconnected\""), "{text}");
        let value: Value = serde_json::from_str(lines[0]).expect("raw status json");
        assert!(value.is_object());
        assert!(value.get("event").is_none());
        server.join().expect("mock server");
    }

    #[test]
    fn watch_cli_parses_json_raw_and_reconnect_flags() {
        assert!(matches!(
            parse_cli(&["limina", "watch", "--json"]),
            CommandLine::Watch {
                json: true,
                raw: false,
                reconnect: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "watch", "--json", "--raw"]),
            CommandLine::Watch {
                json: true,
                raw: true,
                reconnect: false
            }
        ));
        assert!(matches!(
            parse_cli(&["limina", "watch", "--json", "--reconnect"]),
            CommandLine::Watch {
                json: true,
                raw: false,
                reconnect: true
            }
        ));
        assert!(parse_cli(&["limina", "watch", "--json"]).json_requested());
        assert!(Cli::try_parse_from(["limina", "watch", "--raw"]).is_err());
    }
}
