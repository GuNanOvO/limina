use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const STATE_FILES: &[&str] = &[
    "peers.toml",
    "networks.toml",
    "settings.toml",
    "layout.json",
    "tls.cert",
    "tls.key",
    "peers.lock",
    "state.lock",
    "focus.generation",
    "identity.key",
];

fn seed_state(dir: &Path) {
    for name in STATE_FILES {
        fs::write(dir.join(name), format!("stale-{name}")).expect("seed state file");
    }
    fs::write(dir.join("unrelated.txt"), "keep").expect("seed unrelated file");
}

fn run_reset(config_dir: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_limina"))
        .arg("reset")
        .arg("--config-dir")
        .arg(config_dir)
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .expect("run limina reset")
}

#[test]
fn reset_yes_removes_all_stale_state_but_keeps_unrelated_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_state(dir.path());

    let output = run_reset(dir.path(), &["--yes"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in STATE_FILES {
        assert!(!dir.path().join(name).exists(), "{name} should be removed");
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("unrelated.txt")).expect("read unrelated"),
        "keep"
    );
}

#[test]
fn reset_keep_identity_preserves_identity_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_state(dir.path());

    let output = run_reset(dir.path(), &["--yes", "--keep-identity"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.path().join("identity.key").exists());
    for name in STATE_FILES {
        if *name != "identity.key" {
            assert!(!dir.path().join(name).exists(), "{name} should be removed");
        }
    }
}

#[test]
fn reset_requires_confirmation_in_noninteractive_mode_without_yes() {
    let dir = tempfile::tempdir().expect("tempdir");
    seed_state(dir.path());

    let output = run_reset(dir.path(), &[]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--yes"),
        "stderr missing flag hint: {stderr}"
    );
    for name in STATE_FILES {
        assert!(dir.path().join(name).exists(), "{name} should remain");
    }
}

#[test]
fn reset_help_mentions_service_config_directory() {
    let output = Command::new(env!("CARGO_BIN_EXE_limina"))
        .args(["reset", "--help"])
        .output()
        .expect("run limina reset --help");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("service's --config-dir"),
        "help missing service config-dir hint: {stdout}"
    );
}
