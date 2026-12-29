//! Windows Mark-of-the-Web (`Zone.Identifier`) helper shared by user-space
//! file receivers.

use std::path::PathBuf;

#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use super::manifest::is_link_or_reparse;

pub const ZONE_IDENTIFIER_SUFFIX: &str = ":Zone.Identifier";
pub const ZONE_IDENTIFIER_BODY: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

/// Recursively mark regular files below `paths` with the Internet zone
/// (`ZoneId=3`) on Windows. Symlinks and reparse points are never followed or
/// modified. On other platforms this is a no-op.
pub fn apply_mark_of_the_web(paths: &[PathBuf]) {
    for path in paths {
        mark_path(path);
    }
}

#[cfg(windows)]
fn mark_path(path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if is_link_or_reparse(&metadata) {
        return;
    }
    if metadata.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                mark_path(&entry.path());
            }
        }
        return;
    }
    if metadata.is_file() {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(ZONE_IDENTIFIER_SUFFIX);
        let _ = std::fs::write(stream, ZONE_IDENTIFIER_BODY);
    }
}

#[cfg(not(windows))]
fn mark_path(_path: &std::path::Path) {}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn motw_marks_regular_files_recursively_and_skips_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).expect("nested");
        let file = nested.join("report.txt");
        std::fs::write(&file, b"payload").expect("write");
        apply_mark_of_the_web(&[dir.path().to_path_buf()]);
        let mut stream = file.as_os_str().to_os_string();
        stream.push(ZONE_IDENTIFIER_SUFFIX);
        let body = std::fs::read(stream).expect("zone identifier");
        assert_eq!(body, ZONE_IDENTIFIER_BODY);
    }

    #[test]
    fn motw_ignores_missing_paths_and_empty_lists() {
        apply_mark_of_the_web(&[]);
        apply_mark_of_the_web(&[std::path::PathBuf::from("missing-motw-file")]);
    }
}
