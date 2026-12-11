use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use limina_ipc::Status;
use limina_mesh::MeshMessage;
use limina_proto::{PeerId, Side};

use crate::hex;

pub fn set_focus(
    status: &Arc<Mutex<Status>>,
    focus: PeerId,
    generation: u64,
    self_id: PeerId,
    persist: &Path,
) {
    if let Ok(mut status) = status.lock() {
        status.epoch = generation as u32;
        status.peer = (focus != self_id).then(|| hex(&focus.0));
        status.mode = if focus == self_id {
            "Focus: self".to_owned()
        } else {
            format!("Focus: {}", &hex(&focus.0)[..8])
        };
    }
    // Persist outside the async main loop. A synchronous disk write here
    // delayed focus/input processing on the handoff path.
    persist_focus(persist.to_path_buf(), generation);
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

pub fn focus_message(
    focus: PeerId,
    generation: u64,
    side: Option<Side>,
    along: u16,
    to_output: u16,
) -> MeshMessage {
    focus_message_with(
        focus, generation, side, along, to_output, 0, 0, false, false,
    )
}

#[allow(clippy::too_many_arguments)] // One privacy-preserving constructor for every Focus variant.
pub fn focus_message_with(
    focus: PeerId,
    generation: u64,
    side: Option<Side>,
    along: u16,
    to_output: u16,
    global_x: i32,
    global_y: i32,
    aligned: bool,
    takeover: bool,
) -> MeshMessage {
    MeshMessage::Focus {
        owner: hex(&focus.0),
        generation,
        side: side.map(|side| match side {
            Side::Left => "left".to_owned(),
            Side::Right => "right".to_owned(),
            Side::Top => "top".to_owned(),
            Side::Bottom => "bottom".to_owned(),
        }),
        along,
        to_output,
        global_x,
        global_y,
        aligned,
        takeover,
    }
}

/// Local focus state at the moment a claim arrives.
#[derive(Debug, Clone, Copy)]
pub struct FocusState {
    pub local: PeerId,
    pub focus: PeerId,
    pub generation: u64,
    pub guarded: bool,
}

/// A claim parsed from an incoming `MeshMessage::Focus`.
#[derive(Debug, Clone, Copy)]
pub struct IncomingFocus {
    pub peer: PeerId,
    pub owner: PeerId,
    pub incoming: u64,
    pub has_side: bool,
    pub takeover: bool,
}

/// Classify an incoming focus claim against the local state.
/// This is the entire adoption policy; the caller supplies the guard window
/// and edge side so the decision stays free of clocks and I/O.
pub fn focus_claim(state: FocusState, incoming: IncomingFocus) -> FocusClaim {
    // The focus owner is the only node whose edge script may originate a
    // handoff. A non-owner can keep reporting a stale edge for a few frames
    // after losing focus; accepting those claims causes a ping-pong loop.
    // A target may still believe it owns a remote focus when the return edge
    // arrives. An edge claim that names this node as the new owner is
    // authoritative regardless of the old local focus bit; otherwise the
    // return crossing is rejected and the two nodes disagree about ownership.
    let direct_edge_claim = incoming.owner == state.local
        && incoming.has_side
        && (state.focus == state.local || incoming.peer == state.focus);
    // A newer remote claim must be able to break a split where both nodes
    // believe they hold focus; only an older claim is stale.
    // A takeover is allowed to bypass the short guard window, but it must
    // not let an old explicit claim overwrite a newer focus generation. That
    // is exactly how a reconnect/retry takeover from the previous owner can
    // split the pair: each side adopts the other's older takeover and neither
    // processes local input.
    let stale_owner_claim = state.focus == state.local
        && incoming.owner != state.local
        && incoming.incoming < state.generation;
    // A handoff from the peer that currently owns focus is authoritative even
    // when clock skew makes its generation look older. Without this, source
    // and target can both believe they are the owner and inputs stop
    // crossing. An explicit takeover bypasses both the stale-owner and guard
    // checks; it is how the operator recovers when both sides disagree.
    let from_current_owner = incoming.peer == state.focus && incoming.has_side;
    FocusClaim {
        takeover: incoming.takeover,
        guarded: state.guarded,
        direct_edge: direct_edge_claim,
        stale_owner_claim,
        from_current_owner,
        incoming: incoming.incoming,
        generation: state.generation,
        owner_before_focus: incoming.owner != state.focus && incoming.owner.0 < state.focus.0,
    }
}

#[derive(Debug)]
pub struct FocusClaim {
    pub takeover: bool,
    pub guarded: bool,
    pub direct_edge: bool,
    pub stale_owner_claim: bool,
    pub from_current_owner: bool,
    pub incoming: u64,
    pub generation: u64,
    pub owner_before_focus: bool,
}

pub fn adopt_focus_claim(claim: FocusClaim) -> bool {
    (claim.takeover || !claim.guarded || claim.direct_edge)
        && !claim.stale_owner_claim
        && (claim.takeover
            || claim.from_current_owner
            || claim.direct_edge
            || claim.incoming > claim.generation
            || (claim.incoming == claim.generation && claim.owner_before_focus))
}

pub fn next_generation(current: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    current.max(now).saturating_add(1)
}

#[cfg(test)]
mod focus_claim_tests {
    use super::{FocusClaim, adopt_focus_claim};

    #[test]
    fn direct_edge_claim_wins_even_when_old_generation_is_equal() {
        assert!(adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: true,
            direct_edge: true,
            stale_owner_claim: false,
            from_current_owner: false,
            incoming: 7,
            generation: 7,
            owner_before_focus: false,
        }));
    }

    #[test]
    fn stale_owner_claim_is_rejected() {
        assert!(!adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: false,
            direct_edge: false,
            stale_owner_claim: true,
            from_current_owner: true,
            incoming: 99,
            generation: 1,
            owner_before_focus: true,
        }));
    }

    #[test]
    fn guard_rejects_non_edge_claim() {
        assert!(!adopt_focus_claim(FocusClaim {
            takeover: false,
            guarded: true,
            direct_edge: false,
            stale_owner_claim: false,
            from_current_owner: true,
            incoming: 99,
            generation: 1,
            owner_before_focus: true,
        }));
    }

    #[test]
    fn takeover_bypasses_guard() {
        assert!(adopt_focus_claim(FocusClaim {
            takeover: true,
            guarded: true,
            direct_edge: false,
            stale_owner_claim: false,
            from_current_owner: false,
            incoming: 1,
            generation: 99,
            owner_before_focus: false,
        }));
    }

    #[test]
    fn stale_takeover_cannot_override_newer_local_focus() {
        use limina_proto::PeerId;
        let local = PeerId([1; 16]);
        let remote = PeerId([2; 16]);
        let claim = super::focus_claim(
            super::FocusState {
                local,
                focus: local,
                generation: 100,
                guarded: false,
            },
            super::IncomingFocus {
                peer: remote,
                owner: remote,
                incoming: 50,
                has_side: false,
                takeover: true,
            },
        );
        assert!(!adopt_focus_claim(claim));
    }
}
