use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use limina_ipc::Status;
use limina_mesh::MeshMessage;
use limina_proto::{PeerId, Side};

use crate::runtime::hex;

pub(crate) fn set_focus(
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
const FOCUS_TAKEOVER_MARGIN_MS: u64 = 600_000;

pub(crate) fn takeover_generation(current: u64) -> u64 {
    next_generation(current.saturating_add(FOCUS_TAKEOVER_MARGIN_MS))
}

pub(crate) fn focus_message(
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
pub(crate) fn focus_message_with(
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

#[derive(Debug)]
pub(crate) struct FocusClaim {
    pub(crate) takeover: bool,
    pub(crate) guarded: bool,
    pub(crate) direct_edge: bool,
    pub(crate) stale_owner_claim: bool,
    pub(crate) from_current_owner: bool,
    pub(crate) incoming: u64,
    pub(crate) generation: u64,
    pub(crate) owner_before_focus: bool,
}

pub(crate) fn adopt_focus_claim(claim: FocusClaim) -> bool {
    (claim.takeover || !claim.guarded || claim.direct_edge)
        && !claim.stale_owner_claim
        && (claim.takeover
            || claim.from_current_owner
            || claim.direct_edge
            || claim.incoming > claim.generation
            || (claim.incoming == claim.generation && claim.owner_before_focus))
}

pub(crate) fn next_generation(current: u64) -> u64 {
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
}
