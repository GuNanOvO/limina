//! Pure runtime helpers kept outside the runtime event-loop module tree.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use limina_input::HeldInput;
use limina_input::shortcuts::{Shortcut, ShortcutFilter};
use limina_ipc::{Reply, ReplyCode};
use limina_layout::{Layout, SeamEnd, SeamKey};
use limina_mesh::{CalibrationCloseAction, CalibrationSessionId, LeaseExit, MeshMessage};
use limina_node::emergency::{EmergencyOutcome, EmergencyRouter};
use limina_node::hex;
use limina_node::input_state::{
    NetworkPresence, OutboundLease, PlatformSession, PointerLeasePolicy,
};
use limina_proto::{ActionHotkeyBinding, HotkeyAction, InputEvent, OutputAnnounce, PeerId, Side};
use tokio::sync::oneshot;

use crate::action_hotkeys::{ActionHotkeyDetector, configured_side_buttons};
use crate::helper_bridge::{HelperCommand, HelperHandle, release_all_ordered, send_helper};

pub(crate) fn mesh_message_allowed(
    active: Option<&str>,
    network: &str,
    connected: bool,
    message: &MeshMessage,
) -> bool {
    active == Some(network)
        && (connected
            || matches!(
                message,
                MeshMessage::NetworkSnapshot { .. }
                    | MeshMessage::NetworkMemberLeft { .. }
                    | MeshMessage::NetworkClosed { .. }
            ))
}

pub(crate) fn emergency_gesture_pending(router: Option<&EmergencyRouter>, now: Instant) -> bool {
    router.is_some_and(|router| router.in_progress(now))
}

pub(crate) struct EmergencyFrame {
    pub(crate) consumed: bool,
    pub(crate) reclaimed: bool,
}

/// Feed one physical input frame to the emergency router and report whether
/// any event was consumed or the gesture reclaimed local focus.
pub(crate) fn observe_emergency_frame(
    router: Option<&mut EmergencyRouter>,
    events: &[InputEvent],
    now: Instant,
    presence: NetworkPresence,
    session: PlatformSession,
    lease_active: bool,
) -> EmergencyFrame {
    let mut frame = EmergencyFrame {
        consumed: false,
        reclaimed: false,
    };
    let Some(router) = router else {
        return frame;
    };
    for event in events {
        frame.consumed |= router.consumes(event);
        if router.observe(*event, now, presence, session, false, lease_active)
            == EmergencyOutcome::Reclaimed
        {
            frame.reclaimed = true;
            break;
        }
    }
    frame
}

pub(crate) async fn send_sas_after_release(
    helper: &Option<HelperHandle>,
    send: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if !release_all_ordered(helper).await {
        return Err(std::io::Error::other(
            "helper did not confirm ReleaseAll before SendSAS",
        ));
    }
    send()
}

pub(crate) fn filter_action_hotkeys(
    detector: &mut ActionHotkeyDetector,
    events: &mut Vec<InputEvent>,
    emergency_pending: bool,
) -> Vec<HotkeyAction> {
    if emergency_pending {
        detector.reset();
        Vec::new()
    } else {
        detector.filter_events(events)
    }
}

pub(crate) fn observe_action_hotkey(
    detector: &mut ActionHotkeyDetector,
    event: &InputEvent,
    emergency_pending: bool,
) -> Option<HotkeyAction> {
    if emergency_pending {
        detector.reset();
        None
    } else {
        detector.observe(event).action
    }
}

pub(crate) fn reject_game_mode_edge(reply: oneshot::Sender<Reply>) {
    let _ = reply.send(Reply::coded(
        ReplyCode::EdgeSuppressed,
        "relative pointer mode suppresses edge returns",
    ));
}

pub(crate) async fn sync_action_side_buttons(
    helper: &Option<HelperHandle>,
    bindings: &[ActionHotkeyBinding],
) {
    let side_buttons = configured_side_buttons(bindings);
    let _ = send_helper(
        helper,
        HelperCommand::SetActionSideButtons {
            mouse_back: side_buttons.mouse_back,
            mouse_forward: side_buttons.mouse_forward,
        },
    )
    .await;
}

pub(crate) fn reciprocal_claim_cancels_outbound(
    lease: Option<OutboundLease>,
    peer: PeerId,
    local: PeerId,
    now_ms: u64,
) -> bool {
    lease.is_some_and(|lease| {
        lease.is_expired(now_ms)
            || (!lease.is_expired(now_ms) && lease.target == peer && peer.0 < local.0)
    })
}

pub(crate) fn policy_suppression_started(
    old: Option<PointerLeasePolicy>,
    new: PointerLeasePolicy,
) -> bool {
    !old.is_some_and(PointerLeasePolicy::suppress_edges) && new.suppress_edges()
}

pub(crate) fn lease_release_message(target: PeerId, source: PeerId, epoch: u64) -> MeshMessage {
    MeshMessage::LeaseRelease {
        target: hex(&target.0),
        source: hex(&source.0),
        epoch,
    }
}

pub(crate) fn lease_return_message(
    target: PeerId,
    source: PeerId,
    epoch: u64,
    exit: LeaseExit,
) -> MeshMessage {
    MeshMessage::LeaseReturn {
        target: hex(&target.0),
        source: hex(&source.0),
        epoch,
        side: exit.side,
        along: exit.along.min(1000),
        global_x: exit.global_x,
        global_y: exit.global_y,
    }
}

pub(crate) fn valid_outputs(outputs: &[OutputAnnounce]) -> bool {
    outputs.len() <= 16
        && outputs.iter().all(|output| {
            output.width > 0
                && output.height > 0
                && output.width <= 32_000
                && output.height <= 32_000
                && output.x.unsigned_abs() <= 1_000_000
                && output.y.unsigned_abs() <= 1_000_000
        })
        && {
            let mut ids: Vec<u16> = outputs.iter().map(|output| output.id).collect();
            ids.sort_unstable();
            ids.dedup();
            ids.len() == outputs.len()
        }
}

pub(crate) fn pure_pointer_batch(events: &[InputEvent]) -> bool {
    !events.is_empty()
        && events
            .iter()
            .all(|event| event.kind == 0 || (event.kind == 2 && matches!(event.code, 0 | 1)))
}

pub(crate) fn parse_calibration_action(action: &str) -> Option<CalibrationCloseAction> {
    match action {
        "save" => Some(CalibrationCloseAction::Save),
        "reset" => Some(CalibrationCloseAction::Reset),
        "cancel" => Some(CalibrationCloseAction::Cancel),
        _ => None,
    }
}

pub(crate) fn calibration_session_order(id: &CalibrationSessionId) -> (u64, u64, [u8; 16]) {
    (id.boot, id.counter, id.opened_by.0)
}

pub(crate) fn calibration_seam_sort_key(seam: &SeamKey) -> (u128, u16, u8, u128, u16, u8) {
    let end_key = |end: SeamEnd| {
        (
            u128::from_be_bytes(end.peer.0),
            end.output,
            match end.side {
                Side::Left => 0,
                Side::Right => 1,
                Side::Top => 2,
                Side::Bottom => 3,
            },
        )
    };
    let first = end_key(seam.first);
    let second = end_key(seam.second);
    (first.0, first.1, first.2, second.0, second.1, second.2)
}

pub(crate) fn pointer_only_events(events: &[InputEvent]) -> bool {
    const REL_X: u16 = 0;
    const REL_Y: u16 = 1;
    !events.is_empty()
        && events.iter().all(|event| {
            event.kind == 0 || (event.kind == 2 && matches!(event.code, REL_X | REL_Y))
        })
}

/// Lowercase hexadecimal lookup key for a peer id without allocating.
pub(crate) fn peer_scale_key<'a>(peer: &[u8; 16], buffer: &'a mut [u8; 32]) -> &'a str {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (index, byte) in peer.iter().enumerate() {
        buffer[index * 2] = HEX[usize::from(byte >> 4)];
        buffer[index * 2 + 1] = HEX[usize::from(byte & 0x0f)];
    }
    std::str::from_utf8(&buffer[..]).unwrap_or("")
}

pub(crate) fn apply_peer_scroll_patch(
    settings: &mut limina_config::LocalSettings,
    patch: &limina_ipc::SettingsPatch,
) -> Result<(), String> {
    settings.peer_scroll_scales = settings
        .peer_scroll_scales
        .iter()
        .map(|(peer, milli)| (peer.to_ascii_lowercase(), *milli))
        .collect();
    settings.peer_natural_scroll = settings
        .peer_natural_scroll
        .iter()
        .map(|(peer, invert)| (peer.to_ascii_lowercase(), *invert))
        .collect();
    if let Some(scales) = patch.peer_scroll_scales.as_ref() {
        settings.peer_scroll_scales.clear();
        for (peer, milli) in scales {
            if peer.len() != 32 || !peer.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("peer scroll scale keys must be peer ids".to_owned());
            }
            if !(200..=5000).contains(milli) {
                return Err("peer scroll scale must be between 0.2 and 5.0".to_owned());
            }
            settings
                .peer_scroll_scales
                .insert(peer.to_ascii_lowercase(), *milli);
        }
    }
    if let Some(natural) = patch.peer_natural_scroll.as_ref() {
        settings.peer_natural_scroll.clear();
        for (peer, invert) in natural {
            if peer.len() != 32 || !peer.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("peer natural scroll keys must be peer ids".to_owned());
            }
            settings
                .peer_natural_scroll
                .insert(peer.to_ascii_lowercase(), *invert);
        }
    }
    Ok(())
}

const SAS_LEFT_CTRL: u16 = 29;
const SAS_RIGHT_CTRL: u16 = 97;
const SAS_LEFT_ALT: u16 = 56;
const SAS_RIGHT_ALT: u16 = 100;
const SAS_DELETE: u16 = 111;
pub(crate) const LOCK_LEFT_SUPER: u16 = 125;
pub(crate) const LOCK_RIGHT_SUPER: u16 = 126;
pub(crate) const LOCK_KEY_L: u16 = 38;

pub(crate) fn lock_chord_held(held: &HeldInput) -> bool {
    (held.contains_key(LOCK_LEFT_SUPER) || held.contains_key(LOCK_RIGHT_SUPER))
        && held.contains_key(LOCK_KEY_L)
}

/// Detect the first physical `Win+L` press in a filtered inbound batch.
/// Auto-repeat (`value == 2`) and a held L never re-trigger.
pub(crate) fn lock_chord_trigger(held: Option<&HeldInput>, events: &[InputEvent]) -> bool {
    let mut left = held.is_some_and(|held| held.contains_key(LOCK_LEFT_SUPER));
    let mut right = held.is_some_and(|held| held.contains_key(LOCK_RIGHT_SUPER));
    let mut l_held = held.is_some_and(|held| held.contains_key(LOCK_KEY_L));
    for event in events {
        if event.kind != 1 {
            continue;
        }
        let down = event.value != 0;
        match event.code {
            LOCK_LEFT_SUPER => left = down,
            LOCK_RIGHT_SUPER => right = down,
            LOCK_KEY_L => {
                if down && event.value == 1 && (left || right) && !l_held {
                    return true;
                }
                l_held = down;
            }
            _ => {}
        }
    }
    false
}

/// Per-source dedup for the remote lock action. Mirrors `sas_armed`: the
/// chord must be released before another trigger can fire. A complete tap
/// delivered in one batch has `triggered == true` while `chord_held == false`;
/// the trigger takes precedence so the lock is not discarded.
pub(crate) fn remote_lock_should_send(
    target_is_windows: bool,
    session_locked: bool,
    lock_armed: &mut std::collections::HashSet<PeerId>,
    source: PeerId,
    triggered: bool,
    chord_held: bool,
) -> bool {
    if triggered && target_is_windows && !session_locked {
        return lock_armed.insert(source);
    }
    if !chord_held {
        lock_armed.remove(&source);
    }
    false
}

pub(crate) fn sas_chord_held(keys: impl Iterator<Item = u16>) -> bool {
    let (mut ctrl, mut alt, mut delete) = (false, false, false);
    for key in keys {
        match key {
            SAS_LEFT_CTRL | SAS_RIGHT_CTRL => ctrl = true,
            SAS_LEFT_ALT | SAS_RIGHT_ALT => alt = true,
            SAS_DELETE => delete = true,
            _ => {}
        }
    }
    ctrl && alt && delete
}

pub(crate) fn local_outputs(layout: &Arc<Mutex<Layout>>) -> (u64, Vec<OutputAnnounce>) {
    let graph = crate::pairing::lock_recover(layout);
    (graph.revision(), graph.outputs().to_vec())
}

pub(crate) fn parse_peer(text: &str) -> Option<PeerId> {
    limina_proto::parse_peer_id_hex(text)
}

pub(crate) fn in_corner_deadzone(along: u16, extent: i32, deadzone_px: u16) -> bool {
    if deadzone_px == 0 || extent <= 0 {
        return false;
    }
    let threshold = ((u32::from(deadzone_px) * 1000).div_ceil(extent as u32)).min(500) as u16;
    along < threshold || along > 1000u16.saturating_sub(threshold)
}

/// A return-edge warp needs a parseable target exit side and a normalized
/// position. Bare, manual, teardown, or malformed releases carry no exit.
pub(crate) fn validated_return_warp_side(side: &str, along: u16) -> Option<Side> {
    if along > 1000 {
        return None;
    }
    Side::parse(side)
}

#[derive(Debug)]
pub(crate) struct InboundShortcutFilter {
    rules: Vec<Shortcut>,
    per_source: HashMap<PeerId, ShortcutFilter>,
}

impl InboundShortcutFilter {
    pub(crate) fn new(rules: Vec<Shortcut>) -> Self {
        Self {
            rules,
            per_source: HashMap::new(),
        }
    }

    pub(crate) fn set_rules(&mut self, rules: Vec<Shortcut>) {
        self.rules = rules.clone();
        for filter in self.per_source.values_mut() {
            filter.set_rules(rules.clone());
        }
    }

    pub(crate) fn reset(&mut self) {
        self.per_source.clear();
    }

    pub(crate) fn remove(&mut self, source: PeerId) {
        self.per_source.remove(&source);
    }

    pub(crate) fn filter(&mut self, source: PeerId, events: &[InputEvent]) -> Vec<InputEvent> {
        if !self.per_source.contains_key(&source) {
            let filter = ShortcutFilter::new(self.rules.clone());
            self.per_source.insert(source, filter);
        }
        self.per_source
            .get_mut(&source)
            .expect("inbound filter inserted")
            .filter(events)
    }
}
