use clap::Parser;
use limina_ipc::PeerOutputs;
use limina_proto::{
    LayoutAnnounce, LayoutEdge, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyEdge,
    TopologyNode,
};

use crate::cli::{Cli, CommandLine};
use crate::support::hex;

pub(crate) fn parse_cli(args: &[&str]) -> CommandLine {
    Cli::try_parse_from(args).expect("cli parses").command
}

pub(crate) fn peer(byte: u8) -> PeerId {
    PeerId([byte; 16])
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

pub(crate) fn layout_hint_fixture() -> (LayoutAnnounce, Vec<PeerOutputs>) {
    let layout = LayoutAnnounce {
        revision: 4,
        outputs: vec![output(0), output(1)],
        edges: vec![
            LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: peer(2),
                to_output: 0,
            },
            LayoutEdge {
                from_output: 1,
                side: Side::Left,
                to_peer: peer(0xab),
                to_output: 0,
            },
        ],
    };
    let peer_outputs = vec![PeerOutputs {
        peer_id: hex(&peer(2).0),
        revision: 3,
        outputs: vec![output(0), output(1)],
    }];
    (layout, peer_outputs)
}

pub(crate) fn topology_graph() -> TopologyAnnounce {
    TopologyAnnounce {
        revision: 9,
        author: peer(1),
        nodes: vec![
            TopologyNode {
                peer: peer(1),
                name: "local".to_owned(),
                x: 0,
                y: 0,

                presence: Default::default(),
                hidden_outputs: Vec::new(),
            },
            TopologyNode {
                peer: peer(2),
                name: "desk".to_owned(),
                x: 1920,
                y: 0,

                presence: Default::default(),
                hidden_outputs: Vec::new(),
            },
            TopologyNode {
                peer: peer(0xab),
                name: "tablet".to_owned(),
                x: 0,
                y: 1080,

                presence: Default::default(),
                hidden_outputs: Vec::new(),
            },
            TopologyNode {
                peer: peer(0xac),
                name: "watch".to_owned(),
                x: 0,
                y: 2160,

                presence: Default::default(),
                hidden_outputs: Vec::new(),
            },
        ],
        edges: Vec::new(),
        aligned: true,
        alignments: Vec::new(),
    }
}

pub(crate) fn topology_edge(
    from: PeerId,
    side: Side,
    to: PeerId,
    from_output: u16,
    to_output: u16,
) -> TopologyEdge {
    TopologyEdge {
        from,
        side,
        to,
        from_output,
        to_output,
    }
}
