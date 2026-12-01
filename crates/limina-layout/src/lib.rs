//! N-machine layout graph and edge resolution.
//! Layout is advisory: it maps a controller-side edge to a peer/output. It
//! never grants focus; the session state machine still owns that decision.

#![forbid(unsafe_code)]

use limina_proto::{LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    StaleRevision,
    DuplicateOutput(u16),
    UnknownOutput(u16),
    DuplicateEdge { from_output: u16, side: Side },
    RevisionOverflow,
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    fn output(id: u16) -> OutputAnnounce {
        OutputAnnounce {
            id,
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
