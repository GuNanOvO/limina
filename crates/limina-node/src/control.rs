use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use limina_ipc::{
    ClipboardEvent, Command, ControlConnection, PeerIdentity, Reply, ReplyCode, Status, bind,
};
use limina_layout::Layout;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::events::Event;
use crate::layout_store::persist_layout;
use crate::pairing::PairingService;
#[cfg(unix)]
use crate::platform::gid_for_name;

mod auth;
mod subscription;

pub(crate) use auth::*;
use subscription::clipboard_subscription;

/// Overrides the executable allowlist for development and integration tests.
/// Absolute paths are merged into the built-in list; relative entries are
/// ignored so the working directory can never widen the policy.
const CONTROL_ALLOW_EXE_ENV: &str = "LIMINA_CONTROL_ALLOW_EXE";

/// Executables that may talk to the control socket. Root and the target user
/// are still checked first; this list prevents another binary run by an
/// otherwise acceptable uid from issuing privileged daemon commands.
#[cfg(unix)]
const DEFAULT_CONTROL_EXES: [&str; 6] = [
    "/usr/local/bin/limina",
    "/usr/local/bin/limina-agent",
    "/usr/local/bin/limina-bridge",
    "/usr/bin/limina",
    "/usr/bin/limina-agent",
    "/usr/bin/limina-bridge",
];

#[cfg(windows)]
const WINDOWS_CONTROL_EXES: [&str; 3] = ["limina.exe", "limina-agent.exe", "limina-bridge.exe"];

/// Control endpoint policy. The per-user flag selects the narrow pipe DACL
/// used by a portable Windows node; the service keeps the service-control
/// DACL. Unix applies socket permissions after binding instead.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ControlMode {
    pub(crate) current_user: bool,
    pub(crate) require_signature: bool,
}

impl ControlMode {
    pub(crate) const fn new(current_user: bool, require_signature: bool) -> Self {
        Self {
            current_user,
            require_signature,
        }
    }
}

/// Bind the control endpoint with the DACL that matches the daemon mode.
/// A portable Windows node must not use the service-control policy, and a
/// service node must not narrow its pipe to the current user.
async fn bind_control_listener(
    socket: &Path,
    current_user_control: bool,
) -> io::Result<limina_ipc::ControlListener> {
    #[cfg(windows)]
    if current_user_control {
        return limina_ipc::bind_current_user(socket).await;
    }
    #[cfg(not(windows))]
    let _ = current_user_control;
    bind(socket).await
}

/// Serve control requests until the task is dropped.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_control(
    socket: PathBuf,
    mode: ControlMode,
    control_group: Option<String>,
    allowed_uid: u32,
    status: Arc<Mutex<Status>>,
    layout: Arc<Mutex<Layout>>,
    layout_path: PathBuf,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
    clipboard_tx: broadcast::Sender<limina_proto::ClipboardMessage>,
) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = socket.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_file(&socket);
    }
    let mut listener = match bind_control_listener(&socket, mode.current_user).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "control endpoint bind failed");
            return;
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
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
    }
    #[cfg(windows)]
    let _ = (&control_group, allowed_uid);
    let allowlist = control_exe_allowlist();
    loop {
        let connection = match listener.accept().await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(%err, "control accept failed");
                continue;
            }
        };
        let peer = connection.peer_identity().clone();
        match authorize_connection(&peer, allowed_uid, mode.require_signature, &allowlist) {
            Ok(fallback) => {
                if fallback {
                    tracing::debug!(
                        pid = ?peer.pid,
                        "control peer exe is unreadable cross-uid; accepted via cmdline allowlist"
                    );
                }
            }
            Err(reject) => {
                tracing::warn!(pid = ?peer.pid, reason = %reject, "control peer rejected");
                continue;
            }
        }
        let status = status.clone();
        let layout = layout.clone();
        let layout_path = layout_path.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        let clipboard_tx = clipboard_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_control(
                connection,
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
    mut connection: ControlConnection,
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
    loop {
        let mut line = String::new();
        if connection.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        // Clipboard chunks are JSON byte arrays; 24 KiB of payload is
        // several times that on the wire. Keep this bounded but large enough
        // for a single chunk and its metadata.
        if line.len() > 512 * 1024 {
            connection
                .write_json_line(&Reply::coded(
                    ReplyCode::CommandTooLarge,
                    "command too large",
                ))
                .await?;
            return Ok(());
        }
        let command: Command = match serde_json::from_str(line.trim()) {
            Ok(command) => command,
            Err(err) => {
                connection
                    .write_json_line(&Reply::coded(
                        ReplyCode::InvalidCommand,
                        format!("invalid command: {err}"),
                    ))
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
                    let output_ids: std::collections::HashSet<u16> =
                        outputs.iter().map(|output| output.id).collect();
                    let edges = graph
                        .edges()
                        .iter()
                        .filter(|edge| output_ids.contains(&edge.from_output))
                        .cloned()
                        .collect();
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
            Command::SetDeviceName { name } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::SetDeviceName { name, reply: tx })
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
            Command::FeatureUnavailable { feature } => Reply::coded(
                ReplyCode::NotImplemented,
                format!("{feature} is not implemented yet"),
            )
            .with_param("feature", feature),
            Command::Away => {
                let (tx, rx) = oneshot::channel();
                if events.send(Event::Away { reply: tx }).await.is_err() {
                    Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                } else {
                    rx.await.unwrap_or_else(|_| {
                        Reply::coded(ReplyCode::DaemonStopped, "daemon stopped")
                    })
                }
            }
            Command::ResumeNetwork => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::ResumeNetwork { reply: tx })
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
            Command::Operate { target } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::Operate { target, reply: tx })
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
            Command::ReleaseTarget => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::ReleaseTarget { reply: tx })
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
            Command::Capture { enabled } => {
                let (tx, rx) = oneshot::channel();
                if events
                    .send(Event::Capture { enabled, reply: tx })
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
                return clipboard_subscription(connection, clipboard_tx).await;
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
                        connection
                            .write_json_line(&Reply::coded(
                                ReplyCode::InvalidEdgeHint,
                                "invalid edge hint",
                            ))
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
        connection.write_json_line(&reply).await?;
    }
}

#[cfg(all(test, unix))]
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

    #[test]
    fn cmdline_fallback_accepts_only_canonical_allowlisted_argv0() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let allowlist = canonical_allowlist(vec![binary.clone()]);
        let cmdline = dir.path().join("cmdline");
        fs::write(&cmdline, format!("{}\0status\0", binary.display())).expect("write cmdline");
        assert!(super::cmdline_matches_allowlist_at(&cmdline, &allowlist));
        fs::write(&cmdline, "relative/limina\0").expect("write relative cmdline");
        assert!(!super::cmdline_matches_allowlist_at(&cmdline, &allowlist));
        fs::write(&cmdline, "/bin/sh\0").expect("write other cmdline");
        assert!(!super::cmdline_matches_allowlist_at(&cmdline, &allowlist));
    }

    #[test]
    fn cmdline_fallback_resolves_bare_names_only_in_fixed_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let allowlist = canonical_allowlist(vec![binary]);
        let cmdline = dir.path().join("cmdline");
        fs::write(&cmdline, "limina\0status\0").expect("write relative cmdline");
        assert!(super::cmdline_matches_allowlist_in(
            &cmdline,
            &allowlist,
            &[dir.path().to_path_buf()]
        ));
        fs::write(&cmdline, "./limina\0status\0").expect("write dot-relative cmdline");
        assert!(!super::cmdline_matches_allowlist_in(
            &cmdline,
            &allowlist,
            &[dir.path().to_path_buf()]
        ));
        fs::write(&cmdline, "../limina\0status\0").expect("write parent-relative cmdline");
        assert!(!super::cmdline_matches_allowlist_in(
            &cmdline,
            &allowlist,
            &[dir.path().to_path_buf()]
        ));
    }
}

#[cfg(all(test, windows))]
mod windows_control_access_tests {
    use super::{ControlReject, PeerIdentity, authorize_windows_peer_for_session};
    use std::fs;
    use std::path::PathBuf;

    const ACTIVE_SESSION: u32 = 2;

    fn temp_binary(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, b"test binary").expect("write test executable");
        fs::canonicalize(path).expect("canonicalize test executable")
    }

    fn peer(pid: Option<u32>, exe: Option<PathBuf>, session_id: Option<u32>) -> PeerIdentity {
        PeerIdentity {
            pid,
            uid: None,
            exe,
            session_id,
        }
    }

    #[test]
    fn allowlisted_peer_in_active_session_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina-agent.exe");
        let allowlist = vec![exe.clone()];
        let peer = peer(Some(42), Some(exe), Some(ACTIVE_SESSION));
        assert_eq!(
            authorize_windows_peer_for_session(&peer, Some(ACTIVE_SESSION), &allowlist, false),
            Ok(())
        );
    }

    #[test]
    fn session_zero_is_rejected_even_when_reported_active() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina.exe");
        let allowlist = vec![exe.clone()];
        let peer = peer(Some(42), Some(exe.clone()), Some(0));
        assert_eq!(
            authorize_windows_peer_for_session(&peer, Some(0), &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe,
            })
        );
    }

    #[test]
    fn session_mismatch_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina.exe");
        let allowlist = vec![exe.clone()];
        let peer = peer(Some(42), Some(exe.clone()), Some(ACTIVE_SESSION));
        assert_eq!(
            authorize_windows_peer_for_session(&peer, Some(ACTIVE_SESSION + 1), &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe,
            })
        );
    }

    #[test]
    fn unknown_active_session_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina.exe");
        let allowlist = vec![exe.clone()];
        let peer = peer(Some(42), Some(exe.clone()), Some(ACTIVE_SESSION));
        assert_eq!(
            authorize_windows_peer_for_session(&peer, None, &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe,
            })
        );
    }

    #[test]
    fn unknown_peer_session_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina.exe");
        let allowlist = vec![exe.clone()];
        let peer = peer(Some(42), Some(exe.clone()), None);
        assert_eq!(
            authorize_windows_peer_for_session(&peer, None, &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe: exe.clone(),
            })
        );
        assert_eq!(
            authorize_windows_peer_for_session(&peer, Some(ACTIVE_SESSION), &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe,
            })
        );
    }

    #[test]
    fn executable_outside_the_allowlist_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let allowed = temp_binary(&dir, "limina.exe");
        let other = temp_binary(&dir, "untrusted.exe");
        let allowlist = vec![allowed];
        let peer = peer(Some(42), Some(other.clone()), Some(ACTIVE_SESSION));
        assert_eq!(
            authorize_windows_peer_for_session(&peer, Some(ACTIVE_SESSION), &allowlist, false),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe: other,
            })
        );
    }

    #[test]
    fn missing_process_identity_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = temp_binary(&dir, "limina.exe");
        let allowlist = vec![exe.clone()];
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(None, Some(exe), Some(ACTIVE_SESSION)),
                Some(ACTIVE_SESSION),
                &allowlist,
                false,
            ),
            Err(ControlReject::PidUnavailable { uid: 0 })
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), None, Some(ACTIVE_SESSION)),
                Some(ACTIVE_SESSION),
                &allowlist,
                false,
            ),
            Err(ControlReject::ExeUnavailable { uid: 0, pid: 42 })
        );
    }
}
