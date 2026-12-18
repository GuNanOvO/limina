use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::support::{fail, require_confirmation};

const STALE_STATE_FILES: &[&str] = &[
    "peers.toml",
    "networks.toml",
    "settings.toml",
    "alignment.toml",
    "layout.json",
    "tls.cert",
    "tls.key",
    "peers.lock",
    "state.lock",
    "focus.generation",
];

const IDENTITY_FILE: &str = "identity.key";

pub(crate) fn reset_command(
    config_dir: Option<PathBuf>,
    yes: bool,
    keep_identity: bool,
) -> ExitCode {
    let explicit = config_dir.is_some();
    let config_dir = match config_dir {
        Some(dir) => dir,
        None => match limina_config::default_config_dir() {
            Ok(dir) => dir,
            Err(err) => return fail(err),
        },
    };
    let target = if explicit {
        format!("Limina configuration in {}", config_dir.display())
    } else {
        format!(
            "Limina configuration in {} (pass --config-dir with the service's directory, such as /var/lib/limina, to target service state)",
            config_dir.display()
        )
    };
    let consequence = if keep_identity {
        "This removes stored networks, peers, settings, certificates, and layout state, but keeps identity.key."
    } else {
        "This removes stored networks, peers, settings, certificates, layout state, and identity.key."
    };
    if let Err(err) = require_confirmation("Reset", &target, consequence, yes) {
        return fail(err);
    }
    match remove_state_files(&config_dir, keep_identity) {
        Ok(removed) => {
            if removed.is_empty() {
                println!("no stored Limina state found in {}", config_dir.display());
            } else {
                for path in removed {
                    println!("removed {}", path.display());
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => fail(err),
    }
}

fn remove_state_files(config_dir: &Path, keep_identity: bool) -> Result<Vec<PathBuf>, String> {
    let mut removed = Vec::new();
    let mut names: Vec<&str> = STALE_STATE_FILES.to_vec();
    if !keep_identity {
        names.push(IDENTITY_FILE);
    }
    for name in names {
        let path = config_dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!("cannot remove {}: {err}", path.display()));
            }
        }
    }
    Ok(removed)
}
