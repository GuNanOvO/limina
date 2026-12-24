use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::manifest::is_link_or_reparse;
use super::paths::{valid_component, valid_relative_path};

const COPY_BUFFER_BYTES: usize = 64 * 1024;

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
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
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

/// Build an absolute path beneath `base` only from safe relative components.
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

fn open_part_handle(part_path: &Path, create_new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    if create_new {
        options.write(true).create_new(true);
    } else {
        options.append(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(part_path)
}

/// Open (or create) a `.part` file for appending, returning its length and a
/// writable handle. Existing links/reparse points or non-files are rejected,
/// and the opened handle is re-validated after a no-reparse open.
pub fn open_part_for_append(part_path: &Path) -> io::Result<(File, u64)> {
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
            Ok((file, length))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let file = open_part_handle(part_path, true)?;
            let length = validate_partial_handle(&file)?;
            Ok((file, length))
        }
        Err(error) => Err(error),
    }
}

/// Promote a completed `.part` file to its final path with CREATE_NEW-like
/// semantics: an existing final file is never overwritten.
pub fn promote_part_new(part_path: &Path, final_path: &Path) -> io::Result<()> {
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
    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(final_path)?;
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    let copy_result = (|| -> io::Result<()> {
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let Some(chunk) = buffer.get(..read) else {
                return Err(io::Error::other("copy buffer length overflow"));
            };
            destination.write_all(chunk)?;
        }
        destination.flush()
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

/// Check whether a completed cached file exists as a regular, non-reparse
/// file with the expected size.
pub fn finished_file_matches(path: &Path, expected_size: u64) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    !is_link_or_reparse(&metadata) && metadata.is_file() && metadata.len() == expected_size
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
        let (mut handle, length) = open_part_for_append(&part).expect("part");
        assert_eq!(length, 0);
        handle.write_all(b"partial").expect("write part");
        drop(handle);
        let (handle, length) = open_part_for_append(&part).expect("resume part");
        assert_eq!(length, 7);
        drop(handle);
        let final_path = base.join("dir/sub/file.bin");
        promote_part_new(&part, &final_path).expect("promote");
        assert!(!part.exists());
        assert_eq!(fs::read(&final_path).expect("read final"), b"partial");
        assert!(finished_file_matches(&final_path, 7));
        assert!(!finished_file_matches(&final_path, 8));

        let second = base.join("dir/sub/other.bin");
        let second_part = base.join("partials/other.bin");
        let (mut handle, _) = open_part_for_append(&second_part).expect("other part");
        handle.write_all(b"new").expect("write");
        drop(handle);
        fs::write(&second, b"old").expect("existing final");
        assert!(promote_part_new(&second_part, &second).is_err());
        assert_eq!(fs::read(&second).expect("kept"), b"old");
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
        let quoted = safe_join_relative(dir.path(), "a b/c.txt").expect("space");
        assert_eq!(quoted, dir.path().join("a b").join("c.txt"));
        assert_eq!(part_length_if_safe(&real).expect("length"), 4);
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
    }
}
