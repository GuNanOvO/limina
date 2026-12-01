//! Multi-peer controller ownership state.
//! This is the pure state layer that a daemon consumes: links are added by
//! connection supervisors, local edge hints begin handoffs, and exactly one
//! peer may own the input slot. No device or network I/O lives here.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use limina_core::{ArbiterError, FocusArbiter, LockState, SessionState, StateError};
use limina_layout::Layout;
use limina_proto::{PeerId, Side};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkMode {
    Idle,
    HandoffOut,
    Held,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeError {
    UnknownPeer(PeerId),
    Arbiter(ArbiterError),
    State(StateError),
    NoEdge,
}

#[derive(Debug)]
struct Link {
    state: SessionState,
    seq: Option<u32>,
}

pub struct ControllerRuntime {
    links: HashMap<PeerId, Link>,
    arbiter: FocusArbiter,
    layout: Layout,
}

impl ControllerRuntime {
    pub fn new(layout: Layout) -> Self {
        Self {
            links: HashMap::new(),
            arbiter: FocusArbiter::new(),
            layout,
        }
    }

    pub fn add_link(&mut self, peer: PeerId) {
        self.links.entry(peer).or_insert_with(|| Link {
            state: SessionState::new(limina_proto::Role::Controlling),
            seq: None,
        });
    }

    pub fn remove_link(&mut self, peer: PeerId) {
        if self.arbiter.owner() == Some(peer)
            || self.arbiter.pending().is_some_and(|p| p.peer == peer)
        {
            self.arbiter.force_release();
        }
        self.links.remove(&peer);
    }

    pub fn set_lock(&mut self, lock: LockState) {
        for link in self.links.values_mut() {
            link.state.observe_lock(lock);
        }
        if !matches!(lock, LockState::Unlocked) {
            self.arbiter.force_release();
        }
    }

    pub fn enable(&mut self) -> Result<(), RuntimeError> {
        for link in self.links.values_mut() {
            link.state.enable().map_err(RuntimeError::State)?;
        }
        Ok(())
    }

    pub fn begin_edge(
        &mut self,
        peer: PeerId,
        output: u16,
        side: Side,
        seq: u32,
    ) -> Result<(), RuntimeError> {
        let link = self
            .links
            .get_mut(&peer)
            .ok_or(RuntimeError::UnknownPeer(peer))?;
        if self.layout.resolve(output, side) != Some((peer, output)) {
            return Err(RuntimeError::NoEdge);
        }
        self.arbiter
            .begin(peer, seq)
            .map_err(RuntimeError::Arbiter)?;
        link.state
            .begin_handoff(peer, seq)
            .map_err(RuntimeError::State)?;
        link.seq = Some(seq);
        Ok(())
    }

    pub fn grant(&mut self, peer: PeerId, applied_seq: u32) -> Result<(), RuntimeError> {
        let link = self
            .links
            .get_mut(&peer)
            .ok_or(RuntimeError::UnknownPeer(peer))?;
        self.arbiter
            .grant(peer, applied_seq)
            .map_err(RuntimeError::Arbiter)?;
        link.state
            .grant(peer, 1, applied_seq)
            .map_err(RuntimeError::State)?;
        link.seq = None;
        Ok(())
    }

    pub fn release(&mut self, peer: PeerId) -> Result<(), RuntimeError> {
        let link = self
            .links
            .get_mut(&peer)
            .ok_or(RuntimeError::UnknownPeer(peer))?;
        self.arbiter.release(peer).map_err(RuntimeError::Arbiter)?;
        link.state.release(limina_core::LeaveReason::UserRelease);
        link.seq = None;
        Ok(())
    }

    pub fn owner(&self) -> Option<PeerId> {
        self.arbiter.owner()
    }

    pub fn pending(&self) -> Option<PeerId> {
        self.arbiter.pending().map(|pending| pending.peer)
    }

    pub fn mode(&self, peer: PeerId) -> Option<LinkMode> {
        self.links.get(&peer).map(|link| match link.state.mode() {
            limina_core::Mode::HandoffOut => LinkMode::HandoffOut,
            limina_core::Mode::Held => LinkMode::Held,
            _ => LinkMode::Idle,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_layout::Layout;
    use limina_proto::{LayoutAnnounce, LayoutEdge, OutputAnnounce};

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn layout() -> Layout {
        let mut layout = Layout::new();
        layout
            .apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![OutputAnnounce {
                    id: 0,
                    width: 1920,
                    height: 1080,
                    scale_milli: 1000,
                    seat: "seat0".to_owned(),
                }],
                edges: vec![
                    LayoutEdge {
                        from_output: 0,
                        side: Side::Right,
                        to_peer: peer(2),
                        to_output: 0,
                    },
                    LayoutEdge {
                        from_output: 0,
                        side: Side::Left,
                        to_peer: peer(3),
                        to_output: 0,
                    },
                ],
            })
            .expect("layout");
        layout
    }

    #[test]
    fn first_edge_is_the_only_owner() {
        let mut runtime = ControllerRuntime::new(layout());
        runtime.add_link(peer(2));
        runtime.add_link(peer(3));
        runtime.set_lock(LockState::Unlocked);
        runtime.enable().expect("enable");
        runtime
            .begin_edge(peer(2), 0, Side::Right, 7)
            .expect("edge");
        assert_eq!(runtime.pending(), Some(peer(2)));
        assert_eq!(
            runtime.begin_edge(peer(3), 0, Side::Left, 8),
            Err(RuntimeError::Arbiter(ArbiterError::Busy))
        );
        runtime.grant(peer(2), 7).expect("grant");
        assert_eq!(runtime.owner(), Some(peer(2)));
        assert_eq!(runtime.mode(peer(2)), Some(LinkMode::Held));
        assert_eq!(
            runtime.begin_edge(peer(3), 0, Side::Left, 8),
            Err(RuntimeError::Arbiter(ArbiterError::Busy))
        );
        runtime.release(peer(2)).expect("release");
        runtime
            .begin_edge(peer(3), 0, Side::Left, 9)
            .expect("next edge");
    }
}
