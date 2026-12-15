//! Pure session and capture policy shared by the node daemon and its tests.
//!
//! Everything here is state plus decisions: no I/O, D-Bus, helper calls, or
//! global clocks. The daemon owns the effectful side in `runtime/session.rs`.

use limina_proto::PeerId;

use crate::input_state::{
    CaptureIntent, NetworkPresence, PlatformSession, RejectReason, UnlockContinuity,
    capture_desired, inbound_allowed_with_continuity,
};

/// Lock/session state resolved from systemd-logind. `None` means the value
/// could not be determined; unknown state is fail-closed until a confirmed
/// unlocked target-user session is observed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogindState {
    pub locked: Option<bool>,
    pub active: Option<bool>,
    pub active_uid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogindPolicy {
    Allow,
    Locked,
    Inactive,
    Unknown,
    UserMismatch { uid: u32 },
}

/// A locked session or a different active user must stop capture immediately.
/// An unknown state preserves the existing capture behavior.
pub fn logind_policy(state: &LogindState, target_uid: u32) -> LogindPolicy {
    if state.locked == Some(true) {
        return LogindPolicy::Locked;
    }
    if state.active == Some(false) {
        return LogindPolicy::Inactive;
    }
    if let Some(uid) = state.active_uid {
        if uid != target_uid {
            return LogindPolicy::UserMismatch { uid };
        }
    }
    if state.locked.is_none() || state.active.is_none() || state.active_uid.is_none() {
        return LogindPolicy::Unknown;
    }
    LogindPolicy::Allow
}

/// Remote input is allowed while the target user's session is locked only
/// when the local setting is enabled and logind confirms that exact state.
pub fn remote_lock_input_allowed(
    state: &LogindState,
    target_uid: u32,
    remote_unlock: bool,
) -> bool {
    remote_unlock
        && state.locked == Some(true)
        && state.active == Some(true)
        && state.active_uid == Some(target_uid)
}

pub fn remote_unlock_gate_closed(previous: bool, next: bool) -> bool {
    previous && !next
}

/// Decide whether a remote-unlock transition should keep the authenticated
/// source beyond the bounded grace. Only an explicit configured keep or a
/// confidently observed no-local-devices state qualifies; unknown state must
/// preserve the existing grace behavior.
pub fn keep_remote_unlock_continuity(
    keep_after_unlock: bool,
    local_input_presence: Option<bool>,
) -> bool {
    keep_after_unlock || local_input_presence == Some(false)
}

pub fn lock_status_label(locked: Option<bool>) -> &'static str {
    match locked {
        Some(true) => "Locked",
        Some(false) => "Unlocked",
        None => "Unknown",
    }
}

/// Only a confirmed unlocked session for the target user clears a lockdown.
/// An unknown state must not silently re-enable Resume after a lock.
pub fn logind_confirms_unlock(state: &LogindState, target_uid: u32) -> bool {
    state.locked == Some(false)
        && state.active == Some(true)
        && state.active_uid == Some(target_uid)
}

/// A wake may restore capture only if it was enabled before sleep and the
/// latest logind snapshot still allows input for the target user. A missing
/// snapshot, an active lockdown, or any policy other than `Allow` keeps
/// capture suspended.
pub fn sleep_wake_restores(
    restore_session: bool,
    logind_lockdown: bool,
    last_logind: Option<&LogindState>,
    target_uid: u32,
) -> bool {
    restore_session
        && !logind_lockdown
        && last_logind.is_some_and(|state| logind_policy(state, target_uid) == LogindPolicy::Allow)
}

/// Latches a PrepareForSleep cycle so repeated `true` notifications cannot
/// overwrite the capture state saved by the first one. A `false` without a
/// preceding `true` is ignored.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SleepLatch {
    sleeping: bool,
    restore_session: bool,
    restore_capture: bool,
    restore_intent: Option<CaptureIntent>,
}

impl SleepLatch {
    /// Enter sleep. A duplicate `true` (for example after a lost wake
    /// signal) still requires a release, but drops the stale restore state so
    /// a later wake cannot re-enable capture from an earlier cycle.
    #[cfg(test)]
    fn enter(&mut self, session_enabled: bool, local_capture: bool) -> bool {
        let intent = if local_capture {
            CaptureIntent::On
        } else {
            CaptureIntent::Off
        };
        self.enter_with_intent(session_enabled, local_capture, intent)
    }

    fn enter_with_intent(
        &mut self,
        session_enabled: bool,
        local_capture: bool,
        capture_intent: CaptureIntent,
    ) -> bool {
        if self.sleeping {
            self.restore_session = false;
            self.restore_capture = false;
            self.restore_intent = None;
            return false;
        }
        self.sleeping = true;
        self.restore_session = session_enabled;
        self.restore_capture = local_capture;
        self.restore_intent = Some(capture_intent);
        true
    }

    /// Clear the latch. Returns the state saved by the first `enter`.
    #[cfg(test)]
    fn leave(&mut self) -> Option<(bool, bool)> {
        self.leave_with_intent()
            .map(|(session_enabled, local_capture, _)| (session_enabled, local_capture))
    }

    fn leave_with_intent(&mut self) -> Option<(bool, bool, CaptureIntent)> {
        if !self.sleeping {
            return None;
        }
        self.sleeping = false;
        Some((
            self.restore_session,
            self.restore_capture,
            self.restore_intent.unwrap_or(CaptureIntent::Off),
        ))
    }

    /// Whether a suspend cycle is still awaiting its wake notification.
    pub fn is_sleeping(&self) -> bool {
        self.sleeping
    }

    /// Drop a latch that can no longer receive its wake signal. Explicit
    /// Resume/Suspend starts a new cycle, so stale restore state must not
    /// survive a missed PrepareForSleep(false).
    fn forget(&mut self) {
        *self = Self::default();
    }
}

/// Session/capture policy for one node.
///
/// The daemon keeps all effectful work (helper release ordering, status
/// updates, mesh messages) in `runtime/session.rs`; this type only decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionGate {
    pub capture_intent: CaptureIntent,
    pub platform_session: PlatformSession,
    pub logind_lockdown: bool,
    pub remote_lock_allowed: bool,
    pub last_logind: Option<LogindState>,
    pub sleep_latch: SleepLatch,
    pub unlock_continuity: UnlockContinuity,
    pub remote_unlock_source: Option<PeerId>,
    /// Last Windows integrity-boundary generation applied.
    pub capture_block_generation: u32,
}

impl Default for SessionGate {
    fn default() -> Self {
        Self {
            capture_intent: CaptureIntent::Off,
            platform_session: PlatformSession::Unknown,
            // Safe boot state: no capture until Resume, and fail closed until
            // logind confirms an unlocked target-user session.
            logind_lockdown: true,
            remote_lock_allowed: false,
            last_logind: None,
            sleep_latch: SleepLatch::default(),
            unlock_continuity: UnlockContinuity::Normal,
            remote_unlock_source: None,
            capture_block_generation: 0,
        }
    }
}

/// Why a `capture on` request cannot be honored. The daemon maps both cases
/// to the existing `CaptureSuspended` wire reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureRefusal {
    /// The platform cannot guarantee a trusted input path (UIPI).
    PlatformBlocked,
    /// logind reports a locked, inactive, or foreign session.
    LogindLockdown,
}

impl SessionGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Capture and input relay require an active network and an allowed
    /// platform session. `Blocked` is never enabled.
    pub fn session_enabled(&self, presence: NetworkPresence) -> bool {
        presence == NetworkPresence::Active && self.platform_session == PlatformSession::Allowed
    }

    /// Apply a resolved logind policy to the platform session. `Blocked` is
    /// owned by its producer (UIPI) and survives ordinary logind snapshots;
    /// only that producer may clear it.
    pub fn apply_logind_policy(&mut self, policy: LogindPolicy) {
        if self.platform_session == PlatformSession::Blocked {
            return;
        }
        self.platform_session = match policy {
            LogindPolicy::Allow => PlatformSession::Allowed,
            LogindPolicy::Locked => PlatformSession::Locked,
            LogindPolicy::Inactive | LogindPolicy::UserMismatch { .. } => PlatformSession::Inactive,
            LogindPolicy::Unknown => PlatformSession::Unknown,
        };
    }

    /// The fail-closed reason a `capture on` command must be refused before
    /// it changes capture intent or status. `Blocked` takes precedence over a
    /// stale logind lockdown.
    /// Enter a Windows integrity-boundary block. Newer generations win;
    /// stale or duplicate blocked reports are ignored.
    pub fn block_capture(&mut self, generation: u32) -> bool {
        if generation <= self.capture_block_generation {
            return false;
        }
        self.capture_block_generation = generation;
        self.platform_session = PlatformSession::Blocked;
        true
    }

    /// Re-derive the platform session from the last logind snapshot; without
    /// one, stay Unknown (fail closed).
    fn rederive_session(&mut self, target_uid: u32) {
        self.platform_session = match self
            .last_logind
            .as_ref()
            .map(|state| logind_policy(state, target_uid))
        {
            Some(LogindPolicy::Allow) => PlatformSession::Allowed,
            Some(LogindPolicy::Locked) => PlatformSession::Locked,
            Some(LogindPolicy::Inactive | LogindPolicy::UserMismatch { .. }) => {
                PlatformSession::Inactive
            }
            Some(LogindPolicy::Unknown) | None => PlatformSession::Unknown,
        };
    }

    /// Clear a matching integrity block once the helper reports ready again.
    /// Re-derive the platform session from the last logind snapshot; without
    /// one, stay Unknown (fail closed).
    pub fn ready_capture(
        &mut self,
        generation: u32,
        last_logind: Option<&LogindState>,
        target_uid: u32,
    ) -> bool {
        if self.platform_session != PlatformSession::Blocked
            || generation <= self.capture_block_generation
        {
            return false;
        }
        self.capture_block_generation = generation;
        self.platform_session = match last_logind.map(|state| logind_policy(state, target_uid)) {
            Some(LogindPolicy::Allow) => PlatformSession::Allowed,
            Some(LogindPolicy::Locked) => PlatformSession::Locked,
            Some(LogindPolicy::Inactive | LogindPolicy::UserMismatch { .. }) => {
                PlatformSession::Inactive
            }
            Some(LogindPolicy::Unknown) | None => PlatformSession::Unknown,
        };
        true
    }

    /// A new helper connection starts its block generations at 1. Forget the
    /// previous connection's high-water mark so that first frame is never
    /// rejected as stale.
    pub fn on_helper_connected(&mut self) {
        self.capture_block_generation = 0;
    }

    /// The helper connection ended: forget its block high-water mark and
    /// leave a residual `Blocked` state, since no helper can report ready for
    /// that generation anymore. Re-derive from the last logind snapshot, or
    /// fail closed as Unknown. Returns whether a residual block was cleared.
    pub fn on_helper_disconnected(&mut self, target_uid: u32) -> bool {
        let was_blocked = self.platform_session == PlatformSession::Blocked;
        self.capture_block_generation = 0;
        if was_blocked {
            self.rederive_session(target_uid);
        }
        was_blocked
    }

    pub fn capture_on_refusal(&self) -> Option<CaptureRefusal> {
        if self.platform_session == PlatformSession::Blocked {
            Some(CaptureRefusal::PlatformBlocked)
        } else if self.logind_lockdown {
            Some(CaptureRefusal::LogindLockdown)
        } else {
            None
        }
    }

    pub fn inbound_allowed(&self, presence: NetworkPresence, source: PeerId, now_ms: u64) -> bool {
        inbound_allowed_with_continuity(
            presence,
            self.platform_session,
            self.remote_lock_allowed,
            self.unlock_continuity,
            source,
            now_ms,
        )
        .is_ok()
    }

    pub fn inbound_reject_reason(
        &self,
        presence: NetworkPresence,
        source: PeerId,
        now_ms: u64,
    ) -> RejectReason {
        inbound_allowed_with_continuity(
            presence,
            self.platform_session,
            self.remote_lock_allowed,
            self.unlock_continuity,
            source,
            now_ms,
        )
        .err()
        .unwrap_or(RejectReason::NotTarget)
    }

    pub fn capture_desired(&self, focus: PeerId, local: PeerId) -> bool {
        capture_desired(self.capture_intent, focus, local)
    }

    pub fn note_remote_unlock_source(&mut self, source: PeerId) {
        if self.platform_session == PlatformSession::Locked && self.remote_lock_allowed {
            self.remote_unlock_source = Some(source);
        }
    }

    pub fn recover_unlock_from_physical_input(&mut self) {
        self.unlock_continuity.recover_from_physical_input();
        self.remote_unlock_source = None;
    }

    pub fn recover_unlock_from_explicit_command(&mut self) {
        self.unlock_continuity.recover_from_explicit_command();
        self.remote_unlock_source = None;
    }

    /// Clear an indefinite kept continuity without altering bounded grace
    /// state used when keep-after-unlock is disabled.
    pub fn clear_kept_continuity(&mut self) {
        self.unlock_continuity.clear_kept();
    }

    /// Enter a sleep cycle, returning true only for the first notification.
    pub fn enter_sleep(&mut self, presence: NetworkPresence, local_capture: bool) -> bool {
        self.sleep_latch.enter_with_intent(
            self.session_enabled(presence),
            local_capture,
            self.capture_intent,
        )
    }

    /// Restore state saved by the first sleep notification, for logging.
    pub fn sleep_restore_state(&self) -> (bool, bool) {
        (
            self.sleep_latch.restore_session,
            self.sleep_latch.restore_capture,
        )
    }

    /// Leave a sleep cycle with the state saved by the first notification.
    pub fn leave_sleep(&mut self) -> Option<(bool, bool, CaptureIntent)> {
        self.sleep_latch.leave_with_intent()
    }

    pub fn forget_sleep(&mut self) {
        self.sleep_latch.forget();
    }

    pub fn sleeping(&self) -> bool {
        self.sleep_latch.is_sleeping()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_state::inbound_allowed_with_continuity;

    const TARGET: u32 = 1000;
    const SOURCE: PeerId = PeerId([0xaa; 16]);

    fn state(locked: Option<bool>, active_uid: Option<u32>) -> LogindState {
        LogindState {
            locked,
            active: Some(true),
            active_uid,
        }
    }

    fn state_with_active(
        active: Option<bool>,
        locked: Option<bool>,
        active_uid: Option<u32>,
    ) -> LogindState {
        LogindState {
            locked,
            active,
            active_uid,
        }
    }

    #[test]
    fn locked_session_fails_closed() {
        assert_eq!(
            logind_policy(&state(Some(true), Some(TARGET)), TARGET),
            LogindPolicy::Locked
        );
    }

    #[test]
    fn unlocked_target_user_allows_capture() {
        assert_eq!(
            logind_policy(&state(Some(false), Some(TARGET)), TARGET),
            LogindPolicy::Allow
        );
    }

    #[test]
    fn unlocked_other_user_fails_closed() {
        assert_eq!(
            logind_policy(&state(Some(false), Some(2000)), TARGET),
            LogindPolicy::UserMismatch { uid: 2000 }
        );
    }

    #[test]
    fn unknown_state_fails_closed() {
        assert_eq!(
            logind_policy(&state(None, None), TARGET),
            LogindPolicy::Unknown
        );
        assert_eq!(
            logind_policy(&state(None, Some(TARGET)), TARGET),
            LogindPolicy::Unknown
        );
        assert_eq!(
            logind_policy(&state(Some(false), None), TARGET),
            LogindPolicy::Unknown
        );
    }

    #[test]
    fn closing_remote_unlock_gate_only_releases_on_true_to_false() {
        assert!(remote_unlock_gate_closed(true, false));
        assert!(!remote_unlock_gate_closed(false, true));
        assert!(!remote_unlock_gate_closed(true, true));
        assert!(!remote_unlock_gate_closed(false, false));
    }

    #[test]
    fn no_device_keep_requires_confident_absence_or_explicit_setting() {
        assert!(keep_remote_unlock_continuity(true, None));
        assert!(keep_remote_unlock_continuity(true, Some(true)));
        assert!(keep_remote_unlock_continuity(false, Some(false)));
        assert!(!keep_remote_unlock_continuity(false, Some(true)));
        assert!(!keep_remote_unlock_continuity(false, None));
    }

    #[test]
    fn remote_lock_input_requires_locked_active_target_user_and_opt_in() {
        assert!(remote_lock_input_allowed(
            &state(Some(true), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(true), Some(TARGET)),
            TARGET,
            false
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(false), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state(Some(true), Some(2000)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &state_with_active(Some(false), Some(true), Some(TARGET)),
            TARGET,
            true
        ));
        assert!(!remote_lock_input_allowed(
            &LogindState::default(),
            TARGET,
            true
        ));
    }

    #[test]
    fn inactive_session_fails_closed() {
        assert_eq!(
            logind_policy(
                &state_with_active(Some(false), Some(false), Some(TARGET)),
                TARGET
            ),
            LogindPolicy::Inactive
        );
    }

    #[test]
    fn other_user_fails_closed_even_when_lock_is_unknown() {
        assert_eq!(
            logind_policy(&state(None, Some(2000)), TARGET),
            LogindPolicy::UserMismatch { uid: 2000 }
        );
    }

    #[test]
    fn only_a_confirmed_unlock_clears_a_lockdown() {
        assert!(logind_confirms_unlock(
            &state(Some(false), Some(TARGET)),
            TARGET
        ));
        assert!(!logind_confirms_unlock(&state(None, Some(TARGET)), TARGET));
        assert!(!logind_confirms_unlock(&state(Some(false), None), TARGET));
        assert!(!logind_confirms_unlock(
            &state(Some(false), Some(2000)),
            TARGET
        ));
    }

    #[test]
    fn status_lock_labels_match_the_cli_contract() {
        assert_eq!(lock_status_label(Some(true)), "Locked");
        assert_eq!(lock_status_label(Some(false)), "Unlocked");
        assert_eq!(lock_status_label(None), "Unknown");
    }

    #[test]
    fn wake_restores_only_prior_enabled_state_with_allowed_logind() {
        let allow = state(Some(false), Some(TARGET));
        let locked = state(Some(true), Some(TARGET));
        let inactive = state_with_active(Some(false), Some(false), Some(TARGET));
        let unknown = LogindState::default();
        let mismatch = state(Some(false), Some(2000));
        let cases = [
            (true, Some(&allow), true),
            (true, Some(&locked), false),
            (true, Some(&inactive), false),
            (true, Some(&unknown), false),
            (true, Some(&mismatch), false),
            (true, None, false),
            (false, Some(&allow), false),
            (false, Some(&locked), false),
            (false, Some(&inactive), false),
            (false, Some(&unknown), false),
            (false, Some(&mismatch), false),
            (false, None, false),
        ];
        for (restore_session, last_logind, expected) in cases {
            assert_eq!(
                sleep_wake_restores(restore_session, false, last_logind, TARGET),
                expected,
                "restore_session={restore_session} logind={last_logind:?}"
            );
        }
    }

    #[test]
    fn wake_never_bypasses_a_logind_lockdown() {
        let allow = state(Some(false), Some(TARGET));
        assert!(!sleep_wake_restores(true, true, Some(&allow), TARGET));
        assert!(!sleep_wake_restores(false, true, Some(&allow), TARGET));
    }

    #[test]
    fn sleep_latch_invalidates_duplicate_restore() {
        let mut latch = SleepLatch::default();
        assert!(latch.enter(true, true));
        // A duplicate PrepareForSleep(true) is a new release cycle but must
        // not restore the stale pre-first-sleep state.
        assert!(!latch.enter(true, true));
        assert_eq!(latch.leave(), Some((false, false)));
        // A duplicate wake without a new sleep must be a no-op.
        assert_eq!(latch.leave(), None);
    }

    #[test]
    fn sleep_latch_handles_a_disabled_session() {
        let mut latch = SleepLatch::default();
        assert!(latch.enter(false, false));
        assert_eq!(latch.leave(), Some((false, false)));
        assert!(latch.enter(true, false));
        assert_eq!(latch.leave(), Some((true, false)));
    }

    #[test]
    fn sleep_latch_preserves_an_explicit_capture_intent() {
        let mut latch = SleepLatch::default();
        assert!(latch.enter_with_intent(true, false, CaptureIntent::Off));
        assert_eq!(
            latch.leave_with_intent(),
            Some((true, false, CaptureIntent::Off))
        );
        assert!(latch.enter_with_intent(true, true, CaptureIntent::On));
        assert_eq!(
            latch.leave_with_intent(),
            Some((true, true, CaptureIntent::On))
        );
    }

    #[test]
    fn session_gate_matches_the_legacy_session_decisions() {
        let local = PeerId([0x11; 16]);
        let focus = PeerId([0x22; 16]);
        let other = PeerId([0x33; 16]);
        let presences = [
            NetworkPresence::Active,
            NetworkPresence::Away,
            NetworkPresence::Left,
            NetworkPresence::Closed,
        ];
        let sessions = [
            PlatformSession::Allowed,
            PlatformSession::Locked,
            PlatformSession::Inactive,
            PlatformSession::Unknown,
        ];
        let continuities = [
            UnlockContinuity::Normal,
            UnlockContinuity::Grace {
                source: SOURCE,
                expires_at_ms: 500,
            },
            UnlockContinuity::Expired,
        ];
        for presence in presences {
            for platform_session in sessions {
                for remote_lock_allowed in [false, true] {
                    for unlock_continuity in continuities {
                        let gate = SessionGate {
                            capture_intent: CaptureIntent::Off,
                            platform_session,
                            logind_lockdown: false,
                            remote_lock_allowed,
                            last_logind: None,
                            sleep_latch: SleepLatch::default(),
                            unlock_continuity,
                            remote_unlock_source: None,
                            capture_block_generation: 0,
                        };
                        assert_eq!(
                            gate.session_enabled(presence),
                            presence == NetworkPresence::Active
                                && platform_session == PlatformSession::Allowed
                        );
                        assert_eq!(
                            gate.capture_desired(focus, local),
                            capture_desired(CaptureIntent::Off, focus, local)
                        );
                        let expected = inbound_allowed_with_continuity(
                            presence,
                            platform_session,
                            remote_lock_allowed,
                            unlock_continuity,
                            SOURCE,
                            100,
                        );
                        assert_eq!(
                            gate.inbound_allowed(presence, SOURCE, 100),
                            expected.is_ok(),
                            "{presence:?} {platform_session:?} {remote_lock_allowed} {unlock_continuity:?}"
                        );
                        assert_eq!(
                            gate.inbound_reject_reason(presence, SOURCE, 100),
                            expected.err().unwrap_or(RejectReason::NotTarget),
                            "{presence:?} {platform_session:?} {remote_lock_allowed} {unlock_continuity:?}"
                        );
                    }
                }
            }
        }

        let mut locked = SessionGate {
            platform_session: PlatformSession::Locked,
            remote_lock_allowed: true,
            ..SessionGate::default()
        };
        locked.note_remote_unlock_source(SOURCE);
        assert_eq!(locked.remote_unlock_source, Some(SOURCE));
        locked.platform_session = PlatformSession::Allowed;
        locked.note_remote_unlock_source(other);
        assert_eq!(locked.remote_unlock_source, Some(SOURCE));
        locked.recover_unlock_from_physical_input();
        assert_eq!(locked.remote_unlock_source, None);
        assert_eq!(locked.unlock_continuity, UnlockContinuity::Normal);
    }

    #[test]
    fn blocked_session_fails_closed_everywhere() {
        for presence in [
            NetworkPresence::Active,
            NetworkPresence::Away,
            NetworkPresence::Left,
            NetworkPresence::Closed,
        ] {
            for remote_lock_allowed in [false, true] {
                for unlock_continuity in [
                    UnlockContinuity::Normal,
                    UnlockContinuity::Grace {
                        source: SOURCE,
                        expires_at_ms: u64::MAX,
                    },
                    UnlockContinuity::Expired,
                ] {
                    let gate = SessionGate {
                        platform_session: PlatformSession::Blocked,
                        remote_lock_allowed,
                        unlock_continuity,
                        ..SessionGate::default()
                    };
                    assert!(!gate.session_enabled(presence));
                    assert!(!gate.inbound_allowed(presence, SOURCE, 100));
                    assert_eq!(
                        gate.inbound_reject_reason(presence, SOURCE, 100),
                        if presence == NetworkPresence::Active {
                            RejectReason::SessionUnavailable
                        } else {
                            match presence {
                                NetworkPresence::Away => RejectReason::Away,
                                NetworkPresence::Left | NetworkPresence::Closed => {
                                    RejectReason::Unreachable
                                }
                                NetworkPresence::Active => unreachable!(),
                            }
                        },
                        "{presence:?} {remote_lock_allowed} {unlock_continuity:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn blocked_platform_session_survives_logind_updates() {
        let mut gate = SessionGate {
            platform_session: PlatformSession::Blocked,
            ..SessionGate::default()
        };
        for policy in [
            LogindPolicy::Allow,
            LogindPolicy::Locked,
            LogindPolicy::Inactive,
            LogindPolicy::Unknown,
            LogindPolicy::UserMismatch { uid: 2000 },
        ] {
            gate.apply_logind_policy(policy);
            assert_eq!(
                gate.platform_session,
                PlatformSession::Blocked,
                "{policy:?} must not clear Blocked"
            );
        }

        // Only the producer clears the state; the next logind snapshot then
        // maps normally again.
        gate.platform_session = PlatformSession::Allowed;
        gate.apply_logind_policy(LogindPolicy::Locked);
        assert_eq!(gate.platform_session, PlatformSession::Locked);
        gate.apply_logind_policy(LogindPolicy::Allow);
        assert_eq!(gate.platform_session, PlatformSession::Allowed);
        gate.apply_logind_policy(LogindPolicy::Inactive);
        assert_eq!(gate.platform_session, PlatformSession::Inactive);
        gate.apply_logind_policy(LogindPolicy::Unknown);
        assert_eq!(gate.platform_session, PlatformSession::Unknown);
        gate.apply_logind_policy(LogindPolicy::UserMismatch { uid: 2000 });
        assert_eq!(gate.platform_session, PlatformSession::Inactive);
    }

    #[test]
    fn capture_block_generation_is_monotonic_and_ready_rederives_logind() {
        let mut gate = SessionGate::default();
        assert!(gate.block_capture(2));
        assert_eq!(gate.platform_session, PlatformSession::Blocked);
        assert!(!gate.block_capture(1));
        assert!(!gate.ready_capture(2, None, 1000));
        assert_eq!(gate.platform_session, PlatformSession::Blocked);

        let unlocked = LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(1000),
        };
        assert!(gate.ready_capture(3, Some(&unlocked), 1000));
        assert_eq!(gate.platform_session, PlatformSession::Allowed);

        assert!(gate.block_capture(4));
        assert!(gate.ready_capture(5, None, 1000));
        assert_eq!(gate.platform_session, PlatformSession::Unknown);
    }

    #[test]
    fn helper_reconnect_accepts_generation_one_again() {
        let unlocked = LogindState {
            locked: Some(false),
            active: Some(true),
            active_uid: Some(1000),
        };
        let mut gate = SessionGate {
            last_logind: Some(unlocked),
            logind_lockdown: false,
            ..SessionGate::default()
        };
        // Blocked on the old helper connection.
        assert!(gate.block_capture(1));
        assert_eq!(gate.platform_session, PlatformSession::Blocked);

        // Reconnect: the high-water mark restarts at 1 and the stale block is
        // re-derived from logind.
        assert!(gate.on_helper_disconnected(1000));
        assert_eq!(gate.capture_block_generation, 0);
        assert_eq!(gate.platform_session, PlatformSession::Allowed);
        gate.on_helper_connected();

        // The new helper's first frame is generation 1; it must not be
        // rejected as stale after the previous connection used generation 1.
        assert!(gate.block_capture(1));
        assert_eq!(gate.platform_session, PlatformSession::Blocked);
        assert!(!gate.block_capture(1), "duplicate generation 1 is stale");

        // Same connection recovers normally at generation 2.
        assert!(gate.ready_capture(2, Some(&unlocked), 1000));
        assert_eq!(gate.platform_session, PlatformSession::Allowed);
    }

    #[test]
    fn helper_reconnect_can_block_again_at_generation_one() {
        let mut gate = SessionGate::default();
        assert!(gate.block_capture(1));
        assert!(gate.on_helper_disconnected(1000));
        assert_eq!(gate.platform_session, PlatformSession::Unknown);
        assert_eq!(gate.capture_block_generation, 0);

        gate.on_helper_connected();
        // Secure desktop is still in front when the new helper connects.
        assert!(gate.block_capture(1));
        assert_eq!(gate.platform_session, PlatformSession::Blocked);
    }

    #[test]
    fn capture_on_refusal_prefers_blocked_then_lockdown() {
        let blocked = SessionGate {
            platform_session: PlatformSession::Blocked,
            logind_lockdown: true,
            ..SessionGate::default()
        };
        assert_eq!(
            blocked.capture_on_refusal(),
            Some(CaptureRefusal::PlatformBlocked)
        );

        for platform_session in [
            PlatformSession::Allowed,
            PlatformSession::Locked,
            PlatformSession::Inactive,
            PlatformSession::Unknown,
        ] {
            let gate = SessionGate {
                platform_session,
                logind_lockdown: true,
                ..SessionGate::default()
            };
            assert_eq!(
                gate.capture_on_refusal(),
                Some(CaptureRefusal::LogindLockdown),
                "{platform_session:?}"
            );
        }

        let open = SessionGate {
            platform_session: PlatformSession::Allowed,
            logind_lockdown: false,
            ..SessionGate::default()
        };
        assert_eq!(open.capture_on_refusal(), None);
    }

    #[test]
    fn sleep_helpers_preserve_the_latch_contract() {
        let mut gate = SessionGate {
            capture_intent: CaptureIntent::On,
            platform_session: PlatformSession::Allowed,
            ..SessionGate::default()
        };
        assert!(gate.enter_sleep(NetworkPresence::Active, true));
        assert_eq!(gate.sleep_restore_state(), (true, true));
        assert!(!gate.enter_sleep(NetworkPresence::Active, true));
        assert_eq!(gate.sleep_restore_state(), (false, false));
        assert_eq!(gate.leave_sleep(), Some((false, false, CaptureIntent::Off)));
        assert_eq!(gate.leave_sleep(), None);
        assert!(gate.enter_sleep(NetworkPresence::Active, false));
        gate.forget_sleep();
        assert_eq!(gate.leave_sleep(), None);
    }
}
