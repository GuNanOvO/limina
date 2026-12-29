use crate::status_feed::StatusFeed;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_ipc::{
    BoundedLine, ClipboardEvent, Command, ControlConnection, DirectFileEvent,
    DirectFileReceiveEvent, MAX_CONTROL_LINE_BYTES, PeerIdentity, Reply, ReplyCode, bind,
    version_mismatch_reply,
};
use limina_layout::Layout;
use tokio::sync::{broadcast, mpsc, watch};

use crate::audit::AuditLog;
use crate::bulk::{BulkCoordinator, ClipboardGateState};
use crate::events::Event;
use crate::pairing::PairingService;
#[cfg(unix)]
use crate::platform::gid_for_name;

mod auth;
mod commands;
mod subscription;

/// A fresh control endpoint path for tests. Windows named pipes are global,
/// not filesystem sockets, so tests must not build them from tempdir paths.
#[cfg(test)]
pub(crate) async fn bind_test_control(path: &Path) -> io::Result<limina_ipc::ControlListener> {
    #[cfg(windows)]
    {
        limina_ipc::bind_current_user(path).await
    }
    #[cfg(not(windows))]
    {
        bind(path).await
    }
}

#[cfg(test)]
pub(crate) async fn connect_test_control(path: &Path) -> io::Result<limina_ipc::ControlClient> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        limina_ipc::connect_user(path, &exe, None).await
    }
    #[cfg(not(windows))]
    {
        limina_ipc::connect(path).await
    }
}

#[cfg(test)]
pub(crate) fn test_control_path(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let _ = dir;
        PathBuf::from(format!(
            r"\\.\pipe\limina-node-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }
    #[cfg(not(windows))]
    {
        dir.join("control.sock")
    }
}

pub(crate) use auth::*;
use commands::{CommandContext, Outcome};
use subscription::{
    clipboard_subscription, direct_file_receive_subscription, direct_file_subscription,
    status_subscription,
};

/// Shared bulk-stream rendezvous state and clipboard gate for control I/O.
#[derive(Clone)]
pub(crate) struct ControlDeps {
    pub(crate) clipboard_gate: watch::Receiver<ClipboardGateState>,
    pub(crate) clipboard_events: tokio::sync::broadcast::Sender<ClipboardEvent>,
    pub(crate) direct: crate::direct_send::DirectSendCoordinator,
    pub(crate) bulk: Arc<BulkCoordinator>,
    pub(crate) shutdown: Arc<AtomicBool>,
}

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
    pub(crate) service_mode: bool,
}

impl ControlMode {
    pub(crate) const fn new(current_user: bool, require_signature: bool) -> Self {
        Self {
            current_user,
            require_signature,
            service_mode: false,
        }
    }

    #[cfg(windows)]
    pub(crate) const fn with_service_mode(mut self, service_mode: bool) -> Self {
        self.service_mode = service_mode;
        self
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
    status: Arc<StatusFeed>,
    layout: Arc<Mutex<Layout>>,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
    deps: ControlDeps,
    audit: Option<Arc<AuditLog>>,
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
    let mut backoff = Duration::from_millis(100);
    let mut listener = loop {
        match bind_control_listener(&socket, mode.current_user).await {
            Ok(listener) => break listener,
            Err(err) => {
                // A stale pipe or a squatter can take the name briefly. Keep
                // retrying instead of leaving the daemon silently unreachable.
                tracing::warn!(
                    %err,
                    retry_in_ms = backoff.as_millis() as u64,
                    "control endpoint bind failed; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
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
        if let Some(group) = control_group.as_deref()
            && let Some(gid) = gid_for_name(group)
        {
            let _ = std::os::unix::fs::chown(&socket, None, Some(gid));
        }
        let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    }
    #[cfg(windows)]
    let _ = (&control_group, allowed_uid);
    let allowlist = Arc::new(control_exe_allowlist());
    let mut gate_watch = deps.clipboard_gate.clone();
    let bulk_gate = deps.bulk.clone();
    let mut seen_gate_epoch = gate_watch.borrow().epoch;
    tokio::spawn(async move {
        while gate_watch.changed().await.is_ok() {
            let state = *gate_watch.borrow();
            if !state.open || state.epoch != seen_gate_epoch {
                bulk_gate.abort_all(limina_mesh::CLOSE_GATE_CLOSED);
            }
            seen_gate_epoch = state.epoch;
        }
    });
    let mut accept_backoff = Duration::from_millis(50);
    let mut accept_error_logged: Option<Instant> = None;
    loop {
        let connection = match listener.accept().await {
            Ok(value) => {
                accept_backoff = Duration::from_millis(50);
                value
            }
            Err(err) => {
                if accept_error_logged.is_none_or(|last| last.elapsed() >= Duration::from_secs(1)) {
                    tracing::warn!(
                        %err,
                        retry_in_ms = accept_backoff.as_millis() as u64,
                        "control accept failed; retrying"
                    );
                    accept_error_logged = Some(Instant::now());
                }
                tokio::time::sleep(accept_backoff).await;
                accept_backoff = (accept_backoff * 2).min(Duration::from_millis(500));
                continue;
            }
        };
        let peer = connection.peer_identity().clone();
        let control_peer = peer.clone();
        let peer_pid = peer.pid;
        // Authenticode verification (Windows) and the Unix cmdline fallback
        // canonicalize paths; both block, so keep them off the accept loop.
        let allowlist = allowlist.clone();
        let require_signature = mode.require_signature;
        let current_user_control = mode.current_user;
        let authorized = match tokio::task::spawn_blocking(move || {
            authorize_connection(
                &peer,
                allowed_uid,
                current_user_control,
                require_signature,
                allowlist.as_slice(),
            )
        })
        .await
        {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!(%err, "control authorization task failed");
                continue;
            }
        };
        match authorized {
            Ok(fallback) => {
                if fallback {
                    tracing::debug!(
                        pid = ?peer_pid,
                        "control peer exe is unreadable cross-uid; accepted via cmdline allowlist"
                    );
                }
            }
            Err(reject) => {
                if let Some(audit) = audit.as_ref()
                    && let Err(err) = audit.control_rejected(reject.audit_kind())
                {
                    tracing::warn!(%err, "control audit write failed");
                }
                tracing::warn!(pid = ?peer_pid, reason = %reject, "control peer rejected");
                continue;
            }
        }
        let status = status.clone();
        let layout = layout.clone();
        let pairing = pairing.clone();
        let events = events.clone();
        let deps = deps.clone();
        let audit = audit.clone();
        let service_mode = mode.service_mode;
        tokio::spawn(async move {
            if let Err(err) = handle_control(
                connection,
                status,
                layout,
                pairing,
                events,
                deps,
                control_peer,
                service_mode,
                audit,
            )
            .await
            {
                tracing::debug!(%err, "control connection failed");
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_control(
    mut connection: ControlConnection,
    status: Arc<StatusFeed>,
    layout: Arc<Mutex<Layout>>,
    pairing: Arc<PairingService>,
    events: mpsc::Sender<Event>,
    deps: ControlDeps,
    peer: PeerIdentity,
    service_mode: bool,
    audit: Option<Arc<AuditLog>>,
) -> io::Result<()> {
    let context = CommandContext {
        status,
        layout,
        pairing,
        events,
        peer,
        service_mode,
        audit,
        bulk: deps.bulk.clone(),
        clipboard_gate: deps.clipboard_gate.clone(),
        clipboard_events: deps.clipboard_events.clone(),
        direct: deps.direct.clone(),
    };
    // Keep the control connection alive. The desktop bridge deliberately uses
    // one long-lived socket for Approach/Edge; closing after one request made
    // every edge hint pay a reconnect.
    let mut negotiated = false;
    loop {
        let mut line = String::new();
        match connection
            .read_line_limited(&mut line, MAX_CONTROL_LINE_BYTES)
            .await?
        {
            BoundedLine::Eof => return Ok(()),
            BoundedLine::Line(_) => {}
            BoundedLine::TooLarge => {
                if let Some(audit) = context.audit.as_ref()
                    && let Err(err) = audit.control_rejected("command_too_large")
                {
                    tracing::warn!(%err, "control audit write failed");
                }
                connection
                    .write_json_line(&Reply::coded(
                        ReplyCode::CommandTooLarge,
                        "command too large",
                    ))
                    .await?;
                return Ok(());
            }
        }
        let command: Command = match serde_json::from_str(line.trim()) {
            Ok(command) => command,
            Err(err) if negotiated => {
                if let Some(audit) = context.audit.as_ref()
                    && let Err(audit_err) = audit.control_rejected("invalid_command")
                {
                    tracing::warn!(%audit_err, "control audit write failed");
                }
                connection
                    .write_json_line(&Reply::coded(
                        ReplyCode::InvalidCommand,
                        format!("invalid command: {err}"),
                    ))
                    .await?;
                return Ok(());
            }
            Err(_) => {
                if let Some(audit) = context.audit.as_ref()
                    && let Err(audit_err) = audit.control_rejected("invalid_command")
                {
                    tracing::warn!(%audit_err, "control audit write failed");
                }
                connection
                    .write_json_line(&version_mismatch_reply(None))
                    .await?;
                return Ok(());
            }
        };
        let is_hello = matches!(&command, Command::Hello { .. });
        if !negotiated && !is_hello {
            connection
                .write_json_line(&version_mismatch_reply(None))
                .await?;
            return Ok(());
        }
        match commands::execute(command, &context).await {
            Outcome::Reply(reply) => {
                if is_hello {
                    if !reply.ok {
                        connection.write_json_line(&reply).await?;
                        return Ok(());
                    }
                    negotiated = true;
                }
                context.status.mark_dirty();
                connection.write_json_line(&reply).await?;
            }
            Outcome::Close(reply) => {
                context.status.mark_dirty();
                connection.write_json_line(&reply).await?;
                return Ok(());
            }
            Outcome::ClipboardSubscription => {
                return clipboard_subscription(
                    connection,
                    deps.clipboard_gate.clone(),
                    deps.clipboard_events.clone(),
                    deps.bulk.clone(),
                    deps.shutdown.clone(),
                )
                .await;
            }
            Outcome::DirectFileSubscription {
                reply,
                events,
                guard,
            } => {
                return direct_file_subscription(
                    connection,
                    reply,
                    events,
                    guard,
                    deps.shutdown.clone(),
                )
                .await;
            }
            Outcome::DirectFileReceiveSubscription {
                reply,
                events,
                replay,
            } => {
                return direct_file_receive_subscription(
                    connection,
                    reply,
                    events,
                    replay,
                    deps.shutdown.clone(),
                )
                .await;
            }
            Outcome::BulkUpgrade(upgrade) => {
                context.status.mark_dirty();
                let transfer_id = upgrade.transfer_id;
                let gate = match upgrade.route {
                    crate::bulk::BulkRoute::Direct => deps.direct.gate_receiver(),
                    crate::bulk::BulkRoute::Clipboard => deps.clipboard_gate.clone(),
                };
                if let Err(err) = connection.write_json_line(&upgrade.reply).await {
                    if upgrade.route == crate::bulk::BulkRoute::Direct {
                        let served = matches!(
                            &upgrade.direction,
                            crate::bulk::BulkUpgradeDirection::ServeOffer { .. }
                        );
                        deps.bulk.notify_direct_finished(
                            upgrade.offer_id,
                            transfer_id,
                            served,
                            false,
                        );
                    }
                    deps.bulk.remove_active(transfer_id);
                    upgrade
                        .stream
                        .abort(limina_mesh::CLOSE_USER_CANCELLED)
                        .await;
                    return Err(err);
                }
                let (read, write) = connection.into_split();
                return crate::bulk::run_upgrade(read, write, *upgrade, gate, deps.bulk.clone())
                    .await;
            }
            Outcome::StatusSubscription => {
                let status = context.status.clone();
                return status_subscription(connection, status).await;
            }
        }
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
