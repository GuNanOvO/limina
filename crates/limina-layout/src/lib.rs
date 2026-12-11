//! N-machine layout graph and edge resolution.
//! Layout is advisory: it maps a controller-side edge to a peer/output. It
//! never grants focus; the session state machine still owns that decision.

#![forbid(unsafe_code)]

use std::fmt;

use limina_proto::{
    LayoutAnnounce, LayoutEdge, NodePresence, OutputAnnounce, PeerId, Side, TopologyAnnounce,
    TopologyEdge, TopologyNode,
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
                    presence: NodePresence::Active,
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
                presence: NodePresence::Active,
            });
            self.announce.nodes.sort_by_key(|node| node.peer.0);
        }
        self.bump();
        Ok(Some(self.announcement()))
    }

    pub fn aligned(&self) -> bool {
        self.announce.aligned
    }

    /// Recompute reciprocal adjacency edges from the canvas rectangles.
    /// Each side chooses at most one neighbour, preferring the smallest gap
    /// and then the largest perpendicular overlap. Only pairs that choose each
    /// other are committed, so the result always satisfies the topology
    /// invariants. Sizes are `(peer, width, height)` in canvas units.
    pub fn sync_edges_from_positions(
        &mut self,
        local: PeerId,
        sizes: &[(PeerId, i32, i32)],
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        if self
            .announce
            .edges
            .iter()
            .any(|edge| edge.from_output != 0 || edge.to_output != 0)
        {
            // The canvas is a machine-level editor. It cannot infer which
            // real output owns a side, so never flatten a per-output graph
            // just because a node was dragged.
            return Ok(None);
        }
        use std::collections::HashMap;
        let mut rectangles: HashMap<PeerId, (i32, i32, i32, i32)> = HashMap::new();
        for node in &self.announce.nodes {
            let (width, height) = sizes
                .iter()
                .find(|(peer, _, _)| *peer == node.peer)
                .map(|(_, width, height)| (*width, *height))
                .unwrap_or((1920, 1080));
            rectangles.insert(node.peer, (node.x, node.y, width.max(1), height.max(1)));
        }

        let mut chosen: HashMap<(PeerId, Side), (PeerId, i64, i64)> = HashMap::new();
        for &from in &self
            .announce
            .nodes
            .iter()
            .map(|node| node.peer)
            .collect::<Vec<_>>()
        {
            let Some(&(ax, ay, aw, ah)) = rectangles.get(&from) else {
                continue;
            };
            for &to in &self
                .announce
                .nodes
                .iter()
                .map(|node| node.peer)
                .collect::<Vec<_>>()
            {
                if from == to {
                    continue;
                }
                let Some(&(bx, by, bw, bh)) = rectangles.get(&to) else {
                    continue;
                };
                let horizontal_overlap = (ay + ah).min(by + bh) - ay.max(by);
                let vertical_overlap = (ax + aw).min(bx + bw) - ax.max(bx);
                let candidates = [
                    (Side::Right, bx - (ax + aw), i64::from(horizontal_overlap)),
                    (Side::Left, ax - (bx + bw), i64::from(horizontal_overlap)),
                    (Side::Bottom, by - (ay + ah), i64::from(vertical_overlap)),
                    (Side::Top, ay - (by + bh), i64::from(vertical_overlap)),
                ];
                for (side, gap, overlap) in candidates {
                    if overlap <= 0 || gap < 0 {
                        continue;
                    }
                    let gap = i64::from(gap);
                    let entry = chosen.entry((from, side)).or_insert((to, gap, overlap));
                    if (gap, -overlap, to.0) < (entry.1, -entry.2, entry.0.0) {
                        *entry = (to, gap, overlap);
                    }
                }
            }
        }

        let previous: HashMap<(PeerId, PeerId), (u16, u16)> = self
            .announce
            .edges
            .iter()
            .filter(|edge| edge.from == local || edge.to == local)
            .map(|edge| ((edge.from, edge.to), (edge.from_output, edge.to_output)))
            .collect();
        let mut edges = Vec::new();
        for ((from, side), (to, _, _)) in &chosen {
            if chosen
                .get(&(*to, side.opposite()))
                .is_some_and(|(back, _, _)| back == from)
            {
                let (from_output, to_output) =
                    previous.get(&(*from, *to)).copied().unwrap_or((0, 0));
                edges.push(TopologyEdge {
                    from: *from,
                    side: *side,
                    to: *to,
                    from_output,
                    to_output,
                });
            }
        }
        edges.sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
        if self.announce.edges == edges {
            return Ok(None);
        }
        self.announce.edges = edges;
        self.announce.author = local;
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Preview the geometric edge set without mutating or persisting it.
    /// Confirmation is an explicit second step (the caller applies the
    /// returned announcement); cancellation is simply dropping it.
    pub fn preview_geometric(
        &self,
        local: PeerId,
        sizes: &[(PeerId, i32, i32)],
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let mut preview = self.clone();
        preview.sync_edges_from_positions(local, sizes)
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

    /// Remove a node and contract its incident edges when the two surviving
    /// neighbours are physically adjacent. Diagonal or unknown geometry leaves
    /// a hole instead of inventing a detour.
    pub fn remove_node(&mut self, peer: PeerId) -> Result<Option<TopologyAnnounce>, LayoutError> {
        if !self.contains(peer) {
            return Ok(None);
        }
        let previous = self.announce.clone();
        let mut bridges = Vec::new();
        for edge in self.announce.edges.iter().filter(|edge| edge.to == peer) {
            let Some(continuation) = self.announce.edges.iter().find(|candidate| {
                candidate.from == peer
                    && candidate.from_output == edge.to_output
                    && candidate.side == edge.side
                    && candidate.to != edge.from
            }) else {
                continue;
            };
            if continuation.to != peer && edge.from != continuation.to {
                bridges.push((
                    edge.from,
                    edge.from_output,
                    edge.side,
                    continuation.to,
                    continuation.to_output,
                ));
            }
        }
        self.announce.nodes.retain(|node| node.peer != peer);
        self.announce
            .edges
            .retain(|edge| edge.from != peer && edge.to != peer);
        if self.announce.nodes.is_empty() {
            return Err(LayoutError::UnknownNode(peer));
        }
        let geometry_known = self
            .announce
            .nodes
            .iter()
            .any(|node| node.x != 0 || node.y != 0);
        for (from, from_output, side, to, to_output) in bridges {
            if from == to || !self.contains(from) || !self.contains(to) {
                continue;
            }
            if self.announce.edges.iter().any(|edge| {
                (edge.from == from && edge.to == to) || (edge.from == to && edge.to == from)
            }) {
                continue;
            }
            if self.announce.edges.iter().any(|edge| {
                edge.from == from && edge.from_output == from_output && edge.side == side
            }) || self.announce.edges.iter().any(|edge| {
                edge.from == to && edge.from_output == to_output && edge.side == side.opposite()
            }) {
                continue;
            }
            let from_node = self
                .announce
                .nodes
                .iter()
                .find(|node| node.peer == from)
                .cloned();
            let to_node = self
                .announce
                .nodes
                .iter()
                .find(|node| node.peer == to)
                .cloned();
            let (Some(from_node), Some(to_node)) = (from_node, to_node) else {
                continue;
            };
            if !geometry_known {
                // 0,0 is a legitimate canvas coordinate, not proof that the
                // surviving neighbours touch. Without explicit placement
                // geometry, leave a hole instead of inventing a detour.
                continue;
            }
            if edge_overlap(&node_output(&from_node), side, &node_output(&to_node)).is_none() {
                continue;
            }
            self.announce.edges.push(TopologyEdge {
                from,
                side,
                to,
                from_output,
                to_output,
            });
            self.announce.edges.push(TopologyEdge {
                from: to,
                side: side.opposite(),
                to: from,
                from_output: to_output,
                to_output: from_output,
            });
        }
        self.announce
            .edges
            .sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
        self.bump();
        if let Err(err) = validate_topology(&self.announce) {
            // A bridge can be rejected by a concurrent/shape invariant. The
            // member still left: fall back to removing the node and its edges
            // without stitching rather than resurrecting the departed node.
            let mut fallback = previous;
            fallback.nodes.retain(|node| node.peer != peer);
            fallback
                .edges
                .retain(|edge| edge.from != peer && edge.to != peer);
            fallback.revision = fallback.revision.saturating_add(1);
            if fallback.revision == u64::MAX {
                return Err(err);
            }
            validate_topology(&fallback)?;
            self.announce = fallback;
        }
        Ok(Some(self.announcement()))
    }

    /// Update a member's presence without deleting its home topology node.
    pub fn set_presence(
        &mut self,
        peer: PeerId,
        presence: NodePresence,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let Some(node) = self
            .announce
            .nodes
            .iter_mut()
            .find(|node| node.peer == peer)
        else {
            return Err(LayoutError::UnknownNode(peer));
        };
        if node.presence == presence {
            return Ok(None);
        }
        node.presence = presence;
        self.bump();
        Ok(Some(self.announcement()))
    }

    pub fn presence(&self, peer: PeerId) -> Option<NodePresence> {
        self.announce
            .nodes
            .iter()
            .find(|node| node.peer == peer)
            .map(|node| node.presence)
    }

    /// Assign one side of `from` to `to` on the primary output. The reciprocal
    /// side and any previous assignment involving either slot are replaced
    /// atomically.
    pub fn set_edge(
        &mut self,
        local: PeerId,
        from: PeerId,
        side: Side,
        to: PeerId,
    ) -> Result<TopologyAnnounce, LayoutError> {
        self.set_edge_outputs(local, from, 0, side, to, 0)
    }

    /// Assign one output side of `from` to one output of `to`. Output ids are
    /// the compositor's real output ids; 0 is the legacy/primary output.
    #[allow(clippy::too_many_arguments)]
    pub fn set_edge_outputs(
        &mut self,
        local: PeerId,
        from: PeerId,
        from_output: u16,
        side: Side,
        to: PeerId,
        to_output: u16,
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
        self.remove_slot(from, from_output, side);
        self.remove_slot(to, to_output, reciprocal);
        self.announce.edges.retain(|edge| {
            !((edge.from == from && edge.to == to) || (edge.from == to && edge.to == from))
        });
        self.announce.edges.push(TopologyEdge {
            from,
            side,
            to,
            from_output,
            to_output,
        });
        self.announce.edges.push(TopologyEdge {
            from: to,
            side: reciprocal,
            to: from,
            from_output: to_output,
            to_output: from_output,
        });
        self.announce
            .edges
            .sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
        self.announce.author = local;
        self.bump();
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
        Ok(self.announcement())
    }

    /// Drop every edge occupying one output side, including its reciprocal.
    /// A new link replaces a conflicting neighbour instead of leaving two
    /// addresses on the same physical edge.
    fn remove_slot(&mut self, from: PeerId, from_output: u16, side: Side) {
        while let Some(edge) = self
            .announce
            .edges
            .iter()
            .find(|edge| edge.from == from && edge.from_output == from_output && edge.side == side)
            .copied()
        {
            self.announce.edges.retain(|candidate| *candidate != edge);
            self.announce.edges.retain(|candidate| {
                !(candidate.from == edge.to
                    && candidate.to_output == edge.from_output
                    && candidate.side == side.opposite()
                    && candidate.to == from)
            });
        }
    }

    /// Remove the primary-output assignment on one side (and its reciprocal).
    pub fn clear_edge(
        &mut self,
        local: PeerId,
        from: PeerId,
        side: Side,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        self.clear_edge_output(local, from, 0, side)
    }

    pub fn clear_edge_output(
        &mut self,
        local: PeerId,
        from: PeerId,
        from_output: u16,
        side: Side,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        let Some(edge) = self
            .announce
            .edges
            .iter()
            .find(|edge| edge.from == from && edge.from_output == from_output && edge.side == side)
            .copied()
        else {
            return Ok(None);
        };
        self.announce.edges.retain(|candidate| *candidate != edge);
        self.announce.edges.retain(|candidate| {
            !(candidate.from == edge.to
                && candidate.to_output == edge.from_output
                && candidate.side == side.opposite()
                && candidate.to == from)
        });
        self.announce.author = local;
        self.bump();
        Ok(Some(self.announcement()))
    }

    /// Project the global graph into this node's local edge map using the
    /// real local output geometry when available.
    pub fn local_layout(&self, local: PeerId) -> LayoutAnnounce {
        self.local_layout_with_outputs(
            local,
            &[OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            }],
        )
    }

    pub fn local_layout_with_outputs(
        &self,
        local: PeerId,
        outputs: &[OutputAnnounce],
    ) -> LayoutAnnounce {
        if outputs.is_empty() {
            return self.local_layout(local);
        }
        let output_ids: std::collections::HashSet<u16> =
            outputs.iter().map(|output| output.id).collect();
        let mut edges: Vec<LayoutEdge> = self
            .announce
            .edges
            .iter()
            .filter(|edge| {
                edge.from == local
                    && output_ids.contains(&edge.from_output)
                    && self.presence(edge.to) == Some(NodePresence::Active)
            })
            .map(|edge| LayoutEdge {
                from_output: edge.from_output,
                side: edge.side,
                to_peer: edge.to,
                to_output: edge.to_output,
            })
            .collect();
        edges.sort_by_key(|edge| (edge.from_output, edge.side as u8));
        LayoutAnnounce {
            revision: self.announce.revision.max(1),
            outputs: outputs.to_vec(),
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

fn node_output(node: &TopologyNode) -> OutputAnnounce {
    OutputAnnounce {
        id: 0,
        x: node.x,
        y: node.y,
        width: 1920,
        height: 1080,
        scale_milli: 1000,
        seat: String::new(),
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
        if !sides.insert((edge.from, edge.from_output, edge.side)) {
            return Err(LayoutError::DuplicateSide(edge.from, edge.side));
        }
        if !neighbours.entry(edge.from).or_default().insert(edge.to) {
            return Err(LayoutError::DuplicateNeighbour(edge.from, edge.to));
        }
        let reciprocal = announce.edges.iter().any(|candidate| {
            candidate.from == edge.to
                && candidate.from_output == edge.to_output
                && candidate.side == edge.side.opposite()
                && candidate.to == edge.from
                && candidate.to_output == edge.from_output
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
            if !ids.contains(&edge.from_output) {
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

                    presence: Default::default(),
                },
                TopologyNode {
                    peer: b,
                    name: "b".into(),
                    x: 0,
                    y: 0,

                    presence: Default::default(),
                },
            ],
            edges: vec![TopologyEdge {
                from: a,
                side: Side::Right,
                to: b,

                from_output: 0,
                to_output: 0,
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

    #[test]
    fn accepts_remote_output_ids() {
        let mut layout = Layout::new();
        layout
            .apply(LayoutAnnounce {
                revision: 1,
                outputs: vec![output(0)],
                edges: vec![LayoutEdge {
                    from_output: 0,
                    side: Side::Right,
                    to_peer: peer(2),
                    to_output: 7,
                }],
            })
            .expect("remote output ids are valid");
        assert_eq!(layout.resolve(0, Side::Right).map(|edge| edge.1), Some(7));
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

#[cfg(test)]
mod position_edges_tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn setup() -> (Topology, PeerId, PeerId) {
        let a = peer(1);
        let b = peer(2);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("add b");
        (topology, a, b)
    }

    fn sync(topology: &mut Topology, a: PeerId, b: PeerId) {
        topology
            .sync_edges_from_positions(a, &[(a, 1000, 800), (b, 1000, 800)])
            .expect("sync");
    }

    fn sides(topology: &Topology) -> Vec<(u8, Side, u8)> {
        let mut sides: Vec<(u8, Side, u8)> = topology
            .edges()
            .iter()
            .map(|edge| (edge.from.0[0], edge.side, edge.to.0[0]))
            .collect();
        sides.sort_by_key(|edge| (edge.0, edge.1 as u8));
        sides
    }

    #[test]
    fn derives_all_four_cardinal_directions() {
        for (dx, dy, expected) in [
            (1100, 0, vec![(1, Side::Right, 2), (2, Side::Left, 1)]),
            (-1100, 0, vec![(1, Side::Left, 2), (2, Side::Right, 1)]),
            (0, 900, vec![(1, Side::Bottom, 2), (2, Side::Top, 1)]),
            (0, -900, vec![(1, Side::Top, 2), (2, Side::Bottom, 1)]),
        ] {
            let (mut topology, a, b) = setup();
            topology.set_position(a, a, 0, 0).expect("a");
            topology.set_position(a, b, dx, dy).expect("b");
            sync(&mut topology, a, b);
            assert_eq!(sides(&topology), expected, "delta {dx},{dy}");
        }
    }

    #[test]
    fn moving_a_node_replaces_the_old_edge() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("right");
        sync(&mut topology, a, b);
        assert_eq!(sides(&topology).len(), 2);

        topology.set_position(a, b, -1100, 0).expect("left");
        sync(&mut topology, a, b);
        assert_eq!(
            sides(&topology),
            vec![(1, Side::Left, 2), (2, Side::Right, 1)]
        );
    }

    #[test]
    fn three_nodes_form_a_symmetric_chain() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("b");
        topology.set_position(a, c, 2200, 0).expect("c");
        topology
            .sync_edges_from_positions(a, &[(a, 1000, 800), (b, 1000, 800), (c, 1000, 800)])
            .expect("sync");
        assert_eq!(
            sides(&topology),
            vec![
                (1, Side::Right, 2),
                (2, Side::Left, 1),
                (2, Side::Right, 3),
                (3, Side::Left, 2),
            ]
        );
    }

    #[test]
    fn diagonal_nodes_have_no_edge() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 900).expect("b");
        sync(&mut topology, a, b);
        assert!(sides(&topology).is_empty());
    }
    #[test]
    fn topology_presence_keeps_home_and_projects_per_output_edges() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, other, 2)
            .expect("edge");
        topology
            .set_presence(other, NodePresence::Away)
            .expect("away")
            .expect("changed");
        assert_eq!(topology.nodes().len(), 2);
        assert_eq!(topology.presence(other), Some(NodePresence::Away));

        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "seat0".to_owned(),
            },
        ];
        let away_layout = topology.local_layout_with_outputs(local, &outputs);
        assert!(
            away_layout.edges.is_empty(),
            "away nodes stay in the home graph but are not routable"
        );
        topology
            .set_presence(other, NodePresence::Active)
            .expect("resume")
            .expect("changed");
        let layout = topology.local_layout_with_outputs(local, &outputs);
        assert_eq!(layout.edges.len(), 1);
        assert_eq!(layout.edges[0].from_output, 1);
        assert_eq!(layout.edges[0].to_output, 2);
        assert_eq!(layout.edges[0].to_peer, other);
    }

    #[test]
    fn geometric_preview_is_explicit_and_does_not_mutate() {
        let (mut topology, a, b) = setup();
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 1100, 0).expect("b");
        let preview = topology
            .preview_geometric(a, &[(a, 1000, 800), (b, 1000, 800)])
            .expect("preview")
            .expect("edges");
        assert_eq!(preview.edges.len(), 2);
        assert!(topology.edges().is_empty(), "preview must not mutate");
    }

    #[test]
    fn leaving_node_contracts_adjacent_neighbours_but_not_diagonals() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_position(a, a, 0, 0).expect("a");
        topology.set_position(a, b, 900, 0).expect("b");
        topology.set_position(a, c, 1920, 0).expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.remove_node(b).expect("remove");
        assert_eq!(
            topology
                .edges()
                .iter()
                .map(|edge| (edge.from, edge.side, edge.to))
                .collect::<Vec<_>>(),
            vec![(a, Side::Right, c), (c, Side::Left, a)]
        );

        let mut diagonal = Topology::empty(a, "a");
        diagonal.upsert_node(b, "b").expect("b");
        diagonal.upsert_node(c, "c").expect("c");
        diagonal.set_position(a, a, 0, 0).expect("a");
        diagonal.set_position(a, b, 900, 0).expect("b");
        diagonal.set_position(a, c, 1920, 1080).expect("c");
        diagonal.set_edge(a, a, Side::Right, b).expect("a-b");
        diagonal.set_edge(a, b, Side::Right, c).expect("b-c");
        diagonal.remove_node(b).expect("remove");
        assert!(
            diagonal.edges().is_empty(),
            "a diagonal detour must stay a hole"
        );
    }

    #[test]
    fn two_by_two_outputs_route_distinct_edges_and_destinations() {
        let local = peer(1);
        let right_top = peer(2);
        let right_bottom = peer(3);
        let below = peer(4);
        let mut topology = Topology::empty(local, "local");
        for peer in [right_top, right_bottom, below] {
            topology.upsert_node(peer, "peer").expect("node");
        }
        topology
            .set_edge_outputs(local, local, 0, Side::Right, right_top, 2)
            .expect("top right");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, right_bottom, 3)
            .expect("bottom right");
        topology
            .set_edge_outputs(local, local, 2, Side::Bottom, below, 0)
            .expect("below");
        let outputs = vec![
            OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 1,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 2,
                x: 0,
                y: 1080,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
            OutputAnnounce {
                id: 3,
                x: 1920,
                y: 1080,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: "s".into(),
            },
        ];
        let mut layout = Layout::new();
        layout
            .apply(topology.local_layout_with_outputs(local, &outputs))
            .expect("layout");
        assert_eq!(layout.resolve(0, Side::Right), Some((right_top, 2)));
        assert_eq!(layout.resolve(1, Side::Right), Some((right_bottom, 3)));
        assert_eq!(layout.resolve(2, Side::Bottom), Some((below, 0)));
        assert_eq!(layout.resolve(3, Side::Right), None);
    }
    #[test]
    fn canvas_sync_never_flattens_output_specific_edges() {
        let local = peer(1);
        let other = peer(2);
        let mut topology = Topology::empty(local, "one");
        topology.upsert_node(other, "two").expect("add");
        topology
            .set_edge_outputs(local, local, 1, Side::Right, other, 3)
            .expect("edge");
        topology.set_position(local, local, 0, 0).expect("local");
        topology.set_position(local, other, 1920, 0).expect("other");
        let before = topology.announcement();
        let changed = topology
            .sync_edges_from_positions(local, &[(local, 1920, 1080), (other, 1920, 1080)])
            .expect("sync");
        assert!(changed.is_none());
        assert_eq!(topology.announcement().edges, before.edges);
    }
    #[test]
    fn removing_a_triangle_member_never_resurrects_it() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.set_edge(a, a, Side::Bottom, c).expect("a-c");
        topology.remove_node(b).expect("remove still succeeds");
        assert!(!topology.nodes().iter().any(|node| node.peer == b));
        assert!(
            !topology
                .edges()
                .iter()
                .any(|edge| edge.from == b || edge.to == b)
        );
    }
    #[test]
    fn unplaced_leave_chain_leaves_a_hole() {
        let a = peer(1);
        let b = peer(2);
        let c = peer(3);
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        topology.remove_node(b).expect("remove");
        assert!(
            topology.edges().is_empty(),
            "unknown geometry must not become a detour"
        );
    }
}
