#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use limina_ipc::{NetworkView, PairingInfo, PeerOutputs, Reply, Status};
use limina_proto::{
    LayoutAnnounce, OutputAnnounce, PeerId, Side, TopologyAnnounce, TopologyEdge, TopologyNode,
};

static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);

fn temp_socket(label: &str) -> PathBuf {
    let id = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "limina-cli-{label}-{}-{id}.sock",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    path
}

fn run_limina(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_limina"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run limina")
}

fn accept_hello(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>) {
    let mut request = String::new();
    reader.read_line(&mut request).expect("read hello");
    let value: serde_json::Value = serde_json::from_str(request.trim()).expect("decode hello");
    assert_eq!(value["cmd"], "hello");
    let text =
        serde_json::to_string(&limina_ipc::Reply::ok("hello", None)).expect("encode hello reply");
    stream
        .write_all(text.as_bytes())
        .expect("write hello reply");
    stream.write_all(b"\n").expect("write hello newline");
    stream.flush().expect("flush hello reply");
}

fn error_reply_server(path: PathBuf) -> JoinHandle<()> {
    let listener = UnixListener::bind(&path).expect("bind test socket");
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept control client");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        accept_hello(&mut stream, &mut reader);
        let mut request = String::new();
        reader.read_line(&mut request).expect("read request");
        let reply =
            serde_json::to_string(&limina_ipc::Reply::error("command rejected: test failure"))
                .expect("encode reply");
        stream.write_all(reply.as_bytes()).expect("write reply");
        stream.write_all(b"\n").expect("write newline");
        stream.flush().expect("flush reply");
    })
}

fn assert_rejected_without_connection(output: &Output, expected: &[&str]) {
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "stdout should stay empty: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for needle in expected {
        assert!(
            stderr.contains(needle),
            "stderr missing {needle:?}:\n{stderr}"
        );
    }
    assert!(
        !stderr.contains("cannot connect to the Limina control socket"),
        "destructive command reached the control socket:\n{stderr}"
    );
}

fn base_status() -> Status {
    let local = PeerId([1; 16]);
    let desk = PeerId([2; 16]);
    let network_id = "0123456789abcdef0123456789abcdef".to_owned();
    let output = OutputAnnounce {
        id: 0,
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_milli: 1000,
        seat: "seat0".to_owned(),
    };
    let topology = TopologyAnnounce {
        revision: 1,
        author: local,
        nodes: vec![
            TopologyNode {
                peer: local,
                name: "Studio".to_owned(),
                x: 0,
                y: 0,
                presence: Default::default(),
            },
            TopologyNode {
                peer: desk,
                name: "desk".to_owned(),
                x: 1920,
                y: 0,
                presence: Default::default(),
            },
        ],
        edges: vec![
            TopologyEdge {
                from: local,
                side: Side::Right,
                to: desk,
                from_output: 0,
                to_output: 0,
            },
            TopologyEdge {
                from: desk,
                side: Side::Left,
                to: local,
                from_output: 0,
                to_output: 0,
            },
        ],
        aligned: true,
    };
    Status {
        role: "local".to_owned(),
        local_peer_id: "01".repeat(16),
        local_name: Some("Studio".to_owned()),
        mode: "Focus: self".to_owned(),
        presence: "active".to_owned(),
        capture: "on".to_owned(),
        capture_effective: true,
        connected: true,
        enabled: true,
        active_network: Some(network_id.clone()),
        networks: vec![NetworkView {
            id: network_id,
            name: "Home".to_owned(),
            active: true,
            closed: false,
            membership_epoch: 1,
            members: Vec::new(),
            topology: Some(topology.clone()),
        }],
        topology: Some(topology),
        layout: Some(LayoutAnnounce {
            revision: 1,
            outputs: vec![output.clone()],
            edges: Vec::new(),
        }),
        peer_outputs: vec![PeerOutputs {
            peer_id: "02".repeat(16),
            revision: 1,
            outputs: vec![output],
        }],
        pairing_active: false,
        pairing_result: Some("Device added".to_owned()),
        blocked_shortcuts: vec!["Super+L".to_owned()],
        ..Status::default()
    }
}

fn pair_start_status() -> Status {
    let mut status = base_status();
    status.pairing_active = true;
    status.pairing_result = None;
    status.pairing = Some(PairingInfo {
        code: "12345678".to_owned(),
        address: "127.0.0.1:7382".to_owned(),
        network_id: Some("0123456789abcdef0123456789abcdef".to_owned()),
        network_name: Some("Home".to_owned()),
        expires_at_unix_ms: None,
        source: None,
        single_use: true,
    });
    status
}

fn mock_control_server(
    path: PathBuf,
    base: Status,
    start: Status,
    pair_wait: Option<Status>,
    error_reply: Option<String>,
) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let listener = UnixListener::bind(&path).expect("bind mock control socket");
    listener
        .set_nonblocking(true)
        .expect("make mock socket nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = thread::spawn(move || {
        let mut waiting_for_pair = false;
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone mock stream"));
                    accept_hello(&mut stream, &mut reader);
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        continue;
                    }
                    let command: serde_json::Value =
                        serde_json::from_str(request.trim()).unwrap_or_default();
                    let cmd = command
                        .get("cmd")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let reply = if let Some(message) = error_reply.as_ref() {
                        Reply::error(message.clone())
                    } else if cmd == "pair_start" {
                        waiting_for_pair = true;
                        Reply::ok("pairing code 12345678", Some(start.clone()))
                    } else if cmd == "status" && waiting_for_pair {
                        waiting_for_pair = false;
                        Reply::ok(
                            "status",
                            Some(pair_wait.clone().unwrap_or_else(|| base.clone())),
                        )
                    } else {
                        if cmd != "status" {
                            waiting_for_pair = false;
                        }
                        Reply::ok("ok", Some(base.clone()))
                    };
                    let text = serde_json::to_string(&reply).expect("encode mock reply");
                    stream.write_all(text.as_bytes()).expect("write mock reply");
                    stream.write_all(b"\n").expect("write mock newline");
                    stream.flush().expect("flush mock reply");
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (stop, handle)
}

fn scripted_server(path: PathBuf, replies: Vec<Option<Reply>>) -> JoinHandle<()> {
    let listener = UnixListener::bind(&path).expect("bind scripted mock socket");
    thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().expect("accept scripted client");
            let mut reader = BufReader::new(stream.try_clone().expect("clone scripted stream"));
            accept_hello(&mut stream, &mut reader);
            let mut request = String::new();
            reader
                .read_line(&mut request)
                .expect("read scripted request");
            if let Some(reply) = reply {
                let text = serde_json::to_string(&reply).expect("encode scripted reply");
                stream
                    .write_all(text.as_bytes())
                    .expect("write scripted reply");
                stream.write_all(b"\n").expect("write scripted newline");
                stream.flush().expect("flush scripted reply");
            }
        }
    })
}

fn socket_args(path: &str, command: &[&str]) -> Vec<String> {
    let mut args = vec!["--control-socket".to_owned(), path.to_owned()];
    args.extend(command.iter().map(|arg| (*arg).to_owned()));
    args
}

fn run_owned(args: &[String]) -> Output {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_limina(&args)
}

fn parse_single_json(text: &str) -> serde_json::Value {
    serde_json::from_str(text.trim())
        .unwrap_or_else(|err| panic!("expected one JSON document: {err}\n{text}"))
}

fn stop_server(path: &PathBuf, stop: Arc<AtomicBool>, handle: JoinHandle<()>) {
    stop.store(true, Ordering::Relaxed);
    handle.join().expect("join mock server");
    let _ = fs::remove_file(path);
}

fn capture_requests_server(
    path: PathBuf,
    requests: usize,
    first_is_status: bool,
) -> JoinHandle<Vec<serde_json::Value>> {
    let listener = UnixListener::bind(&path).expect("bind capture socket");
    thread::spawn(move || {
        let mut captured = Vec::with_capacity(requests);
        for index in 0..requests {
            let (mut stream, _) = listener.accept().expect("accept capture client");
            let mut reader = BufReader::new(stream.try_clone().expect("clone capture stream"));
            accept_hello(&mut stream, &mut reader);
            let mut request = String::new();
            reader
                .read_line(&mut request)
                .expect("read capture request");
            let value: serde_json::Value =
                serde_json::from_str(request.trim()).expect("decode capture request");
            let reply = if index == 0 && first_is_status {
                Reply::ok("status", Some(base_status()))
            } else {
                Reply::ok("ok", Some(base_status()))
            };
            let text = serde_json::to_string(&reply).expect("encode capture reply");
            stream
                .write_all(text.as_bytes())
                .expect("write capture reply");
            stream.write_all(b"\n").expect("write capture newline");
            stream.flush().expect("flush capture reply");
            captured.push(value);
        }
        captured
    })
}

#[test]
fn topology_move_sends_set_topology_preserving_links_and_emits_json() {
    let path = temp_socket("topology-move");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 2, true);
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "topology",
        "move",
        "DESK",
        "--x",
        "3000",
        "--y",
        "-240",
        "--json",
    ]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(
        output.status.success(),
        "topology move failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let reply = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(reply["ok"], true);
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["cmd"], "status");
    assert_eq!(captured[1]["cmd"], "set_topology");
    assert_eq!(
        captured[1]["expected_network_id"],
        "0123456789abcdef0123456789abcdef"
    );
    assert_eq!(captured[1]["expected_revision"], 1);
    let topology = &captured[1]["topology"];
    assert_eq!(topology["nodes"].as_array().expect("nodes").len(), 2);
    assert_eq!(topology["edges"].as_array().expect("edges").len(), 2);
    let desk = topology["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|node| node["name"] == "desk")
        .expect("desk node");
    assert_eq!(desk["x"], 3000);
    assert_eq!(desk["y"], -240);
}

#[test]
fn network_rename_resolves_name_and_emits_json() {
    let path = temp_socket("network-rename");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 2, true);
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "network",
        "rename",
        "home",
        " Office ",
        "--json",
    ]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(
        output.status.success(),
        "network rename failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let reply = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(reply["ok"], true);
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["cmd"], "status");
    assert_eq!(captured[1]["cmd"], "network_rename");
    assert_eq!(captured[1]["id"], "0123456789abcdef0123456789abcdef");
    assert_eq!(captured[1]["name"], " Office ");
}

#[test]
fn topology_link_and_unlink_send_guard_payloads() {
    for verb in ["link", "unlink"] {
        let path = temp_socket(&format!("topology-{verb}"));
        let path_text = path.to_string_lossy().into_owned();
        let server = capture_requests_server(path.clone(), 2, true);
        let command: Vec<&str> = if verb == "link" {
            vec!["topology", "link", "desk", "--side", "right", "--json"]
        } else {
            vec!["topology", "unlink", "desk", "--side", "right", "--json"]
        };
        let output = run_owned(&socket_args(&path_text, &command));
        let captured = server.join().expect("join capture server");
        let _ = fs::remove_file(&path);
        assert!(
            output.status.success(),
            "topology {verb} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0]["cmd"], "status");
        assert_eq!(captured[1]["cmd"], "set_topology");
        assert_eq!(
            captured[1]["expected_network_id"],
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(captured[1]["expected_revision"], 1);
    }
}

#[test]
fn topology_guarded_edit_rejection_is_structured_json() {
    let path = temp_socket("topology-guard-rejection");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok("status", Some(base_status()))),
            Some(
                limina_ipc::Reply::coded(
                    limina_ipc::ReplyCode::TopologyRejected,
                    "topology revision changed since it was read",
                )
                .with_param("network", "0123456789abcdef0123456789abcdef"),
            ),
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "topology",
        "move",
        "DESK",
        "--x",
        "3000",
        "--y",
        "-240",
        "--json",
    ]);
    handle.join().expect("join guarded topology reply server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["code"], "topology_rejected");
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| message.contains("revision"))
    );
}

#[test]
fn remote_sas_json_patches_only_the_switch() {
    let path = temp_socket("remote-sas");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 1, false);
    let output = run_limina(&["--control-socket", &path_text, "remote-sas", "on", "--json"]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(output.status.success());
    let reply = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(reply["ok"], true);
    assert_eq!(captured[0]["cmd"], "update_settings");
    assert_eq!(captured[0]["patch"]["remote_sas"], true);
}

#[test]
fn remote_unlock_grace_json_patches_only_supplied_grace() {
    let path = temp_socket("remote-unlock-grace");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 1, false);
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "remote-unlock",
        "on",
        "--keep-after-unlock",
        "--grace-ms",
        "60000",
        "--json",
    ]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(output.status.success());
    let reply = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(reply["ok"], true);
    assert_eq!(captured[0]["cmd"], "update_settings");
    assert_eq!(captured[0]["patch"]["remote_unlock"], true);
    assert_eq!(
        captured[0]["patch"]["remote_unlock_keep_after_unlock"],
        true
    );
    assert_eq!(captured[0]["patch"]["remote_unlock_grace_ms"], 60000);

    let path = temp_socket("remote-unlock-no-grace");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 1, false);
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "remote-unlock",
        "on",
        "--json",
    ]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(output.status.success());
    assert_eq!(captured[0]["cmd"], "update_settings");
    assert!(captured[0]["patch"].get("remote_unlock_grace_ms").is_none());
    assert!(
        captured[0]["patch"]
            .get("remote_unlock_keep_after_unlock")
            .is_none(),
        "omitting --keep-after-unlock must preserve the daemon value"
    );
}

#[test]
fn remote_unlock_grace_alone_preserves_keep_after_unlock() {
    let path = temp_socket("remote-unlock-grace-only");
    let path_text = path.to_string_lossy().into_owned();
    let server = capture_requests_server(path.clone(), 1, false);
    let output = run_limina(&[
        "--control-socket",
        &path_text,
        "remote-unlock",
        "on",
        "--grace-ms",
        "5000",
        "--json",
    ]);
    let captured = server.join().expect("join capture server");
    let _ = fs::remove_file(&path);
    assert!(output.status.success());
    assert_eq!(captured[0]["cmd"], "update_settings");
    assert_eq!(captured[0]["patch"]["remote_unlock"], true);
    assert_eq!(captured[0]["patch"]["remote_unlock_grace_ms"], 5000);
    assert!(
        captured[0]["patch"]
            .get("remote_unlock_keep_after_unlock")
            .is_none(),
        "grace-only update must not reset keep_after_unlock"
    );
}

#[test]
fn remote_unlock_grace_rejects_invalid_values_without_connecting() {
    let path = temp_socket("remote-unlock-grace-invalid");
    let path_text = path.to_string_lossy().into_owned();
    for (args, expected) in [
        (
            vec![
                "--control-socket",
                path_text.as_str(),
                "remote-unlock",
                "on",
                "--grace-ms",
                "300001",
                "--json",
            ],
            vec!["--grace-ms", "300000"],
        ),
        (
            vec![
                "--control-socket",
                path_text.as_str(),
                "remote-unlock",
                "off",
                "--grace-ms",
                "1000",
                "--json",
            ],
            vec!["--grace-ms", "remote-unlock on"],
        ),
    ] {
        let output = run_limina(&args);
        assert_rejected_without_connection(&output, &expected);
        let error = parse_single_json(&String::from_utf8_lossy(&output.stderr));
        assert_eq!(error["ok"], false);
    }
}

#[test]
fn diag_json_reports_helper_handles_and_input_latency() {
    let path = temp_socket("diag-metrics");
    let mut status = base_status();
    status.helper_metrics = Some(limina_ipc::HelperMetrics {
        open_fds: Some(17),
        open_handles: None,
        collected_at_ms: 2,
    });
    status.input_latency_p50_ms = Some(12);
    status.input_latency_p99_ms = Some(48);
    status.input_latency_samples = 200;
    let (stop, handle) = mock_control_server(path.clone(), status, pair_start_status(), None, None);
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&["--control-socket", &path_text, "diag", "--json"]);
    stop_server(&path, stop, handle);
    assert!(output.status.success(), "diag failed");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("diag JSON");
    assert_eq!(report["daemon"]["helper_metrics"]["open_fds"], 17);
    assert_eq!(report["daemon"]["input_latency"]["p50_ms"], 12);
    assert_eq!(report["daemon"]["input_latency"]["p99_ms"], 48);
    assert_eq!(report["daemon"]["input_latency"]["samples"], 200);
}

#[test]
fn status_json_is_exactly_the_status_object_and_help_is_grouped() {
    let path = temp_socket("status-exact-json");
    let (stop, handle) =
        mock_control_server(path.clone(), base_status(), pair_start_status(), None, None);
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&["--control-socket", &path_text, "status", "--json"]);
    stop_server(&path, stop, handle);
    assert!(output.status.success(), "status failed");
    let actual: serde_json::Value = serde_json::from_slice(&output.stdout).expect("status JSON");
    let expected = serde_json::to_value(base_status()).expect("expected status");
    assert_eq!(actual, expected);
    assert!(actual.get("capabilities").is_none());

    let help = run_limina(&["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    for heading in [
        "STATUS & DIAGNOSTICS",
        "PAIRING & NETWORKS",
        "TOPOLOGY & SWITCHING",
        "SETTINGS",
    ] {
        assert!(text.contains(heading), "help missing {heading}: {text}");
    }
    assert!(text.contains("limina pair join 12345678"));
    assert!(!text.contains("privileged helper"));
}

#[test]
fn failed_reply_is_written_to_stderr() {
    let path = temp_socket("error-reply");
    let server = error_reply_server(path.clone());
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&["--control-socket", &path_text, "shutdown", "--yes"]);
    server.join().expect("join server");
    let _ = fs::remove_file(&path);
    assert_rejected_without_connection(&output, &["command rejected: test failure"]);
}

#[test]
fn missing_control_socket_explains_next_steps() {
    let path = temp_socket("missing-service");
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&["--control-socket", &path_text, "status"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    for needle in [
        path_text.as_str(),
        "Start the Limina service",
        "limina setup",
        "limina diag",
    ] {
        assert!(
            stderr.contains(needle),
            "stderr missing {needle:?}:\n{stderr}"
        );
    }
}

#[test]
fn destructive_commands_refuse_without_confirmation_or_yes() {
    let path = temp_socket("confirmation");
    let path_text = path.to_string_lossy().into_owned();
    for (args, expected) in [
        (
            vec!["--control-socket", path_text.as_str(), "shutdown"],
            vec!["confirmation required", "Shut down Limina", "--yes (-y)"],
        ),
        (
            vec!["--control-socket", path_text.as_str(), "network", "close"],
            vec![
                "confirmation required",
                "Close the active network",
                "--yes (-y)",
            ],
        ),
        (
            vec![
                "--control-socket",
                path_text.as_str(),
                "network",
                "leave",
                "beta",
            ],
            vec!["confirmation required", "Leave network beta", "--yes (-y)"],
        ),
        (
            vec![
                "--control-socket",
                path_text.as_str(),
                "layout",
                "--edge",
                "0:right:02020202020202020202020202020202:1",
            ],
            vec![
                "confirmation required",
                "Replace the active layout",
                "--yes (-y)",
            ],
        ),
    ] {
        let output = run_limina(&args);
        assert_rejected_without_connection(&output, &expected);
    }
}

#[test]
fn layout_without_edges_never_clears_the_layout() {
    let path = temp_socket("empty-layout");
    let path_text = path.to_string_lossy().into_owned();
    let output = run_limina(&["--control-socket", &path_text, "layout"]);
    assert_rejected_without_connection(
        &output,
        &[
            "layout requires at least one --edge",
            "refusing to clear all layout edges",
        ],
    );
}

#[test]
fn every_json_command_emits_one_json_document_on_stdout() {
    let path = temp_socket("json-matrix");
    let (stop, handle) =
        mock_control_server(path.clone(), base_status(), pair_start_status(), None, None);
    let path_text = path.to_string_lossy().into_owned();
    let cases: &[&[&str]] = &[
        &["status", "--json"],
        &["peers", "--json"],
        &["network", "list", "--json"],
        &["network", "create", "--json"],
        &["network", "activate", "home", "--json"],
        &["network", "leave", "--yes", "--json"],
        &["network", "close", "--yes", "--json"],
        &["network", "rename", "home", "Office", "--json"],
        &["network", "pause", "--json"],
        &["network", "resume", "--json"],
        &["topology", "show", "--json"],
        &["topology", "link", "desk", "--side", "right", "--json"],
        &[
            "topology",
            "link",
            "desk",
            "--side",
            "left",
            "--from-output",
            "0",
            "--to-output",
            "0",
            "--json",
        ],
        &["topology", "unlink", "desk", "--side", "right", "--json"],
        &[
            "topology", "move", "desk", "--x", "3000", "--y", "-240", "--json",
        ],
        &["reconnect", "--json"],
        &["block", "list", "--json"],
        &["block", "add", "Super+L", "--json"],
        &["block", "remove", "Super+L", "--json"],
        &["suppress", "on", "--json"],
        &["suppress", "off", "--json"],
        &["suppress-shortcut", "get", "--json"],
        &["shutdown", "--yes", "--json"],
        &["capture", "on", "--json"],
        &["away", "--json"],
        &["resume-network", "--json"],
        &["remote-unlock", "on", "--json"],
        &["remote-unlock", "on", "--keep-after-unlock", "--json"],
        &[
            "remote-unlock",
            "on",
            "--keep-after-unlock",
            "--grace-ms",
            "60000",
            "--json",
        ],
        &["name", "show", "--json"],
        &["name", "set", "Studio", "--json"],
        &["conflict", "get", "--json"],
        &["conflict", "set", "--mode", "blend", "--json"],
        &["emergency", "get", "--json"],
        &[
            "emergency",
            "set",
            "--shortcut",
            "Ctrl+Alt+Shift+F12",
            "--json",
        ],
        &["watchdog", "get", "--json"],
        &["watchdog", "set", "--enabled", "true", "--json"],
        &["tuning", "get", "--json"],
        &["tuning", "set", "--corner-deadzone-px", "24", "--json"],
        &["focus", "status", "--json"],
        &["focus", "claim", "--json"],
        &["focus", "--json"],
        &["operate", "desk", "--json"],
        &["operate", "--release", "--json"],
        &["lease", "status", "--json"],
        &["pair", "status", "--json"],
        &["pair", "start", "--json"],
        &["pair", "start", "--wait", "--json"],
        &["pair", "cancel", "--json"],
        &[
            "pair",
            "connect",
            "--connect",
            "192.0.2.20:7382",
            "--code",
            "12345678",
            "--json",
        ],
        &["pair", "join", "192.0.2.20", "12345678", "--json"],
        &["diag", "--json"],
    ];
    for command in cases {
        let args = socket_args(&path_text, command);
        let output = run_owned(&args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{command:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        let _ = parse_single_json(&stdout);
    }
    stop_server(&path, stop, handle);
}

#[test]
fn failed_json_replies_write_one_json_document_to_stderr() {
    let path = temp_socket("json-errors");
    let (stop, handle) = mock_control_server(
        path.clone(),
        base_status(),
        pair_start_status(),
        None,
        Some("command rejected: test failure".to_owned()),
    );
    let path_text = path.to_string_lossy().into_owned();
    let cases: &[&[&str]] = &[
        &["status", "--json"],
        &["peers", "--json"],
        &["reconnect", "--json"],
        &["network", "list", "--json"],
        &["network", "create", "--json"],
        &["network", "activate", "home", "--json"],
        &["network", "leave", "--yes", "--json"],
        &["network", "close", "--yes", "--json"],
        &["network", "rename", "home", "Office", "--json"],
        &["network", "pause", "--json"],
        &["network", "resume", "--json"],
        &["topology", "show", "--json"],
        &["topology", "link", "desk", "--side", "right", "--json"],
        &["topology", "unlink", "desk", "--side", "right", "--json"],
        &[
            "topology", "move", "desk", "--x", "3000", "--y", "-240", "--json",
        ],
        &["block", "list", "--json"],
        &["block", "add", "Super+L", "--json"],
        &["block", "remove", "Super+L", "--json"],
        &["suppress", "on", "--json"],
        &["suppress", "off", "--json"],
        &["suppress-shortcut", "get", "--json"],
        &["shutdown", "--yes", "--json"],
        &["pair", "status", "--json"],
        &["pair", "start", "--json"],
        &["pair", "start", "--wait", "--json"],
        &["pair", "cancel", "--json"],
        &[
            "pair",
            "connect",
            "--connect",
            "192.0.2.20:7382",
            "--code",
            "12345678",
            "--json",
        ],
        &["pair", "join", "192.0.2.20", "12345678", "--json"],
        &["focus", "status", "--json"],
        &["focus", "claim", "--json"],
        &["operate", "desk", "--json"],
        &["operate", "--release", "--json"],
        &["lease", "status", "--json"],
        &["name", "show", "--json"],
        &["name", "set", "Studio", "--json"],
        &["conflict", "get", "--json"],
        &["conflict", "set", "--mode", "blend", "--json"],
        &["emergency", "get", "--json"],
        &[
            "emergency",
            "set",
            "--shortcut",
            "Ctrl+Alt+Shift+F12",
            "--json",
        ],
        &["watchdog", "get", "--json"],
        &["watchdog", "set", "--enabled", "true", "--json"],
        &["capture", "on", "--json"],
        &["resume-network", "--json"],
        &["remote-unlock", "on", "--json"],
        &["remote-unlock", "on", "--grace-ms", "60000", "--json"],
    ];
    for command in cases {
        let args = socket_args(&path_text, command);
        let output = run_owned(&args);
        assert!(
            !output.status.success(),
            "{command:?} unexpectedly succeeded"
        );
        assert!(
            output.stdout.is_empty(),
            "{command:?} wrote mixed stdout on failure: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let value = parse_single_json(&stderr);
        assert_eq!(value["ok"], false, "{command:?} error JSON: {value}");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{command:?} error JSON missing message: {value}"
        );
    }
    stop_server(&path, stop, handle);
}

#[test]
fn pair_start_wait_json_combines_start_and_final_outcome() {
    let path = temp_socket("pair-wait-json");
    let (stop, handle) = mock_control_server(
        path.clone(),
        base_status(),
        pair_start_status(),
        Some(base_status()),
        None,
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(
        &path_text,
        &["pair", "start", "--wait", "--json"],
    ));
    stop_server(&path, stop, handle);
    assert!(
        output.status.success(),
        "pair start wait failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(value["ok"], true);
    assert_eq!(value["start"]["ok"], true);
    assert_eq!(value["start"]["status"]["pairing_active"], true);
    assert_eq!(value["pairing"]["code"], "12345678");
    assert_eq!(value["result"], "Device added");
    assert!(value["error"].is_null());
    assert_eq!(value["status"]["pairing_result"], "Device added");
}

#[test]
fn pair_start_without_wait_keeps_the_plain_reply_json() {
    let path = temp_socket("pair-start-json");
    let (stop, handle) =
        mock_control_server(path.clone(), base_status(), pair_start_status(), None, None);
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(&path_text, &["pair", "start", "--json"]));
    stop_server(&path, stop, handle);
    assert!(
        output.status.success(),
        "pair start JSON failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert_eq!(value["ok"], true);
    assert_eq!(value["status"]["pairing_active"], true);
    assert!(value.get("start").is_none());
    assert!(value.get("result").is_none());
}

#[test]
fn pair_start_wait_json_failure_keeps_start_and_uses_stderr() {
    let path = temp_socket("pair-wait-json-failure");
    let mut failed_status = base_status();
    failed_status.pairing_result = None;
    failed_status.pairing_error = Some("pairing code expired".to_owned());
    let (stop, handle) = mock_control_server(
        path.clone(),
        base_status(),
        pair_start_status(),
        Some(failed_status),
        None,
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(
        &path_text,
        &["pair", "start", "--wait", "--json"],
    ));
    stop_server(&path, stop, handle);
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "failed pair wait wrote stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["start"]["ok"], true);
    assert_eq!(value["start"]["status"]["pairing_active"], true);
    assert_eq!(value["error"], "pairing code expired");
    assert!(value["result"].is_null());
    assert_eq!(value["status"]["pairing_error"], "pairing code expired");
}

#[test]
fn discover_json_emits_one_document_without_socket() {
    let output = run_limina(&[
        "discover",
        "--timeout",
        "0",
        "--target",
        "127.0.0.1:9",
        "--json",
    ]);
    assert!(
        output.status.success(),
        "discover --json failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = parse_single_json(&String::from_utf8_lossy(&output.stdout));
    assert!(value["peers"].as_array().is_some());
}

#[test]
fn json_local_errors_are_structured_on_stderr() {
    let path = temp_socket("json-local-errors");
    let path_text = path.to_string_lossy().into_owned();
    let cases: &[&[&str]] = &[
        &["peers", "--json"],
        &["shutdown", "--json"],
        &["network", "leave", "--json"],
        &["conflict", "set", "--json"],
        &["pair", "join", "--json"],
    ];
    for command in cases {
        let output = run_owned(&socket_args(&path_text, command));
        assert!(
            !output.status.success(),
            "{command:?} unexpectedly succeeded"
        );
        assert!(
            output.stdout.is_empty(),
            "{command:?} wrote stdout on local failure: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
        assert_eq!(value["ok"], false, "{command:?} error JSON: {value}");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{command:?} error JSON missing message: {value}"
        );
    }
}

#[test]
fn hinted_topology_json_failures_use_stderr_only() {
    let hint_link = [
        "topology",
        "link",
        "desk",
        "--side",
        "left",
        "--from-output",
        "0",
        "--to-output",
        "0",
        "--json",
    ];
    let base = base_status();

    let path = temp_socket("hinted-layout-failure");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok("status", Some(base.clone()))),
            Some(Reply::ok("topology updated", Some(base.clone()))),
            Some(Reply::error("layout rejected: stale revision")),
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(&path_text, &hint_link));
    handle.join().expect("join hinted layout failure server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["topology"]["ok"], true);
    assert_eq!(value["layout"]["ok"], false);
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| message.contains("layout update failed"))
    );

    let path = temp_socket("hinted-layout-transport");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok("status", Some(base.clone()))),
            Some(Reply::ok("topology updated", Some(base.clone()))),
            None,
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(&path_text, &hint_link));
    handle
        .join()
        .expect("join hinted layout transport failure server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["topology"]["ok"], true);
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| message.contains("layout update failed"))
    );

    let path = temp_socket("topology-reply-failure");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok("status", Some(base))),
            Some(Reply::error("topology rejected: stale revision")),
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(&path_text, &hint_link));
    handle.join().expect("join topology reply failure server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["message"], "topology rejected: stale revision");
}

#[test]
fn pair_wait_json_polling_failures_keep_start_on_stderr() {
    let path = temp_socket("pair-poll-failure");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok(
                "pairing code 12345678",
                Some(pair_start_status()),
            )),
            Some(Reply::error("status rejected: test failure")),
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(
        &path_text,
        &["pair", "start", "--wait", "--json"],
    ));
    handle.join().expect("join pair poll failure server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["start"]["ok"], true);
    assert_eq!(value["error"], "status rejected: test failure");
    assert_eq!(value["status_reply"]["ok"], false);

    let path = temp_socket("pair-poll-missing-status");
    let handle = scripted_server(
        path.clone(),
        vec![
            Some(Reply::ok(
                "pairing code 12345678",
                Some(pair_start_status()),
            )),
            Some(Reply::ok("status", None)),
        ],
    );
    let path_text = path.to_string_lossy().into_owned();
    let output = run_owned(&socket_args(
        &path_text,
        &["pair", "start", "--wait", "--json"],
    ));
    handle.join().expect("join pair poll missing status server");
    let _ = fs::remove_file(&path);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert_eq!(value["start"]["ok"], true);
    assert_eq!(value["error"], "daemon returned no status");
}

#[test]
fn json_resolution_and_discovery_errors_are_structured() {
    let path = temp_socket("json-resolution-errors");
    let (stop, handle) =
        mock_control_server(path.clone(), base_status(), pair_start_status(), None, None);
    let path_text = path.to_string_lossy().into_owned();
    for command in [
        &["network", "activate", "missing", "--json"][..],
        &["network", "leave", "missing", "--yes", "--json"][..],
        &["network", "rename", "missing", "Office", "--json"][..],
        &["topology", "link", "missing", "--side", "right", "--json"][..],
    ] {
        let output = run_owned(&socket_args(&path_text, command));
        assert!(
            !output.status.success(),
            "{command:?} unexpectedly succeeded"
        );
        assert!(output.stdout.is_empty(), "{command:?} wrote stdout");
        let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
        assert_eq!(value["ok"], false, "{command:?} error JSON: {value}");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{command:?} error JSON missing message: {value}"
        );
    }
    stop_server(&path, stop, handle);

    let output = run_limina(&[
        "discover",
        "--target",
        "[::1]:9",
        "--timeout",
        "0",
        "--json",
    ]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let value = parse_single_json(&String::from_utf8_lossy(&output.stderr));
    assert_eq!(value["ok"], false);
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|message| message.contains("IPv4"))
    );
}
