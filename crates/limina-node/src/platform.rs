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

#[cfg(windows)]
pub(crate) fn libc_getuid() -> u32 {
    0
}
