use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn node_exits_on_stale_settings_schema_without_overwriting() {
    let root = tempfile::tempdir().expect("tempdir");
    let config_dir = root.path().join("config");
    let runtime_dir = root.path().join("runtime");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::create_dir_all(&runtime_dir).expect("create runtime dir");
    let settings_path = config_dir.join("settings.toml");
    let original = "schema_version = 1\nremote_unlock = true\n";
    fs::write(&settings_path, original).expect("write stale settings");

    let mut child = Command::new(env!("CARGO_BIN_EXE_limina-node"))
        .arg("--config-dir")
        .arg(&config_dir)
        .arg("--runtime-dir")
        .arg(&runtime_dir)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--pair-listen")
        .arg("127.0.0.1:0")
        .arg("--advertise-port")
        .arg("0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn limina-node");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try wait") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("node kept running with stale settings schema");
        }
        thread::sleep(Duration::from_millis(50));
    };

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_string(&mut stdout)
        .expect("read stdout");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        !status.success(),
        "node unexpectedly succeeded; stdout={stdout}"
    );
    assert!(
        stderr.contains("schema_version 1"),
        "stderr missing schema version: {stderr}"
    );
    assert!(
        stderr.contains("limina reset"),
        "stderr missing reset hint: {stderr}"
    );
    assert!(
        stderr.contains(&settings_path.display().to_string()),
        "stderr missing config path: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&settings_path).expect("read settings"),
        original
    );
}

#[test]
fn node_exits_on_invalid_stored_blocked_shortcuts_without_overwriting() {
    let root = tempfile::tempdir().expect("tempdir");
    let config_dir = root.path().join("config");
    let runtime_dir = root.path().join("runtime");
    fs::create_dir_all(&config_dir).expect("create config dir");
    fs::create_dir_all(&runtime_dir).expect("create runtime dir");
    let settings_path = config_dir.join("settings.toml");
    let original = "schema_version = 2\nblocked_shortcuts = [\"SysRq\"]\n";
    fs::write(&settings_path, original).expect("write invalid blocked shortcut");

    let mut child = Command::new(env!("CARGO_BIN_EXE_limina-node"))
        .arg("--config-dir")
        .arg(&config_dir)
        .arg("--runtime-dir")
        .arg(&runtime_dir)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--pair-listen")
        .arg("127.0.0.1:0")
        .arg("--advertise-port")
        .arg("0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn limina-node");

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("try wait") {
            break status;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("node kept running with invalid stored blocked shortcuts");
        }
        thread::sleep(Duration::from_millis(50));
    };

    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_string(&mut stdout)
        .expect("read stdout");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        !status.success(),
        "node unexpectedly succeeded; stdout={stdout}"
    );
    assert!(
        stderr.contains("invalid local settings") && stderr.contains("reserved"),
        "stderr missing shortcut validation failure: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(&settings_path).expect("read settings"),
        original
    );
}
