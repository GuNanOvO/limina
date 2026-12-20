//! Transient edge-switching pause ("temporary suppress"), not a focus lock.
//!
//! Only the shortcut configuration is persisted. The paused state lives in
//! `EdgeCoordinator`, gates edge-triggered switching, and is cleared on every
//! recovery, session teardown, disconnect, or reconnect path.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use limina_config::DEFAULT_EDGE_SUPPRESS_SHORTCUT;
use limina_input::shortcuts::{Shortcut, is_safe_single_key, parse_shortcut};
use limina_proto::InputEvent;

use super::*;

const NOTICE_MS: u64 = 2200;
const EVENT_KEY: u16 = 1;

/// Local physical shortcut detector shared by monitor events and the normal
/// local Input batch. Only the terminal key press/release is consumed; the
/// chord's modifiers stay with the application unless the user configured them.
#[derive(Debug, Default)]
struct LocalToggle {
    held: BTreeSet<u16>,
    blocked: BTreeSet<u16>,
    fired: bool,
}

impl LocalToggle {
    fn reset(&mut self) {
        self.held.clear();
        self.blocked.clear();
        self.fired = false;
    }

    /// Returns `(consume, trigger)` for one physical key event.
    fn observe(&mut self, event: &InputEvent, shortcut: &Shortcut) -> (bool, bool) {
        if event.kind != EVENT_KEY {
            return (false, false);
        }
        if event.value == 0 {
            self.held.remove(&event.code);
            let consumed = self.blocked.remove(&event.code);
            if consumed && self.blocked.is_empty() {
                self.fired = false;
            }
            return (consumed, false);
        }
        if event.value != 1 {
            return (self.blocked.contains(&event.code), false);
        }
        if !self.held.insert(event.code) {
            // A duplicated observation of an already-held key must not
            // re-trigger the toggle or block release tracking.
            return (self.blocked.contains(&event.code), false);
        }
        if self.blocked.contains(&event.code) {
            return (true, false);
        }
        if !self.fired
            && shortcut.keys.contains(&event.code)
            && shortcut.matches_held(|code| self.held.contains(&code))
        {
            self.fired = true;
            self.blocked.insert(event.code);
            return (true, true);
        }
        (false, false)
    }
}

#[derive(Debug)]
struct Notice {
    sequence: u64,
    enabled: bool,
    remote: bool,
    expires_at: Instant,
}

#[derive(Debug)]
pub(super) struct EdgeSuppress {
    active: bool,
    shortcut: Shortcut,
    local: LocalToggle,
    notice: Option<Notice>,
    notice_sequence: u64,
}

impl Default for EdgeSuppress {
    fn default() -> Self {
        Self::new()
    }
}

impl EdgeSuppress {
    pub(super) fn new() -> Self {
        let shortcut = parse_shortcut(DEFAULT_EDGE_SUPPRESS_SHORTCUT)
            .expect("default edge-suppress shortcut parses");
        Self {
            active: false,
            shortcut,
            local: LocalToggle::default(),
            notice: None,
            notice_sequence: 0,
        }
    }

    pub(super) fn configure(&mut self, shortcut: Shortcut) {
        if self.shortcut == shortcut {
            return;
        }
        self.shortcut = shortcut;
        self.local.reset();
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn notice(&self, now: Instant) -> Option<limina_ipc::EdgeSuppressNotice> {
        let notice = self.notice.as_ref()?;
        if now >= notice.expires_at {
            return None;
        }
        let remaining = notice.expires_at.saturating_duration_since(now);
        let remaining_ms = remaining.as_millis().min(u128::from(u32::MAX)) as u32;
        Some(limina_ipc::EdgeSuppressNotice {
            sequence: notice.sequence,
            enabled: notice.enabled,
            remaining_ms,
            remote: notice.remote,
        })
    }

    fn set(&mut self, active: bool, now: Instant, remote: bool, notify: bool) -> bool {
        let changed = self.active != active;
        self.active = active;
        if notify {
            self.notice_sequence = self.notice_sequence.saturating_add(1);
            self.notice = Some(Notice {
                sequence: self.notice_sequence,
                enabled: active,
                remote,
                expires_at: now + Duration::from_millis(NOTICE_MS),
            });
        } else if !active {
            self.notice = None;
        }
        changed
    }

    /// Clear transient state and reset held-key latches. Called on fail-safe
    /// recovery, teardown, disconnect, and reconnect.
    pub(super) fn clear(&mut self) -> bool {
        let was_active = self.active;
        self.active = false;
        self.notice = None;
        self.local.reset();
        was_active
    }

    /// Filter a local physical batch and report an explicit toggle request.
    /// The toggle is consumed so it does not reach the foreground game/app.
    pub(super) fn filter_local(&mut self, events: &mut Vec<InputEvent>) -> bool {
        let mut triggered = false;
        let mut write = 0usize;
        for read in 0..events.len() {
            let event = events[read];
            let (consume, trigger) = self.local.observe(&event, &self.shortcut);
            triggered |= trigger;
            if !consume {
                events[write] = event;
                write += 1;
            }
        }
        events.truncate(write);
        triggered
    }

    /// Observe a local monitor event without touching the Input batch path.
    pub(super) fn observe_local_monitor(&mut self, event: &InputEvent) -> bool {
        self.local.observe(event, &self.shortcut).1
    }
}

fn publish_status(runtime: &Runtime) {
    if let Ok(mut status) = runtime.shared_status.lock() {
        status.edge_suppressed = runtime.edge_state.suppress.active();
        status.edge_suppress_shortcut = runtime.settings.effective_edge_suppress_shortcut();
        status.edge_suppress_notice = runtime.edge_state.suppress.notice(Instant::now());
    }
    runtime.shared_status.mark_dirty();
}

/// Set the explicit transient state on this node. `remote` is true when the
/// toggle arrived from explicit remote input on a target node; it is used only
/// for the short hint and never changes the safety semantics.
pub(super) fn set_explicit(runtime: &mut Runtime, active: bool, remote: bool) -> bool {
    let now = Instant::now();
    let changed = runtime.edge_state.suppress.set(active, now, remote, true);
    if active {
        runtime.cancel_pending_edge();
    }
    runtime.edge_state.clear_transient_input();
    publish_status(runtime);
    tracing::info!(
        target: "limina_node::runtime",
        active,
        remote,
        changed,
        "edge-switching suppression changed"
    );
    changed
}

pub(super) fn filter_local_events(runtime: &mut Runtime, events: &mut Vec<InputEvent>) -> bool {
    runtime.edge_state.suppress.filter_local(events)
}

/// Send an explicit toggle request to the connected peer currently receiving
/// this node's physical input. The local shortcut is detected from the
/// physical monitor, so the remote peer's own shortcut configuration does not
/// have to match and older/headless targets still honor the user's hotkey.
pub(super) async fn toggle_remote_target(runtime: &mut Runtime) -> bool {
    let Some(target) = runtime.outbound_active().map(|lease| lease.target) else {
        return false;
    };
    if !runtime.network.connected.contains(&target) {
        return false;
    }
    runtime
        .mesh
        .send(
            target,
            MeshMessage::ToggleEdgeSuppress {
                target: hex(&target.0),
            },
        )
        .await;
    true
}

pub(super) fn toggle_local(runtime: &mut Runtime, remote: bool) -> bool {
    let active = !runtime.edge_state.suppress.active();
    set_explicit(runtime, active, remote)
}

/// Fail-safe clear: edge switching is never left suppressed after a disconnect,
/// watchdog recovery, session block, sleep/lock, reconnect, or emergency.
pub(super) fn clear(runtime: &mut Runtime) {
    let was_active = runtime.edge_state.suppress.clear();
    runtime.edge_state.clear_transient_input();
    if was_active {
        tracing::info!(
            target: "limina_node::runtime",
            "edge-switching suppression cleared by fail-safe recovery"
        );
    }
    publish_status(runtime);
}

/// Parse and validate the configured suppress shortcut. Single unsafe keys are
/// rejected; the cross-role conflict checks live in settings application.
pub(super) fn parse_shortcut_setting(settings: &LocalSettings) -> Result<Shortcut, String> {
    let text = settings.effective_edge_suppress_shortcut();
    let shortcut =
        parse_shortcut(&text).map_err(|err| format!("edge suppress shortcut is invalid: {err}"))?;
    if shortcut.keys.len() == 1 && !is_safe_single_key(&shortcut) {
        return Err(
            "single-key edge suppress shortcut must be a function key or system key; use a modifier combination otherwise"
                .to_owned(),
        );
    }
    Ok(shortcut)
}

#[cfg(test)]
mod tests {
    use super::LocalToggle;
    use limina_input::shortcuts::parse_shortcut;
    use limina_proto::InputEvent;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent {
            kind: 1,
            code,
            value,
        }
    }

    #[test]
    fn modifier_only_chord_triggers_in_either_press_order() {
        let shortcut = parse_shortcut("LCtrl+LShift").expect("shortcut");
        for order in [[29u16, 42u16], [42, 29]] {
            let mut local = LocalToggle::default();
            assert_eq!(local.observe(&key(order[0], 1), &shortcut), (false, false));
            assert_eq!(local.observe(&key(order[1], 1), &shortcut), (true, true));
            assert_eq!(local.observe(&key(order[1], 0), &shortcut), (true, false));
            assert_eq!(local.observe(&key(order[0], 0), &shortcut), (false, false));
        }
        let mut local = LocalToggle::default();
        let wrong_side = parse_shortcut("LCtrl+LShift").expect("shortcut");
        assert_eq!(local.observe(&key(97, 1), &wrong_side), (false, false));
        assert_eq!(local.observe(&key(42, 1), &wrong_side), (false, false));
    }

    #[test]
    fn duplicate_held_modifier_does_not_retrigger_toggle() {
        let shortcut = parse_shortcut("Ctrl+Shift+A").expect("shortcut");
        let mut local = LocalToggle::default();
        assert_eq!(local.observe(&key(29, 1), &shortcut), (false, false));
        assert_eq!(
            local.observe(&key(29, 1), &shortcut),
            (false, false),
            "duplicate Ctrl press must be idempotent"
        );
        assert_eq!(local.observe(&key(42, 1), &shortcut), (false, false));
        let first_a = local.observe(&key(30, 1), &shortcut);
        assert_eq!(first_a, (true, true));
        // A duplicated terminal press while held is consumed but never fires again.
        assert_eq!(local.observe(&key(30, 1), &shortcut), (true, false));
        assert_eq!(local.observe(&key(30, 0), &shortcut), (true, false));
        assert_eq!(local.observe(&key(30, 1), &shortcut), (true, true));
    }
}
