//! Clipboard availability gate shared by node control and runtime.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::sync::Arc;

use tokio::sync::watch;

use crate::bulk::{BulkCoordinator, ClipboardGateState};

pub(crate) struct ClipboardCoordinator {
    pub(crate) enabled: bool,
    pub(crate) bulk: Arc<BulkCoordinator>,
    gate: watch::Sender<ClipboardGateState>,
    gate_closed: bool,
}

impl ClipboardCoordinator {
    pub(crate) fn new(
        enabled: bool,
        gate: watch::Sender<ClipboardGateState>,
        bulk: Arc<BulkCoordinator>,
    ) -> Self {
        let gate_closed = !gate.borrow().open;
        Self {
            enabled,
            bulk,
            gate,
            gate_closed,
        }
    }

    pub(crate) fn close_for_gate(&mut self) {
        let was_open = !self.gate_closed;
        self.gate_closed = true;
        if was_open {
            self.gate.send_modify(ClipboardGateState::close);
        }
        self.bulk.abort_all(limina_mesh::CLOSE_GATE_CLOSED);
    }

    pub(crate) fn open_gate(&mut self) {
        let state_open = self.gate.borrow().open;
        if self.gate_closed || !state_open {
            self.gate_closed = false;
            if !state_open {
                self.gate.send_modify(ClipboardGateState::open);
            }
        }
    }

    pub(crate) fn gate_receiver(&self) -> watch::Receiver<ClipboardGateState> {
        self.gate.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_transitions_advance_epoch_and_abort_bulk_work() {
        let (gate_tx, gate_rx) = watch::channel(ClipboardGateState::closed());
        let mut coordinator =
            ClipboardCoordinator::new(true, gate_tx, Arc::new(BulkCoordinator::new(None)));
        assert!(!gate_rx.borrow().open);
        coordinator.open_gate();
        assert!(gate_rx.borrow().open);
        assert_eq!(gate_rx.borrow().epoch, 0);
        coordinator.close_for_gate();
        assert!(!gate_rx.borrow().open);
        assert_eq!(gate_rx.borrow().epoch, 1);
        coordinator.open_gate();
        assert!(gate_rx.borrow().open);
        assert_eq!(gate_rx.borrow().epoch, 1);
    }
}
