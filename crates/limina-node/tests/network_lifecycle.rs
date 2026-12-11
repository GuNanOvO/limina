//! Network lifecycle semantics: away, leave, close, and reconnect.
//! The daemon keeps the authoritative state; this model pins the user-visible
//! contract without booting two machines.

use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Presence {
    Active,
    Away,
    #[default]
    Left,
    Closed,
}

#[derive(Debug, Default)]
struct Lifecycle {
    active: Option<String>,
    away: Option<String>,
    presence: Presence,
    members: BTreeSet<String>,
    focus_local: bool,
    capture_on: bool,
    epoch: u32,
}

impl Lifecycle {
    fn create(&mut self, id: &str) {
        self.active = Some(id.to_owned());
        self.members.insert(id.to_owned());
        self.presence = Presence::Active;
        self.focus_local = true;
        self.epoch += 1;
    }

    fn switch(&mut self, id: &str) {
        if self.active.as_deref() == Some(id) {
            return;
        }
        if let Some(old) = self.active.take() {
            self.away = Some(old);
        }
        self.active = Some(id.to_owned());
        self.members.insert(id.to_owned());
        self.presence = Presence::Active;
        self.focus_local = true;
        self.epoch += 1;
    }

    fn away(&mut self) {
        assert_eq!(self.presence, Presence::Active);
        self.presence = Presence::Away;
        self.focus_local = true;
    }

    fn resume(&mut self) {
        assert_eq!(self.presence, Presence::Away);
        self.presence = Presence::Active;
        self.epoch += 1;
    }

    fn leave(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        self.members.remove(&active);
        self.away = None;
        self.presence = Presence::Left;
        self.focus_local = true;
    }

    fn close(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        self.members.remove(&active);
        self.away = None;
        self.presence = Presence::Closed;
        self.focus_local = true;
    }

    fn reconnect(&mut self) {
        // Reconnect refreshes the transport only. It must not manufacture a
        // focus or capture transition.
    }

    fn inbound_allowed(&self) -> bool {
        self.presence == Presence::Active
    }
}

#[test]
fn away_keeps_membership_and_capture_intent() {
    let mut network = Lifecycle::default();
    network.create("home");
    network.capture_on = true;
    let members = network.members.clone();

    network.away();
    assert_eq!(network.presence, Presence::Away);
    assert_eq!(network.active.as_deref(), Some("home"));
    assert_eq!(network.members, members, "away must not drop membership");
    assert!(network.focus_local);
    assert!(network.capture_on, "away must not rewrite capture intent");
    assert!(!network.inbound_allowed());

    network.resume();
    assert_eq!(network.presence, Presence::Active);
    assert_eq!(network.active.as_deref(), Some("home"));
    assert_eq!(network.members, members, "resume must not re-pair");
    assert!(network.inbound_allowed());
}

#[test]
fn switching_networks_parks_the_previous_one_as_away() {
    let mut network = Lifecycle::default();
    network.create("home");
    network.switch("office");
    assert_eq!(network.active.as_deref(), Some("office"));
    assert_eq!(network.away.as_deref(), Some("home"));
    assert_eq!(network.members.len(), 2);

    network.switch("home");
    assert_eq!(network.active.as_deref(), Some("home"));
    assert_eq!(network.away.as_deref(), Some("office"));
    assert_eq!(
        network.members.len(),
        2,
        "switching never deletes memberships"
    );
}

#[test]
fn leave_drops_membership_and_requires_pairing_again() {
    let mut network = Lifecycle::default();
    network.create("home");
    network.leave();
    assert_eq!(network.presence, Presence::Left);
    assert!(network.active.is_none());
    assert!(network.members.is_empty());
}

#[test]
fn close_marks_network_terminal() {
    let mut network = Lifecycle::default();
    network.create("home");
    network.close();
    assert_eq!(network.presence, Presence::Closed);
    assert!(network.active.is_none());
    assert!(network.members.is_empty());
}

#[test]
fn reconnect_preserves_focus_and_capture_state() {
    let mut network = Lifecycle::default();
    network.create("home");
    network.capture_on = true;
    network.focus_local = false;
    let active = network.active.clone();
    let epoch = network.epoch;

    network.reconnect();
    assert_eq!(network.active, active);
    assert_eq!(network.epoch, epoch);
    assert!(network.capture_on);
    assert!(!network.focus_local);
    assert_eq!(network.presence, Presence::Active);
}

// ---------------------------------------------------------------------------
// Two/three-node projection model
// ---------------------------------------------------------------------------

use std::collections::HashMap;

use limina_node::input_state::{CaptureIntent, capture_desired};
use limina_proto::PeerId;

fn peer(n: u8) -> PeerId {
    PeerId([n; 16])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemoteView {
    present: bool,
    away: bool,
    closed: bool,
    reachable: bool,
    epoch: u32,
}

#[derive(Debug)]
struct SceneNode {
    id: PeerId,
    active: Option<String>,
    away: Option<String>,
    presence: Presence,
    memberships: BTreeSet<String>,
    focus: Option<PeerId>,
    capture_intent: CaptureIntent,
    generation: u64,
    membership_epoch: u32,
    views: HashMap<PeerId, RemoteView>,
}

impl SceneNode {
    fn new(id: PeerId) -> Self {
        Self {
            id,
            active: None,
            away: None,
            presence: Presence::Left,
            memberships: BTreeSet::new(),
            focus: None,
            capture_intent: CaptureIntent::Off,
            generation: 0,
            membership_epoch: 0,
            views: HashMap::new(),
        }
    }

    fn local_capture_desired(&self) -> bool {
        capture_desired(self.capture_intent, self.focus.unwrap_or(self.id), self.id)
    }
}

#[derive(Debug, Default)]
struct Scene {
    nodes: HashMap<PeerId, SceneNode>,
}

impl Scene {
    fn join(&mut self, network: &str, ids: &[PeerId]) {
        for id in ids {
            let node = self.nodes.entry(*id).or_insert_with(|| SceneNode::new(*id));
            node.active = Some(network.to_owned());
            node.presence = Presence::Active;
            node.memberships.insert(network.to_owned());
            node.membership_epoch += 1;
        }
        for id in ids {
            for other in ids.iter().filter(|other| *other != id) {
                self.nodes.get_mut(id).expect("node").views.insert(
                    *other,
                    RemoteView {
                        present: true,
                        away: false,
                        closed: false,
                        reachable: true,
                        epoch: 1,
                    },
                );
            }
        }
    }

    fn broadcast_presence(&mut self, from: PeerId, network: &str, away: bool) -> usize {
        let epoch = self.nodes[&from].membership_epoch;
        let mut delivered = 0;
        for (id, node) in &mut self.nodes {
            if *id == from || !node.memberships.contains(network) {
                continue;
            }
            if let Some(view) = node.views.get_mut(&from) {
                view.away = away;
                view.epoch = epoch;
                delivered += 1;
            }
        }
        delivered
    }

    fn away(&mut self, id: PeerId) -> usize {
        let node = self.nodes.get_mut(&id).expect("node");
        assert_eq!(node.presence, Presence::Active);
        let network = node.active.clone().expect("active network");
        node.presence = Presence::Away;
        node.focus = None;
        self.broadcast_presence(id, &network, true)
    }

    fn resume(&mut self, id: PeerId) -> usize {
        let node = self.nodes.get_mut(&id).expect("node");
        assert_eq!(node.presence, Presence::Away);
        let network = node.active.clone().expect("active network");
        node.presence = Presence::Active;
        self.broadcast_presence(id, &network, false)
    }

    fn switch(&mut self, id: PeerId, network: &str) -> usize {
        let old = {
            let node = self.nodes.get_mut(&id).expect("node");
            if node.active.as_deref() == Some(network) {
                return 0;
            }
            let old = node.active.replace(network.to_owned());
            node.away = old.clone();
            node.presence = Presence::Active;
            node.focus = None;
            node.memberships.insert(network.to_owned());
            node.membership_epoch += 1;
            old
        };
        old.as_deref()
            .map_or(0, |old| self.broadcast_presence(id, old, true))
    }

    fn leave(&mut self, id: PeerId) {
        let network = {
            let node = self.nodes.get_mut(&id).expect("node");
            let network = node.active.take().expect("active network");
            node.memberships.remove(&network);
            node.presence = Presence::Left;
            node.focus = None;
            network
        };
        for node in self.nodes.values_mut().filter(|node| node.id != id) {
            node.views.remove(&id);
        }
        let _ = network;
    }

    fn close(&mut self, id: PeerId) {
        let network = {
            let node = self.nodes.get_mut(&id).expect("node");
            let network = node.active.take().expect("active network");
            node.memberships.remove(&network);
            node.presence = Presence::Closed;
            node.focus = None;
            network
        };
        for node in self.nodes.values_mut().filter(|node| node.id != id) {
            if let Some(view) = node.views.get_mut(&id) {
                view.closed = true;
                view.away = true;
            }
        }
        let _ = network;
    }

    fn disconnect(&mut self, id: PeerId) {
        for node in self.nodes.values_mut().filter(|node| node.id != id) {
            if let Some(view) = node.views.get_mut(&id) {
                view.reachable = false;
            }
        }
    }

    fn reconnect(&mut self, id: PeerId) {
        for node in self.nodes.values_mut().filter(|node| node.id != id) {
            if let Some(view) = node.views.get_mut(&id) {
                view.reachable = true;
            }
        }
    }

    fn node(&self, id: PeerId) -> &SceneNode {
        self.nodes.get(&id).expect("node")
    }

    fn node_mut(&mut self, id: PeerId) -> &mut SceneNode {
        self.nodes.get_mut(&id).expect("node")
    }

    fn view(&self, observer: PeerId, subject: PeerId) -> RemoteView {
        self.node(observer).views[&subject]
    }
}

#[test]
fn two_node_away_broadcast_updates_peer_view_and_keeps_membership() {
    let (a, b) = (peer(1), peer(2));
    let mut scene = Scene::default();
    scene.join("home", &[a, b]);

    assert_eq!(scene.away(a), 1);
    assert!(scene.view(b, a).away);
    assert_eq!(scene.view(b, a).epoch, scene.node(a).membership_epoch);
    assert!(scene.node(a).memberships.contains("home"));
    assert!(scene.node(b).memberships.contains("home"));
    assert_eq!(scene.node(a).presence, Presence::Away);

    assert_eq!(scene.resume(a), 1);
    assert!(!scene.view(b, a).away);
    assert_eq!(scene.node(a).presence, Presence::Active);
}

#[test]
fn three_node_switch_parks_old_network_in_every_peer_view() {
    let (a, b, c) = (peer(1), peer(2), peer(3));
    let mut scene = Scene::default();
    scene.join("home", &[a, b, c]);

    assert_eq!(scene.switch(a, "office"), 2);
    assert_eq!(scene.node(a).active.as_deref(), Some("office"));
    assert_eq!(scene.node(a).away.as_deref(), Some("home"));
    assert!(
        scene.node(a).memberships.contains("home"),
        "switching must retain the old membership"
    );
    assert!(scene.node(a).memberships.contains("office"));
    assert!(scene.view(b, a).away);
    assert!(scene.view(c, a).away);
    assert_eq!(scene.node(b).memberships.len(), 1);
}

#[test]
fn leave_and_close_propagate_to_member_views() {
    let (a, b, c) = (peer(1), peer(2), peer(3));
    let mut scene = Scene::default();
    scene.join("home", &[a, b, c]);

    scene.leave(a);
    assert_eq!(scene.node(a).presence, Presence::Left);
    assert!(scene.node(a).memberships.is_empty());
    assert!(!scene.node(b).views.contains_key(&a));
    assert!(!scene.node(c).views.contains_key(&a));

    scene.close(b);
    assert_eq!(scene.node(b).presence, Presence::Closed);
    assert!(scene.node(b).memberships.is_empty());
    assert!(scene.view(c, b).closed);
    assert!(scene.view(c, b).away);
}

#[test]
fn disconnect_and_reconnect_preserve_focus_capture_and_generation() {
    let (a, b) = (peer(1), peer(2));
    let mut scene = Scene::default();
    scene.join("home", &[a, b]);
    {
        let node = scene.node_mut(a);
        node.focus = Some(b);
        node.capture_intent = CaptureIntent::On;
        node.generation = 7;
    }
    assert!(scene.node(a).local_capture_desired());

    scene.disconnect(b);
    assert!(!scene.view(a, b).reachable);
    assert_eq!(scene.node(a).focus, Some(b));
    assert_eq!(scene.node(a).generation, 7);
    assert!(scene.node(a).local_capture_desired());

    scene.reconnect(b);
    assert!(scene.view(a, b).reachable);
    assert_eq!(scene.node(a).focus, Some(b));
    assert_eq!(scene.node(a).capture_intent, CaptureIntent::On);
    assert_eq!(scene.node(a).generation, 7);
}

#[test]
fn away_resume_does_not_grab_until_focus_moves_to_remote() {
    let (a, b) = (peer(1), peer(2));
    let mut scene = Scene::default();
    scene.join("home", &[a, b]);
    scene.node_mut(a).capture_intent = CaptureIntent::On;

    scene.away(a);
    assert!(!scene.node(a).local_capture_desired());
    scene.resume(a);
    assert!(
        !scene.node(a).local_capture_desired(),
        "resume with local focus must not grab the helper"
    );

    scene.node_mut(a).focus = Some(b);
    assert!(scene.node(a).local_capture_desired());
}
