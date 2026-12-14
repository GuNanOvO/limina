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
    authorized_client_with(
        peer,
        required_exe,
        required_pid,
        require_signature,
        signature_is_trusted,
    )
}

/// Authorization policy with an injectable Authenticode check so the
/// signature paths stay unit-testable off Windows.
fn authorized_client_with(
    peer: &PeerIdentity,
    required_exe: Option<&Path>,
    required_pid: Option<u32>,
    require_signature: bool,
    verify_signature: impl Fn(&Path) -> bool,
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
        if let Some(exe) = peer.exe.as_deref() {
            if required_exe.is_some_and(|required| !same_executable(exe, required)) {
                return false;
            }
            return verify_signature(exe);
        }
        // Image access was denied, which is expected for a LocalSystem
        // service queried by an ordinary user. Verify the executable the
        // service was launched from instead, and require the pipe client to
        // be in Session 0; `ProcessIdToSessionId` reports that without
        // `OpenProcess`.
        let (Some(required), Some(0)) = (required_exe, peer.session_id) else {
            return false;
        };
        return verify_signature(required);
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
    verify_signature(exe)
}

#[cfg(windows)]
fn signature_is_trusted(path: &Path) -> bool {
    limina_ipc::verify_authenticode(path).is_ok()
}

#[cfg(not(windows))]
fn signature_is_trusted(_path: &Path) -> bool {
    false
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

    #[test]
    fn service_client_without_image_access_uses_install_and_session_zero() {
        let installed = PathBuf::from(r"C:\Program Files\Limina\limina-node.exe");
        let verify = |path: &Path| path == installed.as_path();

        // An ordinary user cannot open the LocalSystem service image, so
        // `peer.exe` is None; the installed image plus Session 0 identify it.
        assert!(authorized_client_with(
            &peer(None, Some(0)),
            Some(&installed),
            Some(42),
            true,
            verify,
        ));
        // The helper's own session is not the service.
        assert!(!authorized_client_with(
            &peer(None, Some(2)),
            Some(&installed),
            Some(42),
            true,
            verify,
        ));
        // An unknown session must not be assumed to be Session 0.
        assert!(!authorized_client_with(
            &peer(None, None),
            Some(&installed),
            Some(42),
            true,
            verify,
        ));
        // Without the installed path there is nothing to verify.
        assert!(!authorized_client_with(
            &peer(None, Some(0)),
            None,
            Some(42),
            true,
            verify,
        ));
        // A PID mismatch is rejected before the signature fallback.
        assert!(!authorized_client_with(
            &peer(None, Some(0)),
            Some(&installed),
            Some(43),
            true,
            verify,
        ));
        // An untrusted signature still fails.
        assert!(!authorized_client_with(
            &peer(None, Some(0)),
            Some(&installed),
            Some(42),
            true,
            |_| false,
        ));
    }

    #[test]
    fn readable_service_image_must_match_the_install_and_be_signed() {
        let installed = PathBuf::from(r"C:\Program Files\Limina\limina-node.exe");
        assert!(!authorized_client_with(
            &peer(Some(r"C:\Temp\limina-node.exe"), Some(0)),
            Some(&installed),
            Some(42),
            true,
            |_| true,
        ));
        assert!(authorized_client_with(
            &peer(Some(r"C:\Program Files\Limina\limina-node.exe"), Some(0)),
            Some(&installed),
            Some(42),
            true,
            |_| true,
        ));
        assert!(!authorized_client_with(
            &peer(Some(r"C:\Program Files\Limina\limina-node.exe"), Some(0)),
            Some(&installed),
            Some(42),
            true,
            |_| false,
        ));
    }
}
