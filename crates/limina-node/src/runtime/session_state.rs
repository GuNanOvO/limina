//! Session gate, capture intent, and local presence state.

use super::*;

pub(crate) struct SessionGateCoordinator {
    pub(crate) session: SessionGate,
    pub(super) capture_block_reason: Option<String>,
    pub(super) local_capture: bool,
    pub(super) helper_release_grace: bool,
    pub(super) target_uid: u32,
    pub(super) local_monitor_available: bool,
    pub(super) local_input_presence: Option<bool>,
}

impl SessionGateCoordinator {
    pub(super) fn new(session: SessionGate, target_uid: u32) -> Self {
        Self {
            session,
            capture_block_reason: None,
            local_capture: false,
            helper_release_grace: false,
            target_uid,
            local_monitor_available: false,
            local_input_presence: None,
        }
    }
}
