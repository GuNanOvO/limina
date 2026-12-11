//! Client admission: peer credentials and executable/cgroup policy checks.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};

use crate::unix::{Args, handle_client};
use limina_helper::WireMessage;

/// Occupancy flag for the single active control connection.
#[derive(Debug, Default)]
pub(super) struct ClientSlot {
    active: AtomicBool,
}

impl ClientSlot {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Claim the slot for one authenticated client, or `None` while another
    /// client holds it.
    pub(super) fn try_acquire(self: &Arc<Self>) -> Option<ActiveClient> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ActiveClient {
                slot: Arc::clone(self),
            })
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

/// RAII occupancy of [`ClientSlot`]; released on every exit path, including
/// EOF, errors, panics, and task aborts.
#[derive(Debug)]
pub(super) struct ActiveClient {
    slot: Arc<ClientSlot>,
}

impl Drop for ActiveClient {
    fn drop(&mut self) {
        self.slot.active.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy)]
struct PeerCreds {
    uid: u32,
    pid: Option<u32>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Requirements {
    user: bool,
    exe: bool,
    unit: bool,
}

impl Requirements {
    fn any(self) -> bool {
        self.user || self.exe || self.unit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    Allow,
    Reject,
}

/// Result of comparing the client's executable against `--require-exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExeVerification {
    Match,
    /// `/proc/<pid>/exe` was denied by ptrace_may_access (cross-UID).
    Unreadable,
    /// Readable but different, or not resolvable.
    Rejected,
}

/// Executable admission. The cmdline fallback only applies to an unreadable
/// path and only when the user and unit checks are configured and passed.
fn exe_admission(
    verification: ExeVerification,
    user_and_unit: bool,
    cmdline_matches: bool,
) -> Admission {
    match verification {
        ExeVerification::Match => Admission::Allow,
        ExeVerification::Unreadable if user_and_unit && cmdline_matches => Admission::Allow,
        ExeVerification::Unreadable | ExeVerification::Rejected => Admission::Reject,
    }
}

/// Admission when the kernel could not report peer credentials. Every
/// configured requirement must fail closed, including `require_user` alone.
fn credentials_admission(creds_available: bool, requirements: Requirements) -> Admission {
    if !creds_available && requirements.any() {
        Admission::Reject
    } else {
        Admission::Allow
    }
}

pub(super) async fn accept_client(
    listener: &UnixListener,
    args: &Args,
    slot: &Arc<ClientSlot>,
) -> io::Result<()> {
    let (stream, _) = listener.accept().await?;
    let creds = stream.peer_cred().ok().map(|cred| PeerCreds {
        uid: cred.uid(),
        pid: cred.pid().map(|pid| pid as u32),
    });
    let requirements = Requirements {
        user: args.require_user.is_some(),
        exe: args.require_exe.is_some(),
        unit: args.require_unit.is_some(),
    };
    if credentials_admission(creds.is_some(), requirements) == Admission::Reject {
        tracing::warn!("helper client credentials unavailable");
        return Ok(());
    }
    if let Some(cred) = creds {
        if let Some(user) = args.require_user.as_deref() {
            if uid_for_name(user) != Some(cred.uid) {
                tracing::warn!(uid = cred.uid, user, "helper client uid rejected");
                return Ok(());
            }
        }
        if let Some(unit) = args.require_unit.as_deref() {
            let Some(pid) = cred.pid else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            if !cgroup_allowed(unit, pid) {
                tracing::warn!(uid = cred.uid, pid, unit, "helper client cgroup rejected");
                return Ok(());
            }
        }
        if let Some(expected) = args.require_exe.as_deref() {
            let Some(pid) = cred.pid else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            let verification = executable_verification(expected, pid);
            // Cross-UID /proc/<pid>/exe is gated by ptrace_may_access, which a
            // non-root helper cannot pass. Only degrade to the cmdline marker
            // when the uid and cgroup checks are both configured and passed.
            let user_and_unit = args.require_user.is_some() && args.require_unit.is_some();
            let cmdline_matches = verification == ExeVerification::Unreadable
                && user_and_unit
                && cmdline_matches_expected(expected, pid);
            if exe_admission(verification, user_and_unit, cmdline_matches) == Admission::Reject {
                tracing::warn!(uid = cred.uid, pid, "helper client executable rejected");
                return Ok(());
            }
            if verification == ExeVerification::Unreadable {
                tracing::warn!(
                    uid = cred.uid,
                    pid,
                    exe = %expected.display(),
                    "helper client exe is unreadable cross-uid; accepted via cmdline under user+unit policy"
                );
            }
        }
        tracing::info!(uid = cred.uid, "helper client connected");
    }
    let Some(active) = slot.try_acquire() else {
        tracing::warn!("another helper client is active; rejecting connection");
        reject_busy(stream).await;
        return Ok(());
    };
    tokio::spawn(async move {
        let _active = active;
        if let Err(err) = handle_client(stream).await {
            tracing::warn!(%err, "helper client failed");
        }
    });
    Ok(())
}

async fn reject_busy(mut stream: UnixStream) {
    let message = WireMessage::Reply {
        ok: false,
        message: "helper busy".to_owned(),
    };
    let Ok(mut line) = serde_json::to_vec(&message) else {
        return;
    };
    line.push(b'\n');
    let _ = stream.write_all(&line).await;
    let _ = stream.shutdown().await;
}

fn executable_verification(expected: &Path, pid: u32) -> ExeVerification {
    executable_verification_at(&PathBuf::from(format!("/proc/{pid}/exe")), expected)
}

fn executable_verification_at(proc_exe: &Path, expected: &Path) -> ExeVerification {
    let actual = match fs::canonicalize(proc_exe) {
        Ok(path) => path,
        Err(err) => match fs::read_link(proc_exe) {
            Ok(path) => {
                tracing::debug!(path = %path.display(), "helper client exe resolved by readlink");
                path
            }
            Err(link_err) if link_err.kind() == io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    path = %proc_exe.display(),
                    %err,
                    %link_err,
                    "helper client exe is not readable"
                );
                return ExeVerification::Unreadable;
            }
            Err(link_err) => {
                tracing::warn!(
                    path = %proc_exe.display(),
                    %err,
                    %link_err,
                    "helper client exe unavailable"
                );
                return ExeVerification::Rejected;
            }
        },
    };
    let Ok(expected) = fs::canonicalize(expected) else {
        tracing::warn!(expected = %expected.display(), "helper expected exe unavailable");
        return ExeVerification::Rejected;
    };
    if actual != expected {
        tracing::warn!(actual = %actual.display(), expected = %expected.display(), "helper client exe mismatch");
        return ExeVerification::Rejected;
    }
    ExeVerification::Match
}

fn cmdline_matches_expected(expected: &Path, pid: u32) -> bool {
    cmdline_matches_at(&PathBuf::from(format!("/proc/{pid}/cmdline")), expected)
}

/// Fallback identity marker for cross-UID clients whose `/proc/<pid>/exe` is
/// denied. `argv[0]` is client-controlled, so callers must only use this after
/// the uid and cgroup checks have passed.
fn cmdline_matches_at(cmdline_path: &Path, expected: &Path) -> bool {
    let Ok(cmdline) = fs::read(cmdline_path) else {
        tracing::warn!(path = %cmdline_path.display(), "helper client cmdline unavailable");
        return false;
    };
    let arg0 = cmdline.split(|byte| *byte == 0).next().unwrap_or_default();
    let Ok(arg0) = std::str::from_utf8(arg0) else {
        tracing::warn!("helper client cmdline is not UTF-8");
        return false;
    };
    let arg0 = Path::new(arg0);
    if !arg0.is_absolute() {
        tracing::warn!(cmdline = %arg0.display(), "helper client cmdline is not absolute");
        return false;
    }
    let Ok(actual) = fs::canonicalize(arg0) else {
        tracing::warn!(cmdline = %arg0.display(), "helper client cmdline path unavailable");
        return false;
    };
    let Ok(expected) = fs::canonicalize(expected) else {
        tracing::warn!(expected = %expected.display(), "helper expected exe unavailable");
        return false;
    };
    if actual != expected {
        tracing::warn!(actual = %actual.display(), expected = %expected.display(), "helper client cmdline mismatch");
        return false;
    }
    true
}

fn cgroup_allowed(unit: &str, pid: u32) -> bool {
    let Ok(cgroup) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    cgroup.lines().any(|line| {
        let path = line.split_once("::").map(|(_, path)| path).unwrap_or(line);
        if unit.starts_with('/') {
            path == unit
        } else {
            path.rsplit('/')
                .next()
                .map(|name| name == unit || name.starts_with(&format!("{unit}/")))
                .unwrap_or(false)
        }
    })
}

fn uid_for_name(name: &str) -> Option<u32> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        (entry == name).then_some(uid)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "limina-helper-test-{}-{label}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn unavailable_credentials_reject_require_user_alone() {
        let requirements = Requirements {
            user: true,
            exe: false,
            unit: false,
        };
        assert_eq!(
            credentials_admission(false, requirements),
            Admission::Reject
        );
    }

    #[test]
    fn unavailable_credentials_reject_every_requirement() {
        for requirements in [
            Requirements {
                user: true,
                exe: true,
                unit: false,
            },
            Requirements {
                user: false,
                exe: true,
                unit: true,
            },
            Requirements {
                user: true,
                exe: false,
                unit: true,
            },
            Requirements {
                user: true,
                exe: true,
                unit: true,
            },
        ] {
            assert_eq!(
                credentials_admission(false, requirements),
                Admission::Reject,
                "{requirements:?} must fail closed without credentials"
            );
        }
    }

    #[test]
    fn unavailable_credentials_are_allowed_without_requirements() {
        let requirements = Requirements {
            user: false,
            exe: false,
            unit: false,
        };
        assert_eq!(credentials_admission(false, requirements), Admission::Allow);
    }

    #[test]
    fn available_credentials_defer_to_specific_checks() {
        let requirements = Requirements {
            user: true,
            exe: false,
            unit: false,
        };
        assert_eq!(credentials_admission(true, requirements), Admission::Allow);
    }

    #[test]
    fn executable_match_is_allowed() {
        let dir = TestDir::new("exe-match");
        let actual = dir.path().join("actual");
        fs::write(&actual, b"actual").expect("write executable stand-in");
        assert_eq!(
            executable_verification_at(&actual, &actual),
            ExeVerification::Match
        );
    }

    #[test]
    fn executable_mismatch_is_rejected() {
        let dir = TestDir::new("exe-mismatch");
        let actual = dir.path().join("actual");
        let expected = dir.path().join("expected");
        fs::write(&actual, b"actual").expect("write actual executable stand-in");
        fs::write(&expected, b"expected").expect("write expected executable stand-in");
        assert_eq!(
            executable_verification_at(&actual, &expected),
            ExeVerification::Rejected
        );
    }

    #[test]
    fn exe_fallback_requires_user_and_unit_policy() {
        assert_eq!(
            exe_admission(ExeVerification::Unreadable, false, true),
            Admission::Reject
        );
        assert_eq!(
            exe_admission(ExeVerification::Unreadable, true, true),
            Admission::Allow
        );
    }

    #[test]
    fn exe_fallback_requires_cmdline_match() {
        assert_eq!(
            exe_admission(ExeVerification::Unreadable, true, false),
            Admission::Reject
        );
    }

    #[test]
    fn exe_mismatch_never_uses_cmdline_fallback() {
        assert_eq!(
            exe_admission(ExeVerification::Rejected, true, true),
            Admission::Reject
        );
        assert_eq!(
            exe_admission(ExeVerification::Match, false, false),
            Admission::Allow
        );
    }

    #[test]
    fn cmdline_fallback_matches_expected_absolute_path() {
        let dir = TestDir::new("cmdline-match");
        let expected = dir.path().join("liminad");
        let other = dir.path().join("other");
        fs::write(&expected, b"binary").expect("write expected stand-in");
        fs::write(&other, b"binary").expect("write other stand-in");
        let cmdline_path = dir.path().join("cmdline");
        fs::write(&cmdline_path, format!("{}\0--daemon\0", expected.display()))
            .expect("write cmdline stand-in");
        assert!(cmdline_matches_at(&cmdline_path, &expected));
        assert!(!cmdline_matches_at(&cmdline_path, &other));
    }

    #[test]
    fn cmdline_fallback_rejects_relative_argv0() {
        let dir = TestDir::new("cmdline-relative");
        let expected = dir.path().join("liminad");
        fs::write(&expected, b"binary").expect("write expected stand-in");
        let cmdline_path = dir.path().join("cmdline");
        fs::write(&cmdline_path, b"liminad\0").expect("write cmdline stand-in");
        assert!(!cmdline_matches_at(&cmdline_path, &expected));
    }

    #[test]
    fn active_client_slot_is_exclusive_and_releases_on_drop() {
        let slot = Arc::new(ClientSlot::new());
        let first = slot.try_acquire().expect("first client acquires slot");
        assert!(slot.is_active());
        assert!(
            slot.try_acquire().is_none(),
            "second client must be rejected"
        );
        drop(first);
        assert!(!slot.is_active());
        assert!(
            slot.try_acquire().is_some(),
            "slot must be reusable after release"
        );
    }

    #[tokio::test]
    async fn second_client_gets_helper_busy_reply() {
        use tokio::io::AsyncBufReadExt;

        let dir = TestDir::new("busy");
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).expect("bind test listener");
        let slot = Arc::new(ClientSlot::new());
        let first = slot.try_acquire().expect("first client occupies slot");
        let args = Args {
            socket: path.clone(),
            socket_group: None,
            require_exe: None,
            require_unit: None,
            require_user: None,
        };
        let client = UnixStream::connect(&path).await.expect("connect client");
        accept_client(&listener, &args, &slot)
            .await
            .expect("accept second client");
        let mut reader = tokio::io::BufReader::new(client);
        let mut line = String::new();
        reader.read_line(&mut line).await.expect("read busy reply");
        let reply: WireMessage =
            serde_json::from_str(line.trim_end()).expect("busy reply is valid JSON");
        match reply {
            WireMessage::Reply { ok: false, message } => assert_eq!(message, "helper busy"),
            other => panic!("unexpected reply: {other:?}"),
        }
        drop(first);
    }
}
