//! Device and network display-name policy.
//! Device names belong to the local machine; network names are a separate
//! local/network-owned label and must never be derived from a hostname or a
//! peer id.

use limina_config::{
    MAX_PEER_NAME, NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME, is_legacy_placeholder_name,
};

/// Normalize a user-visible name. Returns `None` for empty, control-character,
/// overlong, or old placeholder names.
pub fn normalize_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > MAX_PEER_NAME
        || name.chars().any(char::is_control)
        || is_legacy_placeholder_name(name)
    {
        return None;
    }
    Some(name.to_owned())
}

/// Resolve the local device name. Explicit CLI/custom names win over the host
/// name; an old or unusable host name becomes [`UNNAMED_DEVICE_NAME`].
pub fn resolve_device_name(
    cli_name: Option<&str>,
    configured_name: Option<&str>,
    hostname: Option<&str>,
) -> String {
    cli_name
        .and_then(normalize_name)
        .or_else(|| configured_name.and_then(normalize_name))
        .or_else(|| hostname.and_then(normalize_name))
        .unwrap_or_else(|| UNNAMED_DEVICE_NAME.to_owned())
}

/// Name used when a paired peer has no recoverable signed display name.
pub fn peer_display_name(raw: Option<&str>) -> String {
    raw.and_then(normalize_name)
        .unwrap_or_else(|| UNNAMED_DEVICE_NAME.to_owned())
}

/// User-facing confirmation for a live rename. Mesh sessions are reconnected,
/// so no daemon restart is required.
pub fn device_name_update_message(name: &str) -> String {
    format!("device name set to {name}; mesh sessions will reconnect with the new name")
}

/// Prefer the name established by the signed pairing record. A mesh hello name
/// is only a fallback for records that predate signed device names.
pub fn trusted_peer_name(stored: Option<&str>, announced: Option<&str>) -> String {
    stored
        .and_then(normalize_name)
        .or_else(|| announced.and_then(normalize_name))
        .unwrap_or_else(|| UNNAMED_DEVICE_NAME.to_owned())
}

/// Network labels are independent of device names. Empty or legacy values get
/// an explicit local bubble label rather than a hostname or short id.
pub fn network_display_name(raw: Option<&str>) -> String {
    raw.and_then(normalize_name)
        .unwrap_or_else(|| NEW_NETWORK_NAME.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_config::{NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME};

    #[test]
    fn legacy_hostnames_do_not_become_device_names() {
        assert_eq!(
            resolve_device_name(None, None, Some("paired")),
            UNNAMED_DEVICE_NAME
        );
        assert_eq!(
            resolve_device_name(None, None, Some("node")),
            UNNAMED_DEVICE_NAME
        );
        assert_eq!(
            resolve_device_name(None, None, Some("  ")),
            UNNAMED_DEVICE_NAME
        );
        assert_eq!(
            resolve_device_name(None, None, Some("desk.example")),
            "desk.example"
        );
    }

    #[test]
    fn explicit_names_win_and_are_trimmed() {
        assert_eq!(
            resolve_device_name(Some(" Studio "), Some("ignored"), Some("host")),
            "Studio"
        );
        assert_eq!(
            resolve_device_name(None, Some("Configured"), Some("host")),
            "Configured"
        );
        assert_eq!(
            resolve_device_name(Some("bad\nname"), None, Some("host")),
            "host"
        );
    }

    #[test]
    fn duplicate_display_names_do_not_change_identity_policy() {
        assert_eq!(resolve_device_name(None, None, Some("studio")), "studio");
        assert_eq!(resolve_device_name(None, None, Some("studio")), "studio");
    }

    #[test]
    fn device_name_update_does_not_claim_restart_is_required() {
        let message = device_name_update_message("Studio");
        assert!(message.contains("Studio"));
        assert!(!message.contains("restart"));
    }

    #[test]
    fn signed_pairing_name_wins_over_unsigned_mesh_hello() {
        assert_eq!(trusted_peer_name(Some("Studio"), Some("Other")), "Studio");
        assert_eq!(
            trusted_peer_name(Some(UNNAMED_DEVICE_NAME), Some("Other")),
            UNNAMED_DEVICE_NAME
        );
        assert_eq!(trusted_peer_name(None, Some("Legacy")), "Legacy");
    }

    #[test]
    fn network_names_are_not_device_names() {
        assert_eq!(network_display_name(Some("Home")), "Home");
        assert_eq!(network_display_name(Some("node")), NEW_NETWORK_NAME);
        assert_eq!(network_display_name(None), NEW_NETWORK_NAME);
        assert_eq!(peer_display_name(Some("paired")), UNNAMED_DEVICE_NAME);
        assert_eq!(peer_display_name(Some("Laptop")), "Laptop");
    }
}
