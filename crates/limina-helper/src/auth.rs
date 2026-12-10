//! Client admission: peer credentials and executable/cgroup policy checks.

use std::fs;
use std::io;

use tokio::net::UnixListener;

use crate::{Args, handle_client};

pub(super) async fn accept_client(listener: &UnixListener, args: &Args) -> io::Result<()> {
    let (stream, _) = listener.accept().await?;
    if let Ok(cred) = stream.peer_cred() {
        if let Some(user) = args.require_user.as_deref() {
            let expected = uid_for_name(user);
            if expected != Some(cred.uid()) {
                tracing::warn!(uid = cred.uid(), user, "helper client uid rejected");
                return Ok(());
            }
        }
        if let Some(expected) = args.require_exe.as_deref() {
            let Some(pid) = cred.pid() else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            if !executable_allowed(expected, pid as u32) {
                tracing::warn!(uid = cred.uid(), pid, "helper client executable rejected");
                return Ok(());
            }
        }
        if let Some(unit) = args.require_unit.as_deref() {
            let Some(pid) = cred.pid() else {
                tracing::warn!("helper client has no pid");
                return Ok(());
            };
            if !cgroup_allowed(unit, pid as u32) {
                tracing::warn!(uid = cred.uid(), pid, unit, "helper client cgroup rejected");
                return Ok(());
            }
        }
        tracing::info!(uid = cred.uid(), "helper client connected");
    } else if args.require_exe.is_some() || args.require_unit.is_some() {
        tracing::warn!("helper client credentials unavailable");
        return Ok(());
    }
    tokio::spawn(async move {
        if let Err(err) = handle_client(stream).await {
            tracing::warn!(%err, "helper client failed");
        }
    });
    Ok(())
}

fn executable_allowed(expected: &std::path::Path, pid: u32) -> bool {
    let proc_path = std::path::PathBuf::from(format!("/proc/{pid}/exe"));
    let actual = match fs::canonicalize(&proc_path) {
        Ok(path) => path,
        Err(err) => match fs::read_link(&proc_path) {
            Ok(path) => {
                tracing::debug!(path = %path.display(), "helper client exe resolved by readlink");
                path
            }
            Err(_) => {
                tracing::warn!(path = %proc_path.display(), %err, "helper client exe unavailable");
                return false;
            }
        },
    };
    let Ok(expected) = fs::canonicalize(expected) else {
        tracing::warn!(expected = %expected.display(), "helper expected exe unavailable");
        return false;
    };
    if actual != expected {
        tracing::warn!(actual = %actual.display(), expected = %expected.display(), "helper client exe mismatch");
        return false;
    }
    true
}

fn cgroup_allowed(unit: &str, pid: u32) -> bool {
    let Ok(cgroup) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    cgroup.lines().any(|line| {
        let path = line.split_once("::").map(|(_, path)| path).unwrap_or(line);
        if unit.starts_with('/') {
            path == unit
        } else {
            path.rsplit('/')
                .next()
                .map(|name| name == unit || name.starts_with(&format!("{unit}/")))
                .unwrap_or(false)
        }
    })
}

fn uid_for_name(name: &str) -> Option<u32> {
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let entry = fields.next()?;
        fields.next()?;
        let uid = fields.next()?.parse().ok()?;
        (entry == name).then_some(uid)
    })
}
