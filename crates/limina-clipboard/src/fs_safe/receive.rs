use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(any(windows, test))]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::manifest::{ScannedSource, file_identity_from_file, is_link_or_reparse};
use super::paths::{valid_component, valid_relative_path};

#[cfg(any(windows, test))]
const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// Apply non-blocking, no-follow open flags on the platforms that support
/// them, so replacing a path with a link or FIFO cannot redirect or hang open.
fn apply_safe_open_flags(options: &mut OpenOptions, append: bool) {
    #[cfg(windows)]
    {
        let _ = append;
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
        if append {
            flags |= OFlags::NONBLOCK;
        }
        options.custom_flags(flags.bits().cast_signed());
    }
}

/// Open a regular source file without following symlinks or reparse points.
pub fn open_source_regular(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    apply_safe_open_flags(&mut options, true);
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || is_link_or_reparse(&opened) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source handle is not a regular file",
        ));
    }
    Ok(file)
}

/// Open a source file and verify its filesystem identity matches the entry
/// sampled during scanning, rejecting a path swapped after the manifest scan.
pub fn open_scanned_source(source: &ScannedSource) -> io::Result<File> {
    let file = open_source_regular(&source.path)?;
    let Some(expected) = source.identity else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source identity unavailable for verification",
        ));
    };
    if file_identity_from_file(&file) != Some(expected) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source identity changed since the manifest scan",
        ));
    }
    Ok(file)
}

/// Build an absolute path beneath `base` only from safe relative components.
/// This helper is lexical and does not resolve or follow links; callers must
/// still create/open entries with no-follow primitives such as the Unix
/// `*_at_root` helpers or Windows reparse-point checks.
pub fn safe_join_relative(base: &Path, rel_path: &str) -> io::Result<PathBuf> {
    if !valid_relative_path(rel_path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe relative path",
        ));
    }
    let mut result = base.to_path_buf();
    for component in rel_path.split('/') {
        if !valid_component(component) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe path component",
            ));
        }
        result.push(component);
    }
    Ok(result)
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_link_or_reparse(&metadata) || !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cache directory component is not a real directory",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(create_error) if create_error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_error) => return Err(create_error),
            }
            let metadata = fs::symlink_metadata(path)?;
            if is_link_or_reparse(&metadata) || !metadata.is_dir() {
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

/// Create or validate a directory chain below `base` without following links.
pub fn ensure_relative_dir(base: &Path, rel_dir: &str) -> io::Result<PathBuf> {
    ensure_directory(base)?;
    let mut current = base.to_path_buf();
    if rel_dir.is_empty() {
        return Ok(current);
    }
    if !valid_relative_path(rel_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe relative directory",
        ));
    }
    for component in rel_dir.split('/') {
        if !valid_component(component) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe directory component",
            ));
        }
        current.push(component);
        ensure_directory(&current)?;
    }
    Ok(current)
}

/// Return the current length of a safe regular `.part` file, or zero when it
/// does not exist. Links, reparse points, and non-files are rejected.
#[cfg(any(windows, test))]
pub fn part_length_if_safe(part_path: &Path) -> io::Result<u64> {
    match fs::symlink_metadata(part_path) {
        Ok(metadata) => {
            if is_link_or_reparse(&metadata) || !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "partial file is not a regular file",
                ));
            }
            Ok(metadata.len())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Create a new output file beneath `root` exclusively, without following
/// symlinks or reparse points on the final component. The parent chain is
/// validated with `ensure_relative_dir` first.
pub fn create_output_file_nofollow(root: &Path, relative_path: &str) -> io::Result<File> {
    if !valid_relative_path(relative_path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe relative path",
        ));
    }
    let (parent_rel, name) = match relative_path.rsplit_once('/') {
        Some((parent, name)) => (Some(parent), name),
        None => (None, relative_path),
    };
    let parent = match parent_rel {
        Some(parent) => ensure_relative_dir(root, parent)?,
        None => {
            ensure_directory(root)?;
            root.to_path_buf()
        }
    };
    if !valid_component(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe path component",
        ));
    }
    let target = parent.join(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    apply_safe_open_flags(&mut options, false);
    let file = options.open(&target)?;
    let opened = file.metadata()?;
    if !opened.is_file() || is_link_or_reparse(&opened) {
        drop(file);
        let _ = fs::remove_file(&target);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output handle is not a regular file",
        ));
    }
    Ok(file)
}

#[cfg(any(windows, test))]
fn validate_partial_handle(file: &File) -> io::Result<u64> {
    let metadata = file.metadata()?;
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "partial handle is not a regular file",
        ));
    }
    Ok(metadata.len())
}

#[cfg(any(windows, test))]
fn open_part_handle(part_path: &Path, create_new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    if create_new {
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
    } else {
        options.append(true);
    }
    apply_safe_open_flags(&mut options, !create_new);
    options.open(part_path)
}

/// Open (or create) a `.part` file for appending, returning its length and a
/// writable handle. Existing links/reparse points or non-files are rejected,
/// and the opened handle is re-validated after a no-reparse open.
#[cfg(any(windows, test))]
pub fn open_part_for_append(part_path: &Path, expected_size: u64) -> io::Result<(File, u64)> {
    if let Some(parent) = part_path.parent() {
        ensure_directory(parent)?;
    }
    match fs::symlink_metadata(part_path) {
        Ok(metadata) => {
            if is_link_or_reparse(&metadata) || !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "partial file is not a regular file",
                ));
            }
            let file = open_part_handle(part_path, false)?;
            let length = validate_partial_handle(&file)?;
            if length > expected_size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "partial file exceeds the expected size",
                ));
            }
            Ok((file, length))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let file = open_part_handle(part_path, true)?;
            let length = validate_partial_handle(&file)?;
            if length != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "new partial file is not empty",
                ));
            }
            Ok((file, length))
        }
        Err(error) => Err(error),
    }
}

/// Promote a completed `.part` file to its final path with CREATE_NEW-like
/// semantics: an existing final file is never overwritten. The copied bytes
/// must match the expected size and BLAKE3 digest; Unix permissions are set
/// to private `0600`/`0700` and the source mtime is preserved.
#[cfg(any(windows, test))]
pub fn promote_part_new(
    part_path: &Path,
    final_path: &Path,
    expected_size: u64,
    expected_digest: &[u8; 32],
) -> io::Result<()> {
    if let Some(parent) = final_path.parent() {
        ensure_directory(parent)?;
    }
    if fs::symlink_metadata(final_path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination file already exists",
        ));
    }
    let mut source = open_source_regular(part_path)?;
    let source_metadata = source.metadata()?;
    if source_metadata.len() != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "partial file size does not match the manifest",
        ));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    apply_safe_open_flags(&mut options, false);
    let mut destination = options.open(final_path)?;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut hasher = blake3::Hasher::new();
    let copy_result = (|| -> io::Result<()> {
        let mut copied = 0u64;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let read = u64::try_from(read).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "partial read length overflow")
            })?;
            copied = copied.checked_add(read).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "partial length overflow")
            })?;
            if copied > expected_size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "partial file grew beyond the expected size",
                ));
            }
            let read = usize::try_from(read).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "partial read length overflow")
            })?;
            let Some(chunk) = buffer.get(..read) else {
                return Err(io::Error::other("copy buffer length overflow"));
            };
            hasher.update(chunk);
            destination.write_all(chunk)?;
        }
        if copied != expected_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "partial file shrank below the expected size",
            ));
        }
        destination.flush()?;
        if *hasher.finalize().as_bytes() != *expected_digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "partial file digest does not match the manifest",
            ));
        }
        apply_promoted_metadata(&destination, &source_metadata)
    })();
    drop(destination);
    drop(source);
    if let Err(error) = copy_result {
        let _ = fs::remove_file(final_path);
        return Err(error);
    }
    fs::remove_file(part_path)?;
    Ok(())
}

#[cfg(any(windows, test))]
fn apply_promoted_metadata(destination: &File, source: &fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if source.permissions().mode() & 0o111 != 0 {
            0o700
        } else {
            0o600
        };
        destination.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    if let Ok(modified) = source.modified() {
        destination.set_times(fs::FileTimes::new().set_modified(modified))?;
    }
    Ok(())
}

/// Check whether a completed cached file exists as a regular, non-reparse
/// file with the expected size and BLAKE3 digest.
#[cfg(any(windows, test))]
pub fn finished_file_matches(path: &Path, expected_size: u64, expected_digest: &[u8; 32]) -> bool {
    let mut file = match open_source_regular(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if metadata.len() != expected_size {
        return false;
    }
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut copied = 0u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => return false,
        };
        let Ok(read) = u64::try_from(read) else {
            return false;
        };
        let Some(next) = copied.checked_add(read) else {
            return false;
        };
        if next > expected_size {
            return false;
        }
        copied = next;
        let Ok(read) = usize::try_from(read) else {
            return false;
        };
        let Some(chunk) = buffer.get(..read) else {
            return false;
        };
        hasher.update(chunk);
    }
    copied == expected_size && *hasher.finalize().as_bytes() == *expected_digest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_and_part_creation_reject_traversal_and_links() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("cache");
        let joined = safe_join_relative(&base, "dir/file.txt").expect("join");
        assert_eq!(joined, base.join("dir/file.txt"));
        assert!(safe_join_relative(&base, "../escape").is_err());
        assert!(safe_join_relative(&base, "CON.txt").is_err());
        let nested = ensure_relative_dir(&base, "dir/sub").expect("dirs");
        assert!(nested.is_dir());
        let part = base.join("partials/file.bin");
        let (mut handle, length) = open_part_for_append(&part, 7).expect("part");
        assert_eq!(length, 0);
        handle.write_all(b"partial").expect("write part");
        drop(handle);
        assert!(open_part_for_append(&part, 6).is_err());
        let (handle, length) = open_part_for_append(&part, 7).expect("resume part");
        assert_eq!(length, 7);
        drop(handle);
        let final_path = base.join("dir/sub/file.bin");
        let partial_digest = *blake3::hash(b"partial").as_bytes();
        promote_part_new(&part, &final_path, 7, &partial_digest).expect("promote");
        assert!(!part.exists());
        assert_eq!(fs::read(&final_path).expect("read final"), b"partial");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&final_path)
                    .expect("final meta")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(finished_file_matches(&final_path, 7, &partial_digest));
        assert!(!finished_file_matches(&final_path, 8, &partial_digest));
        assert!(!finished_file_matches(&final_path, 7, &[0; 32]));

        let second = base.join("dir/sub/other.bin");
        let second_part = base.join("partials/other.bin");
        let (mut handle, _) = open_part_for_append(&second_part, 3).expect("other part");
        handle.write_all(b"new").expect("write");
        drop(handle);
        fs::write(&second, b"old").expect("existing final");
        let new_digest = *blake3::hash(b"new").as_bytes();
        assert!(promote_part_new(&second_part, &second, 3, &new_digest).is_err());
        assert_eq!(fs::read(&second).expect("kept"), b"old");

        let third = base.join("dir/sub/third.bin");
        let wrong_digest = *blake3::hash(b"other").as_bytes();
        assert!(promote_part_new(&second_part, &third, 3, &wrong_digest).is_err());
        assert!(!third.exists());
        assert!(second_part.exists());
    }

    #[test]
    #[cfg(unix)]
    fn open_source_rejects_symlinks_and_non_regular_files() {
        use std::os::unix::fs::symlink;

        use crate::fs_safe::manifest_total_bytes;
        use limina_proto::wire::{BulkEntry, BulkEntryKind, BulkManifest};

        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.txt");
        fs::write(&real, b"data").expect("write");
        let link = dir.path().join("link.txt");
        symlink(&real, &link).expect("link");
        assert!(open_source_regular(&link).is_err());
        assert!(open_source_regular(dir.path()).is_err());
        let file = open_source_regular(&real).expect("real");
        assert_eq!(file.metadata().expect("meta").len(), 4);
        let identity = file_identity_from_file(&file);
        let source = ScannedSource {
            path: real.clone(),
            identity,
        };
        assert!(open_scanned_source(&source).is_ok());
        assert!(
            open_scanned_source(&ScannedSource {
                path: real.clone(),
                identity: None,
            })
            .is_err()
        );
        let replacement = dir.path().join("replacement.txt");
        fs::write(&replacement, b"changed").expect("replacement");
        fs::rename(&replacement, &real).expect("replace");
        assert!(open_scanned_source(&source).is_err());
        let fifo = dir.path().join("fifo");
        let root_fd = rustix::fs::open(
            dir.path(),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .expect("open dir");
        rustix::fs::mkfifoat(&root_fd, "fifo", rustix::fs::Mode::from_raw_mode(0o600))
            .expect("mkfifo");
        assert!(open_source_regular(&fifo).is_err());
        let quoted = safe_join_relative(dir.path(), "a b/c.txt").expect("space");
        assert_eq!(quoted, dir.path().join("a b").join("c.txt"));
        assert_eq!(part_length_if_safe(&real).expect("length"), 7);
        let manifest = BulkManifest {
            offer_id: [1; 16],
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
                    size: 12,
                    mtime_unix: 0,
                    executable: false,
                },
            ],
            skipped_symlinks: 0,
        };
        assert_eq!(manifest_total_bytes(&manifest), Some(12));
        assert!(crate::fs_safe::validate_received_manifest(&manifest, 12).is_ok());
        assert!(crate::fs_safe::validate_received_manifest(&manifest, 11).is_err());
    }
}
