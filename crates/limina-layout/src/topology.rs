//! Topology graph, validation, and edge-spec parsing.

use std::fmt;

use limina_proto::{
    LayoutAnnounce, LayoutEdge, NodePresence, OutputAnnounce, PeerId, SeamCalibration, SeamKey,
    Side, TopologyAnnounce, TopologyEdge, TopologyNode,
};

use crate::edge::perpendicular_overlap;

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
    InvalidCalibration,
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
        let to_peer = limina_proto::parse_peer_id_hex(peer_hex).ok_or("invalid peer id")?;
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
            to_peer,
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
                alignments: Vec::new(),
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

    pub fn calibrations(&self) -> &[SeamCalibration] {
        &self.announce.alignments
    }

    pub fn calibration(&self, key: &SeamKey) -> Option<&SeamCalibration> {
        self.announce
            .alignments
            .iter()
            .find(|calibration| &calibration.key == key)
    }

    /// Replace the calibration for one seam. The seam must exist in the
    /// current edge set; stale geometry is validated by the runtime, not
    /// silently rewritten here.
    pub fn set_calibration(
        &mut self,
        local: PeerId,
        calibration: SeamCalibration,
    ) -> Result<TopologyAnnounce, LayoutError> {
        self.ensure_revision_room()?;
        if !self.seam_exists(&calibration.key) {
            return Err(LayoutError::InvalidCalibration);
        }
        let previous = self.announce.clone();
        self.announce
            .alignments
            .retain(|candidate| candidate.key != calibration.key);
        self.announce.alignments.push(calibration);
        self.announce.alignments.sort_by(|left, right| {
            (
                left.key.first.peer.0,
                left.key.first.output,
                left.key.second.peer.0,
                left.key.second.output,
            )
                .cmp(&(
                    right.key.first.peer.0,
                    right.key.first.output,
                    right.key.second.peer.0,
                    right.key.second.output,
                ))
        });
        self.announce.author = local;
        if let Err(err) = self.bump() {
            self.announce = previous;
            return Err(err);
        }
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
        Ok(self.announcement())
    }

    /// Replace several seam calibrations atomically with one revision bump.
    /// Callers that stage a whole multi-screen draft must not expose a
    /// partially applied graph to peers or to the next edge crossing.
    pub fn set_calibrations(
        &mut self,
        local: PeerId,
        calibrations: Vec<SeamCalibration>,
    ) -> Result<TopologyAnnounce, LayoutError> {
        self.ensure_revision_room()?;
        if calibrations.is_empty() {
            return Ok(self.announcement());
        }
        let mut keys = std::collections::HashSet::new();
        if calibrations
            .iter()
            .any(|calibration| !keys.insert(calibration.key.clone()))
        {
            return Err(LayoutError::InvalidCalibration);
        }
        if calibrations
            .iter()
            .any(|calibration| !self.seam_exists(&calibration.key))
        {
            return Err(LayoutError::InvalidCalibration);
        }
        let previous = self.announce.clone();
        for calibration in calibrations {
            self.announce
                .alignments
                .retain(|candidate| candidate.key != calibration.key);
            self.announce.alignments.push(calibration);
        }
        self.announce.alignments.sort_by(|left, right| {
            (
                left.key.first.peer.0,
                left.key.first.output,
                left.key.second.peer.0,
                left.key.second.output,
            )
                .cmp(&(
                    right.key.first.peer.0,
                    right.key.first.output,
                    right.key.second.peer.0,
                    right.key.second.output,
                ))
        });
        self.announce.author = local;
        if let Err(err) = self.bump() {
            self.announce = previous;
            return Err(err);
        }
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
        Ok(self.announcement())
    }

    pub fn clear_calibration(
        &mut self,
        local: PeerId,
        key: &SeamKey,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        self.ensure_revision_room()?;
        let before = self.announce.alignments.len();
        let previous = self.announce.clone();
        self.announce
            .alignments
            .retain(|calibration| &calibration.key != key);
        if before == self.announce.alignments.len() {
            return Ok(None);
        }
        self.announce.author = local;
        if let Err(err) = self.bump() {
            self.announce = previous;
            return Err(err);
        }
        Ok(Some(self.announcement()))
    }

    fn seam_exists(&self, key: &SeamKey) -> bool {
        self.announce.edges.iter().any(|edge| {
            edge.from == key.first.peer
                && edge.from_output == key.first.output
                && edge.side == key.first.side
                && edge.to == key.second.peer
                && edge.to_output == key.second.output
                && edge.side.opposite() == key.second.side
        })
    }

    fn prune_alignments(&mut self) {
        let edges = self.announce.edges.clone();
        self.announce.alignments.retain(|calibration| {
            edges.iter().any(|edge| {
                edge.from == calibration.key.first.peer
                    && edge.from_output == calibration.key.first.output
                    && edge.side == calibration.key.first.side
                    && edge.to == calibration.key.second.peer
                    && edge.to_output == calibration.key.second.output
                    && edge.side.opposite() == calibration.key.second.side
            })
        });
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
        self.ensure_revision_room()?;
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
        self.bump()?;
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
        self.ensure_revision_room()?;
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
        self.prune_alignments();
        self.announce.author = local;
        self.bump()?;
        Ok(Some(self.announcement()))
    }

    /// Derive seams from every node's real output rectangles. The node
    /// position is the desktop origin and each output is relative to it.
    /// Every adjacent output pair becomes one seam, so a single remote edge
    /// can border two local outputs and each local output can face a
    /// different neighbour.
    pub fn sync_edges_from_outputs(
        &mut self,
        local: PeerId,
        outputs: &[(PeerId, Vec<OutputAnnounce>)],
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        self.ensure_revision_room()?;
        use std::collections::HashMap;
        let mut geometry: HashMap<PeerId, Vec<OutputAnnounce>> = HashMap::new();
        for node in &self.announce.nodes {
            let fallback = OutputAnnounce {
                id: 0,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_milli: 1000,
                seat: String::new(),
            };
            let mut node_outputs = outputs
                .iter()
                .find(|(peer, _)| *peer == node.peer)
                .map(|(_, outputs)| outputs.clone())
                .filter(|outputs| !outputs.is_empty())
                .unwrap_or_else(|| vec![fallback]);
            for output in &mut node_outputs {
                output.x = output.x.saturating_add(node.x);
                output.y = output.y.saturating_add(node.y);
                if output.width == 0 {
                    output.width = 1;
                }
                if output.height == 0 {
                    output.height = 1;
                }
            }
            geometry.insert(node.peer, node_outputs);
        }

        let peers: Vec<PeerId> = self.announce.nodes.iter().map(|node| node.peer).collect();
        let mut seams = Vec::new();
        for (index, from) in peers.iter().enumerate() {
            for to in peers.iter().skip(index + 1) {
                let (Some(from_outputs), Some(to_outputs)) = (geometry.get(from), geometry.get(to))
                else {
                    continue;
                };
                for from_output in from_outputs {
                    for to_output in to_outputs {
                        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
                            if !seam_is_adjacent(
                                *from,
                                from_output,
                                side,
                                *to,
                                to_output,
                                &geometry,
                            ) {
                                continue;
                            }
                            seams.push(TopologyEdge {
                                from: *from,
                                from_output: from_output.id,
                                side,
                                to: *to,
                                to_output: to_output.id,
                            });
                            seams.push(TopologyEdge {
                                from: *to,
                                from_output: to_output.id,
                                side: side.opposite(),
                                to: *from,
                                to_output: from_output.id,
                            });
                        }
                    }
                }
            }
        }
        seams.sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
        seams.dedup();
        if self.announce.edges == seams {
            return Ok(None);
        }
        let previous = self.announce.clone();
        self.announce.edges = seams;
        self.prune_alignments();
        self.announce.author = local;
        if let Err(err) = self.bump() {
            self.announce = previous;
            return Err(err);
        }
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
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
        self.ensure_revision_room()?;
        if self.announce.aligned == aligned {
            return Ok(None);
        }
        self.announce.aligned = aligned;
        self.announce.author = local;
        self.bump()?;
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
        self.ensure_revision_room()?;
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
        self.bump()?;
        Ok(Some(self.announcement()))
    }

    /// Remove a node and bridge its surviving neighbours when their
    /// perpendicular projections overlap. The gap left by the removed node
    /// is closed by contracting the trailing side, so formerly non-adjacent
    /// survivors become neighbours. Diagonal or unknown geometry leaves a
    /// hole instead of inventing a detour.
    pub fn remove_node(&mut self, peer: PeerId) -> Result<Option<TopologyAnnounce>, LayoutError> {
        self.ensure_revision_room()?;
        if !self.contains(peer) {
            return Ok(None);
        }
        let previous = self.announce.clone();
        let removed_geometry = self
            .announce
            .nodes
            .iter()
            .find(|node| node.peer == peer)
            .map(node_output);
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
        // Decide bridges against pre-contraction positions so shifting one
        // trailing chain cannot change another bridge's projection test.
        let positions: std::collections::HashMap<PeerId, TopologyNode> = self
            .announce
            .nodes
            .iter()
            .map(|node| (node.peer, node.clone()))
            .collect();
        let mut shifted: std::collections::HashSet<(PeerId, Side)> =
            std::collections::HashSet::new();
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
            let (Some(from_node), Some(to_node)) = (positions.get(&from), positions.get(&to))
            else {
                continue;
            };
            if !geometry_known {
                // 0,0 is a legitimate canvas coordinate, not proof that the
                // surviving neighbours touch. Without explicit placement
                // geometry, leave a hole instead of inventing a detour.
                continue;
            }
            if perpendicular_overlap(&node_output(from_node), side, &node_output(to_node)).is_none()
            {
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
            if let Some(removed) = &removed_geometry {
                self.contract_trailing(
                    from,
                    peer,
                    side,
                    to,
                    (i32::from(removed.width), i32::from(removed.height)),
                    &mut shifted,
                );
            }
        }
        self.announce
            .edges
            .sort_by_key(|edge| (edge.from.0, edge.from_output, edge.side as u8));
        self.bump()?;
        if validate_topology(&self.announce).is_err() {
            // A bridge can be rejected by a concurrent/shape invariant. The
            // member still left: fall back to removing the node and its edges
            // without stitching rather than resurrecting the departed node.
            let mut fallback = previous;
            fallback.nodes.retain(|node| node.peer != peer);
            fallback
                .edges
                .retain(|edge| edge.from != peer && edge.to != peer);
            fallback.revision = fallback
                .revision
                .checked_add(1)
                .ok_or(LayoutError::TopologyRevisionOverflow)?;
            validate_topology(&fallback)?;
            self.announce = fallback;
        }
        Ok(Some(self.announcement()))
    }

    /// Shift `to` and every node reachable from it by same-side edges toward
    /// `bridge_from` by the removed node's extent, closing the gap. Each
    /// node moves at most once per side within one removal.
    fn contract_trailing(
        &mut self,
        bridge_from: PeerId,
        removed: PeerId,
        side: Side,
        to: PeerId,
        removed_size: (i32, i32),
        shifted: &mut std::collections::HashSet<(PeerId, Side)>,
    ) {
        let (removed_width, removed_height) = removed_size;
        let (dx, dy) = match side {
            Side::Right => (-removed_width, 0),
            Side::Left => (removed_width, 0),
            Side::Bottom => (0, -removed_height),
            Side::Top => (0, removed_height),
        };
        if dx == 0 && dy == 0 {
            return;
        }
        let mut visited = std::collections::HashSet::new();
        visited.insert(bridge_from);
        visited.insert(removed);
        let mut pending = vec![to];
        while let Some(current) = pending.pop() {
            if !visited.insert(current) {
                continue;
            }
            if shifted.insert((current, side))
                && let Some(node) = self
                    .announce
                    .nodes
                    .iter_mut()
                    .find(|node| node.peer == current)
            {
                node.x += dx;
                node.y += dy;
            }
            for edge in self
                .announce
                .edges
                .iter()
                .filter(|edge| edge.from == current && edge.side == side)
                .map(|edge| edge.to)
                .collect::<Vec<_>>()
            {
                pending.push(edge);
            }
        }
    }

    /// Update a member's presence without deleting its home topology node.
    pub fn set_presence(
        &mut self,
        peer: PeerId,
        presence: NodePresence,
    ) -> Result<Option<TopologyAnnounce>, LayoutError> {
        self.ensure_revision_room()?;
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
        self.bump()?;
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
        self.ensure_revision_room()?;
        if from == to {
            return Err(LayoutError::SelfEdge(from));
        }
        // The legacy single-output editor assigns a whole side. Replace every
        // seam on that slot; per-output callers use set_edge_outputs instead.
        self.remove_slot(from, 0, side);
        self.remove_slot(to, 0, side.opposite());
        self.set_edge_outputs(local, from, 0, side, to, 0)
    }

    /// Assign one output side of `from` to one output of `to`. Output ids are
    /// the compositor's real output ids; 0 is the legacy/primary output.
    pub fn assign_edge_outputs(
        &mut self,
        local: PeerId,
        from: PeerId,
        from_output: u16,
        side: Side,
        to: PeerId,
        to_output: u16,
    ) -> Result<TopologyAnnounce, LayoutError> {
        self.ensure_revision_room()?;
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
        self.remove_slot(from, from_output, side);
        self.remove_slot(to, to_output, side.opposite());
        self.set_edge_outputs(local, from, from_output, side, to, to_output)
    }

    pub fn set_edge_outputs(
        &mut self,
        local: PeerId,
        from: PeerId,
        from_output: u16,
        side: Side,
        to: PeerId,
        to_output: u16,
    ) -> Result<TopologyAnnounce, LayoutError> {
        self.ensure_revision_room()?;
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
        self.remove_seam(from, from_output, side, to, to_output);
        self.remove_seam(to, to_output, reciprocal, from, from_output);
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
        self.prune_alignments();
        self.announce.author = local;
        if let Err(err) = self.bump() {
            self.announce = previous;
            return Err(err);
        }
        if let Err(err) = validate_topology(&self.announce) {
            self.announce = previous;
            return Err(err);
        }
        Ok(self.announcement())
    }

    /// Drop one exact seam and its reciprocal, leaving other seams on the
    /// same physical edge intact.
    fn remove_seam(
        &mut self,
        from: PeerId,
        from_output: u16,
        side: Side,
        to: PeerId,
        to_output: u16,
    ) {
        self.announce.edges.retain(|edge| {
            !((edge.from == from
                && edge.from_output == from_output
                && edge.side == side
                && edge.to == to
                && edge.to_output == to_output)
                || (edge.from == to
                    && edge.from_output == to_output
                    && edge.side == side.opposite()
                    && edge.to == from
                    && edge.to_output == from_output))
        });
    }

    /// Drop every edge occupying one output side, including its reciprocal.
    /// Used when a caller explicitly clears a slot rather than one seam.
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
        self.ensure_revision_room()?;
        let before = self.announce.edges.len();
        self.remove_slot(from, from_output, side);
        if self.announce.edges.len() == before {
            return Ok(None);
        }
        self.prune_alignments();
        self.announce.author = local;
        self.bump()?;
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
        let mut edges: Vec<LayoutEdge> = Vec::new();
        let local_edges: Vec<TopologyEdge> = self
            .announce
            .edges
            .iter()
            .filter(|edge| edge.from == local && output_ids.contains(&edge.from_output))
            .copied()
            .collect();
        for edge in local_edges {
            if self.presence(edge.to) == Some(NodePresence::Active) {
                edges.push(LayoutEdge {
                    from_output: edge.from_output,
                    side: edge.side,
                    to_peer: edge.to,
                    to_output: edge.to_output,
                });
                continue;
            }
            let Some((candidate, candidate_output)) = self.failover_target(&edge) else {
                continue;
            };
            let Some(local_output) = outputs.iter().find(|output| output.id == edge.from_output)
            else {
                continue;
            };
            let Some(candidate_node) = self
                .announce
                .nodes
                .iter()
                .find(|node| node.peer == candidate)
            else {
                continue;
            };
            // The gap left by skipped nodes is irrelevant; only the
            // perpendicular projection decides whether the cursor can
            // cross straight into the candidate.
            if perpendicular_overlap(local_output, edge.side, &node_output(candidate_node))
                .is_some()
            {
                edges.push(LayoutEdge {
                    from_output: edge.from_output,
                    side: edge.side,
                    to_peer: candidate,
                    to_output: candidate_output,
                });
            }
        }
        edges.sort_by_key(|edge| (edge.from_output, edge.side as u8));
        LayoutAnnounce {
            revision: self.announce.revision.max(1),
            outputs: outputs.to_vec(),
            edges,
        }
    }

    /// Follow same-side, same-output continuations through non-active
    /// nodes to the first active node. Returns None on a dead end or cycle.
    /// The stored topology is never mutated, so a node that becomes active
    /// again is routed to directly on the next projection.
    fn failover_target(&self, edge: &TopologyEdge) -> Option<(PeerId, u16)> {
        let mut visited = std::collections::HashSet::new();
        visited.insert(edge.from);
        let mut current = edge.to;
        let mut incoming_output = edge.to_output;
        loop {
            if !visited.insert(current) {
                return None;
            }
            if self.presence(current) == Some(NodePresence::Active) {
                return Some((current, incoming_output));
            }
            let continuation = self.announce.edges.iter().find(|candidate| {
                candidate.from == current
                    && candidate.from_output == incoming_output
                    && candidate.side == edge.side
            })?;
            current = continuation.to;
            incoming_output = continuation.to_output;
        }
    }

    fn ensure_revision_room(&self) -> Result<(), LayoutError> {
        if self.announce.revision >= u64::MAX - 1 {
            return Err(LayoutError::TopologyRevisionOverflow);
        }
        Ok(())
    }

    fn bump(&mut self) -> Result<(), LayoutError> {
        self.ensure_revision_room()?;
        self.announce.revision += 1;
        Ok(())
    }
}

/// True when no third output sits between `from` and `to` on `side` within
/// their shared perpendicular span. Stacked outputs that both touch the same
/// side remain valid neighbours; a display lying in front blocks farther ones.
fn seam_is_adjacent(
    from_peer: PeerId,
    from: &OutputAnnounce,
    side: Side,
    to_peer: PeerId,
    to: &OutputAnnounce,
    geometry: &std::collections::HashMap<PeerId, Vec<OutputAnnounce>>,
) -> bool {
    let Some(to_gap) = output_gap(from, side, to).filter(|gap| *gap >= 0) else {
        return false;
    };
    let Some((overlap_start, overlap_end)) = perpendicular_overlap(from, side, to) else {
        return false;
    };
    for (peer, outputs) in geometry {
        for blocker in outputs {
            if (*peer == from_peer && blocker.id == from.id)
                || (*peer == to_peer && blocker.id == to.id)
            {
                continue;
            }
            let Some(blocker_gap) = output_gap(from, side, blocker) else {
                continue;
            };
            if blocker_gap < 0 || blocker_gap >= to_gap {
                continue;
            }
            let Some((blocker_start, blocker_end)) = perpendicular_overlap(from, side, blocker)
            else {
                continue;
            };
            if blocker_start < overlap_end && overlap_start < blocker_end {
                return false;
            }
        }
    }
    true
}

fn output_gap(from: &OutputAnnounce, side: Side, to: &OutputAnnounce) -> Option<i32> {
    let from_right = from.x.saturating_add(i32::from(from.width));
    let from_bottom = from.y.saturating_add(i32::from(from.height));
    let to_right = to.x.saturating_add(i32::from(to.width));
    let to_bottom = to.y.saturating_add(i32::from(to.height));
    Some(match side {
        Side::Right => to.x.checked_sub(from_right)?,
        Side::Left => from.x.checked_sub(to_right)?,
        Side::Bottom => to.y.checked_sub(from_bottom)?,
        Side::Top => from.y.checked_sub(to_bottom)?,
    })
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
    let mut directed = std::collections::HashSet::new();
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
        if !directed.insert((
            edge.from,
            edge.from_output,
            edge.side,
            edge.to,
            edge.to_output,
        )) {
            return Err(LayoutError::DuplicateEdge {
                from_output: edge.from_output,
                side: edge.side,
            });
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
    let mut calibration_keys = std::collections::HashSet::new();
    for calibration in &announce.alignments {
        if !calibration_keys.insert(calibration.key.clone()) {
            return Err(LayoutError::InvalidCalibration);
        }
        let seam_exists = announce.edges.iter().any(|edge| {
            edge.from == calibration.key.first.peer
                && edge.from_output == calibration.key.first.output
                && edge.side == calibration.key.first.side
                && edge.to == calibration.key.second.peer
                && edge.to_output == calibration.key.second.output
                && edge.side.opposite() == calibration.key.second.side
        });
        if !seam_exists {
            return Err(LayoutError::InvalidCalibration);
        }
        SeamCalibration::new(
            calibration.key.clone(),
            calibration.geometry.clone(),
            calibration.u0,
            calibration.u1,
            calibration.v0,
            calibration.v1,
        )
        .map_err(|_| LayoutError::InvalidCalibration)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use limina_proto::{GeometryFingerprint, SeamEnd};

    #[test]
    fn multiple_calibrations_apply_in_one_revision() {
        let a = PeerId([1; 16]);
        let b = PeerId([2; 16]);
        let c = PeerId([3; 16]);
        let output = |x: i32| OutputAnnounce {
            id: 0,
            x,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");
        let ab = SeamKey::new(
            SeamEnd {
                peer: a,
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: b,
                output: 0,
                side: Side::Left,
            },
        );
        let bc = SeamKey::new(
            SeamEnd {
                peer: b,
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: c,
                output: 0,
                side: Side::Left,
            },
        );
        let calibration = |key: SeamKey, left: i32, right: i32| {
            SeamCalibration::new(
                key,
                GeometryFingerprint::new("net", &output(left), &output(right)),
                100.0,
                900.0,
                200.0,
                800.0,
            )
            .expect("calibration")
        };
        let ab_calibration = calibration(ab.clone(), 0, 1920);
        let bc_calibration = calibration(bc.clone(), 1920, 3840);
        let before = topology.revision();
        let announce = topology
            .set_calibrations(a, vec![ab_calibration.clone(), bc_calibration.clone()])
            .expect("atomic set");
        assert_eq!(announce.revision, before + 1);
        assert_eq!(topology.calibrations().len(), 2);

        let settled = topology.announcement();
        let missing = SeamKey::new(
            SeamEnd {
                peer: a,
                output: 0,
                side: Side::Right,
            },
            SeamEnd {
                peer: c,
                output: 0,
                side: Side::Left,
            },
        );
        assert!(
            topology
                .set_calibrations(a, vec![calibration(missing, 0, 1920)])
                .is_err()
        );
        assert_eq!(topology.announcement(), settled);

        let mut invalid = ab_calibration.clone();
        invalid.u0 = invalid.u1;
        assert!(topology.set_calibrations(a, vec![invalid]).is_err());
        assert_eq!(topology.announcement(), settled);

        assert!(
            topology
                .set_calibrations(a, vec![ab_calibration.clone(), ab_calibration.clone()])
                .is_err()
        );
        assert_eq!(topology.announcement(), settled);

        let mut replacement = ab_calibration.clone();
        replacement.u0 = 150.0;
        replacement.u1 = 850.0;
        let before_replace = topology.revision();
        let replaced = topology
            .set_calibrations(a, vec![replacement])
            .expect("replace existing calibration");
        assert_eq!(replaced.revision, before_replace + 1);
        assert_eq!(topology.calibrations().len(), 2);
        assert_eq!(topology.calibration(&ab).expect("ab").u0, 150.0);

        let settled = topology.announcement();
        assert_eq!(
            topology
                .set_calibrations(a, Vec::new())
                .expect("empty batch"),
            settled
        );
        assert_eq!(topology.announcement(), settled);

        topology.announce.revision = u64::MAX - 1;
        let settled = topology.announcement();
        assert_eq!(
            topology.set_calibrations(a, vec![ab_calibration.clone()]),
            Err(LayoutError::TopologyRevisionOverflow)
        );
        assert_eq!(topology.announcement(), settled);
        assert_eq!(
            topology.clear_calibration(a, &ab),
            Err(LayoutError::TopologyRevisionOverflow)
        );
        assert_eq!(topology.announcement(), settled);
    }

    #[test]
    fn every_mutation_rejects_the_last_legal_revision_without_changes() {
        macro_rules! assert_overflow {
            ($topology:ident, $call:expr) => {{
                $topology.announce.revision = u64::MAX - 1;
                let settled = $topology.announcement();
                assert_eq!($call, Err(LayoutError::TopologyRevisionOverflow));
                assert_eq!($topology.announcement(), settled);
            }};
        }

        let a = PeerId([1; 16]);
        let b = PeerId([2; 16]);
        let c = PeerId([3; 16]);
        let output = |x: i32| OutputAnnounce {
            id: 0,
            x,
            y: 0,
            width: 1920,
            height: 1080,
            scale_milli: 1000,
            seat: "seat0".to_owned(),
        };
        let mut topology = Topology::empty(a, "a");
        topology.upsert_node(b, "b").expect("b");
        topology.upsert_node(c, "c").expect("c");
        topology.set_edge(a, a, Side::Right, b).expect("a-b");
        topology.set_edge(a, b, Side::Right, c).expect("b-c");

        assert_overflow!(topology, topology.upsert_node(b, "renamed").map(|_| ()));
        assert_overflow!(
            topology,
            topology
                .sync_edges_from_positions(a, &[(a, 1920, 1080), (b, 1920, 1080), (c, 1920, 1080)],)
                .map(|_| ())
        );
        assert_overflow!(
            topology,
            topology
                .sync_edges_from_outputs(
                    a,
                    &[
                        (a, vec![output(0)]),
                        (b, vec![output(1920)]),
                        (c, vec![output(3840)]),
                    ],
                )
                .map(|_| ())
        );
        assert_overflow!(topology, topology.set_aligned(a, true).map(|_| ()));
        assert_overflow!(topology, topology.set_position(a, b, 10, 20).map(|_| ()));
        assert_overflow!(topology, topology.remove_node(b).map(|_| ()));
        assert_overflow!(
            topology,
            topology.set_presence(b, NodePresence::Away).map(|_| ())
        );
        assert_overflow!(
            topology,
            topology.clear_edge_output(b, b, 0, Side::Right).map(|_| ())
        );
        assert_overflow!(
            topology,
            topology.set_edge(a, a, Side::Right, c).map(|_| ())
        );
        assert_overflow!(
            topology,
            topology
                .assign_edge_outputs(a, a, 0, Side::Right, c, 0)
                .map(|_| ())
        );
    }

    #[test]
    fn edge_spec_peer_hex_rejects_multibyte_utf8_without_panicking() {
        let multibyte = "中文中文中文中文中文中文中文中文中";
        assert!(parse_edge_specs(&[format!("0:right:{multibyte}:0")]).is_err());
        let valid = parse_edge_specs(&["0:right:00112233445566778899aabbccddeeff:1".to_owned()])
            .expect("valid spec");
        assert_eq!(
            valid[0].to_peer,
            PeerId([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ])
        );
    }
}
