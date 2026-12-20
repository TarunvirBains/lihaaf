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

    /// The directory's path, as the caller spelled it (for messages and
    /// subprocess arguments).
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Create the directory `name` in this directory and open it. The
    /// creation is exclusive: an entry already at `name` — a directory, a
    /// file, or a symbolic link — is an error, never reused.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] when `name` exists; the I/O error
    /// otherwise.
    pub(crate) fn create_dir_new(&self, name: &OsStr) -> io::Result<ManagedDir> {
        check_name(name)?;
        let path = self.path.join(name);
        #[cfg(unix)]
        {
            let fd = unix::create_dir_new(&self.fd, name, &path)?;
            Ok(ManagedDir { path, fd })
        }
        #[cfg(not(unix))]
        {
            portable::create_dir_new(&path)?;
            Ok(ManagedDir { path })
        }
    }

    /// Create a new directory named `prefix` followed by random hex digits
    /// and open it; returns its name and the directory.
    ///
    /// # Errors
    ///
    /// The I/O error of the creation, or [`io::ErrorKind::AlreadyExists`]
    /// when every random name tried was taken.
    pub(crate) fn create_unique_dir(&self, prefix: &str) -> io::Result<(OsString, ManagedDir)> {
        for _ in 0..TEMP_ATTEMPTS {
            let random = temp_name();
            let suffix = random.to_string_lossy();
            let name = OsString::from(format!(
                "{prefix}{}",
                suffix.trim_start_matches(TEMP_PREFIX)
            ));
            match self.create_dir_new(&name) {
                Ok(dir) => return Ok((name, dir)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(no_temp_name())
    }

    /// Remove the entry `name` from this directory, whatever it is. A
    /// directory is removed with its contents, entry by entry relative to
    /// its own open handle; a symbolic link is removed as a link, and
    /// nothing it points at is touched — also when the link sits inside a
    /// directory being removed. A missing entry is not an error.
    ///
    /// # Errors
    ///
    /// The first I/O error; entries removed before it stay removed.
    pub(crate) fn remove(&self, name: &OsStr) -> io::Result<()> {
        check_name(name)?;
        #[cfg(unix)]
        {
            unix::remove(&self.fd, name)
        }
        #[cfg(not(unix))]
        {
            portable::remove(&self.path.join(name))
        }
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

/// The error for an entry at `path` that lihaaf expects to be a directory
/// it manages but is a symbolic link or another kind of file.
fn not_a_directory(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotADirectory,
        format!(
            "`{}` is not a directory (it is a symbolic link or a file); lihaaf does not follow \
             links inside the directories it manages. Remove it and run again",
            path.display()
        ),
    )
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

    /// Permissions of a new directory before the umask: what
    /// `std::fs::create_dir` uses.
    const DIR_MODE: Mode = Mode::RWXU.union(Mode::RWXG).union(Mode::RWXO);

    /// Flags that open an existing directory entry only when it is a real
    /// directory: `NOFOLLOW` refuses a symbolic link at the name and
    /// `DIRECTORY` refuses anything else.
    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
        Ok(rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    }

    /// Open the directory `name` in `dir` without following a link;
    /// `path` names it in the error for anything other than a directory.
    fn open_dir(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<OwnedFd> {
        rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty()).map_err(|errno| match errno {
            // `ELOOP` for a symbolic link (`EMLINK` on FreeBSD), `ENOTDIR`
            // for any other non-directory.
            Errno::LOOP | Errno::MLINK | Errno::NOTDIR => super::not_a_directory(path),
            other => other.into(),
        })
    }

    pub(super) fn create_dir_new(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<OwnedFd> {
        rustix::fs::mkdirat(dir, name, DIR_MODE)?;
        open_dir(dir, name, path)
    }

    /// The names in `dir`, without `.` and `..`.
    fn child_names(dir: &OwnedFd) -> io::Result<Vec<OsString>> {
        use std::os::unix::ffi::OsStrExt;

        let mut names = Vec::new();
        let mut stream = rustix::fs::Dir::read_from(dir)?;
        while let Some(entry) = stream.read() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_os_string());
            }
        }
        Ok(names)
    }

    pub(super) fn remove(dir: &OwnedFd, name: &OsStr) -> io::Result<()> {
        let kind = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => rustix::fs::FileType::from_raw_mode(stat.st_mode),
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // Each step below acts on the entry's current state without
        // following it, so an entry swapped for another kind between the
        // stat and the step fails that step instead of redirecting it.
        let flags = if kind == rustix::fs::FileType::Directory {
            let child = match rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty()) {
                Ok(child) => child,
                Err(Errno::NOENT) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            for entry in child_names(&child)? {
                remove(&child, &entry)?;
            }
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        match rustix::fs::unlinkat(dir, name, flags) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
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

    pub(super) fn create_dir_new(path: &Path) -> io::Result<()> {
        std::fs::create_dir(path)?;
        let file_type = std::fs::symlink_metadata(path)?.file_type();
        if file_type.is_dir() && !file_type.is_symlink() {
            Ok(())
        } else {
            Err(super::not_a_directory(path))
        }
    }

    pub(super) fn remove(path: &Path) -> io::Result<()> {
        let file_type = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let removed = if file_type.is_dir() && !file_type.is_symlink() {
            // The standard library's recursive removal does not follow
            // links inside the tree.
            std::fs::remove_dir_all(path)
        } else if file_type.is_symlink() {
            // Windows removes a link to a directory as a directory; the
            // second attempt reports the error when neither applies.
            std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
        } else {
            std::fs::remove_file(path)
        };
        match removed {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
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

    /// Exclusive creation never reuses an existing entry, including a
    /// symbolic link planted where lihaaf will create its directory.
    #[test]
    fn created_directories_are_new() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        let child = dir.create_dir_new(OsStr::new("child")).unwrap();
        assert_eq!(child.path(), tmp.path().join("child"));
        assert_eq!(
            dir.create_dir_new(OsStr::new("child")).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), tmp.path().join("planted")).unwrap();
            assert_eq!(
                dir.create_dir_new(OsStr::new("planted"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
        }
        let (name, unique) = dir.create_unique_dir("prefix-").unwrap();
        assert!(name.to_string_lossy().starts_with("prefix-"), "{name:?}");
        assert_eq!(unique.path(), tmp.path().join(&name));
    }

    /// Removal deletes the tree but never what a link inside it, or the
    /// link at the name itself, points at.
    #[cfg(unix)]
    #[test]
    fn removal_does_not_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("sentinel"), b"precious").unwrap();
        let tree = tmp.path().join("tree/nested");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("file"), b"bytes").unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("top-link")).unwrap();

        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        dir.remove(OsStr::new("tree")).unwrap();
        dir.remove(OsStr::new("top-link")).unwrap();
        dir.remove(OsStr::new("absent")).unwrap();

        assert!(!tmp.path().join("tree").exists());
        assert!(tmp.path().join("top-link").symlink_metadata().is_err());
        assert_eq!(
            std::fs::read(outside.path().join("sentinel")).unwrap(),
            b"precious"
        );
    }

    /// The handle keeps naming the directory that was opened: replacing a
    /// path component afterwards cannot redirect a removal.
    #[cfg(unix)]
    #[test]
    fn operations_stay_in_the_opened_directory_when_its_path_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("victim")).unwrap();
        std::fs::write(outside.path().join("victim/sentinel"), b"precious").unwrap();
        let managed = tmp.path().join("managed");
        std::fs::create_dir(&managed).unwrap();
        std::fs::create_dir(managed.join("victim")).unwrap();

        let dir = ManagedDir::open_root(&managed).unwrap();
        std::fs::rename(&managed, tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &managed).unwrap();
        dir.remove(OsStr::new("victim")).unwrap();

        assert!(!tmp.path().join("moved/victim").exists());
        assert_eq!(
            std::fs::read(outside.path().join("victim/sentinel")).unwrap(),
            b"precious"
        );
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
