//! Session/helper client authorization.
//! The helper pipe DACL already limits the client to the helper's user and
//! SYSTEM. This layer additionally requires the service executable when the
//! helper was launched by the production service.

use std::path::Path;

use limina_ipc::PeerIdentity;

/// Accept a LocalSystem service client only when its process identity and
/// executable match the install. Session 0 is valid for the service itself;
/// the helper must run in a non-zero interactive session.
pub fn authorized_client(
    peer: &PeerIdentity,
    required_exe: Option<&Path>,
    required_pid: Option<u32>,
    require_signature: bool,
) -> bool {
    if let Some(required_pid) = required_pid {
        // The service passes its own PID to the helper. This is stronger than
        // querying the image of a LocalSystem process from an ordinary user,
        // which can legitimately fail with access denied.
        if peer.pid != Some(required_pid) {
            return false;
        }
        if !require_signature {
            return true;
        }
        let Some(exe) = peer.exe.as_deref() else {
            return false;
        };
        #[cfg(windows)]
        return limina_ipc::verify_authenticode(exe).is_ok();
        #[cfg(not(windows))]
        {
            let _ = exe;
            return false;
        }
    }
    let Some(required) = required_exe else {
        return true;
    };
    if peer.session_id != Some(0) {
        return false;
    }
    let Some(exe) = peer.exe.as_deref() else {
        return false;
    };
    if !same_executable(exe, required) {
        return false;
    }
    if !require_signature {
        return true;
    }
    #[cfg(windows)]
    return limina_ipc::verify_authenticode(exe).is_ok();
    #[cfg(not(windows))]
    {
        let _ = exe;
        false
    }
}

fn same_executable(actual: &Path, required: &Path) -> bool {
    if actual == required {
        return true;
    }
    let actual = std::fs::canonicalize(actual).unwrap_or_else(|_| actual.to_path_buf());
    let required = std::fs::canonicalize(required).unwrap_or_else(|_| required.to_path_buf());
    actual == required
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn peer(exe: Option<&str>, session: Option<u32>) -> PeerIdentity {
        PeerIdentity {
            pid: Some(42),
            uid: None,
            exe: exe.map(PathBuf::from),
            session_id: session,
        }
    }

    #[test]
    fn service_client_requires_the_configured_executable() {
        let required = PathBuf::from(r"C:\Program Files\Limina\limina-node.exe");
        assert!(authorized_client(
            &peer(Some(r"C:\Program Files\Limina\limina-node.exe"), Some(0)),
            Some(&required),
            None,
            false,
        ));
        assert!(!authorized_client(
            &peer(Some(r"C:\Temp\fake.exe"), Some(0)),
            Some(&required),
            None,
            false,
        ));
        assert!(!authorized_client(
            &peer(None, Some(0)),
            Some(&required),
            None,
            false
        ));
        assert!(!authorized_client(
            &peer(Some(r"C:\Program Files\Limina\limina-node.exe"), Some(2)),
            Some(&required),
            None,
            false,
        ));
    }

    #[test]
    fn development_helper_accepts_the_same_user_dacl() {
        assert!(authorized_client(&peer(None, Some(0)), None, None, false));
    }

    #[test]
    fn service_helper_accepts_the_node_pid_without_process_image_access() {
        assert!(authorized_client(
            &peer(None, Some(0)),
            None,
            Some(42),
            false
        ));
        assert!(!authorized_client(
            &peer(None, Some(0)),
            None,
            Some(43),
            false
        ));
    }
}
