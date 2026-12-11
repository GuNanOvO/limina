use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use limina_ipc::{ClipboardEvent, Command, Reply, ReplyCode, Status};
use limina_layout::Layout;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::pairing::PairingService;
use crate::runtime::{Event, gid_for_name, persist_layout, remap_output_edges};

/// Overrides the executable allowlist for development and integration tests.
/// Absolute paths are merged into the built-in list; relative entries are
/// ignored so the working directory can never widen the policy.
const CONTROL_ALLOW_EXE_ENV: &str = "LIMINA_CONTROL_ALLOW_EXE";

/// Executables that may talk to the control socket. Root and the target user
/// are still checked first; this list prevents another binary run by an
/// otherwise acceptable uid from issuing privileged daemon commands.
const DEFAULT_CONTROL_EXES: [&str; 6] = [
    "/usr/local/bin/limina",
    "/usr/local/bin/limina-agent",
    "/usr/local/bin/limina-bridge",
    "/usr/bin/limina",
    "/usr/bin/limina-agent",
    "/usr/bin/limina-bridge",
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ControlReject {
    Uid { uid: u32 },
    PidUnavailable { uid: u32 },
    ExeUnavailable { uid: u32, pid: u32 },
    ExeNotAllowed { uid: u32, pid: u32, exe: PathBuf },
}

impl fmt::Display for ControlReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uid { uid } => write!(f, "uid {uid} is neither root nor the target user"),
            Self::PidUnavailable { uid } => write!(f, "peer pid unavailable for uid {uid}"),
            Self::ExeUnavailable { uid, pid } => {
                write!(f, "cannot resolve /proc/{pid}/exe for uid {uid}")
            }
            Self::ExeNotAllowed { uid, pid, exe } => write!(
                f,
                "{} for uid {uid} pid {pid} is not allowlisted",
                exe.display()
            ),
        }
    }
}

/// Built-in allowlist plus `LIMINA_CONTROL_ALLOW_EXE`, with every entry
/// canonicalized. Entries that cannot be resolved now are dropped: a path
/// that does not exist cannot be the executable of a live process, and
/// keeping it would only invite symlink races.
pub(crate) fn control_exe_allowlist() -> Vec<PathBuf> {
    control_exe_allowlist_with(std::env::var_os(CONTROL_ALLOW_EXE_ENV).as_deref())
}

fn control_exe_allowlist_with(extra: Option<&OsStr>) -> Vec<PathBuf> {
    canonical_allowlist(control_exe_entries(extra))
}

fn control_exe_entries(extra: Option<&OsStr>) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = DEFAULT_CONTROL_EXES.iter().map(PathBuf::from).collect();
    let Some(extra) = extra else {
        return entries;
    };
    for entry in extra.to_string_lossy().split(':') {
        if entry.is_empty() {
            continue;
        }
        let path = PathBuf::from(entry);
        if path.is_absolute() {
            entries.push(path);
        } else {
            tracing::warn!(%entry, "ignoring relative LIMINA_CONTROL_ALLOW_EXE entry");
        }
    }
    entries
}

fn canonical_allowlist(entries: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut allowed = Vec::with_capacity(entries.len());
    for entry in entries {
        match fs::canonicalize(&entry) {
            Ok(path) => {
                if !allowed.contains(&path) {
                    allowed.push(path);
                }
            }
            Err(err) => {
                tracing::debug!(path = %entry.display(), %err, "control allowlist entry unavailable");
            }
        }
    }
    allowed
}

fn canonical_proc_exe(pid: u32) -> Option<PathBuf> {
    fs::canonicalize(Path::new("/proc").join(pid.to_string()).join("exe")).ok()
}

/// Fail closed unless the uid is root/target and the peer executable resolves
/// to an allowlisted canonical path. `pid`/`exe` are `None` when the kernel or
/// procfs could not provide them.
fn authorize_peer(
    uid: u32,
    pid: Option<u32>,
    exe: Option<&Path>,
    allowed_uid: u32,
    allowlist: &[PathBuf],
) -> Result<(), ControlReject> {
    if uid != 0 && uid != allowed_uid {
        return Err(ControlReject::Uid { uid });
    }
    let pid = pid.ok_or(ControlReject::PidUnavailable { uid })?;
    let exe = exe.ok_or(ControlReject::ExeUnavailable { uid, pid })?;
    if allowlist.iter().any(|allowed| allowed == exe) {
        Ok(())
    } else {
        Err(ControlReject::ExeNotAllowed {
            uid,
            pid,
            exe: exe.to_path_buf(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_control(
    socket: PathBuf,
    control_group: Option<String>,
    allowed_uid: u32,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
    clipboard_tx: broadcast::Sender<limina_proto::ClipboardMessage>,
) {
    if let Some(parent) = socket.parent() {
        let _ = fs::create_dir_all(parent);
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "control socket bind failed");
            return;
        }
    };
    let mode = if control_group.is_some() {
        0o660
    } else {
        0o600
    };
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(mode));
    if let Some(group) = control_group.as_deref() {
        if let Some(gid) = gid_for_name(group) {
            let _ = std::os::unix::fs::chown(&socket, None, Some(gid));
        }
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    let allowlist = control_exe_allowlist();
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let cred = match stream.peer_cred() {
            Ok(cred) => cred,
            Err(err) => {
                tracing::warn!(%err, "control peer rejected: credentials unavailable");
                continue;
            }
        };
        let uid = cred.uid();
        let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
        let exe = pid.and_then(canonical_proc_exe);
        if let Err(reject) = authorize_peer(uid, pid, exe.as_deref(), allowed_uid, &allowlist) {
            tracing::warn!(uid, pid = ?pid, reason = %reject, "control peer rejected");
            continue;
        }
        let status = status.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        let clipboard_tx = clipboard_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_control(
                stream,
                status,
                layout,
                layout_path,
                pairing,
                events,
                clipboard_tx,
            )
            .await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

pub(crate) async fn handle_control(
    stream: UnixStream,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
    clipboard_tx: broadcast::Sender<limina_proto::ClipboardMessage>,
) -> io::Result<()> {
    // Keep the control connection alive. The desktop bridge deliberately uses
    // one long-lived socket for Approach/Edge; closing after one request made
    // every edge hint pay a reconnect.
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        // Clipboard chunks are JSON byte arrays; 24 KiB of payload is
        // several times that on the wire. Keep this bounded but large enough
        // for a single chunk and its metadata.
        if line.len() > 512 * 1024 {
            write_reply(
                &mut write,
                &Reply::coded(ReplyCode::CommandTooLarge, "command too large"),
            )
            .await?;
            return Ok(());
        }
        let command: Command = match serde_json::from_str(line.trim()) {
            Ok(command) => command,
            Err(err) => {
                write_reply(
                    &mut write,
                    &Reply::coded(ReplyCode::InvalidCommand, format!("invalid command: {err}")),
                )
                .await?;
                return Ok(());
            }
        };
        let reply = match command {
            Command::Status => Reply::ok("status", status.lock().ok().map(|status| status.clone())),
            Command::PairStart { listen } => pairing.start(listen.as_deref()).await,
            Command::PairConnect {
                connect,
                code,
                name,
            } => pairing.connect(&connect, &code, name.as_deref()).await,
            Command::PairCancel => {
                pairing.cancel().await;
                Reply::ok("pairing cancelled", pairing.snapshot())
            }
            Command::ReportOutputs { outputs } => {
                let mut graph = layout.lock().expect("layout mutex");
                if graph.outputs() == outputs.as_slice() {
                    // KWin can re-report identical geometry on cursor movement.
                    // Do not bump the revision or synchronously rewrite disk.
                    Reply::ok("outputs unchanged", None)
                } else {
                    let edges = remap_output_edges(&outputs, graph.edges());
                    match graph.set(outputs, edges) {
                        Ok(()) => {
                            let announcement = graph.announcement();
                            let _ = persist_layout(&layout_path, &announcement);
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement.clone());
                            }
                            let _ = events.try_send(Event::OutputsReported {
                                revision: announcement.revision,
                                outputs: announcement.outputs,
                            });
                            Reply::ok("outputs updated", None)
                        }
                        Err(err) => Reply::coded(
                            ReplyCode::OutputsRejected,
                            format!("outputs rejected: {err:?}"),
                        ),
                    }
                }
            }
            Command::Layout { announce } => {
                let mut graph = layout.lock().expect("layout mutex");
                match graph.set(announce.outputs, announce.edges) {
                    Ok(()) => {
                        let announcement = graph.announcement();
                        if let Err(err) = persist_layout(&layout_path, &announcement) {
                            Reply::coded(
                                ReplyCode::LayoutNotPersisted,
                                format!("layout not persisted: {err}"),
                            )
                        } else {
                            if let Ok(mut status) = status.lock() {
                                status.layout_revision = Some(announcement.revision);
                                status.layout = Some(announcement);
                            }
                            Reply::ok(format!("layout revision {}", graph.revision()), None)
                        }
                    }
                    Err(err) => Reply::coded(
                        ReplyCode::LayoutRejected,
                        format!("layout rejected: {err:?}"),
                    ),
                }
            }
            Command::NetworkCreate { name } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkCreate { name, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkActivate { id } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkActivate { id, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkLeave { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkLeave { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::NetworkClose { network } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::NetworkClose { network, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::SetTopology { topology } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::SetTopology {
                        topology,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::TakeFocus => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::TakeFocus { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::UpdateSettings { patch } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::UpdateSettings { patch, reply: tx })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Reconnect => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Reconnect { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Suspend => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Suspend { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Resume => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Resume { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::Shutdown => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Shutdown { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::ClipboardSubscribe => {
                write_reply(&mut write, &Reply::ok("clipboard subscribed", None)).await?;
                let mut rx = clipboard_tx.subscribe();
                let mut discard = String::new();
                loop {
                    tokio::select! {
                        event = rx.recv() => {
                            match event {
                                Ok(message) => {
                                    let line = serde_json::to_vec(&ClipboardEvent { message })
                                        .map_err(io::Error::other)?;
                                    write.write_all(&line).await?;
                                    write.write_all(b"\n").await?;
                                    write.flush().await?;
                                }
                                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                    tracing::warn!(skipped, "clipboard subscriber lagged");
                                }
                                Err(broadcast::error::RecvError::Closed) => return Ok(()),
                            }
                        }
                        line = reader.read_line(&mut discard) => {
                            // Subscription connections are push-only after the
                            // ack; drain/ignore any stale command and exit on EOF.
                            if line? == 0 {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            Command::ClipboardLocal { message } => {
                if !message.validate() {
                    Reply::coded(ReplyCode::InvalidCommand, "invalid clipboard payload")
                } else if events
                    .send(Event::ClipboardLocal { message })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    Reply::ok("clipboard queued", None)
                }
            }
            Command::EdgePrepare => {
                let _ = events.send(Event::EdgePrepare).await;
                Reply::ok("edge approach acknowledged", None)
            }
            Command::EdgeCancel => {
                let _ = events.send(Event::EdgeCancel).await;
                Reply::ok("edge cancel acknowledged", None)
            }
            command @ Command::Edge { .. } => {
                let (side, along) = match (command.side(), command.along()) {
                    (Some(side), Some(along)) => (side, along),
                    _ => {
                        write_reply(
                            &mut write,
                            &Reply::coded(ReplyCode::InvalidEdgeHint, "invalid edge hint"),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::Edge {
                        output: command.output(),
                        side,
                        along,
                        reply: tx,
                    })
                    .await
                    .is_err()
                {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
        };
        write_reply(&mut write, &reply).await?;
    }
}

pub(crate) async fn write_reply<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    reply: &Reply,
) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    stream.flush().await
}

#[cfg(test)]
mod control_access_tests {
    use super::{ControlReject, authorize_peer, canonical_allowlist, control_exe_allowlist_with};
    use std::ffi::OsStr;
    use std::fs;
    use std::path::PathBuf;

    fn temp_binary(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write test executable");
        fs::canonicalize(path).expect("canonicalize test executable")
    }

    #[test]
    fn uid_gate_allows_root_and_target_user_only() {
        assert_eq!(
            authorize_peer(0, None, None, 1000, &[]),
            Err(ControlReject::PidUnavailable { uid: 0 })
        );
        assert_eq!(
            authorize_peer(1001, Some(7), None, 1000, &[]),
            Err(ControlReject::Uid { uid: 1001 })
        );
        assert_eq!(
            authorize_peer(1000, Some(7), None, 1000, &[]),
            Err(ControlReject::ExeUnavailable { uid: 1000, pid: 7 })
        );
    }

    #[test]
    fn allowlisted_executable_is_accepted_for_root_and_target_user() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let allowlist = canonical_allowlist(vec![binary.clone()]);
        assert!(authorize_peer(1000, Some(42), Some(&binary), 1000, &allowlist).is_ok());
        assert!(authorize_peer(0, Some(42), Some(&binary), 1000, &allowlist).is_ok());
    }

    #[test]
    fn uid_is_checked_before_the_executable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let allowlist = canonical_allowlist(vec![binary.clone()]);
        assert_eq!(
            authorize_peer(1001, Some(42), Some(&binary), 1000, &allowlist),
            Err(ControlReject::Uid { uid: 1001 })
        );
    }

    #[test]
    fn other_executable_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let allowed = temp_binary(&dir, "limina");
        let other = temp_binary(&dir, "untrusted");
        let allowlist = canonical_allowlist(vec![allowed]);
        assert_eq!(
            authorize_peer(1000, Some(42), Some(&other), 1000, &allowlist),
            Err(ControlReject::ExeNotAllowed {
                uid: 1000,
                pid: 42,
                exe: other,
            })
        );
    }

    #[test]
    fn missing_pid_or_exe_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let allowlist = canonical_allowlist(vec![binary.clone()]);
        assert_eq!(
            authorize_peer(1000, None, Some(&binary), 1000, &allowlist),
            Err(ControlReject::PidUnavailable { uid: 1000 })
        );
        assert_eq!(
            authorize_peer(1000, Some(42), None, 1000, &allowlist),
            Err(ControlReject::ExeUnavailable { uid: 1000, pid: 42 })
        );
    }

    #[test]
    fn override_merges_absolute_paths_and_ignores_relative_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina-dev");
        let spec = format!(
            "/nonexistent/limina-override:{}:relative/limina",
            binary.display()
        );
        let allowlist = control_exe_allowlist_with(Some(OsStr::new(&spec)));
        assert!(allowlist.contains(&binary));
        assert!(
            !allowlist
                .iter()
                .any(|path| path.ends_with("relative/limina"))
        );
    }

    #[test]
    fn missing_override_paths_are_dropped() {
        let missing = "/nonexistent/limina-override";
        let allowlist = control_exe_allowlist_with(Some(OsStr::new(missing)));
        assert!(!allowlist.iter().any(|path| path == &PathBuf::from(missing)));
    }
}
