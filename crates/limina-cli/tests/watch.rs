#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use limina_ipc::{PeerView, Reply, Status};
use serde_json::{Value, json};

const LOCAL_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DESK_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TABLET_ID: &str = "cccccccccccccccccccccccccccccccc";

fn peer(peer_id: &str, name: &str, connected: bool) -> PeerView {
    PeerView {
        peer_id: peer_id.to_owned(),
        name: name.to_owned(),
        address: None,
        pinned_address: None,
        connected,
        app_version: None,
        rtt_ms: None,
        rttvar_ms: None,
    }
}

fn base_status() -> Status {
    Status {
        local_peer_id: LOCAL_ID.to_owned(),
        capture: "on".to_owned(),
        capture_effective: true,
        peers: vec![
            peer(DESK_ID, "Desk", true),
            peer(TABLET_ID, "Tablet", false),
        ],
        ..Status::default()
    }
}

fn status_json(status: &Status, game_mode_active: bool) -> Value {
    let mut value = serde_json::to_value(status).expect("encode status");
    value["game_mode_active"] = json!(game_mode_active);
    value
}

fn write_line(stream: &mut UnixStream, line: &str) {
    stream.write_all(line.as_bytes()).expect("write line");
    stream.write_all(b"\n").expect("write newline");
    stream.flush().expect("flush line");
}

fn read_request(reader: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("read request");
    assert!(read > 0, "client closed before request");
    serde_json::from_str(line.trim()).expect("decode request")
}

fn accept_hello(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>) {
    let hello = read_request(reader);
    assert_eq!(hello["cmd"], "hello");
    let reply = Reply::ok("hello", None);
    write_line(
        stream,
        &serde_json::to_string(&reply).expect("encode hello"),
    );
}

fn accept_subscribe(stream: &mut UnixStream, reader: &mut BufReader<UnixStream>, status: Value) {
    let subscribe = read_request(reader);
    assert_eq!(subscribe["cmd"], "status_subscribe");
    let reply = json!({
        "ok": true,
        "message": "status subscribed",
        "status": status,
    });
    write_line(stream, &reply.to_string());
}

fn serve_output(path: PathBuf, first: Value, second: Value) -> JoinHandle<()> {
    let listener = UnixListener::bind(&path).expect("bind test socket");
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        accept_hello(&mut stream, &mut reader);
        accept_subscribe(&mut stream, &mut reader, first);
        write_line(&mut stream, &second.to_string());
        drop(reader);
        drop(stream);
    })
}

fn run_watch(path: &Path, extra: &[&str]) -> Output {
    let path_text = path.to_string_lossy().into_owned();
    let mut args = vec!["--control-socket", &path_text, "watch", "--json"];
    args.extend_from_slice(extra);
    Command::new(env!("CARGO_BIN_EXE_limina"))
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .expect("run limina watch")
}

fn parse_events(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid NDJSON line"))
        .collect()
}

#[test]
fn watch_json_streams_structured_events_from_status_snapshots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("control.sock");
    let first_status = base_status();
    let mut second_status = base_status();
    second_status.peer = Some(TABLET_ID.to_owned());
    second_status.capture = "off".to_owned();
    second_status.capture_effective = false;
    second_status.peers = vec![
        peer(DESK_ID, "Desk", false),
        peer(TABLET_ID, "Tablet", true),
    ];
    let mut first = status_json(&first_status, false);
    let mut second = status_json(&second_status, true);
    second["edge_suppressed"] = json!(true);
    first["edge_suppressed"] = json!(false);

    let server = serve_output(path.clone(), first, second);
    let output = run_watch(&path, &[]);
    server.join().expect("join server");

    assert!(!output.status.success());
    let events = parse_events(&output);
    let names: Vec<&str> = events
        .iter()
        .map(|event| event["event"].as_str().expect("event name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "initial_snapshot",
            "focus_changed",
            "peer_connected",
            "peer_disconnected",
            "capture_changed",
            "game_mode_changed",
            "edge_suppress_changed",
        ]
    );
    assert_eq!(events[0]["snapshot"]["focus"]["peer"], Value::Null);
    assert_eq!(
        events[0]["snapshot"]["connected_peers"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(events[1]["to"]["peer"], TABLET_ID);
    assert_eq!(events[2]["peer_id"], TABLET_ID);
    assert_eq!(events[3]["peer_id"], DESK_ID);
    assert_eq!(events[4]["to"]["capture"], "off");
    assert_eq!(events[5]["active"], true);
    assert_eq!(events[6]["suppressed"], true);
}

#[test]
fn watch_raw_passes_through_complete_status_snapshots() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("control.sock");
    let first_status = base_status();
    let mut second_status = base_status();
    second_status.capture = "off".to_owned();
    second_status.capture_effective = false;
    let first = status_json(&first_status, false);
    let second = status_json(&second_status, true);

    let server = serve_output(path.clone(), first.clone(), second.clone());
    let output = run_watch(&path, &["--raw"]);
    server.join().expect("join server");

    assert!(!output.status.success());
    let snapshots = parse_events(&output);
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0], first);
    assert_eq!(snapshots[1], second);
    assert!(
        snapshots
            .iter()
            .all(|snapshot| snapshot.get("event").is_none())
    );
    assert_eq!(snapshots[0]["local_peer_id"], LOCAL_ID);
}

fn spawn_watch_reconnect(path: &Path) -> (Child, mpsc::Receiver<String>, JoinHandle<()>) {
    let path_text = path.to_string_lossy().into_owned();
    let mut child = Command::new(env!("CARGO_BIN_EXE_limina"))
        .args([
            "--control-socket",
            &path_text,
            "watch",
            "--json",
            "--reconnect",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn limina watch");
    let stdout = child.stdout.take().expect("take stdout");
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.trim().to_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    (child, rx, reader)
}

#[test]
fn watch_reconnect_emits_reconnected_and_resumes_event_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("control.sock");
    let first = status_json(&base_status(), false);
    let mut second_status = base_status();
    second_status.capture = "off".to_owned();
    second_status.capture_effective = false;
    let second = status_json(&second_status, false);
    let third = status_json(&base_status(), false);

    let listener = UnixListener::bind(&path).expect("bind test socket");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept first");
        let mut reader = BufReader::new(stream.try_clone().expect("clone first"));
        accept_hello(&mut stream, &mut reader);
        accept_subscribe(&mut stream, &mut reader, first);
        write_line(&mut stream, &second.to_string());
        drop(reader);
        drop(stream);

        let (mut stream, _) = listener.accept().expect("accept reconnect");
        let mut reader = BufReader::new(stream.try_clone().expect("clone second"));
        accept_hello(&mut stream, &mut reader);
        accept_subscribe(&mut stream, &mut reader, third);
    });

    let (mut child, lines, reader) = spawn_watch_reconnect(&path);
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(line) => {
                collected.push(line);
                let reconnected = collected
                    .iter()
                    .filter(|line| line.contains("\"reconnected\""))
                    .count();
                let capture_changes = collected
                    .iter()
                    .filter(|line| line.contains("\"capture_changed\""))
                    .count();
                if reconnected == 1 && capture_changes >= 2 {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    server.join().expect("join server");

    let events: Vec<Value> = collected
        .iter()
        .map(|line| serde_json::from_str(line).expect("valid NDJSON line"))
        .collect();
    let names: Vec<&str> = events
        .iter()
        .map(|event| event["event"].as_str().expect("event name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "initial_snapshot",
            "capture_changed",
            "reconnected",
            "capture_changed",
        ]
    );
    assert_eq!(events[2]["attempts"], 1);
    assert_eq!(events[3]["from"]["capture"], "off");
    assert_eq!(events[3]["to"]["capture"], "on");
}
