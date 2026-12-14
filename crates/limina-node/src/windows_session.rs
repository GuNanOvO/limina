//! The service keeps one helper per active interactive WTS session, each on
//! its own named pipe. Keeping this decision pure makes console+RDP
//! concurrency, crash/restart, and session switch behavior testable without
//! Windows.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    Start(u32),
    Restart(u32),
    Stop(u32),
}

/// SCM session-change reasons that matter to helper supervision.
///
/// Kept independent of the `windows-service` types so the policy is pure and
/// testable on every host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChangeKind {
    ConsoleConnect,
    ConsoleDisconnect,
    RemoteConnect,
    RemoteDisconnect,
    Logon,
    Logoff,
    Lock,
    Unlock,
    RemoteControl,
    Create,
    Terminate,
}

/// What a session change asks the helper supervisor to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChangeAction {
    /// Locking, unlocking, and remote-control changes keep every healthy
    /// helper attached. Restarting on them would drop held keys and local
    /// capture for no reason.
    Ignore,
    /// Rescan the active sessions and start/stop helpers as membership
    /// changes. A helper for a still-active session is never replaced.
    Reconcile,
}

impl SessionChangeKind {
    pub fn action(self) -> SessionChangeAction {
        match self {
            Self::Lock | Self::Unlock | Self::RemoteControl => SessionChangeAction::Ignore,
            Self::Logon
            | Self::Logoff
            | Self::Create
            | Self::Terminate
            | Self::ConsoleConnect
            | Self::ConsoleDisconnect
            | Self::RemoteConnect
            | Self::RemoteDisconnect => SessionChangeAction::Reconcile,
        }
    }
}

pub fn reconcile_sessions<V>(
    current: &BTreeMap<u32, V>,
    active: &[u32],
    force: bool,
) -> Vec<SessionAction> {
    let active_set: BTreeSet<u32> = active.iter().copied().collect();
    let mut actions = Vec::new();
    for session in current.keys() {
        if !active_set.contains(session) {
            actions.push(SessionAction::Stop(*session));
        }
    }
    for session in active_set {
        if current.contains_key(&session) {
            if force {
                actions.push(SessionAction::Restart(session));
            }
        } else {
            actions.push(SessionAction::Start(session));
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::{SessionAction, reconcile_sessions};
    use std::collections::BTreeMap;

    #[test]
    fn console_and_rdp_each_get_an_independent_helper() {
        let mut current = BTreeMap::new();
        let first = reconcile_sessions(&current, &[1, 2], false);
        assert_eq!(
            first,
            vec![SessionAction::Start(1), SessionAction::Start(2)]
        );
        current.insert(1, 100);
        current.insert(2, 200);
        assert!(reconcile_sessions(&current, &[1, 2], false).is_empty());
        current.remove(&2);
        assert_eq!(
            reconcile_sessions(&current, &[1, 2], false),
            vec![SessionAction::Start(2)]
        );
    }

    #[test]
    fn session_change_restarts_and_logout_stops() {
        let mut current = BTreeMap::new();
        current.insert(1, 100);
        current.insert(2, 200);
        assert_eq!(
            reconcile_sessions(&current, &[1, 2], true),
            vec![SessionAction::Restart(1), SessionAction::Restart(2),]
        );
        assert_eq!(
            reconcile_sessions(&current, &[2], false),
            vec![SessionAction::Stop(1)]
        );
    }

    #[test]
    fn removed_session_without_remaining_active_sessions_stops_all() {
        let mut current = BTreeMap::new();
        current.insert(1, 100);
        assert_eq!(
            reconcile_sessions(&current, &[], false),
            vec![SessionAction::Stop(1)]
        );
    }

    #[test]
    fn lock_unlock_and_remote_control_never_touch_helpers() {
        use super::{SessionChangeAction, SessionChangeKind};

        for kind in [
            SessionChangeKind::Lock,
            SessionChangeKind::Unlock,
            SessionChangeKind::RemoteControl,
        ] {
            assert_eq!(
                kind.action(),
                SessionChangeAction::Ignore,
                "{kind:?} must not restart a healthy helper"
            );
        }
    }

    #[test]
    fn membership_changes_reconcile_helpers() {
        use super::{SessionChangeAction, SessionChangeKind};

        for kind in [
            SessionChangeKind::Logon,
            SessionChangeKind::Logoff,
            SessionChangeKind::Create,
            SessionChangeKind::Terminate,
            SessionChangeKind::ConsoleConnect,
            SessionChangeKind::ConsoleDisconnect,
            SessionChangeKind::RemoteConnect,
            SessionChangeKind::RemoteDisconnect,
        ] {
            assert_eq!(
                kind.action(),
                SessionChangeAction::Reconcile,
                "{kind:?} must rescan the active sessions"
            );
        }
    }
}
