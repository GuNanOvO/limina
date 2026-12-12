//! Protocol and client for the privileged input helper.

#![forbid(unsafe_code)]

use std::io;
use std::path::Path;

use limina_ipc::ControlWriteHalf;
#[cfg(unix)]
use limina_ipc::connect;

pub mod session;
use limina_proto::{InputBatch, InputEvent};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Helper wire-protocol version. A daemon refuses a helper with a different
/// value rather than interpreting an incompatible request stream.
pub const PROTOCOL_VERSION: &str = "2";
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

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
    Release,
    Apply { batch: InputBatch },
    ApplyFast { batch: InputBatch },
    ReleaseAll,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// A deferred grab finished. Sent without a request so a slow capture
    /// prewarm can never hold up release or warp commands.
    Captured {
        ok: bool,
        message: String,
    },
}

/// Result of a grab that the helper completed after acknowledging it.
#[derive(Debug, Clone)]
pub struct CaptureUpdate {
    pub ok: bool,
    pub message: String,
}

pub struct HelperClient {
    writer: ControlWriteHalf,
    replies: mpsc::Receiver<WireMessage>,
    events: Option<mpsc::Receiver<InputEvent>>,
    activity: Option<mpsc::Receiver<bool>>,
    local_keys: Option<mpsc::Receiver<InputEvent>>,
    lost: Option<mpsc::Receiver<()>>,
    ready: Option<mpsc::Receiver<()>>,
    captures: Option<mpsc::Receiver<CaptureUpdate>>,
    reader: JoinHandle<()>,
}

impl HelperClient {
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::connect_with_expected(path, None).await
    }

    pub async fn connect_with_expected(
        path: impl AsRef<Path>,
        _expected_exe: Option<&Path>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let (mut read, write) = connect(path.as_ref()).await?.into_split();
        #[cfg(windows)]
        let (mut read, write) = {
            let exe = _expected_exe
                .map(Path::to_path_buf)
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .and_then(|exe| exe.parent().map(|dir| dir.join("limina-helper.exe")))
                })
                .ok_or_else(|| io::Error::other("cannot resolve helper executable"))?;
            limina_ipc::connect_user(path.as_ref(), &exe)
                .await?
                .into_split()
        };
        #[cfg(not(any(unix, windows)))]
        let (mut read, write) = return Err(io::Error::other("unsupported platform"));
        let (reply_tx, replies) = mpsc::channel(64);
        let (event_tx, events) = mpsc::channel(1024);
        let (activity_tx, activity) = mpsc::channel::<bool>(16);
        let (key_tx, local_keys) = mpsc::channel::<InputEvent>(128);
        let (lost_tx, lost) = mpsc::channel(4);
        let (ready_tx, ready) = mpsc::channel(4);
        let (capture_tx, captures) = mpsc::channel(4);
        let reader = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match read.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => match serde_json::from_str::<WireMessage>(&line) {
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
                            // Never block the reader on the event backlog: a
                            // liveness reply must remain reachable.
                            let _ = event_tx.try_send(event);
                        }
                        Ok(WireMessage::Events { events }) => {
                            for event in events {
                                let _ = event_tx.try_send(event);
                            }
                        }
                        Ok(WireMessage::LocalActivity { key }) => {
                            let _ = activity_tx.try_send(key);
                        }
                        Ok(WireMessage::LocalKey { event }) => {
                            let _ = key_tx.try_send(event);
                        }
                        Ok(WireMessage::MonitorLost) => {
                            let _ = lost_tx.try_send(());
                        }
                        Ok(WireMessage::MonitorReady) => {
                            let _ = ready_tx.try_send(());
                        }
                        Ok(WireMessage::Captured { ok, message }) => {
                            let _ = capture_tx.try_send(CaptureUpdate { ok, message });
                        }
                        Err(err) => {
                            eprintln!("limina-helper-client: bad line: {err}");
                            break;
                        }
                    },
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
            activity: Some(activity),
            local_keys: Some(local_keys),
            lost: Some(lost),
            ready: Some(ready),
            captures: Some(captures),
            reader,
        })
    }

    pub fn take_events(&mut self) -> Option<mpsc::Receiver<InputEvent>> {
        self.events.take()
    }

    pub fn take_capture_updates(&mut self) -> Option<mpsc::Receiver<CaptureUpdate>> {
        self.captures.take()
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

    pub fn take_local_activity(&mut self) -> Option<mpsc::Receiver<bool>> {
        self.activity.take()
    }

    pub fn take_local_keys(&mut self) -> Option<mpsc::Receiver<InputEvent>> {
        self.local_keys.take()
    }

    pub fn take_monitor_lost(&mut self) -> Option<mpsc::Receiver<()>> {
        self.lost.take()
    }

    pub fn take_monitor_ready(&mut self) -> Option<mpsc::Receiver<()>> {
        self.ready.take()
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
                | Ok(Some(WireMessage::Captured { .. })) => continue,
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
    use super::{PACKAGE_VERSION, PROTOCOL_VERSION, wire_version};

    #[test]
    fn wire_version_carries_protocol_and_package_versions() {
        let version = wire_version();
        assert!(version.contains(&format!("protocol={PROTOCOL_VERSION}")));
        assert!(version.contains(&format!("package={PACKAGE_VERSION}")));
    }

    #[test]
    fn monitor_ready_is_an_explicit_wire_event() {
        let line = serde_json::to_string(&super::WireMessage::MonitorReady).unwrap();
        assert_eq!(line, r#"{"type":"monitor_ready"}"#);
        let decoded: super::WireMessage = serde_json::from_str(&line).unwrap();
        assert!(matches!(decoded, super::WireMessage::MonitorReady));
    }
}

#[cfg(all(test, unix))]
mod client_lifecycle_tests {
    use super::HelperClient;
    use std::time::Duration;

    #[tokio::test]
    async fn capture_updates_are_routed_without_being_taken_as_replies() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let path = std::env::temp_dir().join(format!(
            "limina-helper-capture-update-{}.sock",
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
            stream
                .write_all(
                    b"{\"type\":\"captured\",\"ok\":true,\"message\":\"grabbed\"}\n\
                      {\"type\":\"reply\",\"ok\":true,\"message\":\"pong\"}\n",
                )
                .await
                .expect("write replies");
            stream.flush().await.expect("flush replies");
        });
        let mut client = HelperClient::connect(&path)
            .await
            .expect("connect test client");
        let mut updates = client
            .take_capture_updates()
            .expect("capture update channel");
        client.ping().await.expect("ping");
        let update = tokio::time::timeout(Duration::from_secs(1), updates.recv())
            .await
            .expect("capture update timeout")
            .expect("capture update");
        assert!(update.ok);
        assert_eq!(update.message, "grabbed");
        server.await.expect("server task");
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
