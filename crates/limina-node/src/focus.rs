use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use limina_ipc::Status;
use limina_proto::PeerId;

use crate::hex;
use crate::input_state::{InboundLease, OutboundLease, OutboundState};

/// Minimal status-mutation abstraction shared by the binary's debounced
/// StatusFeed and the library's plain Mutex-backed status in tests.
pub trait FocusStatus {
    fn update_focus_status(&self, update: impl FnOnce(&mut Status));
}

impl FocusStatus for Mutex<Status> {
    fn update_focus_status(&self, update: impl FnOnce(&mut Status)) {
        if let Ok(mut status) = self.lock() {
            update(&mut status);
        }
    }
}

pub fn set_focus<S: FocusStatus + ?Sized>(
    status: &Arc<S>,
    focus: PeerId,
    generation: u64,
    self_id: PeerId,
    persist: &Path,
) {
    status.update_focus_status(|status| {
        status.epoch = generation as u32;
        status.peer = (focus != self_id).then(|| hex(&focus.0));
        status.mode = focus_mode(focus, self_id);
    });
    // Persist outside the async main loop. A synchronous disk write here
    // delayed focus/input processing on the handoff path.
    persist_focus(persist.to_path_buf(), generation);
}

/// The user-visible label of the compatibility focus projection.
pub fn focus_mode(owner: PeerId, local: PeerId) -> String {
    if owner == local {
        "Focus: self".to_owned()
    } else {
        format!("Focus: {}", &hex(&owner.0)[..8])
    }
}

/// Compatibility focus projection derived from the per-target leases. The
/// owner is the active outbound target; an inbound lease never changes local
/// ownership. `epoch` is the outbound lease epoch, falling back to the local
/// generation while no outbound is active. This projection is for status and
/// UI only; input routing is decided by the leases themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusProjection {
    pub owner: PeerId,
    pub epoch: u64,
    pub outbound: Option<PeerId>,
    pub inbound: Option<PeerId>,
}

impl FocusProjection {
    pub fn is_local(self, local: PeerId) -> bool {
        self.owner == local
    }
}

pub fn project_focus(
    local: PeerId,
    generation: u64,
    outbound: Option<OutboundLease>,
    inbound: Option<InboundLease>,
) -> FocusProjection {
    let inbound = inbound.map(|lease| lease.source);
    match outbound.filter(|lease| lease.state == OutboundState::Active) {
        Some(lease) => FocusProjection {
            owner: lease.target,
            epoch: lease.epoch,
            outbound: Some(lease.target),
            inbound,
        },
        None => FocusProjection {
            owner: local,
            epoch: generation,
            outbound: None,
            inbound,
        },
    }
}

fn persist_focus(path: PathBuf, generation: u64) {
    static PERSIST: std::sync::OnceLock<std::sync::mpsc::Sender<(PathBuf, u64)>> =
        std::sync::OnceLock::new();
    let tx = PERSIST.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, u64)>();
        let _ = std::thread::Builder::new()
            .name("limina-focus-persist".to_owned())
            .spawn(move || {
                while let Ok((path, generation)) = rx.recv() {
                    let _ = fs::write(path, generation.to_string());
                }
            });
        tx
    });
    let _ = tx.send((path, generation));
}

/// A fresh claim must outrun a peer whose wall clock is ahead. The generation
/// is only a logical ordering token; the margin is deliberately large enough
/// for normal NTP skew.
pub const FOCUS_TAKEOVER_MARGIN_MS: u64 = 600_000;

pub fn takeover_generation(current: u64) -> u64 {
    next_generation(current.saturating_add(FOCUS_TAKEOVER_MARGIN_MS))
}

pub fn next_generation(current: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    current.max(now).saturating_add(1)
}

#[cfg(test)]
mod projection_tests {
    use super::{focus_mode, project_focus};
    use crate::input_state::{InboundLease, OutboundLease, OutboundState};
    use limina_proto::PeerId;

    #[test]
    fn projection_prefers_the_active_outbound_lease() {
        let local = PeerId([1; 16]);
        let target = PeerId([2; 16]);
        let source = PeerId([3; 16]);
        let inbound = InboundLease {
            source,
            epoch: 4,
            expires_at_ms: 10,
        };
        let provisional = project_focus(
            local,
            9,
            Some(OutboundLease {
                target,
                epoch: 9,
                state: OutboundState::Provisional,
                expires_at_ms: 10,
            }),
            Some(inbound),
        );
        assert_eq!(provisional.owner, local);
        assert_eq!(provisional.epoch, 9);
        assert_eq!(provisional.inbound, Some(source));

        let active = project_focus(
            local,
            9,
            Some(OutboundLease {
                target,
                epoch: 11,
                state: OutboundState::Active,
                expires_at_ms: 10,
            }),
            None,
        );
        assert_eq!(active.owner, target);
        assert_eq!(active.epoch, 11);
        assert_eq!(active.outbound, Some(target));
        assert!(!active.is_local(local));
        assert_eq!(focus_mode(target, local), "Focus: 02020202");
    }
}
