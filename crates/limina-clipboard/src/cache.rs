//! Managed clipboard receive directory: dynamic quota, LRU eviction with an
//! active-offer pin, bounded `.partial` retention, and legacy cleanup.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::fs_safe::is_link_or_reparse;

pub const MIN_CACHE_QUOTA_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const PART_RETENTION: Duration = Duration::from_secs(5 * 60);
const PARTIAL_SUFFIX: &str = ".partial";

/// Dynamic disk quota floor: at least 2 GiB, and never below the configured
/// single-transfer ceiling.
pub fn cache_quota_bytes(max_file_mib: u32) -> u64 {
    u64::from(max_file_mib)
        .saturating_mul(1024 * 1024)
        .max(MIN_CACHE_QUOTA_BYTES)
}

fn app_cache_dir(xdg_cache_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(cache) = xdg_cache_home.filter(|path| !path.as_os_str().is_empty()) {
        return Some(cache.join("limina"));
    }
    home.filter(|path| !path.as_os_str().is_empty())
        .map(|home| home.join(".cache").join("limina"))
}

pub fn cache_root_from(xdg_cache_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    app_cache_dir(xdg_cache_home, home).map(|base| base.join("received"))
}

pub fn legacy_clipboard_root_from(
    xdg_cache_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    app_cache_dir(xdg_cache_home, home).map(|base| base.join("clipboard"))
}

#[cfg(any(windows, test))]
fn windows_cache_base(
    local_appdata: Option<&Path>,
    user_profile: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(local) = local_appdata.filter(|path| !path.as_os_str().is_empty()) {
        return Some(local.join("limina"));
    }
    if let Some(profile) = user_profile.filter(|path| !path.as_os_str().is_empty()) {
        return Some(profile.join("AppData").join("Local").join("limina"));
    }
    home.filter(|path| !path.as_os_str().is_empty())
        .map(|home| home.join(".cache").join("limina"))
}

fn default_cache_base() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        windows_cache_base(local.as_deref(), profile.as_deref(), home.as_deref())
    }
    #[cfg(not(windows))]
    {
        let cache_home = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        app_cache_dir(cache_home.as_deref(), home.as_deref())
    }
}

pub fn default_cache_root() -> Option<PathBuf> {
    default_cache_base().map(|base| base.join("received"))
}

pub fn default_legacy_clipboard_root() -> Option<PathBuf> {
    default_cache_base().map(|base| base.join("clipboard"))
}

#[cfg(any(windows, test))]
fn windows_v1_legacy_clipboard_root(local_appdata: Option<&Path>) -> Option<PathBuf> {
    local_appdata
        .filter(|path| !path.as_os_str().is_empty())
        .map(|base| base.join("Limina").join("Cache").join("clipboard"))
}

pub fn default_legacy_clipboard_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = default_legacy_clipboard_root() {
        roots.push(root);
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && let Some(root) = windows_v1_legacy_clipboard_root(Some(Path::new(&local)))
        && !roots.contains(&root)
    {
        roots.push(root);
    }
    roots
}

pub fn offer_dir_name(offer_id: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in offer_id {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn offer_dir(root: &Path, offer_id: &[u8; 16]) -> PathBuf {
    root.join(offer_dir_name(offer_id))
}

pub fn partial_offer_dir_name(offer_id: &[u8; 16]) -> String {
    format!("{}{PARTIAL_SUFFIX}", offer_dir_name(offer_id))
}

pub fn partial_offer_dir(root: &Path, offer_id: &[u8; 16]) -> PathBuf {
    root.join(partial_offer_dir_name(offer_id))
}

#[cfg(unix)]
fn set_dir_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn is_real_dir(metadata: &fs::Metadata) -> bool {
    !is_link_or_reparse(metadata) && metadata.is_dir()
}

fn is_real_file(metadata: &fs::Metadata) -> bool {
    !is_link_or_reparse(metadata) && metadata.is_file()
}

fn entry_metadata(entry: &fs::DirEntry) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(entry.path())
}

fn ensure_real_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !is_real_dir(&metadata) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cache directory component is not a real directory",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            let metadata = fs::symlink_metadata(path)?;
            if !is_real_dir(&metadata) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "created cache directory is not a real directory",
                ));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub fn prepare_root(root: &Path) -> io::Result<()> {
    ensure_real_dir(root)?;
    set_dir_mode(root)
}

pub fn prepare_offer_dir(root: &Path, offer_id: &[u8; 16]) -> io::Result<PathBuf> {
    prepare_root(root)?;
    let dir = offer_dir(root, offer_id);
    ensure_real_dir(&dir)?;
    set_dir_mode(&dir)?;
    Ok(dir)
}

pub fn prepare_partial_offer_dir(root: &Path, offer_id: &[u8; 16]) -> io::Result<PathBuf> {
    prepare_root(root)?;
    let dir = partial_offer_dir(root, offer_id);
    ensure_real_dir(&dir)?;
    set_dir_mode(&dir)?;
    Ok(dir)
}

fn count_files(dir: &Path) -> io::Result<usize> {
    let mut count = 0usize;
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(0);
    };
    for entry in entries {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link_or_reparse(&metadata) {
            continue;
        }
        if is_real_dir(&metadata) {
            count = count.saturating_add(count_files(&entry.path())?);
        } else if is_real_file(&metadata) {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

fn remove_tree(dir: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if is_link_or_reparse(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cache directory is a symlink or reparse point",
        ));
    }
    if !metadata.is_dir() {
        return Ok(());
    }
    remove_dir_contents(dir)?;
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_dir_contents(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link_or_reparse(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache directory contains a symlink or reparse point",
            ));
        }
        if metadata.is_dir() {
            remove_tree(&path)?;
        } else {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn remove_partial_tree(dir: &Path) -> io::Result<usize> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !is_real_dir(&metadata) {
        return Ok(0);
    }
    let count = count_files(dir)?;
    remove_tree(dir)?;
    Ok(count)
}

pub fn remove_offer_parts_in(root: &Path, offer_id: &[u8; 16]) -> io::Result<usize> {
    remove_partial_tree(&partial_offer_dir(root, offer_id))
}

pub fn remove_offer_dir_in(root: &Path, offer_id: &[u8; 16]) -> io::Result<()> {
    let dir = offer_dir(root, offer_id);
    let metadata = match fs::symlink_metadata(&dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !is_real_dir(&metadata) {
        return Ok(());
    }
    remove_tree(&dir)
}

pub fn remove_all_parts_in(root: &Path) -> io::Result<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0usize;
    for entry in entries {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !is_real_dir(&metadata) {
            continue;
        }
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.ends_with(PARTIAL_SUFFIX))
        {
            continue;
        }
        removed = removed.saturating_add(remove_partial_tree(&entry.path())?);
    }
    Ok(removed)
}

pub fn clear_cache_root(root: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !is_real_dir(&metadata) {
            continue;
        }
        if let Err(error) = remove_tree(&entry.path())
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    Ok(())
}

pub fn cleanup_orphan_parts(
    root: &Path,
    _active_offer: Option<&[u8; 16]>,
    now: SystemTime,
) -> io::Result<usize> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0usize;
    for entry in entries {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !is_real_dir(&metadata) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(_) = name.strip_suffix(PARTIAL_SUFFIX) else {
            continue;
        };
        removed = removed.saturating_add(cleanup_partial_dir(&entry.path(), now)?);
    }
    Ok(removed)
}

fn cleanup_partial_dir(dir: &Path, now: SystemTime) -> io::Result<usize> {
    let mut removed = 0usize;
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(0);
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link_or_reparse(&metadata) {
            continue;
        }
        if metadata.is_dir() {
            removed = removed.saturating_add(cleanup_partial_dir(&path, now)?);
            continue;
        }
        if !is_real_file(&metadata) {
            continue;
        }
        let stale = part_is_older_than(&metadata, now, PART_RETENTION);
        if stale && fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    let _ = fs::remove_dir(dir);
    Ok(removed)
}

fn part_is_older_than(metadata: &fs::Metadata, now: SystemTime, retention: Duration) -> bool {
    let Ok(modified) = metadata.modified() else {
        return true;
    };
    now.duration_since(modified)
        .is_ok_and(|age| age > retention)
}

pub fn enforce_quota(
    root: &Path,
    quota_bytes: u64,
    pinned_offer: Option<&[u8; 16]>,
) -> io::Result<u64> {
    let pinned_name = pinned_offer.map(offer_dir_name);
    let pinned_partial = pinned_offer.map(|id| format!("{}{PARTIAL_SUFFIX}", offer_dir_name(id)));
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut offers: Vec<(SystemTime, u64, bool, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for entry in entries {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !is_real_dir(&metadata) {
            continue;
        }
        let name = entry.file_name();
        let pinned =
            pinned_name.as_deref() == name.to_str() || pinned_partial.as_deref() == name.to_str();
        let dir = entry.path();
        let bytes = directory_size(&dir)?;
        total = total.saturating_add(bytes);
        let last_used = directory_last_used(&dir)?;
        offers.push((last_used, bytes, pinned, dir));
    }
    if total <= quota_bytes {
        return Ok(total);
    }
    offers.sort_by_key(|(last_used, _, pinned, _)| (*pinned, *last_used));
    for (_, bytes, pinned, dir) in offers {
        if total <= quota_bytes {
            break;
        }
        if pinned {
            continue;
        }
        if remove_tree(&dir).is_ok() {
            total = total.saturating_sub(bytes);
        }
    }
    Ok(total)
}

fn directory_size(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = match entry_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link_or_reparse(&metadata) {
            continue;
        }
        if is_real_dir(&metadata) {
            total = total.saturating_add(directory_size(&entry.path())?);
        } else if is_real_file(&metadata) {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

fn directory_last_used(dir: &Path) -> io::Result<SystemTime> {
    Ok(fs::symlink_metadata(dir)?
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH))
}

pub fn touch_offer(dir: &Path) -> io::Result<()> {
    let handle = fs::File::open(dir)?;
    handle.set_modified(SystemTime::now())
}

fn clear_legacy_clipboard_root(legacy: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(legacy) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !is_real_dir(&metadata) {
        return Ok(());
    }
    remove_tree(legacy)
}

pub fn startup_maintenance_for(root: &Path, max_file_mib: u32) -> io::Result<()> {
    prepare_root(root)?;
    cleanup_orphan_parts(root, None, SystemTime::now())?;
    let _ = enforce_quota(root, cache_quota_bytes(max_file_mib), None)?;
    Ok(())
}

pub fn startup_maintenance(max_file_mib: u32) -> io::Result<()> {
    let Some(root) = default_cache_root() else {
        return Ok(());
    };
    for legacy in default_legacy_clipboard_roots() {
        if legacy == root {
            continue;
        }
        if let Err(error) = clear_legacy_clipboard_root(&legacy)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
    }
    startup_maintenance_for(&root, max_file_mib)
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_cache_base_prefers_local_appdata() {
        use super::windows_cache_base;
        use std::path::Path;
        let base = windows_cache_base(
            Some(Path::new("C:/Users/a/AppData/Local")),
            Some(Path::new("C:/Users/a")),
            Some(Path::new("C:/msys/home")),
        );
        assert_eq!(
            base,
            Some(Path::new("C:/Users/a/AppData/Local/limina").to_path_buf())
        );
        let profile = windows_cache_base(None, Some(Path::new("C:/Users/a")), None);
        assert_eq!(
            profile,
            Some(Path::new("C:/Users/a/AppData/Local/limina").to_path_buf())
        );
    }
    use super::*;
    use std::fs::OpenOptions;

    fn offer(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn set_age(path: &Path, age: Duration) {
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open fixture for mtime");
        let modified = SystemTime::now()
            .checked_sub(age)
            .expect("system time supports fixture age");
        file.set_modified(modified).expect("set fixture mtime");
    }

    #[test]
    fn quota_floor_tracks_large_file_limit() {
        assert_eq!(cache_quota_bytes(2048), MIN_CACHE_QUOTA_BYTES);
        assert_eq!(cache_quota_bytes(16), MIN_CACHE_QUOTA_BYTES);
        assert_eq!(cache_quota_bytes(4096), 4096u64 * 1024 * 1024);
        assert_eq!(cache_quota_bytes(16_384), 16_384u64 * 1024 * 1024);
    }

    #[test]
    fn root_prefers_xdg_cache_and_uses_received_dir() {
        assert_eq!(
            cache_root_from(Some(Path::new("/cache")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/cache/limina/received"))
        );
        assert_eq!(
            legacy_clipboard_root_from(Some(Path::new("/cache")), Some(Path::new("/home/u"))),
            Some(PathBuf::from("/cache/limina/clipboard"))
        );
        assert_eq!(
            cache_root_from(None, Some(Path::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache/limina/received"))
        );
        assert_eq!(cache_root_from(Some(Path::new("")), None), None);
        assert_eq!(
            offer_dir_name(&[0xab; 16]),
            "abababababababababababababababab"
        );
    }

    #[test]
    fn orphan_parts_are_cleaned_with_active_five_minute_exception() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let active = offer(9);
        let active_partial = prepare_partial_offer_dir(root, &active).expect("active partial");
        let orphan_partial = prepare_partial_offer_dir(root, &offer(7)).expect("orphan partial");
        let orphan_dir = prepare_offer_dir(root, &offer(7)).expect("orphan offer dir");
        let fresh_part = active_partial.join("fresh.limina.part");
        let stale_part = active_partial.join("stale.limina.part");
        let orphan_part = orphan_partial.join("orphan.limina.part");
        let complete = orphan_dir.join("complete.part");
        fs::write(&fresh_part, b"fresh").expect("fresh part");
        fs::write(&stale_part, b"stale").expect("stale part");
        fs::write(&orphan_part, b"orphan").expect("orphan part");
        fs::write(&complete, b"complete").expect("complete file");
        set_age(&fresh_part, Duration::from_secs(30));
        set_age(&stale_part, Duration::from_secs(301));

        let now = SystemTime::now();
        let removed = cleanup_orphan_parts(root, Some(&active), now).expect("cleanup orphan parts");
        assert_eq!(removed, 1);
        assert!(fresh_part.exists(), "fresh active part is retained");
        assert!(!stale_part.exists(), "five-minute part retention applies");
        assert!(
            orphan_part.exists(),
            "fresh orphan part is retained within retention"
        );
        assert!(
            complete.exists(),
            "completed files named *.part are untouched"
        );
    }

    #[test]
    fn remove_all_parts_and_clear_cache_handle_offer_trees() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let first = offer(4);
        let second = offer(5);
        let first_dir = prepare_offer_dir(root, &first).expect("first dir");
        let second_dir = prepare_offer_dir(root, &second).expect("second dir");
        let first_partial = prepare_partial_offer_dir(root, &first).expect("first partial");
        let second_partial = prepare_partial_offer_dir(root, &second).expect("second partial");
        fs::create_dir_all(first_partial.join("nested")).expect("nested");
        fs::write(first_partial.join("nested/a.limina.part"), b"part").expect("part");
        fs::write(first_dir.join("final.bin"), b"final").expect("final");
        fs::write(second_partial.join("b.part"), b"part").expect("part");
        let removed = remove_offer_parts_in(root, &first).expect("remove offer parts");
        assert_eq!(removed, 1);
        assert!(!first_partial.exists());
        assert!(first_dir.join("final.bin").exists());
        assert!(second_partial.join("b.part").exists());

        let removed = remove_all_parts_in(root).expect("remove all parts");
        assert_eq!(removed, 1);
        assert!(!second_partial.exists());
        clear_cache_root(root).expect("clear cache");
        assert!(!first_dir.exists());
        assert!(!second_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn quota_evicts_lru_but_pins_active_offer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let old_offer = offer(1);
        let middle_offer = offer(2);
        let pinned_offer = offer(3);
        let old_dir = prepare_offer_dir(root, &old_offer).expect("old dir");
        let middle_dir = prepare_offer_dir(root, &middle_offer).expect("middle dir");
        let pinned_dir = prepare_offer_dir(root, &pinned_offer).expect("pinned dir");
        let old_file = old_dir.join("a.bin");
        let middle_file = middle_dir.join("b.bin");
        let pinned_file = pinned_dir.join("c.bin");
        fs::write(&old_file, vec![0u8; 1000]).expect("old file");
        fs::write(&middle_file, vec![0u8; 1000]).expect("middle file");
        fs::write(&pinned_file, vec![0u8; 1000]).expect("pinned file");
        set_age(&old_file, Duration::from_secs(300));
        let old_time = SystemTime::now() - Duration::from_secs(300);
        fs::File::open(&old_dir)
            .expect("open old dir")
            .set_modified(old_time)
            .expect("old mtime");
        let middle_time = SystemTime::now() - Duration::from_secs(100);
        fs::File::open(&middle_dir)
            .expect("open middle dir")
            .set_modified(middle_time)
            .expect("middle mtime");
        let pinned_time = SystemTime::now() - Duration::from_secs(500);
        fs::File::open(&pinned_dir)
            .expect("open pinned dir")
            .set_modified(pinned_time)
            .expect("pinned mtime");

        let remaining = enforce_quota(root, 2000, Some(&pinned_offer)).expect("quota");
        assert_eq!(remaining, 2000);
        assert!(!old_dir.exists(), "least-recently-used offer is evicted");
        assert!(middle_dir.exists(), "quota stops after one eviction");
        assert!(pinned_dir.exists(), "pinned active offer survives eviction");
    }

    #[test]
    fn windows_v1_legacy_clipboard_root_uses_limina_cache_path() {
        use super::windows_v1_legacy_clipboard_root;
        assert_eq!(
            windows_v1_legacy_clipboard_root(Some(Path::new("C:/Users/a/AppData/Local"))),
            Some(Path::new("C:/Users/a/AppData/Local/Limina/Cache/clipboard").to_path_buf())
        );
        assert_eq!(windows_v1_legacy_clipboard_root(None), None);
        assert_eq!(windows_v1_legacy_clipboard_root(Some(Path::new(""))), None);
    }

    #[test]
    fn startup_maintenance_removes_legacy_clipboard_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let legacy = temp.path().join("clipboard");
        fs::create_dir_all(legacy.join("old-offer")).expect("legacy");
        fs::write(legacy.join("old-offer/file"), b"old").expect("legacy file");
        clear_legacy_clipboard_root(&legacy).expect("clear legacy");
        assert!(!legacy.exists());
    }

    #[test]
    fn prepare_root_rejects_regular_file_components() {
        let temp = tempfile::tempdir().expect("tempdir");
        let file = temp.path().join("not-a-dir");
        fs::write(&file, b"file").expect("write");
        let err = prepare_root(&file).expect_err("file root rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_dirs_are_rejected_and_never_traversed_or_removed() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("received");
        fs::create_dir(&root).expect("root");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        fs::write(outside.join("keep.bin"), b"keep").expect("outside file");

        let linked_root = temp.path().join("linked-root");
        symlink(&root, &linked_root).expect("root link");
        let err = prepare_root(&linked_root).expect_err("symlink root rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let linked_offer = offer_dir(&root, &offer(10));
        symlink(&outside, &linked_offer).expect("offer link");
        let err = prepare_offer_dir(&root, &offer(10)).expect_err("symlink offer rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        remove_offer_dir_in(&root, &offer(10)).expect("symlink offer skipped");
        assert!(fs::symlink_metadata(&linked_offer).is_ok());
        assert!(outside.join("keep.bin").exists());

        let nested_offer = prepare_offer_dir(&root, &offer(11)).expect("offer dir");
        symlink(&outside, nested_offer.join("nested")).expect("nested link");
        let err = remove_offer_dir_in(&root, &offer(11)).expect_err("nested link rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(nested_offer.join("nested")).is_ok());
        assert!(outside.join("keep.bin").exists());

        let err = clear_cache_root(&root).expect_err("clear rejects nested link");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(outside.join("keep.bin").exists());
    }

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_cache_dirs_are_rejected_and_never_traversed_or_removed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("received");
        fs::create_dir(&root).expect("root");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        fs::write(outside.join("keep.bin"), b"keep").expect("outside file");

        let junction_root = temp.path().join("junction-root");
        if !create_junction(&junction_root, &outside) {
            return;
        }
        let err = prepare_root(&junction_root).expect_err("junction root rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err = remove_tree(&junction_root).expect_err("junction removal rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(outside.join("keep.bin").exists());
        let _ = fs::remove_dir(&junction_root);

        let junction_offer = offer_dir(&root, &offer(20));
        if !create_junction(&junction_offer, &outside) {
            return;
        }
        let err = prepare_offer_dir(&root, &offer(20)).expect_err("junction offer rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        remove_offer_dir_in(&root, &offer(20)).expect("junction offer skipped");
        assert!(fs::symlink_metadata(&junction_offer).is_ok());
        assert!(outside.join("keep.bin").exists());
        let _ = fs::remove_dir(&junction_offer);

        let nested_offer = prepare_offer_dir(&root, &offer(21)).expect("offer dir");
        let nested_junction = nested_offer.join("nested-junction");
        if !create_junction(&nested_junction, &outside) {
            let _ = fs::remove_dir_all(&nested_offer);
            return;
        }
        let err = remove_offer_dir_in(&root, &offer(21)).expect_err("nested junction rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&nested_junction).is_ok());
        assert!(outside.join("keep.bin").exists());
        let _ = fs::remove_dir(&nested_junction);
        let _ = fs::remove_dir(&nested_offer);
    }
}
