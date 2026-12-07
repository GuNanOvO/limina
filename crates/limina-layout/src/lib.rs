//! N-machine layout graph and edge resolution.
//! Layout is advisory: it maps a controller-side edge to a peer/output. It
//! never grants focus; the session state machine still owns that decision.

#![forbid(unsafe_code)]

use std::fmt;

use limina_proto::{
    LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyEdge,
    TopologyNode,
};

const MAX_TOPOLOGY_NODES: usize = 64;
const MAX_TOPOLOGY_NAME: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    StaleRevision,
    DuplicateOutput(u16),
    UnknownOutput(u16),
    DuplicateEdge { from_output: u16, side: Side },
    RevisionOverflow,
    TooManyNodes,
    EmptyNodeName,
    NodeNameTooLong,
    DuplicateNode(PeerId),
    UnknownNode(PeerId),
    SelfEdge(PeerId),
    DuplicateSide(PeerId, Side),
    MissingReciprocal(PeerId, Side),
    DuplicateNeighbour(PeerId, PeerId),
    TopologyRevisionOverflow,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for LayoutError {}

/// Parse `FROM:SIDE:PEER_HEX:TO` edge specs used by the CLI and agent.
pub fn parse_edge_specs(raw: &[String]) -> Result<Vec<LayoutEdge>, String> {
    let mut edges = Vec::with_capacity(raw.len());
    for spec in raw {
        let mut fields = spec.split(':');
        let from_output = fields
            .next()
            .ok_or("edge missing from-output")?
            .parse::<u16>()
            .map_err(|_| "invalid from-output")?;
        let side = match fields.next().ok_or("edge missing side")? {
            "left" | "Left" => Side::Left,
            "right" | "Right" => Side::Right,
            "top" | "Top" => Side::Top,
            "bottom" | "Bottom" => Side::Bottom,
            other => return Err(format!("invalid side: {other}")),
        };
        let peer_hex = fields.next().ok_or("edge missing peer")?;
        if peer_hex.len() != 32 {
            return Err("peer id must be 32 hex characters".to_owned());
        }
        let mut peer = [0u8; 16];
        for (index, slot) in peer.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&peer_hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| "invalid peer id")?;
        }
        let to_output = fields
            .next()
            .ok_or("edge missing to-output")?
            .parse::<u16>()
            .map_err(|_| "invalid to-output")?;
        if fields.next().is_some() {
            return Err("too many edge fields".to_owned());
        }
        edges.push(LayoutEdge {
            from_output,
            side,
            to_peer: PeerId(peer),
            to_output,
        });
    }
    Ok(edges)
}

/// Network-wide physical arrangement. Each edge is stored twice (once per
/// endpoint) and validation rejects half-edges, duplicate sides, and multiple
/// links between the same pair of machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    announce: TopologyAnnounce,
}

impl Topology {
    pub fn empty(local: PeerId, name: impl Into<String>) -> Self {
        Self {
            announce: TopologyAnnounce {
                revision: 1,
                author: local,
                nodes: vec![TopologyNode {
                    peer: local,
                    name: sanitize_name(name.into()),
                    x: 0,
                    y: 0,
                }],
                edges: Vec::new(),
                aligned: false,
            },
        }
    }

    pub fn from_announcement(announce: TopologyAnnounce) -> Result<Self, LayoutError> {
        validate_topology(&announce)?;
        Ok(Self { announce })
    }

    pub fn announcement(&self) -> TopologyAnnounce {
        self.announce.clone()
    }

    pub fn set_author(&mut self, author: PeerId) {
        self.announce.author = author;
    }

    pub fn revision(&self) -> u64 {
        self.announce.revision
    }

    pub fn nodes(&self) -> &[TopologyNode] {
        &self.announce.nodes
    }

    pub fn edges(&self) -> &[TopologyEdge] {
        &self.announce.edges
    }

    pub fn contains(&self, peer: PeerId) -> bool {
        self.announce.nodes.iter().any(|node| node.peer == peer)
    }

    pub fn node_name(&self, peer: PeerId) -> Option<&str> {
        self.announce
            .nodes
            .iter()
            .find(|node| node.peer == peer)
            .map(|node| node.name.as_str())
    }

    /// Accept a newer snapshot. Ties on the Lamport revision are broken by
    /// author id, so two concurrent edits cannot oscillate forever.
    pub fn apply(&mut self, announce: TopologyAnnounce) -> Result<(), LayoutError> {
        if announce.revision < self.announce.revision
            || (announce.revision == self.announce.revision
                && announce.author.0 <= self.announce.author.0)
        {
            return Err(LayoutError::StaleRevision);
        }
        validate_topology(&announce)?;
        self.announce = announce;
        Ok(())
    }

    /// Add or update a member. New nodes start unplaced. Returns a new
    /// announcement when the membership actually changed.
    pub fn upsert_node(
        &mut self,
        peer: PeerId,
        name: impl Into<String>,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let name = sanitize_name(name.into());
        if let Some(node) = self
            .announce
            .nodes
            .iter_mut()
            .find(|node| node.peer == peer)
        {
            if node.name == name {
                return Ok(None);
            }
            node.name = name;
        } else {
            if self.announce.nodes.len() >= MAX_TOPOLOGY_NODES {
                return Err(LayoutError::TooManyNodes);
            }
            self.announce.nodes.push(TopologyNode {
                peer,
                name,
                x: 0,
                y: 0,
            });
            self.announce.nodes.sort_by_key(|node| node.peer.0);
        }
        self.bump();
        Ok(Some(self.announcement()))
    }

    pub fn aligned(&self) -> bool {
        self.announce.aligned
    }

    pub fn set_aligned(
        &mut self,
        local: PeerId,
        aligned: bool,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        if self.announce.aligned == aligned {
            return Ok(None);
        }
        self.announce.aligned = aligned;
        self.announce.author = local;
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Move a node in the shared 2D canvas. Positions are advisory display
    /// coordinates until the compositor reports real output geometry.
    pub fn set_position(
        &mut self,
        local: PeerId,
        peer: PeerId,
        x: i32,
        y: i32,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let Some(node) = self
            .announce
            .nodes
            .iter_mut()
            .find(|node| node.peer == peer)
        else {
            return Err(LayoutError::UnknownNode(peer));
        };
        if node.x == x && node.y == y {
            return Ok(None);
        }
        node.x = x;
        node.y = y;
        self.announce.author = local;
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Remove a node and every edge touching it.
    pub fn remove_node(&mut self, peer: PeerId) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let before = self.announce.nodes.len();
        self.announce.nodes.retain(|node| node.peer != peer);
        self.announce
            .edges
            .retain(|edge| edge.from != peer && edge.to != peer);
        if self.announce.nodes.len() == before {
            return Ok(None);
        }
        if self.announce.nodes.is_empty() {
            return Err(LayoutError::UnknownNode(peer));
        }
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Assign one side of `from` to `to`. The reciprocal side and any previous
    /// assignment involving either slot are replaced atomically.
    pub fn set_edge(
        &mut self,
        local: PeerId,
        from: PeerId,
        side: Side,
        to: PeerId,
    ) -> Result<TopologyAnnounce, LayoutError> {
        if from == to {
            return Err(LayoutError::SelfEdge(from));
        }
        if !self.contains(from) || !self.contains(to) {
            return Err(LayoutError::UnknownNode(if self.contains(from) {
                to
            } else {
                from
            }));
        }
        let reciprocal = side.opposite();
        let previous = self.announce.clone();
        self.remove_slot(from, side);
        self.remove_slot(to, reciprocal);
        self.announce.edges.retain(|edge| {
            !((edge.from == from && edge.to == to) || (edge.from == to && edge.to == from))
        });
        self.announce.edges.push(TopologyEdge { from, side, to });
        self.announce.edges.push(TopologyEdge {
            from: to,
            side: reciprocal,
            to: from,
        });
        self.announce
            .edges
            .sort_by_key(|edge| (edge.from.0, edge.side as u8));
        self.announce.author = local;
        self.bump();
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
        Ok(self.announcement())
    }

    fn remove_slot(&mut self, from: PeerId, side: Side) {
        let Some(edge) = self
            .announce
            .edges
            .iter()
            .find(|edge| edge.from == from && edge.side == side)
            .copied()
        else {
            return;
        };
        self.announce.edges.retain(|candidate| *candidate != edge);
        self.announce.edges.retain(|candidate| {
            !(candidate.from == edge.to
                && candidate.side == side.opposite()
                && candidate.to == from)
        });
    }

    /// Remove the assignment on one side (and its reciprocal).
    pub fn clear_edge(
        &mut self,
        local: PeerId,
        from: PeerId,
        side: Side,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let Some(edge) = self
            .announce
            .edges
            .iter()
            .find(|edge| edge.from == from && edge.side == side)
            .copied()
        else {
            return Ok(None);
        };
        self.announce.edges.retain(|candidate| *candidate != edge);
        self.announce.edges.retain(|candidate| {
            !(candidate.from == edge.to
                && candidate.side == side.opposite()
                && candidate.to == from)
        });
        self.announce.author = local;
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Project the global graph into this node's local edge map.
    pub fn local_layout(&self, local: PeerId) -> LayoutAnnounce {
        let mut edges: Vec<LayoutEdge> = self
            .announce
            .edges
            .iter()
            .filter(|edge| edge.from == local)
            .map(|edge| LayoutEdge {
                from_output: 0,
                side: edge.side,
                to_peer: edge.to,
                to_output: 0,
            })
            .collect();
        edges.sort_by_key(|edge| edge.side as u8);
        LayoutAnnounce {
            revision: self.announce.revision.max(1),
            outputs: vec![OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
            edges,
        }
    }

    fn bump(&mut self) {
        self.announce.revision = self.announce.revision.saturating_add(1);
        if self.announce.revision == u64::MAX {
            self.announce.revision = u64::MAX - 1;
        }
    }
}

fn sanitize_name(name: String) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "node".to_owned();
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > MAX_TOPOLOGY_NAME {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "node".to_owned()
    } else {
        out
    }
}

fn validate_topology(announce: &TopologyAnnounce) -> Result<(), LayoutError> {
    if announce.revision == u64::MAX {
        return Err(LayoutError::TopologyRevisionOverflow);
    }
    if announce.nodes.is_empty() || announce.nodes.len() > MAX_TOPOLOGY_NODES {
        return Err(LayoutError::TooManyNodes);
    }
    let mut nodes = std::collections::HashSet::new();
    for node in &announce.nodes {
        if node.name.is_empty() {
            return Err(LayoutError::EmptyNodeName);
        }
        if node.name.len() > MAX_TOPOLOGY_NAME {
            return Err(LayoutError::NodeNameTooLong);
        }
        if !nodes.insert(node.peer) {
            return Err(LayoutError::DuplicateNode(node.peer));
        }
    }
    let mut sides = std::collections::HashSet::new();
    let mut neighbours: std::collections::HashMap<PeerId, std::collections::HashSet<PeerId>> =
        std::collections::HashMap::new();
    for edge in &announce.edges {
        if !nodes.contains(&edge.from) {
            return Err(LayoutError::UnknownNode(edge.from));
        }
        if !nodes.contains(&edge.to) {
            return Err(LayoutError::UnknownNode(edge.to));
        }
        if edge.from == edge.to {
            return Err(LayoutError::SelfEdge(edge.from));
        }
        if !sides.insert((edge.from, edge.side)) {
            return Err(LayoutError::DuplicateSide(edge.from, edge.side));
        }
        if !neighbours.entry(edge.from).or_default().insert(edge.to) {
            return Err(LayoutError::DuplicateNeighbour(edge.from, edge.to));
        }
        let reciprocal = announce.edges.iter().any(|candidate| {
            candidate.from == edge.to
                && candidate.side == edge.side.opposite()
                && candidate.to == edge.from
        });
        if !reciprocal {
            return Err(LayoutError::MissingReciprocal(
                edge.to,
                edge.side.opposite(),
            ));
        }
    }
    Ok(())
}

pub struct Layout {
    revision: u64,
    outputs: Vec<OutputAnnounce>,
    edges: Vec<LayoutEdge>,
}

impl Layout {
    pub fn new() -> Self {
        Self {
            revision: 0,
            outputs: Vec::new(),
            edges: Vec::new(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn outputs(&self) -> &[OutputAnnounce] {
        &self.outputs
    }

    pub fn edges(&self) -> &[LayoutEdge] {
        &self.edges
    }

    /// Replace the graph only with a newer revision. Duplicate outputs and
    /// ambiguous edges are rejected instead of resolved by ordering.
    pub fn apply(&mut self, announce: LayoutAnnounce) -> Result<(), LayoutError> {
        if announce.revision <= self.revision && self.revision != 0 {
            return Err(LayoutError::StaleRevision);
        }
        let mut ids = std::collections::HashSet::new();
        for output in &announce.outputs {
            if !ids.insert(output.id) {
                return Err(LayoutError::DuplicateOutput(output.id));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for edge in &announce.edges {
            if !ids.contains(&edge.from_output) || !ids.contains(&edge.to_output) {
                return Err(LayoutError::UnknownOutput(edge.from_output));
            }
            if !seen.insert((edge.from_output, edge.side)) {
                return Err(LayoutError::DuplicateEdge {
                    from_output: edge.from_output,
                    side: edge.side,
                });
            }
        }
        self.revision = announce.revision;
        self.outputs = announce.outputs;
        self.edges = announce.edges;
        Ok(())
    }

    /// Apply a locally produced graph, stamping the next revision. Producers
    /// do not need to know the current revision.
    pub fn set(
        &mut self,
        outputs: Vec<OutputAnnounce>,
        edges: Vec<LayoutEdge>,
    ) -> Result<(), LayoutError> {
        let revision = self
            .revision
            .checked_add(1)
            .ok_or(LayoutError::RevisionOverflow)?;
        self.apply(LayoutAnnounce {
            revision,
            outputs,
            edges,
        })
    }

    pub fn announcement(&self) -> LayoutAnnounce {
        LayoutAnnounce {
            revision: self.revision,
            outputs: self.outputs.clone(),
            edges: self.edges.clone(),
        }
    }

    pub fn resolve(&self, from_output: u16, side: Side) -> Option<(PeerId, u16)> {
        self.edges
            .iter()
            .find(|edge| edge.from_output == from_output && edge.side == side)
            .map(|edge| (edge.to_peer, edge.to_output))
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared perpendicular extent of two outputs that touch on `side`.
/// Returns global coordinates on the perpendicular axis. A two-pixel seam
/// tolerance absorbs compositor rounding; no overlap means the outputs are
/// diagonal neighbours and cannot be crossed directly.
pub fn edge_overlap(from: &OutputAnnounce, side: Side, to: &OutputAnnounce) -> Option<(i32, i32)> {
    const TOLERANCE: i32 = 2;
    let from_right = from.x + i32::from(from.width);
    let from_bottom = from.y + i32::from(from.height);
    let to_right = to.x + i32::from(to.width);
    let to_bottom = to.y + i32::from(to.height);
    let (touches, from_start, from_end, to_start, to_end) = match side {
        Side::Right => (
            (to.x - from_right).abs() <= TOLERANCE,
            from.y,
            from_bottom,
            to.y,
            to_bottom,
        ),
        Side::Left => (
            (from.x - to_right).abs() <= TOLERANCE,
            from.y,
            from_bottom,
            to.y,
            to_bottom,
        ),
        Side::Bottom => (
            (to.y - from_bottom).abs() <= TOLERANCE,
            from.x,
            from_right,
            to.x,
            to_right,
        ),
        Side::Top => (
            (from.y - to_bottom).abs() <= TOLERANCE,
            from.x,
            from_right,
            to.x,
            to_right,
        ),
    };
    if !touches {
        return None;
    }
    let start = from_start.max(to_start);
    let end = from_end.min(to_end);
    (end > start).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn output(id: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    fn edge(from: u16, side: Side, to: u8) -> LayoutEdge {
        LayoutEdge {
            from_output: from,
            side,
            to_peer: peer(to),
            to_output: 0,
        }
    }

    #[test]
    fn resolves_and_rejects_ambiguous_edges() {
        let mut layout = Layout::new();
        layout
            .apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0), output(1)],
                edges: vec![edge(0, Side::Right, 2), edge(1, Side::Left, 3)],
            })
            .expect("layout");
        assert_eq!(layout.resolve(0, Side::Right), Some((peer(2), 0)));
        assert_eq!(layout.resolve(1, Side::Left), Some((peer(3), 0)));
        assert_eq!(layout.resolve(1, Side::Right), None);
        assert_eq!(
            layout.apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: Vec::new(),
            }),
            Err(LayoutError::StaleRevision)
        );
        assert!(matches!(
            layout.apply(LayoutAnnounce {
                revision: 2,
                outputs: vec![output(0)],
                edges: vec![edge(0, Side::Right, 2), edge(0, Side::Right, 3)],
            }),
            Err(LayoutError::DuplicateEdge { .. })
        ));
    }

    #[test]
    fn topology_edges_are_bilateral_and_project_locally() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        let announce = topology
            .set_edge(local, local, Side::Right, other)
            .expect("edge");
        assert_eq!(topology.edges().len(), 2);
        assert_eq!(
            topology
                .edges()
                .iter()
                .find(|edge| edge.from == other)
                .map(|edge| edge.side),
            Some(Side::Left)
        );
        let layout = topology.local_layout(local);
        assert_eq!(layout.edges.len(), 1);
        assert_eq!(layout.edges[0].to_peer, other);
        assert_eq!(layout.edges[0].side, Side::Right);
        assert_eq!(announce.author, local);
    }

    #[test]
    fn topology_reassigns_a_side_atomically() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("b edge");
        let announce = topology.set_edge(a, a, Side::Right, c).expect("c edge");
        assert_eq!(announce.edges.len(), 2);
        assert_eq!(topology.edges()[0].from, a);
        assert_eq!(topology.edges()[0].side, Side::Right);
        assert_eq!(topology.edges()[0].to, c);
        assert_eq!(topology.edges()[1].from, c);
        assert_eq!(topology.edges()[1].side, Side::Left);
    }

    #[test]
    fn topology_rejects_half_edges_and_duplicate_neighbours() {
        let a = peer(1);
        let b = peer(2);
        let half = TopologyAnnounce {
            revision: 1,
            author: a,
            nodes: vec![
                TopologyNode {
                    peer: a,
                    name: "a".into(),
                    x: 0,
                    y: 0,
                },
                TopologyNode {
                    peer: b,
                    name: "b".into(),
                    x: 0,
                    y: 0,
                },
            ],
            edges: vec![TopologyEdge {
                from: a,
                side: Side::Right,
                to: b,
            }],
            aligned: false,
        };
        assert!(matches!(
            Topology::from_announcement(half),
            Err(LayoutError::MissingReciprocal(..))
        ));

        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("add");
        topology.set_edge(a, a, Side::Right, b).expect("right");
        assert!(topology.set_edge(a, a, Side::Left, b).is_ok());
        assert_eq!(topology.edges().len(), 2);
    }

    #[test]
    fn topology_concurrent_revisions_converge_by_author() {
        let a = peer(1);
        let b = peer(2);
        let mut x = Topology::empty(a, "a");
        x.upsert_node(b, "b").expect("add");
        let mut y = x.clone();
        let from_x = x.set_edge(a, a, Side::Right, b).expect("x");
        let from_y = y.set_edge(b, b, Side::Right, a).expect("y");
        assert_eq!(from_x.revision, from_y.revision);
        // y's author id is larger, so both sides adopt it.
        x.apply(from_y).expect("adopt y");
        assert_eq!(x.edges(), y.edges());
        assert!(y.apply(from_x).is_err());
    }

    #[test]
    fn parses_edge_specs() {
        let edges = parse_edge_specs(&["0:right:01010101010101010101010101010101:0".to_owned()])
            .expect("parse");
        assert_eq!(edges[0].side, Side::Right);
        assert!(parse_edge_specs(&["0:diagonal:01:0".to_owned()]).is_err());
    }

    #[test]
    fn local_set_stamps_revisions() {
        let mut layout = Layout::new();
        layout
            .set(vec![output(0)], vec![edge(0, Side::Right, 2)])
            .expect("first");
        assert_eq!(layout.revision(), 1);
        layout.set(vec![output(0)], vec![]).expect("second");
        assert_eq!(layout.revision(), 2);
        assert_eq!(layout.announcement().revision, 2);
    }

    #[test]
    fn rejects_unknown_outputs() {
        let mut layout = Layout::new();
        assert_eq!(
            layout.apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: vec![edge(1, Side::Left, 2)],
            }),
            Err(LayoutError::UnknownOutput(1))
        );
    }
}

#[cfg(test)]
mod overlap_tests {
    use super::*;

    fn output(id: u16, x: i32, y: i32, width: u16, height: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
            x,
            y,
            width,
            height,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        }
    }

    #[test]
    fn shared_edge_reports_perpendicular_intersection() {
        let left = output(0, 0, 0, 1920, 1080);
        let right = output(1, 1920, 200, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &right), Some((200, 1080)));
        assert_eq!(edge_overlap(&right, Side::Left, &left), Some((200, 1080)));
        let below = output(2, 0, 1080, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Bottom, &below), Some((0, 1920)));
    }

    #[test]
    fn diagonal_or_detached_outputs_do_not_share_an_edge() {
        let left = output(0, 0, 0, 1920, 1080);
        let diagonal = output(1, 1920, 1081, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &diagonal), None);
        let detached = output(2, 1930, 0, 1920, 1080);
        assert_eq!(edge_overlap(&left, Side::Right, &detached), None);
    }
}
