use std::path::Path;
use std::process::ExitCode;

use limina_ipc::{Command, Status};

use crate::cli::PeerCommand;
use crate::support::{fail_for, fetch_status_detailed, resolve_peer_target, send_reply};

fn pinned_address(value: &str) -> Result<String, String> {
    limina_config::normalize_peer_address(value).map_err(|_| {
        "connection address must be host:port or [IPv6]:port with a port from 1 to 65535".to_owned()
    })
}

fn pin_request(status: &Status, peer: &str, address: &str) -> Result<Command, String> {
    let peer_id = resolve_peer_target(status, peer)?;
    let address = pinned_address(address)?;
    Ok(Command::SetPeerPinnedAddress {
        peer_id,
        address: Some(address),
    })
}

fn unpin_request(status: &Status, peer: &str) -> Result<Command, String> {
    let peer_id = resolve_peer_target(status, peer)?;
    Ok(Command::SetPeerPinnedAddress {
        peer_id,
        address: None,
    })
}

pub(crate) fn peer_command(socket: &Path, action: PeerCommand) -> ExitCode {
    let json = match &action {
        PeerCommand::Pin { json, .. } | PeerCommand::Unpin { json, .. } => *json,
    };
    let status = match fetch_status_detailed(socket) {
        Ok(status) => status,
        Err(err) => return err.exit(json),
    };
    let command = match action {
        PeerCommand::Pin { peer, address, .. } => pin_request(&status, &peer, &address),
        PeerCommand::Unpin { peer, .. } => unpin_request(&status, &peer),
    };
    match command {
        Ok(command) => send_reply(socket, &command, json),
        Err(err) => fail_for(json, err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::hex;
    use crate::test_support::peer;
    use limina_ipc::PeerView;
    #[cfg(unix)]
    use limina_ipc::Reply;

    fn status() -> Status {
        Status {
            local_peer_id: hex(&peer(1).0),
            local_name: Some("Studio".to_owned()),
            peers: vec![PeerView {
                peer_id: hex(&peer(2).0),
                name: "desk".to_owned(),
                address: Some("198.51.100.10:29381".to_owned()),
                pinned_address: None,
                connected: true,
                app_version: None,
                rtt_ms: None,
                rttvar_ms: None,
            }],
            ..Status::default()
        }
    }

    #[test]
    fn pin_and_unpin_requests_resolve_peer_and_build_commands() {
        let status = status();
        let pinned = pin_request(&status, "DESK", " 203.0.113.10:29381 ").expect("pin request");
        assert_eq!(
            pinned,
            Command::SetPeerPinnedAddress {
                peer_id: hex(&peer(2).0),
                address: Some("203.0.113.10:29381".to_owned()),
            }
        );
        let json = serde_json::to_value(&pinned).expect("command JSON");
        assert_eq!(json["cmd"], "set_peer_pinned_address");
        assert_eq!(json["peer_id"], hex(&peer(2).0));
        assert_eq!(json["address"], "203.0.113.10:29381");

        let unpinned = unpin_request(&status, &hex(&peer(2).0)).expect("unpin request");
        assert_eq!(
            unpinned,
            Command::SetPeerPinnedAddress {
                peer_id: hex(&peer(2).0),
                address: None,
            }
        );
        let json = serde_json::to_value(&unpinned).expect("clear command JSON");
        assert_eq!(json["cmd"], "set_peer_pinned_address");
        assert!(json.get("address").is_none());
    }

    #[test]
    fn pinned_address_matches_config_validation() {
        assert_eq!(
            pinned_address(" [2001:db8::1]:29381 ").expect("IPv6 host port"),
            "[2001:db8::1]:29381"
        );
        assert_eq!(
            pinned_address("203.0.113.10:65535").expect("maximum port"),
            "203.0.113.10:65535"
        );
        for invalid in [
            "   ",
            "desk",
            "desk:",
            "desk:0",
            "desk:65536",
            "desk:99999",
            "2001:db8::1:29381",
            "[2001:db8::1]",
            "bad address:1",
            "bad\taddress:1",
            "bad\naddress:1",
        ] {
            assert!(
                pinned_address(invalid).is_err(),
                "accepted invalid connection address {invalid:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn peer_command_dispatches_pin_and_unpin_over_control_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).expect("bind control socket");
        let base = status();
        let peer_id = hex(&peer(2).0);
        let server_status = base.clone();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept control client");
                let mut reader = BufReader::new(stream.try_clone().expect("clone control stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read hello");
                let hello: serde_json::Value =
                    serde_json::from_str(line.trim()).expect("hello JSON");
                assert_eq!(hello["cmd"], "hello");
                stream
                    .write_all(b"{\"ok\":true,\"message\":\"hello\"}\n")
                    .expect("write hello reply");
                line.clear();
                reader.read_line(&mut line).expect("read request");
                let request: serde_json::Value =
                    serde_json::from_str(line.trim()).expect("request JSON");
                let mut current = server_status.clone();
                let reply = match request["cmd"].as_str() {
                    Some("status") => Reply::ok("status", Some(current)),
                    Some("set_peer_pinned_address") => {
                        let pinned = request
                            .get("address")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        for view in &mut current.peers {
                            view.pinned_address = pinned.clone();
                        }
                        Reply::ok("updated", Some(current))
                    }
                    other => panic!("unexpected command {other:?}"),
                };
                let text = serde_json::to_string(&reply).expect("reply JSON") + "\n";
                stream
                    .write_all(text.as_bytes())
                    .expect("write control reply");
                seen.push(request);
            }
            seen
        });
        assert_eq!(
            peer_command(
                &socket,
                PeerCommand::Pin {
                    peer: "desk".to_owned(),
                    address: " 203.0.113.10:29381 ".to_owned(),
                    json: true,
                },
            ),
            ExitCode::SUCCESS
        );
        assert_eq!(
            peer_command(
                &socket,
                PeerCommand::Unpin {
                    peer: "desk".to_owned(),
                    json: true,
                },
            ),
            ExitCode::SUCCESS
        );
        let seen = server.join().expect("mock server");
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[1]["cmd"], "set_peer_pinned_address");
        assert_eq!(seen[1]["peer_id"], peer_id);
        assert_eq!(seen[1]["address"], "203.0.113.10:29381");
        assert_eq!(seen[3]["cmd"], "set_peer_pinned_address");
        assert_eq!(seen[3]["peer_id"], peer_id);
        assert!(seen[3].get("address").is_none());
    }

    #[test]
    fn pin_rejects_invalid_address_local_target_and_unknown_device() {
        let status = status();
        for address in [
            "",
            "   ",
            "bad address:1",
            "bad\naddress:1",
            &"a".repeat(257),
        ] {
            assert!(
                pin_request(&status, "desk", address).is_err(),
                "address {address:?} must be rejected"
            );
        }
        for target in ["Studio", "missing"] {
            assert!(pin_request(&status, target, "203.0.113.10:29381").is_err());
            assert!(unpin_request(&status, target).is_err());
        }
    }
}
