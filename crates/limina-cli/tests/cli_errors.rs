#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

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

fn error_reply_server(path: PathBuf) -> JoinHandle<()> {
    let listener = UnixListener::bind(&path).expect("bind test socket");
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept control client");
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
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
