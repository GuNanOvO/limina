//! Compile-only Windows tray stub.
//!
//! A notification-area icon replaces this stub once implemented. Until then the
//! window stays visible (`spawn` reports no tray), and the handle exposes the
//! same show/quit actions the real tray will call.

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;

use crate::model::{Action, Model};

/// Platform-neutral handle used by the model worker to refresh the menu.
pub(crate) struct TrayHandle {
    actions: UnboundedSender<Action>,
}

impl TrayHandle {
    pub(crate) async fn update(&self) {}

    /// Show the window, matching the Linux tray's activate action.
    #[expect(
        dead_code,
        reason = "compile-only Windows tray stub; wired when the tray icon is implemented"
    )]
    pub(crate) fn show(&self) {
        let _ = self.actions.send(Action::Show);
    }

    /// Quit through the same action path as the Linux tray menu.
    #[expect(
        dead_code,
        reason = "compile-only Windows tray stub; wired when the tray icon is implemented"
    )]
    pub(crate) fn quit(&self) {
        let _ = self.actions.send(Action::Quit);
    }
}

/// Windows has no notification-area icon yet; keeping the handle absent makes
/// the window visible instead of hiding it beyond reach.
pub(crate) async fn spawn(
    _model: Arc<Mutex<Model>>,
    _actions: UnboundedSender<Action>,
) -> Option<TrayHandle> {
    None
}
