//! Platform identity helpers that avoid raw libc calls in the daemon.

#[cfg(unix)]
use std::fs;

#[cfg(unix)]
pub(crate) fn gid_for_name(name: &str) -> Option<u32> {
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let gid = fields.next()?.parse().ok()?;
        (entry == name).then_some(gid)
    })
}

// `#![forbid(unsafe_code)]` is deliberate for the daemon; fetch the uid through
// a safe helper instead of introducing raw libc calls.
#[cfg(unix)]
pub(crate) fn libc_getuid() -> u32 {
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|fields| fields.split_whitespace().next())
                .and_then(|uid| uid.parse().ok())
        });
    uid.unwrap_or(0)
}

/// `SoftwareSASGeneration` bit 0 enables services to generate SAS (values 1 and 3).
#[cfg(any(windows, test))]
const SAS_SERVICE_BIT: u32 = 1;

#[cfg(any(windows, test))]
pub(crate) fn sas_policy_allows_services(
    disable_cad: Option<u32>,
    generation: Option<u32>,
) -> bool {
    disable_cad == Some(0) && generation.unwrap_or(0) & SAS_SERVICE_BIT != 0
}

#[cfg(windows)]
mod windows_sas;

#[cfg(windows)]
pub(crate) fn send_sas() -> std::io::Result<()> {
    windows_sas::send_sas()
}

#[cfg(windows)]
pub(crate) fn sas_readiness() -> Result<(), String> {
    windows_sas::readiness()
}

#[cfg(not(windows))]
pub(crate) fn send_sas() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "SendSAS is only available on Windows",
    ))
}

#[cfg(not(windows))]
pub(crate) fn sas_readiness() -> Result<(), String> {
    Err("SendSAS is only available on the Windows LocalSystem service".to_owned())
}

#[cfg(windows)]
pub(crate) fn libc_getuid() -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::sas_policy_allows_services;

    #[test]
    fn sas_policy_requires_secure_sign_in_and_service_generation() {
        assert!(!sas_policy_allows_services(Some(1), Some(1)));
        assert!(!sas_policy_allows_services(Some(1), Some(3)));
        assert!(!sas_policy_allows_services(None, Some(1)));
        assert!(!sas_policy_allows_services(None, Some(3)));
    }

    #[test]
    fn sas_service_generation_bit_is_bit_zero() {
        assert!(sas_policy_allows_services(Some(0), Some(1)));
        assert!(sas_policy_allows_services(Some(0), Some(3)));
        assert!(!sas_policy_allows_services(Some(0), Some(2)));
        assert!(!sas_policy_allows_services(Some(0), Some(0)));
        assert!(!sas_policy_allows_services(Some(0), None));
    }
}
