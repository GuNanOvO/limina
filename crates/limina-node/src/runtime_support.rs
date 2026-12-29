//! Pure runtime helpers kept outside the runtime event-loop module tree.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use limina_input::HeldInput;
use limina_input::shortcuts::{Shortcut, ShortcutFilter};
use limina_layout::Layout;
use limina_proto::{InputEvent, OutputAnnounce, PeerId, Side};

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
