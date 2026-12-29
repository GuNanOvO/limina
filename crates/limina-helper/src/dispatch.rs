//! Shared request routing and reply envelopes for the platform helpers.
//!
//! The wire protocol is platform neutral. Device capture/injection, monitor
//! sources, and the historical stop semantics stay in each platform backend;
//! this module only maps a [`Request`] to the matching backend method and
//! carries the reply that the connection loop must write.

use std::time::Duration;

use limina_proto::InputBatch;
use tokio::sync::mpsc;

use crate::{Request, WireMessage};

const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// One reply frame. The transport loop owns delivery so both helpers can use
/// the same routing table without sharing a socket or channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub ok: bool,
    pub message: String,
    follow_up: Vec<WireMessage>,
}

impl Reply {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            follow_up: Vec::new(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            follow_up: Vec::new(),
        }
    }

    pub fn with_follow_up(mut self, message: WireMessage) -> Self {
        self.follow_up.push(message);
        self
    }

    pub fn into_parts(self) -> (WireMessage, Vec<WireMessage>) {
        (
            WireMessage::Reply {
                ok: self.ok,
                message: self.message,
            },
            self.follow_up,
        )
    }

    /// Send this reply, then any follow-up frame, with the helpers'
    /// two-second write bound for each frame.
    pub async fn send(self, out: &mpsc::Sender<WireMessage>) {
        let Self {
            ok,
            message,
            follow_up,
        } = self;
        reply(out, ok, message).await;
        for message in follow_up {
            let _ = tokio::time::timeout(SEND_TIMEOUT, out.send(message)).await;
        }
    }
}

/// Platform adapter for the requests that need capture or injection work.
///
/// Implementations own their device handles and stop semantics. The shared
/// dispatcher never inspects backend state; it only routes the request and
/// returns the reply for the connection loop to write.
#[allow(async_fn_in_trait)]
pub trait HelperBackend {
    /// Liveness reply. Unix and Windows historically used different text.
    fn ping(&self) -> Reply {
        Reply::ok("limina-helper")
    }

    async fn warmup(&mut self) -> Reply;
    async fn prepare(&mut self) -> Reply;
    async fn grab(&mut self) -> Reply;
    async fn release(&mut self) -> Reply;
    async fn release_keep_keys(&mut self) -> Reply;
    async fn release_all(&mut self) -> Reply;
    async fn lock_workstation(&mut self) -> Reply {
        Reply::error("lock workstation is unsupported on this helper")
    }

    async fn set_idle_inhibit(&mut self, enabled: bool) -> Reply {
        let _ = enabled;
        Reply::ok("idle inhibit unchanged")
    }

    async fn set_injection_policy(&mut self, ignore_third_party_injected: bool) -> Reply {
        let _ = ignore_third_party_injected;
        Reply::ok("injection policy unchanged")
    }

    async fn configure_touchpad(
        &mut self,
        enabled: bool,
        tap_to_click: bool,
        natural_scroll: bool,
    ) -> Reply;
    async fn monitor_local(&mut self) -> Reply;
    async fn monitor_stop(&mut self) -> Reply;
    /// Arm or disarm post-edge relative displacement reporting.
    async fn push_track(&mut self, enabled: bool) -> Reply;
    /// Query the current global pointer position in logical coordinates.
    async fn query_cursor_position(&mut self) -> Reply;
    /// Arm or disarm relative displacement reporting for shake detection.
    async fn set_shake_tracking(&mut self, enabled: bool) -> Reply;
    /// Swallow configured mouse side buttons while input stays local.
    async fn set_action_side_buttons(&mut self, mouse_back: bool, mouse_forward: bool) -> Reply;
    async fn apply(&mut self, batch: &InputBatch) -> Reply;
    async fn apply_fast(&mut self, batch: &InputBatch) -> Option<Reply>;

    /// Write the platform's final reply and perform its stop semantics.
    ///
    /// Unix exits the helper process; Windows ends the current client loop.
    /// The shared dispatcher returns `None` afterwards and must not write a
    /// second frame.
    async fn shutdown(&mut self) -> Reply;
}

/// Route one request to the platform backend.
///
/// `Some` is the reply the connection loop must write. `None` means no frame
/// is written here: `ApplyFast` is fire-and-forget, and `Shutdown` is
/// completed by the backend's own stop path.
pub async fn handle<B: HelperBackend>(request: Request, backend: &mut B) -> Option<Reply> {
    match request {
        Request::Ping => Some(backend.ping()),
        Request::Version => Some(Reply::ok(crate::wire_version())),
        Request::Warmup => Some(backend.warmup().await),
        Request::Prepare => Some(backend.prepare().await),
        Request::Grab => Some(backend.grab().await),
        Request::Release => Some(backend.release().await),
        Request::ReleaseKeepKeys => Some(backend.release_keep_keys().await),
        Request::ReleaseAll => Some(backend.release_all().await),
        Request::LockWorkstation => Some(backend.lock_workstation().await),
        Request::SetIdleInhibit { enabled } => Some(backend.set_idle_inhibit(enabled).await),
        Request::SetInjectionPolicy {
            ignore_third_party_injected,
        } => Some(
            backend
                .set_injection_policy(ignore_third_party_injected)
                .await,
        ),
        Request::ConfigureTouchpad {
            enabled,
            tap_to_click,
            natural_scroll,
        } => Some(
            backend
                .configure_touchpad(enabled, tap_to_click, natural_scroll)
                .await,
        ),
        Request::Metrics => Some(Reply::ok(
            serde_json::to_string(&crate::process_metrics()).unwrap_or_default(),
        )),
        Request::MonitorLocal => Some(backend.monitor_local().await),
        Request::MonitorStop => Some(backend.monitor_stop().await),
        Request::PushTrack { enabled } => Some(backend.push_track(enabled).await),
        Request::QueryCursorPosition => Some(backend.query_cursor_position().await),
        Request::SetShakeTracking { enabled } => Some(backend.set_shake_tracking(enabled).await),
        Request::SetActionSideButtons {
            mouse_back,
            mouse_forward,
        } => Some(
            backend
                .set_action_side_buttons(mouse_back, mouse_forward)
                .await,
        ),
        Request::Apply { batch } => Some(backend.apply(&batch).await),
        Request::ApplyFast { batch } => {
            drop(backend.apply_fast(&batch).await);
            None
        }
        Request::Shutdown => {
            drop(backend.shutdown().await);
            None
        }
    }
}

/// Send a reply frame with the helpers' two-second write bound.
pub async fn reply(out: &mpsc::Sender<WireMessage>, ok: bool, message: impl Into<String>) {
    let message = WireMessage::Reply {
        ok,
        message: message.into(),
    };
    let _ = tokio::time::timeout(SEND_TIMEOUT, out.send(message)).await;
}

/// Send a deferred capture result with the same write bound.
pub async fn captured(out: &mpsc::Sender<WireMessage>, ok: bool, message: impl Into<String>) {
    let message = WireMessage::Captured {
        ok,
        message: message.into(),
    };
    let _ = tokio::time::timeout(SEND_TIMEOUT, out.send(message)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::InputEvent;

    #[derive(Default)]
    struct FakeBackend {
        calls: Vec<&'static str>,
        applied: Vec<InputEvent>,
        fast_applied: Vec<InputEvent>,
        lock_supported: bool,
        touchpad: Option<(bool, bool, bool)>,
        cursor_position: Option<(i32, i32)>,
        shake_tracking: Option<bool>,
        action_side_buttons: Option<(bool, bool)>,
    }

    impl HelperBackend for FakeBackend {
        async fn warmup(&mut self) -> Reply {
            self.calls.push("warmup");
            Reply::ok("warm")
        }

        async fn prepare(&mut self) -> Reply {
            self.calls.push("prepare");
            Reply::ok("prepared")
        }

        async fn grab(&mut self) -> Reply {
            self.calls.push("grab");
            Reply::ok("grabbed")
        }

        async fn release(&mut self) -> Reply {
            self.calls.push("release");
            Reply::ok("released")
        }

        async fn release_keep_keys(&mut self) -> Reply {
            self.calls.push("release_keep_keys");
            Reply::ok("released")
        }

        async fn release_all(&mut self) -> Reply {
            self.calls.push("release_all");
            Reply::ok("released all")
        }

        async fn lock_workstation(&mut self) -> Reply {
            self.calls.push("lock_workstation");
            if self.lock_supported {
                Reply::ok("locked")
            } else {
                Reply::error("lock workstation is unsupported on this helper")
            }
        }

        async fn monitor_local(&mut self) -> Reply {
            self.calls.push("monitor_local");
            Reply::ok("monitoring local input")
                .with_follow_up(WireMessage::MonitorReady)
                .with_follow_up(WireMessage::InputPresence { present: true })
        }

        async fn monitor_stop(&mut self) -> Reply {
            self.calls.push("monitor_stop");
            Reply::ok("monitor stopped")
        }

        async fn push_track(&mut self, _enabled: bool) -> Reply {
            self.calls.push("push_track");
            Reply::ok("push tracking")
        }

        async fn query_cursor_position(&mut self) -> Reply {
            self.calls.push("query_cursor_position");
            match self.cursor_position {
                Some((x, y)) => Reply::ok(format!(r#"{{"x":{x},"y":{y}}}"#)),
                None => Reply::error("cursor position unavailable"),
            }
        }

        async fn set_shake_tracking(&mut self, enabled: bool) -> Reply {
            self.calls.push("set_shake_tracking");
            self.shake_tracking = Some(enabled);
            Reply::ok("shake tracking updated")
        }

        async fn set_action_side_buttons(
            &mut self,
            mouse_back: bool,
            mouse_forward: bool,
        ) -> Reply {
            self.calls.push("set_action_side_buttons");
            self.action_side_buttons = Some((mouse_back, mouse_forward));
            Reply::ok("action side buttons updated")
        }

        async fn apply(&mut self, batch: &InputBatch) -> Reply {
            self.calls.push("apply");
            self.applied.extend_from_slice(&batch.events);
            Reply::ok("applied")
        }

        async fn apply_fast(&mut self, batch: &InputBatch) -> Option<Reply> {
            self.calls.push("apply_fast");
            self.fast_applied.extend_from_slice(&batch.events);
            Some(Reply::ok("must not be sent"))
        }

        async fn configure_touchpad(
            &mut self,
            enabled: bool,
            tap_to_click: bool,
            natural_scroll: bool,
        ) -> Reply {
            self.calls.push("configure_touchpad");
            self.touchpad = Some((enabled, tap_to_click, natural_scroll));
            Reply::ok("touchpad configured")
        }

        async fn shutdown(&mut self) -> Reply {
            self.calls.push("shutdown");
            Reply::ok("shutting down")
        }
    }

    fn event(code: u16) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value: 1,
        }
    }

    fn batch(events: Vec<InputEvent>) -> InputBatch {
        InputBatch {
            epoch: 7,
            seq: 9,
            events,
        }
    }

    #[tokio::test]
    async fn ping_and_version_use_shared_replies() {
        let mut backend = FakeBackend::default();
        assert_eq!(
            handle(Request::Ping, &mut backend).await,
            Some(Reply::ok("limina-helper"))
        );
        assert_eq!(
            handle(Request::Version, &mut backend).await,
            Some(Reply::ok(crate::wire_version()))
        );
        assert!(backend.calls.is_empty());
    }

    #[tokio::test]
    async fn metrics_reports_process_descriptor_health() {
        let mut backend = FakeBackend::default();
        let reply = handle(Request::Metrics, &mut backend)
            .await
            .expect("metrics reply");
        assert!(reply.ok);
        let metrics: limina_ipc::HelperMetrics =
            serde_json::from_str(&reply.message).expect("metrics JSON");
        assert!(metrics.collected_at_ms > 0);
        #[cfg(unix)]
        assert!(metrics.open_fds.is_some());
        #[cfg(windows)]
        assert!(metrics.open_handles.is_some());
        assert!(backend.calls.is_empty());
    }

    #[tokio::test]
    async fn warmup_delegates_to_the_backend() {
        let mut backend = FakeBackend::default();
        assert_eq!(
            handle(Request::Warmup, &mut backend).await,
            Some(Reply::ok("warm"))
        );
        assert_eq!(backend.calls, ["warmup"]);
    }

    #[tokio::test]
    async fn apply_forwards_the_batch_and_returns_the_reply() {
        let mut backend = FakeBackend::default();
        let batch = batch(vec![event(30), event(31)]);
        assert_eq!(
            handle(
                Request::Apply {
                    batch: batch.clone()
                },
                &mut backend
            )
            .await,
            Some(Reply::ok("applied"))
        );
        assert_eq!(backend.applied, batch.events);
    }

    #[tokio::test]
    async fn apply_fast_is_fire_and_forget() {
        let mut backend = FakeBackend::default();
        let batch = batch(vec![event(32)]);
        assert_eq!(
            handle(
                Request::ApplyFast {
                    batch: batch.clone()
                },
                &mut backend
            )
            .await,
            None
        );
        assert_eq!(backend.calls, ["apply_fast"]);
        assert_eq!(backend.fast_applied, batch.events);
    }

    #[tokio::test]
    async fn lock_workstation_routes_to_the_backend() {
        let mut unsupported = FakeBackend::default();
        assert_eq!(
            handle(Request::LockWorkstation, &mut unsupported).await,
            Some(Reply::error(
                "lock workstation is unsupported on this helper"
            ))
        );
        assert_eq!(unsupported.calls, ["lock_workstation"]);

        let mut supported = FakeBackend {
            lock_supported: true,
            ..FakeBackend::default()
        };
        assert_eq!(
            handle(Request::LockWorkstation, &mut supported).await,
            Some(Reply::ok("locked"))
        );
        assert_eq!(supported.calls, ["lock_workstation"]);
    }

    #[tokio::test]
    async fn configure_touchpad_routes_all_flags_to_the_backend() {
        let mut backend = FakeBackend::default();
        assert_eq!(
            handle(
                Request::ConfigureTouchpad {
                    enabled: false,
                    tap_to_click: true,
                    natural_scroll: true,
                },
                &mut backend
            )
            .await,
            Some(Reply::ok("touchpad configured"))
        );
        assert_eq!(backend.calls, ["configure_touchpad"]);
        assert_eq!(backend.touchpad, Some((false, true, true)));
    }

    #[tokio::test]
    async fn action_side_buttons_route_to_the_backend() {
        let mut backend = FakeBackend::default();
        assert_eq!(
            handle(
                Request::SetActionSideButtons {
                    mouse_back: true,
                    mouse_forward: false,
                },
                &mut backend
            )
            .await,
            Some(Reply::ok("action side buttons updated"))
        );
        assert_eq!(backend.calls, ["set_action_side_buttons"]);
        assert_eq!(backend.action_side_buttons, Some((true, false)));
    }

    #[tokio::test]
    async fn cursor_and_shake_requests_route_to_the_backend() {
        let mut backend = FakeBackend {
            cursor_position: Some((120, -40)),
            ..FakeBackend::default()
        };
        assert_eq!(
            handle(Request::QueryCursorPosition, &mut backend).await,
            Some(Reply::ok(r#"{"x":120,"y":-40}"#))
        );
        assert_eq!(
            handle(Request::SetShakeTracking { enabled: true }, &mut backend).await,
            Some(Reply::ok("shake tracking updated"))
        );
        assert_eq!(
            backend.calls,
            ["query_cursor_position", "set_shake_tracking"]
        );
        assert_eq!(backend.shake_tracking, Some(true));

        let mut unavailable = FakeBackend::default();
        assert_eq!(
            handle(Request::QueryCursorPosition, &mut unavailable).await,
            Some(Reply::error("cursor position unavailable"))
        );
        assert_eq!(unavailable.calls, ["query_cursor_position"]);
    }

    #[tokio::test]
    async fn shutdown_is_completed_by_the_backend() {
        let mut backend = FakeBackend::default();
        assert_eq!(handle(Request::Shutdown, &mut backend).await, None);
        assert_eq!(backend.calls, ["shutdown"]);
    }

    #[tokio::test]
    async fn reply_writes_exactly_one_frame_without_a_follow_up() {
        let (tx, mut rx) = mpsc::channel(2);
        Reply::ok("done").send(&tx).await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Reply {
                ok: true,
                message: "done".to_owned()
            })
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn monitor_local_emits_reply_then_monitor_ready_and_presence() {
        let mut backend = FakeBackend::default();
        let reply = handle(Request::MonitorLocal, &mut backend)
            .await
            .expect("monitor_local returns a reply");
        let (tx, mut rx) = mpsc::channel(4);
        reply.send(&tx).await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Reply {
                ok: true,
                message: "monitoring local input".to_owned()
            })
        );
        assert_eq!(rx.recv().await, Some(WireMessage::MonitorReady));
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::InputPresence { present: true })
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(backend.calls, ["monitor_local"]);
    }

    #[tokio::test]
    async fn follow_ups_are_written_after_the_reply_in_order() {
        let (tx, mut rx) = mpsc::channel(4);
        Reply::ok("monitoring local input")
            .with_follow_up(WireMessage::MonitorReady)
            .with_follow_up(WireMessage::InputPresence { present: false })
            .send(&tx)
            .await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Reply {
                ok: true,
                message: "monitoring local input".to_owned()
            })
        );
        assert_eq!(rx.recv().await, Some(WireMessage::MonitorReady));
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::InputPresence { present: false })
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn reply_split_keeps_every_follow_up_frame() {
        let (reply, follow_ups) = Reply::ok("monitoring local input")
            .with_follow_up(WireMessage::MonitorReady)
            .with_follow_up(WireMessage::InputPresence { present: true })
            .into_parts();
        assert_eq!(
            reply,
            WireMessage::Reply {
                ok: true,
                message: "monitoring local input".to_owned()
            }
        );
        assert_eq!(
            follow_ups,
            vec![
                WireMessage::MonitorReady,
                WireMessage::InputPresence { present: true }
            ]
        );
    }

    #[tokio::test]
    async fn captured_keeps_its_wire_shape() {
        let (tx, mut rx) = mpsc::channel(1);
        captured(&tx, false, "no devices").await;
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Captured {
                ok: false,
                message: "no devices".to_owned()
            })
        );
    }
}
