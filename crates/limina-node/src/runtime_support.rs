//! Pure runtime helpers kept outside the runtime event-loop module tree.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
