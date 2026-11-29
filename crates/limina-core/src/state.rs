/// Which machine currently owns the keyboard and pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Local,
    Remote,
}

/// Whether a machine's session is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
}

/// Focus and lock state for both ends of a Limina connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionState {
    pub focus: Focus,
    pub local_lock: LockState,
    pub remote_lock: LockState,
}

impl Default for SessionState {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionState {
    pub const fn new() -> Self {
        Self {
            focus: Focus::Local,
            local_lock: LockState::Unlocked,
            remote_lock: LockState::Unlocked,
        }
    }

    /// Input may be forwarded only while the local session is unlocked.
    /// A locked remote session is intentional: forwarding input lets the user
    /// type the remote lock-screen password.
    pub const fn can_forward_input(&self) -> bool {
        matches!(self.local_lock, LockState::Unlocked)
    }

    /// Edge switching is disabled only while the local session is locked.
    /// The remote side may be locked: pointer polling still works there, so the
    /// user can cross to the remote lock screen to type a password (remote
    /// unlock), or cross back to the local machine.
    pub const fn can_edge_switch(&self) -> bool {
        matches!(self.local_lock, LockState::Unlocked)
    }

    pub fn switch_to(&mut self, focus: Focus) {
        if self.can_edge_switch() {
            self.focus = focus;
        }
    }

    pub fn set_local_lock(&mut self, state: LockState) {
        self.local_lock = state;
        if matches!(state, LockState::Locked) {
            self.focus = Focus::Local;
        }
    }

    pub fn set_remote_lock(&mut self, state: LockState) {
        self.remote_lock = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_local_and_unlocked() {
        let state = SessionState::new();
        assert_eq!(state.focus, Focus::Local);
        assert!(state.can_forward_input());
        assert!(state.can_edge_switch());
    }

    #[test]
    fn local_lock_forces_focus_back() {
        let mut state = SessionState::new();
        state.switch_to(Focus::Remote);
        state.set_local_lock(LockState::Locked);
        assert_eq!(state.focus, Focus::Local);
        assert!(!state.can_forward_input());
        assert!(!state.can_edge_switch());
    }

    #[test]
    fn remote_lock_keeps_input_and_edge_switching() {
        let mut state = SessionState::new();
        state.set_remote_lock(LockState::Locked);
        assert!(state.can_forward_input());
        assert!(state.can_edge_switch());
        state.switch_to(Focus::Remote);
        assert_eq!(state.focus, Focus::Remote);
    }
}
