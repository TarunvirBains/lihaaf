//! Filesystem operations on the directories lihaaf manages.
//!
//! lihaaf writes, replaces, and removes files only inside trees it owns:
//! the `lihaaf`-named directories under the target directory Cargo
//! reports, the snapshots beside a configured fixture, and compat mode's
//! staged overlay. Each tree is reached from a **root** the caller chose
//! explicitly (the target directory, a fixture directory, a
//! `--compat-root`). Symbolic links on the way to that root are part of
//! the caller's choice and are resolved once, when the root is opened.
//! Beneath the root nothing is followed:
//!
//! - a file is written through an exclusively created, randomly named
//!   temporary file in the destination's directory and renamed into
//!   place, so a file, symbolic link, or hard link that already sits at a
//!   predictable name is never opened for writing or truncated, and a
//!   reader sees either the old bytes or the new ones;
//! - a directory lihaaf manages is opened, created, and removed by name
//!   relative to its parent's open handle, and anything other than a real
//!   directory where lihaaf expects one (a symbolic link, a file) is
//!   refused rather than followed, so a link planted or swapped in during
//!   a run cannot redirect a write or a recursive removal outside the
//!   tree.
//!
//! On Unix these guarantees come from directory handles (`openat` and the
//! other `*at` calls, through `rustix`): every operation acts on the
//! directory that was opened, even if a path component is replaced
//! afterwards. Elsewhere the same checks run on paths, so a link swapped
//! in between a check and the operation that follows it is not detected.
//!
//! Paths handed to subprocesses (Cargo's `--target-dir`, rustc's `-o`) are
//! checked the same way before the subprocess starts, but the subprocess
//! itself opens them by path: lihaaf trusts the compilers and build
//! scripts it runs, and does not sandbox them.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

/// How many unused temporary names [`ManagedDir::write_file_atomic`] tries
/// before giving up. Names are random, so a collision means another
/// process is creating files with lihaaf's naming scheme in the same
/// directory; a handful of retries tells that apart from bad luck.
const TEMP_ATTEMPTS: usize = 16;

/// The prefix of every temporary file lihaaf creates. It starts with a dot
/// and has no extension, so fixture discovery (which reads `.rs` and
/// `.stderr` entries) never mistakes a leftover temporary for a fixture
/// or a snapshot.
const TEMP_PREFIX: &str = ".lihaaf-tmp-";

/// A directory lihaaf operates in.
///
/// On Unix it holds an open handle, and every operation below names its
/// target relative to that handle. Elsewhere it holds the path.
pub(crate) struct ManagedDir {
    /// The directory's path, in the spelling the caller used. Messages and
    /// subprocess arguments name the directory by it.
    path: PathBuf,
    /// The open directory.
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

impl std::fmt::Debug for ManagedDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedDir")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ManagedDir {
    /// Open `path`, a root the caller selected explicitly. Symbolic links
    /// in `path` are followed: they are part of the caller's choice.
    ///
    /// # Errors
    ///
    /// The I/O error when `path` does not name an existing directory.
    pub(crate) fn open_root(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            #[cfg(unix)]
            fd: unix::open_root(path)?,
        })
    }

    /// Replace the file `name` in this directory with `contents`,
    /// atomically: the bytes go to a new temporary file (created
    /// exclusively, so nothing already there is opened), are synced, and
    /// the temporary is renamed onto `name`. A symbolic link or hard link
    /// at `name` is replaced as a directory entry; its target, or the
    /// file's other links, keep their bytes.
    ///
    /// # Errors
    ///
    /// The I/O error of the step that failed; `name` keeps its previous
    /// contents and the temporary file is removed. `name` must be a single
    /// path component, and a directory at `name` is never replaced.
    pub(crate) fn write_file_atomic(&self, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        check_name(name)?;
        #[cfg(unix)]
        {
            unix::write_file_atomic(&self.fd, name, contents)
        }
        #[cfg(not(unix))]
        {
            portable::write_file_atomic(&self.path, name, contents)
        }
    }
}

/// Require `name` to be one normal path component: not empty, not `.` or
/// `..`, and free of separators (and, on Windows, of a drive prefix).
fn check_name(name: &OsStr) -> io::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(only)), None) if only == name => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "`{}` is not a single file name inside the directory",
                Path::new(name).display()
            ),
        )),
    }
}

/// A fresh temporary file name: [`TEMP_PREFIX`] and 16 random hex digits.
///
/// The digits come from the standard library's randomly keyed hasher over
/// a process-wide counter, the process id, and the time, so the name is
/// unpredictable to other processes. Exclusive creation, not the
/// randomness, is what makes the file safe to write: an existing entry
/// with the name is never opened.
fn temp_name() -> OsString {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::hash::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_u32(std::process::id());
    if let Ok(since_epoch) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        hasher.write_u128(since_epoch.as_nanos());
    }
    OsString::from(format!("{TEMP_PREFIX}{:016x}", hasher.finish()))
}

/// Write `contents` to `file` and flush it to the device, so the rename
/// that publishes the file never exposes a partly written one after a
/// crash.
fn write_and_sync(mut file: File, contents: &[u8]) -> io::Result<()> {
    file.write_all(contents)?;
    file.sync_all()
}

/// The error for running out of temporary names.
fn no_temp_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{TEMP_ATTEMPTS} random temporary file names were all taken"),
    )
}

#[cfg(unix)]
mod unix {
    //! The handle-based implementation.

    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::path::Path;

    use rustix::fs::{AtFlags, Mode, OFlags};
    use rustix::io::Errno;

    /// Permissions of a new file before the umask: what `File::create`
    /// uses.
    const FILE_MODE: Mode = Mode::RUSR
        .union(Mode::WUSR)
        .union(Mode::RGRP)
        .union(Mode::WGRP)
        .union(Mode::ROTH)
        .union(Mode::WOTH);

    pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
        Ok(rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    }

    /// Create a new temporary file in `dir`: exclusively, without
    /// following a symbolic link at the name.
    fn create_temp(dir: &OwnedFd) -> io::Result<(OsString, File)> {
        for _ in 0..super::TEMP_ATTEMPTS {
            let name = super::temp_name();
            match rustix::fs::openat(
                dir,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                FILE_MODE,
            ) {
                Ok(fd) => return Ok((name, File::from(fd))),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(super::no_temp_name())
    }

    pub(super) fn write_file_atomic(
        dir: &OwnedFd,
        name: &OsStr,
        contents: &[u8],
    ) -> io::Result<()> {
        let (temp, file) = create_temp(dir)?;
        let published = super::write_and_sync(file, contents)
            .and_then(|()| Ok(rustix::fs::renameat(dir, &temp, dir, name)?));
        if published.is_err() {
            // The step that failed is the error to report. A temporary
            // that cannot be removed as well is hidden and has no
            // extension, so fixture discovery ignores it.
            let _cleanup: rustix::io::Result<()> =
                rustix::fs::unlinkat(dir, &temp, AtFlags::empty());
        }
        published
    }
}

#[cfg(not(unix))]
mod portable {
    //! The path-based implementation for platforms without `*at` calls.

    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io;
    use std::path::Path;

    fn create_temp(dir: &Path) -> io::Result<(OsString, File)> {
        for _ in 0..super::TEMP_ATTEMPTS {
            let name = super::temp_name();
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(&name))
            {
                Ok(file) => return Ok((name, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(super::no_temp_name())
    }

    pub(super) fn write_file_atomic(dir: &Path, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        let (temp, file) = create_temp(dir)?;
        let temp = dir.join(temp);
        let published = super::write_and_sync(file, contents)
            .and_then(|()| std::fs::rename(&temp, dir.join(name)));
        if published.is_err() {
            // See the Unix implementation: the failed step is the error.
            let _cleanup: io::Result<()> = std::fs::remove_file(&temp);
        }
        published
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries of `dir` whose names start with [`TEMP_PREFIX`].
    fn temporaries(dir: &Path) -> Vec<OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with(TEMP_PREFIX))
            .collect()
    }

    #[test]
    fn names_must_be_one_component() {
        for bad in ["", ".", "..", "a/b", "/abs"] {
            assert!(check_name(OsStr::new(bad)).is_err(), "{bad:?}");
        }
        for good in ["a", "a.rs", ".hidden", "..."] {
            assert!(check_name(OsStr::new(good)).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn temporary_names_are_hidden_extensionless_and_distinct() {
        let names: std::collections::BTreeSet<OsString> = (0..64).map(|_| temp_name()).collect();
        assert_eq!(names.len(), 64);
        for name in &names {
            let path = Path::new(name);
            assert!(name.to_string_lossy().starts_with(TEMP_PREFIX));
            assert_eq!(path.extension(), None, "{name:?}");
        }
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temporary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        dir.write_file_atomic(OsStr::new("out"), b"first").unwrap();
        dir.write_file_atomic(OsStr::new("out"), b"second").unwrap();
        assert_eq!(std::fs::read(tmp.path().join("out")).unwrap(), b"second");
        assert!(temporaries(tmp.path()).is_empty());
    }

    /// A directory at the destination stays, and the temporary is gone.
    #[test]
    fn atomic_write_never_replaces_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("out")).unwrap();
        std::fs::write(tmp.path().join("out/keep"), b"kept").unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        dir.write_file_atomic(OsStr::new("out"), b"bytes")
            .unwrap_err();
        assert_eq!(std::fs::read(tmp.path().join("out/keep")).unwrap(), b"kept");
        assert!(temporaries(tmp.path()).is_empty());
    }

    #[test]
    fn atomic_write_rejects_names_with_separators() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        let error = dir
            .write_file_atomic(OsStr::new("../escape"), b"bytes")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!tmp.path().parent().unwrap().join("escape").exists());
    }
}
