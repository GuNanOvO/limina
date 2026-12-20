use std::ffi::OsStr;

use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ControlReject {
    #[cfg(unix)]
    Uid {
        uid: u32,
    },
    PidUnavailable {
        uid: u32,
    },
    ExeUnavailable {
        uid: u32,
        pid: u32,
    },
    ExeNotAllowed {
        uid: u32,
        pid: u32,
        exe: PathBuf,
    },
}

impl ControlReject {
    pub(crate) fn audit_kind(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::Uid { .. } => "uid",
            Self::PidUnavailable { .. } => "pid_unavailable",
            Self::ExeUnavailable { .. } => "exe_unavailable",
            Self::ExeNotAllowed { .. } => "exe_not_allowed",
        }
    }
}

impl fmt::Display for ControlReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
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

pub(crate) fn control_exe_allowlist_with(extra: Option<&OsStr>) -> Vec<PathBuf> {
    canonical_allowlist(control_exe_entries(extra))
}

pub(crate) fn control_exe_entries(extra: Option<&OsStr>) -> Vec<PathBuf> {
    #[cfg(unix)]
    let mut entries: Vec<PathBuf> = DEFAULT_CONTROL_EXES.iter().map(PathBuf::from).collect();
    #[cfg(windows)]
    let mut entries: Vec<PathBuf> = {
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
        else {
            return Vec::new();
        };
        WINDOWS_CONTROL_EXES
            .iter()
            .map(|name| dir.join(name))
            .collect()
    };
    let Some(extra) = extra else {
        return entries;
    };
    let separator = if cfg!(windows) { ';' } else { ':' };
    for entry in extra.to_string_lossy().split(separator) {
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

pub(crate) fn canonical_allowlist(entries: Vec<PathBuf>) -> Vec<PathBuf> {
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

#[cfg(unix)]
pub(crate) fn cmdline_matches_allowlist(pid: u32, allowlist: &[PathBuf]) -> bool {
    let path = Path::new("/proc").join(pid.to_string()).join("cmdline");
    cmdline_matches_allowlist_at(&path, allowlist)
}

#[cfg(unix)]
pub(crate) fn cmdline_matches_allowlist_at(path: &Path, allowlist: &[PathBuf]) -> bool {
    cmdline_matches_allowlist_in(
        path,
        allowlist,
        &[PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")],
    )
}

#[cfg(unix)]
pub(crate) fn cmdline_matches_allowlist_in(
    path: &Path,
    allowlist: &[PathBuf],
    search_dirs: &[PathBuf],
) -> bool {
    let Ok(cmdline) = fs::read(path) else {
        tracing::warn!(path = %path.display(), "control peer cmdline unavailable");
        return false;
    };
    let arg0 = cmdline.split(|byte| *byte == 0).next().unwrap_or_default();
    let Ok(arg0) = std::str::from_utf8(arg0) else {
        tracing::warn!("control peer cmdline is not UTF-8");
        return false;
    };
    let arg0 = Path::new(arg0);
    let resolved = if arg0.is_absolute() {
        fs::canonicalize(arg0).ok()
    } else if arg0.components().count() == 1 {
        // A bare command name has no trustworthy cwd/PATH information in the
        // daemon. Only resolve it in the fixed installation directories.
        search_dirs
            .iter()
            .find_map(|dir| fs::canonicalize(dir.join(arg0)).ok())
    } else {
        None
    };
    let Some(actual) = resolved else {
        tracing::warn!(cmdline = %arg0.display(), "control peer cmdline path unavailable");
        return false;
    };
    allowlist.iter().any(|allowed| allowed == &actual)
}

/// Fail closed unless the uid is root/target and the peer executable resolves
/// to an allowlisted canonical path. `pid`/`exe` are `None` when the kernel or
/// procfs could not provide them.
#[cfg(unix)]
pub(crate) fn authorize_peer(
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

#[cfg(windows)]
pub(crate) fn authorize_windows_peer(
    peer: &PeerIdentity,
    allowlist: &[PathBuf],
    require_signature: bool,
    current_user_control: bool,
) -> Result<(), ControlReject> {
    let session = if current_user_control {
        limina_ipc::current_session_id()
    } else {
        limina_ipc::active_session_id()
    };
    authorize_windows_peer_for_session(peer, session, allowlist, require_signature)
}

/// Session and executable policy for a Windows control peer. Separate from
/// [`authorize_windows_peer`] so the policy is testable without querying the
/// live session; callers must pass `limina_ipc::active_session_id()`.
#[cfg(windows)]
pub(crate) fn authorize_windows_peer_for_session(
    peer: &PeerIdentity,
    active_session: Option<u32>,
    allowlist: &[PathBuf],
    require_signature: bool,
) -> Result<(), ControlReject> {
    let pid = peer.pid.ok_or(ControlReject::PidUnavailable { uid: 0 })?;
    let exe = peer
        .exe
        .as_deref()
        .ok_or(ControlReject::ExeUnavailable { uid: 0, pid })?;
    // Fail closed on unknown identity: only a known, equal, non-zero session
    // on both sides passes. `(None, None)` must not compare equal here.
    let session_allowed = matches!(
        (peer.session_id, active_session),
        (Some(session), Some(active)) if session != 0 && session == active
    );
    if !session_allowed {
        return Err(ControlReject::ExeNotAllowed {
            uid: 0,
            pid,
            exe: exe.to_path_buf(),
        });
    }
    if !allowlist.iter().any(|allowed| allowed == exe) {
        return Err(ControlReject::ExeNotAllowed {
            uid: 0,
            pid,
            exe: exe.to_path_buf(),
        });
    }
    if require_signature {
        limina_ipc::verify_authenticode(exe).map_err(|_| ControlReject::ExeNotAllowed {
            uid: 0,
            pid,
            exe: exe.to_path_buf(),
        })?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn authorize_connection(
    peer: &PeerIdentity,
    allowed_uid: u32,
    _current_user_control: bool,
    _require_signature: bool,
    allowlist: &[PathBuf],
) -> Result<bool, ControlReject> {
    let uid = peer.uid.ok_or(ControlReject::Uid { uid: u32::MAX })?;
    let pid = peer.pid;
    let exe = peer.exe.as_deref();
    match authorize_peer(uid, pid, exe, allowed_uid, allowlist) {
        Ok(()) => Ok(false),
        Err(reject)
            if uid == allowed_uid
                && peer.exe.is_none()
                && pid.is_some_and(|pid| cmdline_matches_allowlist(pid, allowlist)) =>
        {
            let _ = reject;
            Ok(true)
        }
        Err(reject) => Err(reject),
    }
}

#[cfg(windows)]
pub(crate) fn authorize_connection(
    peer: &PeerIdentity,
    _allowed_uid: u32,
    current_user_control: bool,
    require_signature: bool,
    allowlist: &[PathBuf],
) -> Result<bool, ControlReject> {
    authorize_windows_peer(peer, allowlist, require_signature, current_user_control).map(|()| false)
}
