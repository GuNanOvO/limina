//! Focus handoff state machine: two nodes repeatedly cross an edge.
//! These tests drive the production claim classifier and adoption predicate
//! (`focus_claim` + `adopt_focus_claim`) with real `MeshMessage::Focus`
//! frames. Only the surrounding two-node state is local to the test, so no
//! mesh, clock-sensitive full node, or hardware is involved.

use limina_mesh::MeshMessage;
use limina_node::focus::{
    FOCUS_TAKEOVER_MARGIN_MS, FocusState, IncomingFocus, adopt_focus_claim, focus_claim,
    focus_message_with, next_generation, takeover_generation,
};
use limina_proto::{PeerId, Side};

const A: PeerId = PeerId([0xaa; 16]);
const B: PeerId = PeerId([0xbb; 16]);

fn peer_from_hex(value: &str) -> PeerId {
    assert_eq!(value.len(), 32, "peer id must be 32 hex characters");
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("valid peer hex");
    }
    PeerId(bytes)
}

fn focus_frame(message: &MeshMessage) -> (&str, u64, bool, bool) {
    let MeshMessage::Focus {
        owner,
        generation,
        side,
        takeover,
        ..
    } = message
    else {
        panic!("expected a Focus message");
    };
    (owner, *generation, side.is_some(), *takeover)
}

/// Minimal counterpart of the daemon's focus fields. Every decision goes
/// through the real policy functions; only the mutation of `focus` and
/// `generation` mirrors `Node::on_focus_message`.
struct Node {
    local: PeerId,
    focus: PeerId,
    generation: u64,
    guarded: bool,
}

impl Node {
    fn new(local: PeerId) -> Self {
        Self {
            local,
            focus: local,
            generation: 0,
            guarded: false,
        }
    }

    fn receive(&mut self, from: PeerId, message: &MeshMessage) -> bool {
        let (owner, incoming, has_side, takeover) = focus_frame(message);
        let owner = peer_from_hex(owner);
        let claim = focus_claim(
            FocusState {
                local: self.local,
                focus: self.focus,
                generation: self.generation,
                guarded: self.guarded,
            },
            IncomingFocus {
                peer: from,
                owner,
                incoming,
                has_side,
                takeover,
            },
        );
        if adopt_focus_claim(claim) {
            self.focus = owner;
            self.generation = incoming;
            true
        } else {
            false
        }
    }

    /// The sender-side edge command: claim the target and stamp a generation
    /// newer than any generation either side has seen.
    fn hand_off(&mut self, target: PeerId, side: Side, along: u16) -> MeshMessage {
        self.focus = target;
        self.generation = next_generation(self.generation);
        focus_message_with(
            target,
            self.generation,
            Some(side),
            along,
            0,
            0,
            0,
            false,
            false,
        )
    }

    fn takeover(&mut self, target: PeerId) -> MeshMessage {
        self.focus = target;
        self.generation = takeover_generation(self.generation);
        focus_message_with(target, self.generation, None, 0, 0, 0, 0, false, true)
    }
}

#[test]
fn rapid_alternating_edge_handoffs_stay_monotonic_and_deterministic() {
    let mut a = Node::new(A);
    let mut b = Node::new(B);
    let mut generations = Vec::with_capacity(40);

    for round in 0..40 {
        let (sender, receiver, sender_id, target, side) = if round % 2 == 0 {
            (&mut a, &mut b, A, B, Side::Right)
        } else {
            (&mut b, &mut a, B, A, Side::Left)
        };
        let message = sender.hand_off(target, side, 500);
        let (_, stamped, has_side, takeover) = focus_frame(&message);
        assert!(has_side);
        assert!(!takeover);
        generations.push(stamped);

        assert_eq!(sender.focus, target, "sender must commit before sending");
        assert!(
            receiver.receive(sender_id, &message),
            "round {round} rejected"
        );
        assert_eq!(receiver.focus, target);
        assert_eq!(receiver.generation, stamped);
        assert_eq!(sender.generation, stamped);
    }

    assert!(
        generations.windows(2).all(|pair| pair[1] > pair[0]),
        "generations must be strictly monotonic: {generations:?}"
    );
    // 40 crossings end with B handing focus back to A.
    assert_eq!(a.focus, A);
    assert_eq!(b.focus, A);
    assert_eq!(a.generation, b.generation);
}

#[test]
fn stale_claims_never_move_focus() {
    let mut a = Node::new(A);
    a.generation = next_generation(next_generation(0));
    let settled = a.generation;

    // An older non-edge claim from B while A owns focus is stale.
    let stale = focus_message_with(B, settled - 1, None, 0, 0, 0, 0, false, false);
    assert!(!a.receive(B, &stale));
    assert_eq!(a.focus, A);
    assert_eq!(a.generation, settled);

    // The stale claim is also rejected when it pretends to be an edge claim:
    // B is not the current owner and B is not the claimed target.
    let stale_edge = focus_message_with(B, settled - 1, Some(Side::Left), 0, 0, 0, 0, false, false);
    assert!(!a.receive(B, &stale_edge));
    assert_eq!(a.focus, A);

    // During the post-handoff guard an unsolicited newer claim is ignored.
    a.guarded = true;
    let guarded = focus_message_with(B, settled + 10, None, 0, 0, 0, 0, false, false);
    assert!(!a.receive(B, &guarded));
    assert_eq!(a.focus, A);
    assert_eq!(a.generation, settled);
}

#[test]
fn takeover_breaks_a_split_and_guards_the_new_epoch() {
    let mut a = Node::new(A);
    let mut b = Node::new(B);
    a.generation = next_generation(0);
    a.guarded = true;
    let before = a.generation;
    b.generation = before;

    // B explicitly takes over. A takeover outranks the guard and the stale
    // generation check, which is how a two-owner split is repaired.
    let takeover = b.takeover(B);
    assert!(a.receive(B, &takeover));
    assert_eq!(a.focus, B);
    assert!(a.generation >= before + FOCUS_TAKEOVER_MARGIN_MS);
    assert_eq!(a.generation, b.generation);

    // The return edge is accepted and strictly newer than the takeover.
    let back = b.hand_off(A, Side::Left, 250);
    assert!(a.receive(B, &back));
    assert_eq!(a.focus, A);
    assert!(a.generation > before + FOCUS_TAKEOVER_MARGIN_MS);
    assert_eq!(a.generation, b.generation);

    // Once A owns focus again, an older claim from B cannot re-take it
    // without a fresh takeover.
    let stale = focus_message_with(B, a.generation - 1, None, 0, 0, 0, 0, false, false);
    assert!(!a.receive(B, &stale));
    assert_eq!(a.focus, A);
}

#[test]
fn takeover_generations_outrun_every_prior_epoch() {
    for current in [0, 1, 42, 1_000_000, 1 << 60] {
        let takeover = takeover_generation(current);
        assert!(
            takeover > current,
            "takeover {takeover} must exceed {current}"
        );
        assert!(
            takeover >= current + FOCUS_TAKEOVER_MARGIN_MS,
            "takeover {takeover} must clear the clock-skew margin over {current}"
        );
        assert!(
            next_generation(takeover) > takeover,
            "an edge claim after takeover must be strictly newer"
        );
    }
}
