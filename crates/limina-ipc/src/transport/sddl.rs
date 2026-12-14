//! Service-control named-pipe security descriptor.
//!
//! The descriptor is written as SDDL so the object owner can be pinned
//! explicitly. Without an `O:` component Windows uses the creating token's
//! default owner (BUILTIN\Administrators for a LocalSystem token), which
//! breaks a medium-integrity client that falls back to the pipe owner after
//! being denied access to the service process token.

/// DACL for the LocalSystem service control pipe.
///
/// `IU` (interactive users) gets `0x12019B`, the client access mask without
/// `FILE_CREATE_PIPE_INSTANCE`; `SY` (LocalSystem) gets generic all. `O:SY`
/// pins the pipe object owner to LocalSystem so an ordinary user's
/// `GetSecurityInfo(OWNER_SECURITY_INFORMATION)` check identifies the service
/// even when `OpenProcess` on the Session 0 service is denied.
pub(crate) const SERVICE_CONTROL_SDDL: &str = "O:SYD:(A;;0x12019B;;;IU)(A;;GA;;;SY)";

#[cfg(test)]
mod tests {
    use super::SERVICE_CONTROL_SDDL;

    const LOCAL_SYSTEM_ALIAS: &str = "SY";
    const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

    /// Owner component of an SDDL string: either a two-letter well-known
    /// alias (`SY`, `BA`, ...) or a full `S-...` SID.
    fn owner_component(sddl: &str) -> Option<&str> {
        let rest = sddl.strip_prefix("O:")?;
        if rest.starts_with("S-") {
            let end = rest.find(|c: char| !(c == 'S' || c == '-' || c.is_ascii_digit()))?;
            rest.get(..end)
        } else {
            rest.get(..2)
        }
    }

    #[test]
    fn service_control_pipe_owner_is_local_system() {
        let owner = owner_component(SERVICE_CONTROL_SDDL).expect("SDDL owner component");
        let sid = match owner {
            LOCAL_SYSTEM_ALIAS => LOCAL_SYSTEM_SID,
            other => other,
        };
        assert_eq!(sid, "S-1-5-18");
    }

    #[test]
    fn owner_component_rejects_a_descriptor_without_an_owner() {
        assert_eq!(owner_component("D:(A;;GA;;;SY)"), None);
        assert_eq!(owner_component("O:BA"), Some("BA"));
        assert_eq!(
            owner_component("O:S-1-5-18D:(A;;GA;;;SY)"),
            Some("S-1-5-18")
        );
    }
}
