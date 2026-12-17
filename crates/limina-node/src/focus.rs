use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use limina_ipc::Status;
use limina_proto::PeerId;

use crate::hex;
use crate::input_state::{InboundLease, OutboundLease, OutboundState};

/// Minimal status-mutation abstraction shared by the binary's debounced
/// StatusFeed and the library's plain Mutex-backed status in tests.
pub trait FocusStatus {
    fn update_focus_status(&self, update: impl FnOnce(&mut Status));
}

impl FocusStatus for Mutex<Status> {
    fn update_focus_status(&self, update: impl FnOnce(&mut Status)) {
        if let Ok(mut status) = self.lock() {
            update(&mut status);
        }
    }
}

pub fn set_focus<S: FocusStatus + ?Sized>(
    status: &Arc<S>,
    focus: PeerId,
    generation: u64,
    self_id: PeerId,
    persist: &Path,
) {
    status.update_focus_status(|status| {
        status.epoch = generation as u32;
        status.peer = (focus != self_id).then(|| hex(&focus.0));
        status.mode = focus_mode(focus, self_id);
    });
    // Persist durably before returning so a crash cannot reuse this epoch.
    persist_focus(persist, generation);
}

/// The user-visible label of the compatibility focus projection.
pub fn focus_mode(owner: PeerId, local: PeerId) -> String {
    if owner == local {
        "Focus: self".to_owned()
    } else {
        format!("Focus: {}", &hex(&owner.0)[..8])
    }
}

/// Compatibility focus projection derived from the per-target leases. The
/// owner is the active outbound target; an inbound lease never changes local
/// ownership. `epoch` is the outbound lease epoch, falling back to the local
/// generation while no outbound is active. This projection is for status and
/// UI only; input routing is decided by the leases themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusProjection {
    pub owner: PeerId,
    pub epoch: u64,
    pub outbound: Option<PeerId>,
    pub inbound: Option<PeerId>,
}

impl FocusProjection {
    pub fn is_local(self, local: PeerId) -> bool {
        self.owner == local
    }
}

pub fn project_focus(
    local: PeerId,
    generation: u64,
    outbound: Option<OutboundLease>,
    inbound: Option<InboundLease>,
) -> FocusProjection {
    let inbound = inbound.map(|lease| lease.source);
    match outbound.filter(|lease| lease.state == OutboundState::Active) {
        Some(lease) => FocusProjection {
            owner: lease.target,
            epoch: lease.epoch,
            outbound: Some(lease.target),
            inbound,
        },
        None => FocusProjection {
            owner: local,
            epoch: generation,
            outbound: None,
            inbound,
        },
    }
}

fn sync_parent(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Write `generation` atomically: temp file in the same directory, fsync,
/// rename over the destination, then fsync the directory. A crash leaves
/// either the old counter or the new counter, never a truncated file.
pub fn persist_focus(path: &Path, generation: u64) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(parent);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("focus.generation");
    let temp = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(generation.to_string().as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        sync_parent(path);
        Ok(())
    })();
    if write.is_err() {
        let _ = fs::remove_file(&temp);
    }
}

/// Load the persisted generation. Missing, empty, or corrupt files fall back
/// to a safe baseline of 1 rather than consulting wall-clock time.
pub fn load_generation(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1)
}

/// A fresh claim must advance the persisted logical generation. The counter
/// is independent of wall-clock time so an NTP forward jump can never pin
/// focus generations into the future or make a later claim fail to outrun it.
pub fn takeover_generation(current: u64) -> u64 {
    next_generation(current)
}

pub fn next_generation(current: u64) -> u64 {
    current.saturating_add(1)
}

#[cfg(test)]
mod projection_tests {
    use super::{
        focus_mode, load_generation, next_generation, persist_focus, project_focus, set_focus,
        takeover_generation,
    };
    use crate::input_state::{InboundLease, OutboundLease, OutboundState};
    use limina_ipc::Status;
    use limina_proto::PeerId;
    use std::sync::{Arc, Mutex};

    #[test]
    fn projection_prefers_the_active_outbound_lease() {
        let local = PeerId([1; 16]);
        let target = PeerId([2; 16]);
        let source = PeerId([3; 16]);
        let inbound = InboundLease {
            source,
            epoch: 4,
            expires_at_ms: 10,
        };
        let provisional = project_focus(
            local,
            9,
            Some(OutboundLease {
                target,
                epoch: 9,
                state: OutboundState::Provisional,
                expires_at_ms: 10,
            }),
            Some(inbound),
        );
        assert_eq!(provisional.owner, local);
        assert_eq!(provisional.epoch, 9);
        assert_eq!(provisional.inbound, Some(source));

        let active = project_focus(
            local,
            9,
            Some(OutboundLease {
                target,
                epoch: 11,
                state: OutboundState::Active,
                expires_at_ms: 10,
            }),
            None,
        );
        assert_eq!(active.owner, target);
        assert_eq!(active.epoch, 11);
        assert_eq!(active.outbound, Some(target));
        assert!(!active.is_local(local));
        assert_eq!(focus_mode(target, local), "Focus: 02020202");
    }

    #[test]
    fn generation_counter_is_monotonic_without_wall_clock() {
        let start = 7u64;
        assert_eq!(next_generation(start), 8);
        assert_eq!(takeover_generation(8), 9);
        // A wall-clock future value is just a persisted counter baseline; a
        // large persisted value only advances by one instead of being pinned
        // by the current system time.
        let future = 4_000_000_000_000u64;
        assert_eq!(next_generation(future), future + 1);
        assert_eq!(next_generation(u64::MAX), u64::MAX);
        assert_eq!(takeover_generation(u64::MAX), u64::MAX);
    }

    #[test]
    fn persisted_generation_survives_restart_and_recovers_from_corrupt_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("focus.generation");
        // Missing file starts at a safe nonzero floor without wall-clock input.
        assert_eq!(load_generation(&path), 1);
        let status = Arc::new(Mutex::new(Status::default()));
        let local = PeerId([1; 16]);
        let peer = PeerId([2; 16]);
        set_focus(&status, peer, 17, local, &path);
        assert_eq!(load_generation(&path), 17);
        assert_eq!(
            status.lock().expect("status").epoch,
            17,
            "status projection still updates synchronously"
        );
        // A fresh process loading the same file advances monotonically.
        let reloaded = load_generation(&path);
        let next = takeover_generation(reloaded);
        assert_eq!(next, 18);
        persist_focus(&path, next);
        assert_eq!(load_generation(&path), 18);
        // No temp artifacts remain after atomic replacement.
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        // Empty or corrupt files fail to an explicit safe baseline.
        std::fs::write(&path, "").expect("empty");
        assert_eq!(load_generation(&path), 1);
        std::fs::write(&path, "not-a-generation").expect("corrupt");
        assert_eq!(load_generation(&path), 1);
    }
}
