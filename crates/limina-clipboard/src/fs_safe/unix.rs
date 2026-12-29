use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path};

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
)))]
use rustix::fs::linkat;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, Timespec, Timestamps, fchmod, fstat, futimens, mkdirat, open,
    openat, unlinkat,
};
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
))]
use rustix::fs::{RenameFlags, renameat_with};
use rustix::io::Errno;

use super::paths::{PathError, validate_components};

#[derive(Debug)]
pub enum OpenError {
    Path(PathError),
    Io(io::Error),
    NotRegular,
    Symlink,
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(err) => err.fmt(formatter),
            Self::Io(err) => write!(formatter, "filesystem error: {err}"),
            Self::NotRegular => formatter.write_str("not a regular file"),
            Self::Symlink => formatter.write_str("path is a symlink"),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<PathError> for OpenError {
    fn from(err: PathError) -> Self {
        Self::Path(err)
    }
}

impl From<io::Error> for OpenError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Errno> for OpenError {
    fn from(err: Errno) -> Self {
        Self::Io(io::Error::from(err))
    }
}

/// A safely opened regular file. The length is sampled from the same
/// descriptor that was checked with `fstat`, so the caller can read without a
/// path re-resolution race.
#[derive(Debug)]
pub struct SafeFile {
    pub file: File,
    pub len: u64,
    pub dev: u64,
    pub ino: u64,
}

/// Open a local file with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`
/// and immediately verify `S_ISREG` on the returned descriptor. Opening a FIFO
/// cannot block because `O_NONBLOCK` is part of the initial open.
pub fn open_regular_readonly(path: &Path) -> Result<SafeFile, OpenError> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = open(path, flags, Mode::empty())?;
    let stat = fstat(&fd)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(OpenError::NotRegular);
    }
    let len = u64::try_from(stat.st_size).map_err(|_| OpenError::NotRegular)?;
    Ok(SafeFile {
        file: File::from(fd),
        len,
        dev: stat.st_dev,
        ino: stat.st_ino,
    })
}

/// Cycle protection for recursive traversal: each directory's `(st_dev,
/// st_ino)` pair may be visited once, preventing bind-mount and symlink loops.
#[derive(Debug, Default)]
pub struct TraversalGuard {
    seen: HashSet<(u64, u64)>,
}

impl TraversalGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn visit(&mut self, dev: u64, ino: u64) -> bool {
        self.seen.insert((dev, ino))
    }

    pub fn visit_fd<F: AsFd>(&mut self, fd: F) -> io::Result<bool> {
        let stat = fstat(fd).map_err(io::Error::from)?;
        Ok(self.visit(stat.st_dev, stat.st_ino))
    }
}

fn open_receive_root(root: &Path) -> Result<OwnedFd, OpenError> {
    let Some(name) = root.file_name() else {
        return Ok(open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
    };
    let parent = root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_fd = open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(openat(
        &parent_fd,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// Open (creating with mode `0700`) a receive directory below `root`,
/// walking every component with `O_DIRECTORY | O_NOFOLLOW`.
fn open_receive_parent(root: &Path, parents: &[&str]) -> Result<OwnedFd, OpenError> {
    let mut dir = open_receive_root(root)?;
    for component in parents {
        let child = match openat(
            &dir,
            *component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(err) if err == Errno::NOENT => {
                match mkdirat(&dir, *component, Mode::from_raw_mode(0o700)) {
                    Ok(()) => {}
                    Err(exists) if exists == Errno::EXIST => {}
                    Err(other) => return Err(other.into()),
                }
                openat(
                    &dir,
                    *component,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?
            }
            Err(err) => return Err(err.into()),
        };
        dir = child;
    }
    Ok(dir)
}

fn split_receive_path(path: &str) -> Result<(&str, Vec<&str>), OpenError> {
    let components = validate_components(path)?;
    let Some((last, parents)) = components.split_last() else {
        return Err(OpenError::Path(PathError::Empty));
    };
    Ok((*last, parents.to_vec()))
}

/// Create a receive destination stepwise from `root`: every parent directory
/// is opened with `O_DIRECTORY | O_NOFOLLOW` (created with mode `0700` when
/// absent), and the final file with `O_CREAT | O_EXCL | O_NOFOLLOW` and mode
/// `0600`. No `..` or absolute path can escape `root`.
pub fn create_receive_file(root: &Path, relative_path: &str) -> Result<File, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_receive_parent(root, &parents)?;
    let fd = openat(
        &parent,
        last,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    Ok(File::from(fd))
}

/// Open or create a receive directory below `root` with mode `0700` and
/// `O_DIRECTORY | O_NOFOLLOW` at every step.
pub fn open_or_create_receive_dir(root: &Path, relative_path: &str) -> Result<File, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_receive_parent(root, &parents)?;
    let dir = match openat(
        &parent,
        last,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) if err == Errno::NOENT => {
            match mkdirat(&parent, last, Mode::from_raw_mode(0o700)) {
                Ok(()) => {}
                Err(exists) if exists == Errno::EXIST => {}
                Err(other) => return Err(other.into()),
            }
            openat(
                &parent,
                last,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
        }
        Err(err) => return Err(err.into()),
    };
    Ok(File::from(dir))
}

/// Open a `.part` receive file for resumable writing: parents are created
/// safely, the final component is opened with `O_NOFOLLOW` (without
/// truncation), checked with `fstat` to be a regular file, and positioned at
/// its current end. Returns the handle and the existing prefix length.
pub fn open_receive_part(
    root: &Path,
    relative_path: &str,
    expected_size: u64,
) -> Result<(File, u64), OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_receive_parent(root, &parents)?;
    let fd = match openat(
        &parent,
        last,
        OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(fd) => fd,
        Err(err) if err == Errno::EXIST => openat(
            &parent,
            last,
            OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?,
        Err(err) => return Err(err.into()),
    };
    let stat = fstat(&fd)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(OpenError::NotRegular);
    }
    let len = u64::try_from(stat.st_size).map_err(|_| OpenError::NotRegular)?;
    if len > expected_size {
        return Err(OpenError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "partial file exceeds the expected size",
        )));
    }
    let mut file = File::from(fd);
    file.seek(SeekFrom::Start(len))?;
    Ok((file, len))
}

/// Atomically rename a completed `.part` file to its final relative path
/// without replacing an existing destination. Both parent directories are
/// resolved stepwise with `O_NOFOLLOW` and created privately if missing; the
/// source must be a regular non-symlink file.
pub fn rename_between(
    from_root: &Path,
    from_relative: &str,
    to_root: &Path,
    to_relative: &str,
) -> Result<(), OpenError> {
    let (from_last, from_parents) = split_receive_path(from_relative)?;
    let (to_last, to_parents) = split_receive_path(to_relative)?;
    let from_parent = open_receive_parent(from_root, &from_parents)?;
    let to_parent = open_receive_parent(to_root, &to_parents)?;
    let source = openat(
        &from_parent,
        from_last,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fstat(&source)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(OpenError::NotRegular);
    }
    let (source_dev, source_ino) = (stat.st_dev, stat.st_ino);
    drop(source);
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    ))]
    {
        renameat_with(
            &from_parent,
            from_last,
            &to_parent,
            to_last,
            RenameFlags::NOREPLACE,
        )?;
        verify_regular_destination(&to_parent, to_last, source_dev, source_ino)?;
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    )))]
    {
        linkat(
            &from_parent,
            from_last,
            &to_parent,
            to_last,
            AtFlags::empty(),
        )?;
        if let Err(err) = verify_regular_destination(&to_parent, to_last, source_dev, source_ino) {
            return Err(err);
        }
        if let Err(err) = unlinkat(&from_parent, from_last, AtFlags::empty()) {
            remove_destination_entry(&to_parent, to_last);
            return Err(err.into());
        }
    }
    Ok(())
}

fn remove_destination_entry(parent: &OwnedFd, name: &str) {
    if unlinkat(parent, name, AtFlags::empty()).is_err() {
        let _ = unlinkat(parent, name, AtFlags::REMOVEDIR);
    }
}

fn verify_regular_destination(
    parent: &OwnedFd,
    name: &str,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<(), OpenError> {
    let opened = match openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => opened,
        Err(err) => {
            remove_destination_entry(parent, name);
            return Err(err.into());
        }
    };
    let stat = match fstat(&opened) {
        Ok(stat) => stat,
        Err(err) => {
            drop(opened);
            remove_destination_entry(parent, name);
            return Err(err.into());
        }
    };
    if FileType::from_raw_mode(stat.st_mode).is_file()
        && stat.st_dev == expected_dev
        && stat.st_ino == expected_ino
    {
        Ok(())
    } else {
        drop(opened);
        remove_destination_entry(parent, name);
        Err(OpenError::NotRegular)
    }
}

/// Remove a receive directory tree below `root` without following symlinks.
/// Missing directories are treated as already removed.
pub fn remove_receive_dir_all(root: &Path, relative_path: &str) -> Result<(), OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_receive_parent(root, &parents)?;
    let dir = match openat(
        &parent,
        last,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(err) if err == Errno::NOENT => return Ok(()),
        Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => {
            return Err(OpenError::Symlink);
        }
        Err(err) => return Err(err.into()),
    };
    remove_dir_contents(&dir)?;
    drop(dir);
    match unlinkat(&parent, last, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn remove_dir_contents(dir: &OwnedFd) -> Result<(), OpenError> {
    let mut entries = rustix::fs::Dir::read_from(dir)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        let name_bytes = name.to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let child = match openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(child) => Some(child),
            Err(err) if err == Errno::NOENT => continue,
            Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => None,
            Err(err) => return Err(err.into()),
        };
        if let Some(child_fd) = child {
            remove_dir_contents(&child_fd)?;
            drop(child_fd);
            match unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(err) => return Err(err.into()),
            }
        } else {
            match unlinkat(dir, name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

/// Remove a receive file without following symlinks. Missing files are
/// treated as already removed.
pub fn remove_receive_file(root: &Path, relative_path: &str) -> Result<(), OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let mut dir = open_receive_root(root)?;
    for component in &parents {
        dir = openat(
            &dir,
            *component,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
    }
    match unlinkat(&dir, last, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn open_child_dir_no_follow<P: AsFd + ?Sized>(
    parent: &P,
    name: &str,
    create: bool,
) -> Result<OwnedFd, OpenError> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(err) if err == Errno::NOENT && create => {
            match mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
                Ok(()) => {}
                Err(exists) if exists == Errno::EXIST => {}
                Err(other) => return Err(other.into()),
            }
            match openat(parent, name, flags, Mode::empty()) {
                Ok(fd) => Ok(fd),
                Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => Err(OpenError::Symlink),
                Err(err) => Err(err.into()),
            }
        }
        Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => Err(OpenError::Symlink),
        Err(err) => Err(err.into()),
    }
}

fn walk_dir_path(path: &Path, create: bool) -> Result<File, OpenError> {
    let mut dir = if path.is_absolute() {
        open(
            Path::new("/"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?
    } else {
        open(
            Path::new("."),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?
    };
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Prefix(_) => {
                return Err(OpenError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "path prefix is not supported on Unix",
                )));
            }
            Component::ParentDir => return Err(OpenError::Path(PathError::DotDot)),
            Component::Normal(name) => {
                let name = name.to_str().ok_or_else(|| {
                    OpenError::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path component is not valid UTF-8",
                    ))
                })?;
                dir = open_child_dir_no_follow(&dir, name, create)?;
            }
        }
    }
    Ok(File::from(dir))
}

/// Open an existing directory path with `O_DIRECTORY | O_NOFOLLOW` at every
/// component, rejecting symlinks and non-directories.
pub fn open_dir_no_follow(path: &Path) -> Result<File, OpenError> {
    walk_dir_path(path, false)
}

/// Ensure a directory path exists, creating missing components with mode
/// `0700` and opening every component with `O_DIRECTORY | O_NOFOLLOW`.
pub fn ensure_dir_all_no_follow(path: &Path) -> Result<File, OpenError> {
    walk_dir_path(path, true)
}

fn open_relative_parent_from_root(
    root: &File,
    parents: &[&str],
    create: bool,
) -> Result<OwnedFd, OpenError> {
    let mut dir = openat(
        root,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for component in parents {
        dir = open_child_dir_no_follow(&dir, component, create)?;
    }
    Ok(dir)
}

/// Create a directory exclusively below an already-open root, walking each
/// parent with `O_NOFOLLOW`. Returns `AlreadyExists` when the final component
/// exists.
pub fn create_dir_exclusive_in_root(root: &File, relative_path: &str) -> Result<File, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_relative_parent_from_root(root, &parents, true)?;
    match mkdirat(&parent, last, Mode::from_raw_mode(0o700)) {
        Ok(()) => {}
        Err(err) if err == Errno::EXIST => {
            return Err(OpenError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination directory already exists",
            )));
        }
        Err(err) => return Err(err.into()),
    }
    let dir = match openat(
        &parent,
        last,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => {
            return Err(OpenError::Symlink);
        }
        Err(err) => return Err(err.into()),
    };
    Ok(File::from(dir))
}

/// Create a regular file exclusively below an already-open root, walking all
/// parents with `O_NOFOLLOW` and opening the final component with
/// `O_CREAT | O_EXCL | O_NOFOLLOW`.
pub fn create_file_exclusive_in_root(root: &File, relative_path: &str) -> Result<File, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_relative_parent_from_root(root, &parents, false)?;
    let fd = openat(
        &parent,
        last,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    Ok(File::from(fd))
}

/// Open an existing directory below an already-open root with no-follow
/// traversal at every component.
pub fn open_relative_dir_from_root(root: &File, relative_path: &str) -> Result<File, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_relative_parent_from_root(root, &parents, false)?;
    let dir = match openat(
        &parent,
        last,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => {
            return Err(OpenError::Symlink);
        }
        Err(err) => return Err(err.into()),
    };
    Ok(File::from(dir))
}

/// Open an existing regular file below an already-open root with no-follow
/// traversal, non-blocking open, and an `fstat` check on the returned handle.
pub fn open_relative_regular_from_root(
    root: &File,
    relative_path: &str,
) -> Result<SafeFile, OpenError> {
    let (last, parents) = split_receive_path(relative_path)?;
    let parent = open_relative_parent_from_root(root, &parents, false)?;
    let fd = match openat(
        &parent,
        last,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) if err == Errno::LOOP || err == Errno::NOTDIR => {
            return Err(OpenError::Symlink);
        }
        Err(err) => return Err(err.into()),
    };
    let stat = fstat(&fd)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(OpenError::NotRegular);
    }
    let len = u64::try_from(stat.st_size).map_err(|_| OpenError::NotRegular)?;
    Ok(SafeFile {
        file: File::from(fd),
        len,
        dev: stat.st_dev,
        ino: stat.st_ino,
    })
}

/// Apply private file metadata before renaming a completed receive file:
/// `0600` (or `0700` when the source was executable) and the source mtime.
pub fn set_file_metadata(file: &File, mtime_unix: i64, executable: bool) -> io::Result<()> {
    let mode = if executable { 0o700 } else { 0o600 };
    fchmod(file, Mode::from_raw_mode(mode)).map_err(io::Error::from)?;
    let modified = Timespec {
        tv_sec: mtime_unix,
        tv_nsec: 0,
    };
    futimens(
        file,
        &Timestamps {
            last_access: modified,
            last_modification: modified,
        },
    )
    .map_err(io::Error::from)
}

/// Apply private directory mode `0700` and the source mtime to a received
/// directory handle.
pub fn set_dir_metadata(dir: &File, mtime_unix: i64) -> io::Result<()> {
    fchmod(dir, Mode::from_raw_mode(0o700)).map_err(io::Error::from)?;
    let modified = Timespec {
        tv_sec: mtime_unix,
        tv_nsec: 0,
    };
    futimens(
        dir,
        &Timestamps {
            last_access: modified,
            last_modification: modified,
        },
    )
    .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::mkfifoat;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::time::{Duration, Instant};

    #[test]
    fn open_regular_readonly_rejects_fifo_without_blocking() {
        let temp = tempfile::tempdir().expect("tempdir");
        let fifo = temp.path().join("pipe");
        let root = open(
            temp.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open root");
        mkfifoat(&root, "pipe", Mode::from_raw_mode(0o600)).expect("mkfifo");
        let started = Instant::now();
        let err = open_regular_readonly(&fifo).expect_err("fifo rejected");
        assert!(matches!(err, OpenError::NotRegular));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "opening a FIFO must not block"
        );
    }

    #[test]
    fn open_regular_readonly_rejects_symlink_and_reads_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("target.txt");
        let link = temp.path().join("link.txt");
        fs::write(&target, b"hello").expect("write target");
        symlink(&target, &link).expect("symlink");
        assert!(matches!(
            open_regular_readonly(&link).expect_err("symlink rejected"),
            OpenError::Io(_)
        ));
        let opened = open_regular_readonly(&target).expect("regular file");
        assert_eq!(opened.len, 5);
        assert_eq!(opened.file.metadata().expect("metadata").len(), 5);
        let mut guard = TraversalGuard::new();
        assert!(guard.visit(opened.dev, opened.ino));
    }

    #[test]
    fn traversal_guard_rejects_repeated_dev_ino() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = File::open(temp.path()).expect("open dir");
        let mut guard = TraversalGuard::new();
        assert!(guard.visit_fd(&dir).expect("first visit"));
        assert!(!guard.visit_fd(&dir).expect("repeat visit"));
        assert!(guard.visit(1, 999));
    }

    #[test]
    fn rename_between_rejects_existing_destination_and_symlink_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("cache");
        fs::create_dir(&root).expect("root");
        let mut part = create_receive_file(&root, "partials/file.part").expect("part");
        use std::io::Write as _;
        part.write_all(b"payload").expect("write");
        drop(part);
        rename_between(&root, "partials/file.part", &root, "final/file.bin").expect("rename");
        assert_eq!(
            fs::read(root.join("final/file.bin")).expect("read"),
            b"payload"
        );

        let mut second = create_receive_file(&root, "partials/second.part").expect("second");
        second.write_all(b"new").expect("write second");
        drop(second);
        assert!(rename_between(&root, "partials/second.part", &root, "final/file.bin").is_err());
        assert_eq!(
            fs::read(root.join("final/file.bin")).expect("kept"),
            b"payload"
        );

        symlink(root.join("final/file.bin"), root.join("partials/link.part")).expect("symlink");
        assert!(rename_between(&root, "partials/link.part", &root, "final/link.bin").is_err());
        assert!(!root.join("final/link.bin").exists());

        let mut third = create_receive_file(&root, "partials/third.part").expect("third");
        third.write_all(b"third").expect("write third");
        drop(third);
        assert!(rename_between(&root, "partials/third.part", &root, "final/third.bin").is_ok());
        assert_eq!(
            fs::read(root.join("final/third.bin")).expect("read"),
            b"third"
        );
    }

    #[test]
    fn open_receive_part_resumes_and_rejects_oversized_prefix() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("cache");
        fs::create_dir(&root).expect("root");
        let (mut part, len) = open_receive_part(&root, "partials/file.part", 10).expect("new");
        assert_eq!(len, 0);
        use std::io::Write as _;
        part.write_all(b"12345").expect("write");
        drop(part);
        let (part, len) = open_receive_part(&root, "partials/file.part", 10).expect("resume");
        assert_eq!(len, 5);
        drop(part);
        assert!(open_receive_part(&root, "partials/file.part", 4).is_err());
    }

    #[test]
    fn receive_directory_and_remove_helpers_apply_private_metadata() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("cache");
        fs::create_dir(&root).expect("root");
        let dir = open_or_create_receive_dir(&root, "folder/sub").expect("dir");
        set_dir_metadata(&dir, 456).expect("dir metadata");
        let metadata = dir.metadata().expect("meta");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            metadata
                .modified()
                .expect("mtime")
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_secs(),
            456
        );
        let file = create_receive_file(&root, "folder/sub/file.bin").expect("file");
        drop(file);
        remove_receive_file(&root, "folder/sub/file.bin").expect("remove");
        assert!(!root.join("folder/sub/file.bin").exists());
        remove_receive_file(&root, "folder/sub/file.bin").expect("idempotent remove");
    }

    #[test]
    fn receive_root_accepts_dot_directory() {
        assert!(open_receive_root(Path::new(".")).is_ok());
    }

    #[test]
    fn set_file_metadata_applies_private_mode_and_mtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("cache");
        fs::create_dir(&root).expect("root");
        let file = create_receive_file(&root, "file.bin").expect("file");
        set_file_metadata(&file, 123, false).expect("metadata");
        let metadata = file.metadata().expect("meta");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            metadata
                .modified()
                .expect("mtime")
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_secs(),
            123
        );
    }

    #[test]
    fn create_receive_file_creates_private_tree_and_rejects_escape() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("cache");
        fs::create_dir(&root).expect("root");
        let mut file =
            create_receive_file(&root, "folder/sub/file.bin").expect("create receive file");
        use std::io::Write as _;
        file.write_all(b"data").expect("write");
        drop(file);
        let nested = root.join("folder").join("sub").join("file.bin");
        assert_eq!(fs::read(&nested).expect("read"), b"data");
        assert_eq!(
            fs::metadata(&nested).expect("meta").permissions().mode() & 0o777,
            0o600
        );
        let folder_meta = fs::metadata(root.join("folder")).expect("folder meta");
        assert_eq!(folder_meta.permissions().mode() & 0o777, 0o700);

        assert!(matches!(
            create_receive_file(&root, "folder/sub/file.bin").expect_err("exclusive"),
            OpenError::Io(_)
        ));
        assert!(matches!(
            create_receive_file(&root, "../outside").expect_err("traversal"),
            OpenError::Path(PathError::DotDot)
        ));

        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        symlink(&outside, root.join("escape")).expect("escape link");
        assert!(create_receive_file(&root, "escape/file.bin").is_err());
        assert!(!outside.join("file.bin").exists());
    }
}
