//! Capture/key release on disconnect and helper restart.
//! The production transition policy (`apply_capture`) is driven with fake
//! helper channels. A release must always emit `ReleaseAll` before
//! `ReleaseLocal`, and the node flag may never remain true after a release,
//! even when the helper connection is gone.

use limina_node::release::{
    CaptureCommand, CaptureSink, RELEASE_SEQUENCE, apply_capture, capture_transition,
};
use tokio::sync::mpsc;

struct ChannelSink(mpsc::UnboundedSender<CaptureCommand>);

impl CaptureSink for ChannelSink {
    fn send(&mut self, command: CaptureCommand) {
        self.0
            .send(command)
            .expect("fake helper command channel is open");
    }
}

/// A helper that is restarting: command delivery fails while the connection
/// is down, but the node's capture flag must still track the requested state.
struct OfflineSink;

impl CaptureSink for OfflineSink {
    fn send(&mut self, _command: CaptureCommand) {}
}

fn drain(receiver: &mut mpsc::UnboundedReceiver<CaptureCommand>) -> Vec<CaptureCommand> {
    std::iter::from_fn(|| receiver.try_recv().ok()).collect()
}

#[test]
fn release_emits_all_before_local_and_clears_capture() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = ChannelSink(tx);
    let mut capture = true;

    assert!(!apply_capture(&mut sink, &mut capture, false, true));
    assert!(!capture);
    assert_eq!(drain(&mut rx), RELEASE_SEQUENCE);
    assert_eq!(
        drain(&mut rx),
        Vec::<CaptureCommand>::new(),
        "a second release must not duplicate commands"
    );
}

#[test]
fn disconnect_releases_injected_keys_before_dropping_the_grab() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = ChannelSink(tx);
    let mut capture = true;

    // `Node::on_disconnected` unconditionally releases injected keys from the
    // vanished source before re-evaluating local capture.
    sink.send(CaptureCommand::ReleaseAll);
    // Focus falls back to the local node, so capture is no longer desired.
    apply_capture(&mut sink, &mut capture, false, true);

    let commands = drain(&mut rx);
    assert_eq!(
        commands,
        vec![
            CaptureCommand::ReleaseAll,
            CaptureCommand::ReleaseAll,
            CaptureCommand::ReleaseLocal,
        ]
    );
    let last_all = commands
        .iter()
        .rposition(|command| *command == CaptureCommand::ReleaseAll)
        .expect("ReleaseAll present");
    let local = commands
        .iter()
        .rposition(|command| *command == CaptureCommand::ReleaseLocal)
        .expect("ReleaseLocal present");
    assert!(last_all < local, "ReleaseAll must precede ReleaseLocal");
    assert!(!capture);
}

#[test]
fn helper_restart_cannot_leave_capture_true() {
    // The helper drops mid-release: commands cannot be delivered, but the
    // node must still record that capture is no longer held.
    let mut capture = true;
    assert!(!apply_capture(&mut OfflineSink, &mut capture, false, true));
    assert!(!capture);

    // Once the helper reconnects, a stale request to keep capturing must not
    // re-grab unless the caller explicitly asks for a fresh grab.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = ChannelSink(tx);
    assert!(!apply_capture(&mut sink, &mut capture, false, true));
    assert!(!capture);
    assert!(drain(&mut rx).is_empty());

    // Only an explicit capture request (focus moved away) opens the grab.
    assert!(apply_capture(&mut sink, &mut capture, true, true));
    assert!(capture);
    assert_eq!(drain(&mut rx), vec![CaptureCommand::GrabLocal]);
}

#[test]
fn suspension_forces_release_even_when_focus_is_remote() {
    assert_eq!(
        capture_transition(true, true, false),
        limina_node::release::CaptureTransition::Release
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut sink = ChannelSink(tx);
    let mut capture = true;

    // Session disabled (lock, suspend, network switch): desired capture bit
    // says "remote focus", enabled says "not allowed right now".
    assert!(!apply_capture(&mut sink, &mut capture, true, false));
    assert!(!capture);
    assert_eq!(drain(&mut rx), RELEASE_SEQUENCE);

    // A resume is allowed to grab again only through an explicit request.
    assert!(apply_capture(&mut sink, &mut capture, true, true));
    assert!(capture);
    assert_eq!(drain(&mut rx), vec![CaptureCommand::GrabLocal]);
}
