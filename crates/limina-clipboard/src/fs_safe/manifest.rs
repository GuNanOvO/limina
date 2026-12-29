use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use limina_proto::wire::{BulkEntry, BulkEntryKind, BulkManifest, validate_bulk_manifest};

use super::paths::{MAX_PATH_BYTES, MAX_PATH_DEPTH, valid_component, valid_relative_path};

pub const MAX_MANIFEST_ENTRIES: usize = 10_000;
pub const FLAT_HDROP_LIMIT_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug)]
pub enum ScanError {
    NoUsableRoots,
    TooManyEntries,
    SizeLimit,
    UnsafePath,
    Collision,
    Io(io::Error),
}

impl From<io::Error> for ScanError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoUsableRoots => f.write_str("no usable file roots"),
            Self::TooManyEntries => f.write_str("too many file entries"),
            Self::SizeLimit => f.write_str("file offer exceeds size limit"),
            Self::UnsafePath => f.write_str("path component is unsafe on another platform (including ':' and reserved Windows names)"),
            Self::Collision => f.write_str("case-folded path collision"),
            Self::Io(error) => write!(f, "file scan I/O failed: {error}"),
        }
    }
}

impl std::error::Error for ScanError {}

/// Filesystem identity sampled from metadata at scan time. Opening a source
/// later can verify the descriptor still refers to the same object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume: u64,
    pub index: u64,
}

pub fn file_identity_from_file(file: &fs::File) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = file.metadata().ok()?;
        Some(FileIdentity {
            volume: metadata.dev(),
            index: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        // SAFETY: zeroed BY_HANDLE_FILE_INFORMATION is a valid output buffer
        // for GetFileInformationByHandle.
        let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
        // SAFETY: file owns a live handle and info is a valid writable slot.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        (ok != 0).then(|| FileIdentity {
            volume: u64::from(info.dwVolumeSerialNumber),
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

pub fn file_identity(metadata: &fs::Metadata, path: &Path) -> Option<FileIdentity> {
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Some(FileIdentity {
            volume: metadata.dev(),
            index: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let mut options = fs::OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        let file = options.open(path).ok()?;
        let opened = file.metadata().ok()?;
        if !metadata.is_file() || !opened.is_file() || is_link_or_reparse(&opened) {
            return None;
        }
        file_identity_from_file(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedSource {
    pub path: PathBuf,
    pub identity: Option<FileIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedEntry {
    pub entry: BulkEntry,
    pub source: Option<ScannedSource>,
}

#[derive(Debug)]
pub struct ScannedOffer {
    pub entries: Vec<ScannedEntry>,
    pub skipped_symlinks: u32,
    pub total_bytes: u64,
}

impl ScannedOffer {
    pub fn into_manifest(
        self,
        offer_id: [u8; 16],
    ) -> Result<(BulkManifest, Vec<Option<ScannedSource>>), ScanError> {
        let mut manifest_entries = Vec::with_capacity(self.entries.len());
        let mut sources = Vec::with_capacity(self.entries.len());
        for scanned in self.entries {
            manifest_entries.push(scanned.entry);
            sources.push(scanned.source);
        }
        let manifest = BulkManifest {
            offer_id,
            entries: manifest_entries,
            skipped_symlinks: self.skipped_symlinks,
        };
        validate_bulk_manifest(&manifest).map_err(|_| ScanError::UnsafePath)?;
        Ok((manifest, sources))
    }
}

/// Validate a decoded manifest and check for case-folded path collisions.
pub fn validate_received_manifest(
    manifest: &BulkManifest,
    max_total_bytes: u64,
) -> Result<(), &'static str> {
    validate_bulk_manifest(manifest).map_err(|_| "invalid bulk manifest")?;
    let mut seen = HashSet::with_capacity(manifest.entries.len());
    let mut total = 0u64;
    for entry in &manifest.entries {
        if !valid_relative_path(&entry.rel_path) {
            return Err("unsafe manifest path");
        }
        if !seen.insert(entry.rel_path.to_lowercase()) {
            return Err("case-folded manifest path collision");
        }
        if entry.entry_kind == BulkEntryKind::Dir && entry.size != 0 {
            return Err("directory entry has non-zero size");
        }
        if entry.entry_kind == BulkEntryKind::File {
            total = total
                .checked_add(entry.size)
                .ok_or("manifest total size overflow")?;
            if total > max_total_bytes {
                return Err("manifest total size exceeds limit");
            }
        }
    }
    Ok(())
}

pub fn is_flat_hdrop_candidate(manifest: &BulkManifest) -> bool {
    if manifest.entries.is_empty() || manifest.entries.len() > MAX_MANIFEST_ENTRIES {
        return false;
    }
    let mut total = 0u64;
    for entry in &manifest.entries {
        if entry.entry_kind != BulkEntryKind::File
            || !valid_component(&entry.rel_path)
            || entry.rel_path.contains('/')
        {
            return false;
        }
        let Some(next) = total.checked_add(entry.size) else {
            return false;
        };
        total = next;
        if total > FLAT_HDROP_LIMIT_BYTES {
            return false;
        }
    }
    true
}

pub fn manifest_total_bytes(manifest: &BulkManifest) -> Option<u64> {
    let mut total = 0u64;
    for entry in &manifest.entries {
        if entry.entry_kind == BulkEntryKind::File {
            total = total.checked_add(entry.size)?;
        }
    }
    Some(total)
}

pub fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    let symlink = metadata.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        symlink || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        symlink
    }
}

#[cfg(not(unix))]
fn safe_component_from_path(path: &Path) -> Result<String, ScanError> {
    let Some(name) = path.file_name() else {
        return Err(ScanError::UnsafePath);
    };
    let Some(name) = name.to_str() else {
        return Err(ScanError::UnsafePath);
    };
    if !valid_component(name) {
        return Err(ScanError::UnsafePath);
    }
    Ok(name.to_owned())
}

fn mtime_unix(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn is_executable(_metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        _metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

struct ScanState {
    entries: Vec<ScannedEntry>,
    names: HashSet<String>,
    skipped_symlinks: u32,
    total_bytes: u64,
    max_total_bytes: u64,
    #[cfg(unix)]
    visited_dirs: HashSet<(u64, u64)>,
}

impl ScanState {
    fn new(max_total_bytes: u64) -> Self {
        Self {
            entries: Vec::new(),
            names: HashSet::new(),
            skipped_symlinks: 0,
            total_bytes: 0,
            max_total_bytes,
            #[cfg(unix)]
            visited_dirs: HashSet::new(),
        }
    }

    fn reserve_name(&mut self, rel_path: &str) -> Result<(), ScanError> {
        if !valid_relative_path(rel_path) {
            return Err(ScanError::UnsafePath);
        }
        if self.entries.len() >= MAX_MANIFEST_ENTRIES {
            return Err(ScanError::TooManyEntries);
        }
        if !self.names.insert(rel_path.to_lowercase()) {
            return Err(ScanError::Collision);
        }
        Ok(())
    }

    fn add_entry(&mut self, scanned: ScannedEntry, is_file: bool) -> Result<(), ScanError> {
        self.reserve_name(&scanned.entry.rel_path)?;
        if is_file {
            let next = self
                .total_bytes
                .checked_add(scanned.entry.size)
                .ok_or(ScanError::SizeLimit)?;
            if next > self.max_total_bytes {
                return Err(ScanError::SizeLimit);
            }
            self.total_bytes = next;
        }
        self.entries.push(scanned);
        Ok(())
    }

    fn push_directory(
        &mut self,
        rel_path: String,
        metadata: &fs::Metadata,
    ) -> Result<(), ScanError> {
        let entry = BulkEntry {
            rel_path: rel_path.clone(),
            entry_kind: BulkEntryKind::Dir,
            size: 0,
            mtime_unix: mtime_unix(metadata),
            executable: false,
        };
        self.add_entry(
            ScannedEntry {
                entry,
                source: None,
            },
            false,
        )
    }

    fn push_file(
        &mut self,
        rel_path: String,
        _metadata: &fs::Metadata,
        source: &Path,
    ) -> Result<(), ScanError> {
        #[cfg(windows)]
        let (metadata, identity) = {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            let mut options = fs::OpenOptions::new();
            options
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            let file = options.open(source)?;
            let opened = file.metadata()?;
            if !opened.is_file() || is_link_or_reparse(&opened) {
                return Err(ScanError::UnsafePath);
            }
            let identity = file_identity_from_file(&file).ok_or(ScanError::UnsafePath)?;
            (opened, Some(identity))
        };
        #[cfg(not(windows))]
        let (metadata, identity) = (_metadata.clone(), file_identity(_metadata, source));
        let entry = BulkEntry {
            rel_path,
            entry_kind: BulkEntryKind::File,
            size: metadata.len(),
            mtime_unix: mtime_unix(&metadata),
            executable: is_executable(&metadata),
        };
        self.add_entry(
            ScannedEntry {
                entry,
                source: Some(ScannedSource {
                    path: source.to_path_buf(),
                    identity,
                }),
            },
            true,
        )
    }

    #[cfg(not(unix))]
    fn walk_directory(
        &mut self,
        path: &Path,
        parent_rel: Option<&str>,
        depth: usize,
    ) -> Result<(), ScanError> {
        let metadata = fs::symlink_metadata(path)?;
        if is_link_or_reparse(&metadata) {
            self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
            return Ok(());
        }
        if !metadata.is_dir() {
            return Ok(());
        }
        if depth > MAX_PATH_DEPTH {
            return Err(ScanError::UnsafePath);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let key = (metadata.dev(), metadata.ino());
            if !self.visited_dirs.insert(key) {
                self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
                return Ok(());
            }
        }
        if let Some(parent) = parent_rel {
            self.push_directory(parent.to_owned(), &metadata)?;
        }
        let mut children = Vec::new();
        for entry in fs::read_dir(path)? {
            if children.len() >= MAX_MANIFEST_ENTRIES {
                return Err(ScanError::TooManyEntries);
            }
            children.push(entry?);
        }
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = safe_component_from_path(&child.path())?;
            let rel = match parent_rel {
                Some(parent) => format!("{parent}/{name}"),
                None => name,
            };
            if rel.len() > MAX_PATH_BYTES {
                return Err(ScanError::UnsafePath);
            }
            let child_path = child.path();
            let child_metadata = fs::symlink_metadata(&child_path)?;
            if is_link_or_reparse(&child_metadata) {
                self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
                continue;
            }
            if child_metadata.is_dir() {
                if depth.saturating_add(1) > MAX_PATH_DEPTH {
                    return Err(ScanError::UnsafePath);
                }
                self.walk_directory(&child_path, Some(&rel), depth.saturating_add(1))?;
            } else if child_metadata.is_file() {
                self.push_file(rel, &child_metadata, &child_path)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn walk_directory_fd(
        &mut self,
        dir_file: fs::File,
        dir_path: &Path,
        parent_rel: Option<&str>,
        depth: usize,
    ) -> Result<(), ScanError> {
        let metadata = dir_file.metadata()?;
        if !metadata.is_dir() {
            return Ok(());
        }
        if depth > MAX_PATH_DEPTH {
            return Err(ScanError::UnsafePath);
        }
        use std::os::unix::fs::MetadataExt as _;
        let key = (metadata.dev(), metadata.ino());
        if !self.visited_dirs.insert(key) {
            self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
            return Ok(());
        }
        if let Some(parent) = parent_rel {
            self.push_directory(parent.to_owned(), &metadata)?;
        }
        self.walk_children_fd(&dir_file, dir_path, parent_rel, depth)
    }

    #[cfg(unix)]
    fn walk_children_fd(
        &mut self,
        dir_file: &fs::File,
        dir_path: &Path,
        parent_rel: Option<&str>,
        depth: usize,
    ) -> Result<(), ScanError> {
        use rustix::fs::{Dir, OFlags};
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStrExt as _;
        let mut names: Vec<OsString> = Vec::new();
        for entry in Dir::read_from(dir_file).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if names.len() >= MAX_MANIFEST_ENTRIES {
                return Err(ScanError::TooManyEntries);
            }
            names.push(OsString::from(std::ffi::OsStr::from_bytes(bytes)));
        }
        names.sort();
        for name in names {
            let Some(name_str) = name.to_str() else {
                return Err(ScanError::UnsafePath);
            };
            if !valid_component(name_str) {
                return Err(ScanError::UnsafePath);
            }
            let rel = match parent_rel {
                Some(parent) => format!("{parent}/{name_str}"),
                None => name_str.to_owned(),
            };
            if rel.len() > MAX_PATH_BYTES {
                return Err(ScanError::UnsafePath);
            }
            use rustix::fs::AtFlags;
            let stat = match rustix::fs::statat(dir_file, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(err) if err == rustix::io::Errno::NOENT => continue,
                Err(err) => return Err(ScanError::Io(io::Error::from(err))),
            };
            let file_type = rustix::fs::FileType::from_raw_mode(stat.st_mode);
            if file_type.is_symlink() {
                self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
                continue;
            }
            if !file_type.is_dir() && !file_type.is_file() {
                continue;
            }
            let flags = if file_type.is_dir() {
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
            } else {
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
            };
            let child = match rustix::fs::openat(dir_file, &name, flags, rustix::fs::Mode::empty())
            {
                Ok(fd) => fs::File::from(fd),
                Err(err) if err == rustix::io::Errno::LOOP => {
                    self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
                    continue;
                }
                Err(err) if err == rustix::io::Errno::NOENT => continue,
                Err(err) => return Err(ScanError::Io(io::Error::from(err))),
            };
            let metadata = child.metadata()?;
            if is_link_or_reparse(&metadata) {
                self.skipped_symlinks = self.skipped_symlinks.saturating_add(1);
                continue;
            }
            if metadata.is_dir() {
                if depth.saturating_add(1) > MAX_PATH_DEPTH {
                    return Err(ScanError::UnsafePath);
                }
                self.walk_directory_fd(child, &dir_path.join(&name), Some(&rel), depth + 1)?;
            } else if metadata.is_file() {
                self.push_file(rel, &metadata, &dir_path.join(&name))?;
            }
        }
        Ok(())
    }
}

/// Build a safe metadata-only manifest from clipboard file roots. Content is
/// never opened or read. Symlinks and reparse points are counted and skipped.
pub fn scan_roots(roots: &[PathBuf], max_total_bytes: u64) -> Result<ScannedOffer, ScanError> {
    if roots.is_empty() {
        return Err(ScanError::NoUsableRoots);
    }
    let mut state = ScanState::new(max_total_bytes);
    for root in roots {
        let Some(file_name) = root.file_name() else {
            return Err(ScanError::UnsafePath);
        };
        let Some(file_name) = file_name.to_str() else {
            return Err(ScanError::UnsafePath);
        };
        if !valid_component(file_name) {
            return Err(ScanError::UnsafePath);
        }
        #[cfg(unix)]
        {
            let parent = root
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let parent_fd = match rustix::fs::open(
                parent,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(err) if err == rustix::io::Errno::NOENT || err == rustix::io::Errno::LOOP => {
                    state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                    continue;
                }
                Err(err) => return Err(ScanError::Io(io::Error::from(err))),
            };
            let stat = match rustix::fs::statat(
                &parent_fd,
                file_name,
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(stat) => stat,
                Err(err) if err == rustix::io::Errno::NOENT || err == rustix::io::Errno::LOOP => {
                    state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                    continue;
                }
                Err(err) => return Err(ScanError::Io(io::Error::from(err))),
            };
            let file_type = rustix::fs::FileType::from_raw_mode(stat.st_mode);
            if file_type.is_symlink() {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                continue;
            }
            if !file_type.is_dir() && !file_type.is_file() {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                continue;
            }
            let flags = if file_type.is_dir() {
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC
            } else {
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC
            };
            let opened =
                match rustix::fs::openat(&parent_fd, file_name, flags, rustix::fs::Mode::empty()) {
                    Ok(fd) => fs::File::from(fd),
                    Err(err)
                        if err == rustix::io::Errno::NOENT || err == rustix::io::Errno::LOOP =>
                    {
                        state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                        continue;
                    }
                    Err(err) => return Err(ScanError::Io(io::Error::from(err))),
                };
            let metadata = opened.metadata()?;
            if is_link_or_reparse(&metadata) {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
            } else if metadata.is_dir() {
                state.walk_directory_fd(opened, root, Some(file_name), 1)?;
            } else if metadata.is_file() {
                state.push_file(file_name.to_owned(), &metadata, root)?;
            } else {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
            }
        }
        #[cfg(not(unix))]
        {
            let metadata = match fs::symlink_metadata(root) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                    continue;
                }
                Err(error) => return Err(ScanError::Io(error)),
            };
            if is_link_or_reparse(&metadata) {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
                continue;
            }
            if metadata.is_dir() {
                state.walk_directory(root, Some(file_name), 1)?;
            } else if metadata.is_file() {
                state.push_file(file_name.to_owned(), &metadata, root)?;
            } else {
                state.skipped_symlinks = state.skipped_symlinks.saturating_add(1);
            }
        }
    }
    if state.entries.is_empty() {
        return Err(ScanError::NoUsableRoots);
    }
    Ok(ScannedOffer {
        entries: state.entries,
        skipped_symlinks: state.skipped_symlinks,
        total_bytes: state.total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn build_nested(root: &Path) {
        fs::create_dir_all(root.join("bundle/empty")).expect("mkdir");
        fs::create_dir_all(root.join("bundle/sub")).expect("mkdir sub");
        fs::write(root.join("bundle/a.txt"), b"hello").expect("write a");
        fs::write(root.join("bundle/sub/deep.bin"), [0u8; 10]).expect("write deep");
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_sockets_and_symlink_roots_with_trailing_slash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("bundle");
        fs::create_dir(&bundle).expect("bundle");
        fs::write(bundle.join("file.txt"), b"data").expect("file");
        std::os::unix::net::UnixListener::bind(bundle.join("sock")).expect("socket");
        let scanned = scan_roots(std::slice::from_ref(&bundle), 1024).expect("scan");
        let paths: Vec<&str> = scanned
            .entries
            .iter()
            .map(|entry| entry.entry.rel_path.as_str())
            .collect();
        assert_eq!(paths, vec!["bundle", "bundle/file.txt"]);

        let link = dir.path().join("link");
        symlink(&bundle, &link).expect("symlink");
        let trailing = PathBuf::from(format!("{}/", link.display()));
        assert!(matches!(
            scan_roots(&[trailing], 1024),
            Err(ScanError::NoUsableRoots)
        ));
    }

    #[test]
    fn scan_lists_empty_dirs_before_children_and_skips_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("bundle");
        build_nested(bundle.parent().expect("parent"));
        #[cfg(unix)]
        {
            symlink(
                dir.path().join("bundle/a.txt"),
                dir.path().join("bundle/link"),
            )
            .expect("link");
            symlink(dir.path().join("bundle"), dir.path().join("bundle/loop")).expect("loop");
        }
        let scanned = scan_roots(&[bundle], 1024 * 1024).expect("scan");
        let paths: Vec<&str> = scanned
            .entries
            .iter()
            .map(|entry| entry.entry.rel_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "bundle",
                "bundle/a.txt",
                "bundle/empty",
                "bundle/sub",
                "bundle/sub/deep.bin"
            ]
        );
        let empty_index = paths
            .iter()
            .position(|p| *p == "bundle/empty")
            .expect("empty");
        let child_index = paths
            .iter()
            .position(|p| *p == "bundle/sub/deep.bin")
            .expect("deep");
        assert!(empty_index < child_index);
        assert_eq!(scanned.total_bytes, 15);
        #[cfg(unix)]
        assert!(
            scanned.skipped_symlinks >= 2,
            "symlink and cycle should be counted"
        );
        let empty = scanned
            .entries
            .iter()
            .find(|entry| entry.entry.rel_path == "bundle/empty")
            .expect("empty dir");
        assert_eq!(empty.entry.entry_kind, BulkEntryKind::Dir);
        assert_eq!(empty.entry.size, 0);
        let deep = scanned
            .entries
            .iter()
            .find(|entry| entry.entry.rel_path == "bundle/sub/deep.bin")
            .expect("deep");
        assert_eq!(deep.entry.entry_kind, BulkEntryKind::File);
        assert_eq!(deep.entry.size, 10);
        assert_eq!(
            deep.source.as_ref().map(|source| source.path.as_path()),
            Some(dir.path().join("bundle/sub/deep.bin").as_path())
        );
        #[cfg(unix)]
        assert!(
            deep.source
                .as_ref()
                .and_then(|source| source.identity)
                .is_some()
        );
    }

    #[test]
    fn scan_enforces_entry_and_size_limits_and_detects_collisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("data.bin");
        fs::write(&file, vec![1u8; 100]).expect("write");
        let full_root = dir.path().join("data.bin");
        assert!(matches!(
            scan_roots(std::slice::from_ref(&full_root), 50),
            Err(ScanError::SizeLimit)
        ));
        let scanned = scan_roots(std::slice::from_ref(&full_root), 100).expect("within limit");
        assert_eq!(scanned.entries.len(), 1);
        assert_eq!(scanned.entries.first().map(|e| e.entry.size), Some(100));

        #[cfg(unix)]
        {
            let other = dir.path().join("other");
            fs::create_dir_all(&other).expect("mkdir");
            let upper = other.join("DATA.BIN");
            fs::write(&upper, b"x").expect("write upper");
            assert!(matches!(
                scan_roots(&[full_root.clone(), upper], 1024),
                Err(ScanError::Collision)
            ));
        }

        let manifest = BulkManifest {
            offer_id: [1; 16],
            entries: scanned
                .entries
                .into_iter()
                .map(|entry| entry.entry)
                .collect(),
            skipped_symlinks: 0,
        };
        let (manifest, sources) = ScannedOffer {
            entries: manifest
                .entries
                .into_iter()
                .map(|entry| ScannedEntry {
                    entry,
                    source: Some(ScannedSource {
                        path: full_root.clone(),
                        identity: None,
                    }),
                })
                .collect(),
            skipped_symlinks: 0,
            total_bytes: 100,
        }
        .into_manifest([1; 16])
        .expect("manifest");
        assert_eq!(sources.len(), 1);
        assert!(validate_received_manifest(&manifest, 100).is_ok());
        assert!(validate_received_manifest(&manifest, 99).is_err());
        assert!(is_flat_hdrop_candidate(&manifest));
    }

    #[test]
    fn flat_candidate_rejects_recursive_or_large_manifests() {
        let dir_entry = BulkManifest {
            offer_id: [2; 16],
            entries: vec![
                BulkEntry {
                    rel_path: "dir".to_owned(),
                    entry_kind: BulkEntryKind::Dir,
                    size: 0,
                    mtime_unix: 0,
                    executable: false,
                },
                BulkEntry {
                    rel_path: "dir/file".to_owned(),
                    entry_kind: BulkEntryKind::File,
                    size: 1,
                    mtime_unix: 0,
                    executable: false,
                },
            ],
            skipped_symlinks: 0,
        };
        assert!(!is_flat_hdrop_candidate(&dir_entry));
        let large = BulkManifest {
            offer_id: [3; 16],
            entries: vec![BulkEntry {
                rel_path: "big.bin".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: FLAT_HDROP_LIMIT_BYTES.saturating_add(1),
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        assert!(!is_flat_hdrop_candidate(&large));
        let ok = BulkManifest {
            offer_id: [4; 16],
            entries: vec![BulkEntry {
                rel_path: "ok.txt".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 12,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        assert!(is_flat_hdrop_candidate(&ok));
    }

    #[test]
    fn received_manifest_rejects_zero_offer_id_and_case_folded_ancestor_prefix() {
        let zero_offer = BulkManifest {
            offer_id: [0; 16],
            entries: vec![BulkEntry {
                rel_path: "a.txt".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        assert!(validate_received_manifest(&zero_offer, 1).is_err());

        let mismatched_ancestor = BulkManifest {
            offer_id: [5; 16],
            entries: vec![
                BulkEntry {
                    rel_path: "Dir".to_owned(),
                    entry_kind: BulkEntryKind::Dir,
                    size: 0,
                    mtime_unix: 0,
                    executable: false,
                },
                BulkEntry {
                    rel_path: "dir/file.txt".to_owned(),
                    entry_kind: BulkEntryKind::File,
                    size: 1,
                    mtime_unix: 0,
                    executable: false,
                },
            ],
            skipped_symlinks: 0,
        };
        assert!(validate_received_manifest(&mismatched_ancestor, 1).is_err());
    }

    #[test]
    fn received_manifest_rejects_bidi_control_paths() {
        for rel_path in [
            "invoice\u{202E}txt.exe".to_owned(),
            "dir/invoice\u{2066}txt.exe".to_owned(),
            "dir/\u{200E}name".to_owned(),
            "dir/\u{200F}name".to_owned(),
            "dir/\u{061C}name".to_owned(),
        ] {
            let manifest = BulkManifest {
                offer_id: [6; 16],
                entries: vec![BulkEntry {
                    rel_path,
                    entry_kind: BulkEntryKind::File,
                    size: 1,
                    mtime_unix: 0,
                    executable: false,
                }],
                skipped_symlinks: 0,
            };
            assert!(validate_received_manifest(&manifest, 1).is_err());
        }
        let legitimate = BulkManifest {
            offer_id: [6; 16],
            entries: vec![BulkEntry {
                rel_path: "图像 1.png".to_owned(),
                entry_kind: BulkEntryKind::File,
                size: 1,
                mtime_unix: 0,
                executable: false,
            }],
            skipped_symlinks: 0,
        };
        assert!(validate_received_manifest(&legitimate, 1).is_ok());
    }
}
