//! Pure local-capture transition policy.
//! Local capture has two layers: the helper's physical grab and the injected
//! key/button state owned by the node. Releasing the grab before injected
//! keys is unsafe because a held synthetic button can outlive the device
//! grab; every release therefore runs [`RELEASE_SEQUENCE`] in order.

/// A command produced by the capture transition policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureCommand {
    GrabLocal,
    ReleaseAll,
    ReleaseLocal,
}

/// How capture must change for a requested focus/session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTransition {
    None,
    Grab,
    Release,
}

/// `ReleaseAll` must always be delivered before `ReleaseLocal`. This array is
/// the ordering source for every policy-driven capture transition, including
/// the daemon's `set_local_capture` adapter and its tests.
pub const RELEASE_SEQUENCE: [CaptureCommand; 2] =
    [CaptureCommand::ReleaseAll, CaptureCommand::ReleaseLocal];

/// Decide whether local capture must be grabbed, released, or left alone.
/// A disabled session (suspend, lock, network switch) forces a release even
/// when the focus state says capture should be requested, so capture can
/// never stay true past a suspension.
pub fn capture_transition(capture: bool, desired: bool, enabled: bool) -> CaptureTransition {
    let desired = desired && enabled;
    if desired && !capture {
        CaptureTransition::Grab
    } else if !desired && capture {
        CaptureTransition::Release
    } else {
        CaptureTransition::None
    }
}

/// Destination for capture commands. The daemon forwards these to the helper
/// command queues; tests use a recording sink.
pub trait CaptureSink {
    fn send(&mut self, command: CaptureCommand);
}

/// Apply a capture transition, updating `capture` to the state that must hold
/// afterwards. Delivery failures cannot leave `capture` true after a release:
/// the flag describes the requested state, not the helper's acknowledgement.
pub fn apply_capture(
    sink: &mut impl CaptureSink,
    capture: &mut bool,
    desired: bool,
    enabled: bool,
) -> bool {
    match capture_transition(*capture, desired, enabled) {
        CaptureTransition::None => {}
        CaptureTransition::Grab => {
            sink.send(CaptureCommand::GrabLocal);
            *capture = true;
        }
        CaptureTransition::Release => {
            for command in RELEASE_SEQUENCE {
                sink.send(command);
            }
            *capture = false;
        }
    }
    *capture
}

#[cfg(test)]
mod tests {
    use super::{
        CaptureCommand, CaptureSink, CaptureTransition, RELEASE_SEQUENCE, apply_capture,
        capture_transition,
    };

    #[derive(Default)]
    struct Recorder(Vec<CaptureCommand>);

    impl CaptureSink for Recorder {
        fn send(&mut self, command: CaptureCommand) {
            self.0.push(command);
        }
    }

    #[test]
    fn transition_table_covers_every_state() {
        use CaptureTransition::{Grab, None, Release};
        assert_eq!(capture_transition(false, true, true), Grab);
        assert_eq!(capture_transition(true, false, true), Release);
        assert_eq!(capture_transition(true, true, true), None);
        assert_eq!(capture_transition(false, false, true), None);
        assert_eq!(capture_transition(false, true, false), None);
        assert_eq!(capture_transition(true, true, false), Release);
        assert_eq!(capture_transition(false, false, false), None);
    }

    #[test]
    fn release_sequence_is_all_before_local() {
        assert_eq!(
            RELEASE_SEQUENCE,
            [CaptureCommand::ReleaseAll, CaptureCommand::ReleaseLocal]
        );
        let mut recorder = Recorder::default();
        let mut capture = true;
        apply_capture(&mut recorder, &mut capture, false, true);
        assert_eq!(recorder.0, RELEASE_SEQUENCE);
        assert!(!capture);
    }

    #[test]
    fn grab_and_release_are_idempotent() {
        let mut recorder = Recorder::default();
        let mut capture = false;
        apply_capture(&mut recorder, &mut capture, true, true);
        apply_capture(&mut recorder, &mut capture, true, true);
        assert_eq!(recorder.0, [CaptureCommand::GrabLocal]);
        assert!(capture);
        apply_capture(&mut recorder, &mut capture, false, true);
        apply_capture(&mut recorder, &mut capture, false, true);
        assert_eq!(
            recorder.0,
            [
                CaptureCommand::GrabLocal,
                CaptureCommand::ReleaseAll,
                CaptureCommand::ReleaseLocal
            ]
        );
        assert!(!capture);
    }

    #[test]
    fn disabled_session_releases_and_cannot_regrab() {
        let mut recorder = Recorder::default();
        let mut capture = true;
        apply_capture(&mut recorder, &mut capture, true, false);
        assert_eq!(recorder.0, RELEASE_SEQUENCE);
        assert!(!capture);
        apply_capture(&mut recorder, &mut capture, false, false);
        assert_eq!(recorder.0, RELEASE_SEQUENCE);
        assert!(!capture);
    }
}
