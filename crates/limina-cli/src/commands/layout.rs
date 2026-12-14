use limina_ipc::Command;
use limina_proto::{LayoutAnnounce, LayoutEdge, OutputAnnounce, Side};

use crate::support::parse_peer_id;

pub(crate) fn layout_command(revision: u64, raw_edges: &[String]) -> Result<Command, String> {
    if raw_edges.is_empty() {
        return Err(
            "layout requires at least one --edge; refusing to clear all layout edges".to_owned(),
        );
    }
    let mut edges = Vec::with_capacity(raw_edges.len());
    for raw in raw_edges {
        let mut fields = raw.split(':');
        let from = fields
            .next()
            .ok_or("layout edge missing from-output")?
            .parse::<u16>()
            .map_err(|_| "invalid from-output")?;
        let side = match fields.next().ok_or("layout edge missing side")? {
            "left" | "Left" => Side::Left,
            "right" | "Right" => Side::Right,
            "top" | "Top" => Side::Top,
            "bottom" | "Bottom" => Side::Bottom,
            other => return Err(format!("invalid side: {other}")),
        };
        let peer_hex = fields.next().ok_or("layout edge missing peer")?;
        if peer_hex.len() != 32 {
            return Err("peer id must be 32 hex characters".to_owned());
        }
        let peer = parse_peer_id(peer_hex).ok_or("invalid peer id")?;
        let to = fields
            .next()
            .ok_or("layout edge missing to-output")?
            .parse::<u16>()
            .map_err(|_| "invalid to-output")?;
        if fields.next().is_some() {
            return Err("too many layout edge fields".to_owned());
        }
        edges.push(LayoutEdge {
            from_output: from,
            side,
            to_peer: peer,
            to_output: to,
        });
    }
    Ok(Command::Layout {
        announce: LayoutAnnounce {
            revision,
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
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CommandLine;
    use crate::support::hex;
    use crate::test_support::{parse_cli, peer};

    #[test]
    fn parses_legacy_layout_command() {
        let peer_hex = hex(&peer(2).0);
        let edge = format!("0:right:{peer_hex}:1");
        let command = parse_cli(&["limina", "layout", "--revision", "4", "--edge", &edge]);
        let CommandLine::Layout {
            revision,
            edge: edges,
            yes: false,
        } = command
        else {
            panic!("legacy layout");
        };
        assert_eq!(revision, 4);
        let command = layout_command(revision, &edges).expect("layout command");
        let Command::Layout { announce } = command else {
            panic!("layout command variant");
        };
        assert_eq!(announce.revision, 4);
        assert_eq!(
            announce.edges,
            vec![LayoutEdge {
                from_output: 0,
                side: Side::Right,
                to_peer: peer(2),
                to_output: 1,
            }]
        );
    }

    #[test]
    fn layout_without_edges_is_rejected_and_yes_is_parsed() {
        let err = layout_command(1, &[]).expect_err("empty layout");
        assert!(err.contains("--edge"));
        assert!(err.contains("clear all layout edges"));
        assert!(matches!(
            parse_cli(&["limina", "layout", "--yes"]),
            CommandLine::Layout {
                revision: 1,
                edge,
                yes: true,
            } if edge.is_empty()
        ));
        assert!(matches!(
            parse_cli(&["limina", "layout", "-y"]),
            CommandLine::Layout { yes: true, .. }
        ));
    }
}
