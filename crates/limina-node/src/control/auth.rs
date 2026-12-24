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
    if current_user_control {
        return authorize_windows_peer_for_session(
            peer,
            limina_ipc::current_session_id(),
            allowlist,
            require_signature,
        );
    }
    let sessions = limina_ipc::active_sessions();
    authorize_windows_peer_for_sessions(peer, &sessions, allowlist, require_signature)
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
    let sessions: Vec<u32> = active_session.into_iter().collect();
    authorize_windows_peer_for_sessions(peer, &sessions, allowlist, require_signature)
}

#[cfg(windows)]
fn authorize_windows_peer_for_sessions(
    peer: &PeerIdentity,
    active_sessions: &[u32],
    allowlist: &[PathBuf],
    require_signature: bool,
) -> Result<(), ControlReject> {
    let pid = peer.pid.ok_or(ControlReject::PidUnavailable { uid: 0 })?;
    let exe = peer
        .exe
        .as_deref()
        .ok_or(ControlReject::ExeUnavailable { uid: 0, pid })?;
    // Fail closed on unknown identity: only a known, non-zero active session
    // passes.
    let session_allowed = peer
        .session_id
        .is_some_and(|session| session != 0 && active_sessions.contains(&session));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_binary(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write test executable");
        fs::canonicalize(path).expect("canonicalize test executable")
    }

    #[test]
    fn canonical_allowlist_deduplicates_and_drops_unresolvable_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina");
        let missing = dir.path().join("missing-limina");
        let allowlist = canonical_allowlist(vec![binary.clone(), missing, binary.clone()]);
        assert_eq!(allowlist, vec![binary]);
    }

    #[test]
    fn allowlist_override_ignores_relative_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina-dev");
        let separator = if cfg!(windows) { ';' } else { ':' };
        let spec = format!(
            "{}{separator}relative/limina{separator}./limina{separator}../limina{separator}",
            binary.display()
        );
        let entries = control_exe_entries(Some(OsStr::new(&spec)));
        assert!(entries.contains(&binary));
        for relative in ["relative/limina", "./limina", "../limina"] {
            assert!(!entries.iter().any(|path| path == Path::new(relative)));
        }
        let allowlist = control_exe_allowlist_with(Some(OsStr::new(&spec)));
        assert!(allowlist.contains(&binary));
    }

    #[test]
    fn allowlist_override_empty_segments_do_not_widen_policy() {
        assert_eq!(
            control_exe_entries(Some(OsStr::new("::"))),
            control_exe_entries(None)
        );
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn canonical_allowlist_resolves_symlinks_to_their_target() {
            let dir = tempfile::tempdir().expect("tempdir");
            let binary = temp_binary(&dir, "limina");
            let alias = dir.path().join("limina-alias");
            symlink(&binary, &alias).expect("symlink test executable");
            let allowlist = canonical_allowlist(vec![alias.clone(), binary.clone()]);
            assert_eq!(allowlist, vec![binary]);
        }

        #[test]
        fn cmdline_matching_requires_the_exact_first_argument() {
            let dir = tempfile::tempdir().expect("tempdir");
            let binary = temp_binary(&dir, "limina");
            let sibling = temp_binary(&dir, "limina-extra");
            let allowlist = canonical_allowlist(vec![binary.clone()]);
            let cmdline = dir.path().join("cmdline");

            fs::write(&cmdline, format!("{}\0status\0", binary.display())).expect("write cmdline");
            assert!(cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]));

            fs::write(&cmdline, format!("{}\0", sibling.display())).expect("write cmdline");
            assert!(
                !cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]),
                "a sibling path sharing a prefix must not match"
            );

            fs::write(&cmdline, format!("status\0{}\0", binary.display())).expect("write cmdline");
            assert!(
                !cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]),
                "only argv[0] may satisfy the allowlist"
            );

            fs::write(&cmdline, b"").expect("write empty cmdline");
            assert!(!cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]));

            fs::write(&cmdline, [0xff, 0x00]).expect("write invalid utf8 cmdline");
            assert!(!cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]));

            assert!(!cmdline_matches_allowlist_in(
                &dir.path().join("missing-cmdline"),
                &allowlist,
                &[]
            ));
        }

        #[test]
        fn cmdline_matching_rejects_relative_paths_and_resolves_bare_names_in_fixed_dirs() {
            let dir = tempfile::tempdir().expect("tempdir");
            let bin_dir = dir.path().join("bin");
            fs::create_dir_all(&bin_dir).expect("create bin dir");
            let binary = temp_binary(&dir, "limina");
            let allowlist = canonical_allowlist(vec![binary.clone()]);
            let cmdline = dir.path().join("cmdline");
            let search = [bin_dir.clone()];

            for arg0 in [
                binary.to_string_lossy().into_owned(),
                "./limina".to_owned(),
                "../limina".to_owned(),
                "relative/limina".to_owned(),
                "sub/limina".to_owned(),
            ] {
                fs::write(&cmdline, format!("{arg0}\0status\0")).expect("write cmdline");
                let expected = Path::new(&arg0).is_absolute();
                assert_eq!(
                    cmdline_matches_allowlist_in(&cmdline, &allowlist, &search),
                    expected,
                    "cmdline argv[0] {arg0:?}"
                );
            }

            fs::write(&cmdline, "limina\0status\0").expect("write bare-name cmdline");
            assert!(
                !cmdline_matches_allowlist_in(&cmdline, &allowlist, &search),
                "a bare name must not resolve when it is absent from fixed directories"
            );
            assert!(!cmdline_matches_allowlist_in(&cmdline, &allowlist, &[]));

            symlink(&binary, bin_dir.join("limina")).expect("symlink into fixed directory");
            assert!(
                cmdline_matches_allowlist_in(&cmdline, &allowlist, &search),
                "a fixed-directory hit must still resolve to the canonical allowed executable"
            );
        }

        #[test]
        fn authorize_peer_fails_closed_on_identity_gaps_and_noncanonical_paths() {
            let dir = tempfile::tempdir().expect("tempdir");
            let binary = temp_binary(&dir, "limina");
            let other = temp_binary(&dir, "untrusted");
            let alias = dir.path().join("limina-alias");
            symlink(&binary, &alias).expect("symlink test executable");
            let allowlist = canonical_allowlist(vec![binary.clone()]);

            assert_eq!(
                authorize_peer(1001, None, None, 1000, &allowlist),
                Err(ControlReject::Uid { uid: 1001 })
            );
            assert_eq!(
                authorize_peer(1000, None, Some(&binary), 1000, &allowlist),
                Err(ControlReject::PidUnavailable { uid: 1000 })
            );
            assert_eq!(
                authorize_peer(0, None, None, 1000, &allowlist),
                Err(ControlReject::PidUnavailable { uid: 0 })
            );
            assert_eq!(
                authorize_peer(1000, Some(42), None, 1000, &allowlist),
                Err(ControlReject::ExeUnavailable { uid: 1000, pid: 42 })
            );
            assert_eq!(
                authorize_peer(1000, Some(42), Some(&alias), 1000, &allowlist),
                Err(ControlReject::ExeNotAllowed {
                    uid: 1000,
                    pid: 42,
                    exe: alias,
                })
            );
            assert_eq!(
                authorize_peer(1000, Some(42), Some(&other), 1000, &[]),
                Err(ControlReject::ExeNotAllowed {
                    uid: 1000,
                    pid: 42,
                    exe: other,
                })
            );
            assert!(authorize_peer(1000, Some(42), Some(&binary), 1000, &allowlist).is_ok());
            assert!(authorize_peer(0, Some(42), Some(&binary), 1000, &allowlist).is_ok());
        }

        #[test]
        fn authorize_connection_rejects_missing_credentials_and_nonmatching_fallbacks() {
            let dir = tempfile::tempdir().expect("tempdir");
            let binary = temp_binary(&dir, "limina");
            let other = temp_binary(&dir, "untrusted");
            let allowlist = canonical_allowlist(vec![binary.clone()]);
            let peer = |pid, uid, exe| PeerIdentity {
                pid,
                uid,
                exe,
                session_id: None,
            };

            assert_eq!(
                authorize_connection(
                    &peer(Some(42), None, Some(binary.clone())),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::Uid { uid: u32::MAX })
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(42), Some(1001), Some(binary.clone())),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::Uid { uid: 1001 })
            );
            assert_eq!(
                authorize_connection(
                    &peer(None, Some(1000), Some(binary.clone())),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::PidUnavailable { uid: 1000 })
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(u32::MAX), Some(1000), None),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::ExeUnavailable {
                    uid: 1000,
                    pid: u32::MAX,
                })
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(u32::MAX), Some(0), None),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::ExeUnavailable {
                    uid: 0,
                    pid: u32::MAX,
                }),
                "root must not use the target-user cmdline fallback"
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(std::process::id()), Some(1000), None),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::ExeUnavailable {
                    uid: 1000,
                    pid: std::process::id(),
                }),
                "an unrelated live process must not satisfy the cmdline fallback"
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(std::process::id()), Some(1000), Some(other.clone())),
                    1000,
                    false,
                    false,
                    &allowlist,
                ),
                Err(ControlReject::ExeNotAllowed {
                    uid: 1000,
                    pid: std::process::id(),
                    exe: other,
                }),
                "an explicit non-allowlisted exe must not fall back to cmdline matching"
            );
            assert_eq!(
                authorize_connection(
                    &peer(Some(42), Some(1000), Some(binary)),
                    1000,
                    true,
                    true,
                    &allowlist,
                ),
                Ok(false)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_connection_policy_fails_closed_on_unknown_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = temp_binary(&dir, "limina.exe");
        let allowlist = vec![binary.clone()];
        let peer = |pid, exe, session_id| PeerIdentity {
            pid,
            uid: None,
            exe,
            session_id,
        };

        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(None, Some(binary.clone()), Some(2)),
                Some(2),
                &allowlist,
                false,
            ),
            Err(ControlReject::PidUnavailable { uid: 0 })
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), None, Some(2)),
                Some(2),
                &allowlist,
                false,
            ),
            Err(ControlReject::ExeUnavailable { uid: 0, pid: 42 })
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), Some(binary.clone()), Some(0)),
                Some(0),
                &allowlist,
                false,
            ),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe: binary.clone(),
            })
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), Some(binary.clone()), Some(2)),
                Some(3),
                &allowlist,
                false,
            ),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe: binary.clone(),
            })
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), Some(binary.clone()), None),
                None,
                &allowlist,
                false,
            ),
            Err(ControlReject::ExeNotAllowed {
                uid: 0,
                pid: 42,
                exe: binary.clone(),
            }),
            "missing sessions on both sides must not compare equal"
        );
        assert_eq!(
            authorize_windows_peer_for_session(
                &peer(Some(42), Some(binary.clone()), Some(2)),
                Some(2),
                &allowlist,
                false,
            ),
            Ok(())
        );
    }
}
