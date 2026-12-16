//! Protocol and client for the privileged input helper.

#![forbid(unsafe_code)]

use std::io;
use std::path::Path;

#[cfg(unix)]
use limina_ipc::connect;
use limina_ipc::{BoundedLine, ControlWriteHalf};

pub mod dispatch;
pub mod session;
use limina_proto::{InputBatch, InputEvent, OutputAnnounce};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Helper wire-protocol version. A daemon refuses a helper with a different
/// value rather than interpreting an incompatible request stream.
pub const PROTOCOL_VERSION: &str = "7";
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Maximum JSON line accepted from either side of the helper protocol. The
/// largest legitimate payload is an 8 MiB clipboard string, whose worst-case
/// JSON escaping is six bytes per input byte.
pub const MAX_HELPER_LINE_BYTES: usize = limina_proto::CLIPBOARD_MAX_BYTES * 6 + 64 * 1024;

pub fn wire_version() -> String {
    format!("protocol={PROTOCOL_VERSION};package={PACKAGE_VERSION}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Version,
    Warmup,
    Prepare,
    Grab,
    MonitorLocal,
    MonitorStop,
    ClipboardStart,
    ClipboardStop,
    ClipboardWrite { text: String },
    Release,
    Apply { batch: InputBatch },
    ApplyFast { batch: InputBatch },
    ReleaseAll,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCandidate {
    pub output: u16,
    pub side: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMessage {
    Reply {
        ok: bool,
        message: String,
    },
    Event {
        event: InputEvent,
    },
    Events {
        events: Vec<InputEvent>,
    },
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    MonitorLost,
    /// The local activity monitor is live again after a device hotplug or an
    /// internal restart. Distinguishes recovery from stale queued activity.
    MonitorReady,
    /// Latest observation of physical input devices on the helper host.
    /// `false` is emitted only after a successful discovery found no devices;
    /// monitor loss or helper disconnect makes this state unknown again.
    InputPresence {
        present: bool,
    },
    /// A deferred grab finished. Sent without a request so a slow capture
    /// prewarm can never hold up release or warp commands.
    Captured {
        ok: bool,
        message: String,
    },
    /// Display outputs available to the interactive session. Produced by the
    /// Windows output reporting.
    Outputs {
        outputs: Vec<OutputAnnounce>,
    },
    /// A pointer reached a physical outer edge. Produced by the Windows edge
    /// edge detection.
    Edge {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<EdgeCandidate>,
    },
    /// Injection is blocked at an integrity boundary. Produced by the UIPI
    /// UIPI boundary detection.
    CaptureBlocked {
        reason: String,
        generation: u32,
    },
    /// Injection may resume after a `CaptureBlocked`. Produced by the UIPI
    /// UIPI boundary detection.
    CaptureReady {
        generation: u32,
    },
    /// The pointer left the outer edge before a dwell completed.
    EdgeCancel,
    /// Local clipboard text observed on the helper's desktop.
    ClipboardText {
        text: String,
    },
}

/// Control events share one bounded channel so their wire order survives. The
/// channel is sized to absorb a burst, and pointer `LocalActivity` frames may
/// only use capacity above [`CONTROL_LOCAL_ACTIVITY_RESERVE`]; a mouse flood
/// therefore drops only itself and can never displace edges, capture state, or
/// local keys.
const CONTROL_CHANNEL_CAPACITY: usize = 256;
const CONTROL_LOCAL_ACTIVITY_RESERVE: usize = 32;

/// Control-plane event from the helper. The reader preserves wire order on a
/// single bounded channel; input events keep their separate data-plane
/// channel because a slow consumer may drop them without losing control.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperEvent {
    CaptureUpdate(CaptureUpdate),
    LocalActivity {
        key: bool,
    },
    LocalKey {
        event: InputEvent,
    },
    MonitorLost,
    MonitorReady,
    InputPresence {
        present: bool,
    },
    Outputs(Vec<OutputAnnounce>),
    Edge {
        output: u16,
        side: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        candidates: Vec<EdgeCandidate>,
    },
    CaptureBlocked {
        reason: String,
        generation: u32,
    },
    CaptureReady {
        generation: u32,
    },
    EdgeCancel,
    ClipboardText {
        text: String,
    },
}

/// Result of a grab that the helper completed after acknowledging it.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureUpdate {
    pub ok: bool,
    pub message: String,
}

#[cfg(windows)]
fn resolve_windows_helper_exe(expected: Option<&Path>) -> io::Result<std::path::PathBuf> {
    expected
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("limina-helper.exe")))
        })
        .ok_or_else(|| io::Error::other("cannot resolve helper executable"))
}

async fn forward_input_event(
    event_tx: &mpsc::Sender<InputEvent>,
    frame_has_key: &mut bool,
    event: InputEvent,
) -> bool {
    let is_rel = event.kind == limina_input::EV_REL;
    let is_sync = event.kind == limina_input::EV_SYN;
    let preserve = if is_sync {
        let keep = *frame_has_key;
        *frame_has_key = false;
        keep
    } else if is_rel {
        false
    } else {
        *frame_has_key = true;
        true
    };
    if !preserve {
        return !matches!(
            event_tx.try_send(event),
            Err(mpsc::error::TrySendError::Closed(_))
        );
    }
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(event)) => event_tx.send(event).await.is_ok(),
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

pub struct HelperClient {
    writer: ControlWriteHalf,
    replies: mpsc::Receiver<WireMessage>,
    events: Option<mpsc::Receiver<InputEvent>>,
    control: Option<mpsc::Receiver<HelperEvent>>,
    reader: JoinHandle<()>,
}

impl HelperClient {
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::connect_with_expected(path, None, None).await
    }

    pub async fn connect_with_expected(
        path: impl AsRef<Path>,
        _expected_exe: Option<&Path>,
        expected_session: Option<u32>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let (read, write) = connect(path.as_ref()).await?.into_split();
        #[cfg(windows)]
        let (read, write) = {
            let exe = resolve_windows_helper_exe(_expected_exe)?;
            limina_ipc::connect_user(path.as_ref(), &exe, expected_session)
                .await?
                .into_split()
        };
        #[cfg(not(any(unix, windows)))]
        let (read, write) = return Err(io::Error::other("unsupported platform"));
        #[cfg(not(windows))]
        let _ = expected_session;
        Self::from_split(read, write)
    }

    /// Connect to a SYSTEM-only privileged helper pipe. Both the pipe server
    /// and the client are LocalSystem; the image, session, and (when required)
    /// Authenticode signature are verified before the connection is used.
    #[cfg(windows)]
    pub async fn connect_privileged_with_expected(
        path: impl AsRef<Path>,
        expected_exe: Option<&Path>,
        expected_session: Option<u32>,
        require_signature: bool,
    ) -> io::Result<Self> {
        let exe = resolve_windows_helper_exe(expected_exe)?;
        let (read, write) = limina_ipc::connect_privileged(
            path.as_ref(),
            &exe,
            expected_session,
            require_signature,
        )
        .await?
        .into_split();
        Self::from_split(read, write)
    }

    fn from_split(
        mut read: limina_ipc::ControlReadHalf,
        write: ControlWriteHalf,
    ) -> io::Result<Self> {
        let (reply_tx, replies) = mpsc::channel(64);
        let (event_tx, events) = mpsc::channel(1024);
        let (control_tx, control) = mpsc::channel(CONTROL_CHANNEL_CAPACITY);
        let reader = tokio::spawn(async move {
            let mut line = String::new();
            let mut frame_has_key = false;
            loop {
                line.clear();
                match read
                    .read_line_limited(&mut line, MAX_HELPER_LINE_BYTES)
                    .await
                {
                    Ok(BoundedLine::Eof) => break,
                    Ok(BoundedLine::Line(_)) => match serde_json::from_str::<WireMessage>(&line) {
                        Ok(WireMessage::Reply { ok, message }) => {
                            if reply_tx
                                .send(WireMessage::Reply { ok, message })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::Event { event }) => {
                            if !forward_input_event(&event_tx, &mut frame_has_key, event).await {
                                break;
                            }
                        }
                        Ok(WireMessage::Events { events }) => {
                            let mut open = true;
                            for event in events {
                                if !forward_input_event(&event_tx, &mut frame_has_key, event).await
                                {
                                    open = false;
                                    break;
                                }
                            }
                            if !open {
                                break;
                            }
                        }
                        // Control events share one bounded channel so their
                        // wire order survives. Pointer activity is droppable;
                        // keys, edges, and capture state are not, so those
                        // apply backpressure to the pipe instead.
                        Ok(WireMessage::LocalActivity { key }) => {
                            if key {
                                if control_tx
                                    .send(HelperEvent::LocalActivity { key })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if control_tx.capacity() > CONTROL_LOCAL_ACTIVITY_RESERVE {
                                let _ = control_tx.try_send(HelperEvent::LocalActivity { key });
                            }
                        }
                        Ok(WireMessage::LocalKey { event }) => {
                            if control_tx
                                .send(HelperEvent::LocalKey { event })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::MonitorLost) => {
                            if control_tx.send(HelperEvent::MonitorLost).await.is_err() {
                                break;
                            }
                        }
                        Ok(WireMessage::MonitorReady) => {
                            if control_tx.send(HelperEvent::MonitorReady).await.is_err() {
                                break;
                            }
                        }
                        Ok(WireMessage::InputPresence { present }) => {
                            if control_tx
                                .send(HelperEvent::InputPresence { present })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::Captured { ok, message }) => {
                            if control_tx
                                .send(HelperEvent::CaptureUpdate(CaptureUpdate { ok, message }))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::Outputs { outputs }) => {
                            if control_tx
                                .send(HelperEvent::Outputs(outputs))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::Edge {
                            output,
                            side,
                            x,
                            y,
                            width,
                            height,
                            candidates,
                        }) => {
                            if control_tx
                                .send(HelperEvent::Edge {
                                    output,
                                    side,
                                    x,
                                    y,
                                    width,
                                    height,
                                    candidates,
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::CaptureBlocked { reason, generation }) => {
                            if control_tx
                                .send(HelperEvent::CaptureBlocked { reason, generation })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::CaptureReady { generation }) => {
                            if control_tx
                                .send(HelperEvent::CaptureReady { generation })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(WireMessage::EdgeCancel) => {
                            if control_tx.send(HelperEvent::EdgeCancel).await.is_err() {
                                break;
                            }
                        }
                        Ok(WireMessage::ClipboardText { text }) => {
                            if control_tx
                                .send(HelperEvent::ClipboardText { text })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            eprintln!("limina-helper-client: bad line: {err}");
                            break;
                        }
                    },
                    Ok(BoundedLine::TooLarge) => {
                        eprintln!("limina-helper-client: line too large");
                        break;
                    }
                    Err(err) => {
                        eprintln!("limina-helper-client: read failed: {err}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            writer: write,
            replies,
            events: Some(events),
            control: Some(control),
            reader,
        })
    }

    pub fn take_events(&mut self) -> Option<mpsc::Receiver<InputEvent>> {
        self.events.take()
    }

    pub fn take_control_events(&mut self) -> Option<mpsc::Receiver<HelperEvent>> {
        self.control.take()
    }

    /// True once the reader has seen EOF or a protocol/read error. The daemon
    /// must notice this even while it has no command to send.
    pub fn is_closed(&self) -> bool {
        self.reader.is_finished()
    }

    pub async fn version(&mut self) -> io::Result<String> {
        self.request(Request::Version).await
    }

    pub async fn warmup(&mut self) -> io::Result<()> {
        self.request(Request::Warmup).await.map(|_| ())
    }

    pub async fn monitor_local(&mut self) -> io::Result<()> {
        self.request(Request::MonitorLocal).await.map(|_| ())
    }

    pub async fn stop_local_monitor(&mut self) -> io::Result<()> {
        self.request(Request::MonitorStop).await.map(|_| ())
    }

    pub async fn clipboard_start(&mut self) -> io::Result<()> {
        self.request(Request::ClipboardStart).await.map(|_| ())
    }

    pub async fn clipboard_stop(&mut self) -> io::Result<()> {
        self.request(Request::ClipboardStop).await.map(|_| ())
    }

    pub async fn clipboard_write(&mut self, text: &str) -> io::Result<()> {
        self.request(Request::ClipboardWrite {
            text: text.to_owned(),
        })
        .await
        .map(|_| ())
    }

    pub async fn ping(&mut self) -> io::Result<()> {
        self.request(Request::Ping).await.map(|_| ())
    }

    pub async fn prepare(&mut self) -> io::Result<()> {
        self.request(Request::Prepare).await.map(|_| ())
    }

    pub async fn grab(&mut self) -> io::Result<()> {
        self.request(Request::Grab).await.map(|_| ())
    }

    pub async fn release(&mut self) -> io::Result<()> {
        self.request(Request::Release).await.map(|_| ())
    }

    pub async fn apply(&mut self, batch: &InputBatch) -> io::Result<()> {
        self.request(Request::Apply {
            batch: batch.clone(),
        })
        .await
        .map(|_| ())
    }

    /// Queue an input batch without waiting for a helper reply. The reply
    /// round-trip is on the hot path and used to stall release/warp commands.
    pub async fn apply_fast(&mut self, batch: &InputBatch) -> io::Result<()> {
        self.writer
            .write_json_line(&Request::ApplyFast {
                batch: batch.clone(),
            })
            .await
    }

    pub async fn release_all(&mut self) -> io::Result<()> {
        self.request(Request::ReleaseAll).await.map(|_| ())
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.request(Request::Shutdown).await.map(|_| ())
    }

    async fn request(&mut self, request: Request) -> io::Result<String> {
        self.writer.write_json_line(&request).await?;
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), self.replies.recv()).await
            {
                Ok(Some(WireMessage::Reply { ok: true, message })) => return Ok(message),
                Ok(Some(WireMessage::Reply { ok: false, message })) => {
                    return Err(io::Error::other(message));
                }
                Ok(Some(WireMessage::Event { .. }))
                | Ok(Some(WireMessage::Events { .. }))
                | Ok(Some(WireMessage::LocalActivity { .. }))
                | Ok(Some(WireMessage::LocalKey { .. }))
                | Ok(Some(WireMessage::MonitorLost))
                | Ok(Some(WireMessage::MonitorReady))
                | Ok(Some(WireMessage::InputPresence { .. }))
                | Ok(Some(WireMessage::Captured { .. }))
                | Ok(Some(WireMessage::Outputs { .. }))
                | Ok(Some(WireMessage::Edge { .. }))
                | Ok(Some(WireMessage::CaptureBlocked { .. }))
                | Ok(Some(WireMessage::CaptureReady { .. }))
                | Ok(Some(WireMessage::EdgeCancel))
                | Ok(Some(WireMessage::ClipboardText { .. })) => continue,
                Ok(None) => return Err(io::Error::other("helper closed the connection")),
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "helper reply timed out",
                    ));
                }
            }
        }
    }
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(test)]
mod protocol_version_tests {
    use super::{
        EdgeCandidate, PACKAGE_VERSION, PROTOCOL_VERSION, Request, WireMessage, wire_version,
    };
    use limina_proto::OutputAnnounce;

    #[test]
    fn wire_version_carries_protocol_and_package_versions() {
        let version = wire_version();
        assert_eq!(version, format!("protocol=7;package={PACKAGE_VERSION}"));
        assert!(version.contains(&format!("package={PACKAGE_VERSION}")));
    }

    #[test]
    fn old_protocol_is_rejected_by_exact_comparison() {
        let old = format!("protocol=6;package={PACKAGE_VERSION}");
        assert_eq!(PROTOCOL_VERSION, "7");
        assert_ne!(wire_version(), old);
    }

    #[test]
    fn clipboard_wire_events_and_requests_round_trip() {
        let message = WireMessage::ClipboardText {
            text: "hello".to_owned(),
        };
        let line = serde_json::to_string(&message).unwrap();
        assert_eq!(line, r#"{"type":"clipboard_text","text":"hello"}"#);
        let decoded: WireMessage = serde_json::from_str(&line).unwrap();
        assert_eq!(decoded, message);

        for (request, expected) in [
            (Request::ClipboardStart, r#"{"cmd":"clipboard_start"}"#),
            (Request::ClipboardStop, r#"{"cmd":"clipboard_stop"}"#),
            (
                Request::ClipboardWrite {
                    text: "hello".to_owned(),
                },
                r#"{"cmd":"clipboard_write","text":"hello"}"#,
            ),
        ] {
            let line = serde_json::to_string(&request).unwrap();
            assert_eq!(line, expected);
            let decoded: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(serde_json::to_string(&decoded).unwrap(), expected);
        }
    }

    #[test]
    fn monitor_ready_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&WireMessage::MonitorReady).unwrap();
        assert_eq!(line, r#"{"type":"monitor_ready"}"#);
        let decoded: WireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(decoded, WireMessage::MonitorReady));
    }

    #[test]
    fn input_presence_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&WireMessage::InputPresence { present: false }).unwrap();
        assert_eq!(line, r#"{"type":"input_presence","present":false}"#);
        let decoded: WireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(
            decoded,
            WireMessage::InputPresence { present: false }
        ));
    }

    #[test]
    fn edge_candidates_are_additive_and_round_trip_in_order() {
        let legacy: WireMessage = serde_json::from_str(
            r#"{"type":"edge","output":0,"side":"left","x":0,"y":0,"width":1920,"height":1080}"#,
        )
        .expect("legacy edge decode");
        assert!(matches!(
            legacy,
            WireMessage::Edge {
                candidates,
                ..
            } if candidates.is_empty()
        ));

        let message = WireMessage::Edge {
            output: 0,
            side: "left".to_owned(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            candidates: vec![
                EdgeCandidate {
                    output: 0,
                    side: "left".to_owned(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                EdgeCandidate {
                    output: 0,
                    side: "top".to_owned(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ],
        };
        let value = serde_json::to_value(&message).expect("encode edge");
        let sides: Vec<&str> = value["candidates"]
            .as_array()
            .expect("candidates array")
            .iter()
            .map(|candidate| candidate["side"].as_str().expect("side"))
            .collect();
        assert_eq!(sides, vec!["left", "top"]);
        let decoded: WireMessage = serde_json::from_value(value).expect("decode edge");
        assert_eq!(decoded, message);
    }

    #[test]
    fn future_control_wire_messages_round_trip_with_expected_tags() {
        let outputs = vec![OutputAnnounce {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        let messages = [
            (
                WireMessage::Outputs {
                    outputs: outputs.clone(),
                },
                "outputs",
            ),
            (
                WireMessage::Edge {
                    output: 2,
                    side: "left".to_owned(),
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    candidates: vec![EdgeCandidate {
                        output: 2,
                        side: "left".to_owned(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    }],
                },
                "edge",
            ),
            (
                WireMessage::CaptureBlocked {
                    reason: "secure desktop".to_owned(),
                    generation: 7,
                },
                "capture_blocked",
            ),
            (WireMessage::CaptureReady { generation: 7 }, "capture_ready"),
            (WireMessage::EdgeCancel, "edge_cancel"),
        ];
        for (message, tag) in messages {
            let value = serde_json::to_value(&message).expect("encode wire message");
            assert_eq!(value["type"], tag);
            let decoded: WireMessage = serde_json::from_value(value).expect("decode wire message");
            assert_eq!(decoded, message);
        }
    }
}

#[cfg(all(test, unix))]
mod client_lifecycle_tests {
    use super::{CaptureUpdate, HelperClient, HelperEvent, WireMessage};
    use limina_proto::{InputEvent, OutputAnnounce};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn control_events_are_ordered_on_one_channel_and_never_replies() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-control-events-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");

        let key = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        let outputs = vec![OutputAnnounce {
            id: 2,
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }];
        let scripted = [
            WireMessage::MonitorLost,
            WireMessage::LocalActivity { key: true },
            WireMessage::LocalKey { event: key },
            WireMessage::MonitorReady,
            WireMessage::InputPresence { present: false },
            WireMessage::Captured {
                ok: true,
                message: "grabbed".to_owned(),
            },
            WireMessage::Outputs {
                outputs: outputs.clone(),
            },
            WireMessage::Edge {
                output: 2,
                side: "left".to_owned(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                candidates: Vec::new(),
            },
            WireMessage::CaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 7,
            },
            WireMessage::CaptureReady { generation: 7 },
        ];
        let mut lines = String::new();
        for message in &scripted {
            lines.push_str(&serde_json::to_string(message).expect("encode control event"));
            lines.push('\n');
        }

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept test client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read request");
            }
            assert!(request.contains("\"cmd\":\"ping\""), "{request}");
            stream
                .write_all(lines.as_bytes())
                .await
                .expect("write control events");
            stream
                .write_all(b"{\"type\":\"reply\",\"ok\":true,\"message\":\"pong\"}\n")
                .await
                .expect("write reply");
            stream.flush().await.expect("flush replies");
        });
        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut control = client.take_control_events().expect("control event channel");
        client.ping().await.expect("ping");

        let expected = [
            HelperEvent::MonitorLost,
            HelperEvent::LocalActivity { key: true },
            HelperEvent::LocalKey { event: key },
            HelperEvent::MonitorReady,
            HelperEvent::InputPresence { present: false },
            HelperEvent::CaptureUpdate(CaptureUpdate {
                ok: true,
                message: "grabbed".to_owned(),
            }),
            HelperEvent::Outputs(outputs),
            HelperEvent::Edge {
                output: 2,
                side: "left".to_owned(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                candidates: Vec::new(),
            },
            HelperEvent::CaptureBlocked {
                reason: "secure desktop".to_owned(),
                generation: 7,
            },
            HelperEvent::CaptureReady { generation: 7 },
        ];
        for expected in expected {
            let actual = tokio::time::timeout(Duration::from_secs(1), control.recv())
                .await
                .expect("control event timeout")
                .expect("control event");
            assert_eq!(actual, expected);
        }
        server.await.expect("server task");
        let end = tokio::time::timeout(Duration::from_secs(1), control.recv())
            .await
            .expect("control channel closure timeout");
        assert!(end.is_none(), "unexpected extra control event");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn reader_closure_is_visible_while_the_client_is_idle() {
        let path = std::env::temp_dir().join(format!(
            "limina-helper-lifecycle-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept test client");
        });
        let client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        server.await.expect("server task");
        for _ in 0..50 {
            if client.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(client.is_closed(), "closed helper reader was not detected");
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
mod control_reserve_tests {
    use super::{HelperClient, HelperEvent, forward_input_event};
    use limina_proto::InputEvent;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn backlog_drops_motion_but_preserves_key_and_key_sync() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let initial = InputEvent {
            kind: 2,
            code: 0,
            value: 1,
        };
        tx.try_send(initial).expect("fill input channel");
        let mut frame_has_key = false;
        let motion = InputEvent {
            kind: 2,
            code: 0,
            value: 5,
        };
        assert!(forward_input_event(&tx, &mut frame_has_key, motion).await);
        assert_eq!(rx.try_recv().expect("initial event"), initial);

        let key_down = InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        };
        let sync = InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        };
        let key_up = InputEvent {
            kind: 1,
            code: 30,
            value: 0,
        };
        let sender = tx.clone();
        let send = tokio::spawn(async move {
            let mut frame_has_key = false;
            for event in [key_down, sync, key_up, sync] {
                assert!(forward_input_event(&sender, &mut frame_has_key, event).await);
            }
        });
        let mut received = Vec::new();
        for _ in 0..4 {
            received.push(
                tokio::time::timeout(Duration::from_secs(1), rx.recv())
                    .await
                    .expect("event timeout")
                    .expect("event channel closed"),
            );
        }
        send.await.expect("sender task");
        assert_eq!(received, vec![key_down, sync, key_up, sync]);
    }

    #[tokio::test]
    async fn pointer_activity_flood_never_displaces_edges() {
        let flood = 400;
        let path = std::env::temp_dir().join(format!(
            "limina-helper-control-reserve-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind test socket");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept test client");
            let mut request = String::new();
            {
                let mut reader = tokio::io::BufReader::new(&mut stream);
                reader.read_line(&mut request).await.expect("read request");
            }
            assert!(request.contains("\"cmd\":\"ping\""), "{request}");
            let mut lines = String::new();
            for _ in 0..flood {
                lines.push_str("{\"type\":\"local_activity\",\"key\":false}\n");
            }
            lines.push_str("{\"type\":\"edge_cancel\"}\n");
            lines.push_str("{\"type\":\"reply\",\"ok\":true,\"message\":\"pong\"}\n");
            stream
                .write_all(lines.as_bytes())
                .await
                .expect("write control flood");
            stream.flush().await.expect("flush replies");
        });
        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut control = client.take_control_events().expect("control event channel");
        client.ping().await.expect("ping");

        let mut saw_edge = false;
        for _ in 0..=flood + 1 {
            let event = tokio::time::timeout(Duration::from_secs(1), control.recv())
                .await
                .expect("control event timeout")
                .expect("control event");
            if event == HelperEvent::EdgeCancel {
                saw_edge = true;
                break;
            }
        }
        assert!(
            saw_edge,
            "pointer activity flood displaced the edge control event"
        );
        server.await.expect("server task");
        let _ = std::fs::remove_file(path);
    }
}
