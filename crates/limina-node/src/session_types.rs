//! Leaf session state types shared across the node modules.

/// Lock/session state resolved from systemd-logind. `None` means the value
/// could not be determined; unknown state is fail-closed until a confirmed
/// unlocked target-user session is observed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LogindState {
    pub(crate) locked: Option<bool>,
    pub(crate) active: Option<bool>,
    pub(crate) active_uid: Option<u32>,
}
