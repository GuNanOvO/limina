//! Local layout projection and edge resolution.

use limina_proto::{LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side};

use crate::topology::LayoutError;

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
            if !seen.insert((edge.from_output, edge.side, edge.to_peer, edge.to_output)) {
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

    /// All neighbours sharing one physical output side. Calibration ranges
    /// select one of them from the pointer coordinate.
    pub fn resolve_all(&self, from_output: u16, side: Side) -> impl Iterator<Item = &LayoutEdge> {
        self.edges
            .iter()
            .filter(move |edge| edge.from_output == from_output && edge.side == side)
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self::new()
    }
}
