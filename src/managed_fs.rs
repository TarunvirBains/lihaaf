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

/// A file's identity: its device and inode numbers. Two paths with one
/// identity name the same file; a path whose identity changed was
/// replaced. Only Unix reports identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    device: u64,
    inode: u64,
}

/// What a directory entry is, read without following a symbolic link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// A regular file.
    File,
    /// A real directory.
    Directory,
    /// A symbolic link (on Windows, also a junction).
    Symlink,
    /// A FIFO, socket, or device.
    Other,
}

/// Where an existing file or directory is: its canonical path and, where
/// the platform reports identities, the identity of the entry and of every
/// directory above it. A check can then tell whether it lies inside a
/// directory however either is spelled: through a symbolic link, with
/// `..`, or — on a filesystem that folds letter case — in another case,
/// which a comparison of paths alone would miss.
#[derive(Debug, Clone)]
pub(crate) struct Located {
    canonical: PathBuf,
    is_dir: bool,
    /// The entry's identity, then each enclosing directory's up to the
    /// root; empty where the platform reports none.
    chain: Vec<FileIdentity>,
}

impl Located {
    /// What `path` names, symbolic links followed (it is a path the
    /// caller chose); `Ok(None)` when nothing is there: the path, or a
    /// directory on the way to it, does not exist, or a file stands where
    /// a directory would.
    ///
    /// # Errors
    ///
    /// Any other error of resolving `path` or reading an identity on it (a
    /// directory lihaaf may not search, say): lihaaf cannot tell what is
    /// there.
    pub(crate) fn find(path: &Path) -> io::Result<Option<Self>> {
        let absent = |error: &io::Error| {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        };
        let canonical = match std::fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) if absent(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = match std::fs::metadata(&canonical) {
            Ok(metadata) => metadata,
            Err(error) if absent(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        let chain = {
            use std::os::unix::fs::MetadataExt;

            let identity = |metadata: &std::fs::Metadata| FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            };
            let mut chain = vec![identity(&metadata)];
            for ancestor in canonical.ancestors().skip(1) {
                chain.push(identity(&std::fs::metadata(ancestor)?));
            }
            chain
        };
        #[cfg(not(unix))]
        let chain = Vec::new();
        Ok(Some(Self {
            is_dir: metadata.is_dir(),
            canonical,
            chain,
        }))
    }

    /// The canonical path.
    pub(crate) fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// Whether the entry is a directory.
    pub(crate) fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// The entry's own identity (`None` where the platform reports none).
    pub(crate) fn identity(&self) -> Option<FileIdentity> {
        self.chain.first().copied()
    }

    /// Whether the entry is the one whose identity is `identity`, or lies
    /// inside that directory.
    pub(crate) fn is_within(&self, identity: FileIdentity) -> bool {
        self.chain.contains(&identity)
    }

    /// A location with the given canonical path and identity chain, for
    /// tests of checks that compare them.
    #[cfg(test)]
    pub(crate) fn for_tests(canonical: PathBuf, chain: Vec<FileIdentity>) -> Self {
        Self {
            canonical,
            is_dir: true,
            chain,
        }
    }
}

#[cfg(test)]
impl FileIdentity {
    /// An identity no file has, for tests of checks that compare them.
    pub(crate) fn for_tests(inode: u64) -> Self {
        Self {
            device: u64::MAX,
            inode,
        }
    }
}

/// A file opened for reading after checking that it is a regular file: a
/// symbolic link at its last path component is refused rather than
/// followed (on Unix; elsewhere the check precedes the open), as is a FIFO
/// or a device. Placing it (see [`ManagedDir::place_file`]) links or copies
/// this opened file, not whatever its path names later.
pub(crate) struct SourceFile {
    path: PathBuf,
    file: File,
    identity: Option<FileIdentity>,
}

impl SourceFile {
    /// Open `path` (symbolic links in its directories are followed: the
    /// caller chose it) for reading.
    ///
    /// # Errors
    ///
    /// An error naming `path` when it is not a regular file; the I/O
    /// error of the open otherwise.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let file = unix::open_regular(path)?;
            let identity = Some(unix::identity_of(&file)?);
            Ok(Self {
                path: path.to_path_buf(),
                file,
                identity,
            })
        }
        #[cfg(not(unix))]
        {
            if portable::entry_kind(path)? != Some(EntryKind::File) {
                return Err(not_a_regular_file(path));
            }
            Ok(Self {
                path: path.to_path_buf(),
                file: File::open(path)?,
                identity: None,
            })
        }
    }

    /// Open `path` for reading, following symbolic links all the way —
    /// for an input the adopter owns (a lockfile) — but still requiring a
    /// regular file at the end and never waiting on a FIFO.
    ///
    /// # Errors
    ///
    /// An error naming `path` when it does not resolve to a regular file;
    /// the I/O error of the open otherwise.
    pub(crate) fn open_following(path: &Path) -> io::Result<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(not_a_regular_file(path));
        }
        #[cfg(unix)]
        let identity = Some(unix::identity_of(&file)?);
        #[cfg(not(unix))]
        let identity = None;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            identity,
        })
    }

    /// The opened file's identity (`None` where the platform reports
    /// none).
    pub(crate) fn identity(&self) -> Option<FileIdentity> {
        self.identity
    }

    /// The opened file's metadata.
    ///
    /// # Errors
    ///
    /// The I/O error of `fstat`.
    pub(crate) fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.file.metadata()
    }

    /// All bytes of the opened file, read from its start.
    ///
    /// # Errors
    ///
    /// The I/O error of the read.
    pub(crate) fn read_all(&self) -> io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};

        let mut reader = &self.file;
        reader.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// A source whose open handle cannot be read (opened for writing
    /// only), to exercise a copy that fails part-way.
    #[cfg(test)]
    pub(crate) fn unreadable_for_tests(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            file: std::fs::OpenOptions::new().write(true).open(path)?,
            identity: None,
        })
    }
}

/// How [`ManagedDir::place_file`] placed a file.
#[derive(Debug)]
pub(crate) enum Placement {
    /// As a hard link to the source file.
    Linked,
    /// As a copy, because the filesystem could not link it there.
    Copied {
        /// Why the hard link failed.
        link_error: io::Error,
    },
}

/// Why [`ManagedDir::place_file`] did not place a file.
#[derive(Debug)]
pub(crate) enum PlaceError {
    /// The name is taken (on a case-insensitive filesystem, possibly by a
    /// name that differs only in case). The entry there is never replaced.
    Taken,
    /// Linking failed for a reason a copy cannot fix, the linked file is
    /// not the source file (it was replaced meanwhile), or the copy
    /// failed. Nothing is left at the name.
    Io(io::Error),
}

/// True when a hard-link failure means the filesystem cannot link the
/// file at the destination at all — the files are on different devices,
/// the filesystem has no hard links, or the source reached the link-count
/// limit — so a copy is the right fallback.
pub(crate) fn link_unsupported(error: &io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        // `EPERM` is how Linux reports a filesystem without hard-link
        // support; a missing permission is `EACCES`, which a copy would
        // hit too.
        return [
            libc::EXDEV,
            libc::EPERM,
            libc::EMLINK,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
        ]
        .contains(&code);
    }
    matches!(
        error.kind(),
        io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported | io::ErrorKind::TooManyLinks
    )
}

/// An exclusive advisory lock on a directory, released when dropped. See
/// [`ManagedDir::lock`].
pub(crate) struct DirLock {
    /// The open file description the lock belongs to.
    #[cfg(unix)]
    _held: std::os::fd::OwnedFd,
}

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
    /// The opened directory's identity, when the platform reports one.
    identity: Option<FileIdentity>,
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
        #[cfg(unix)]
        {
            let fd = unix::open_root(path)?;
            Ok(Self {
                path: path.to_path_buf(),
                identity: Some(unix::identity(&fd)?),
                fd,
            })
        }
        #[cfg(not(unix))]
        {
            portable::require_directory(path)?;
            Ok(Self {
                path: path.to_path_buf(),
                identity: None,
            })
        }
    }

    /// Open `path` like [`Self::open_root`], requiring it to still be the
    /// directory whose identity was recorded as `expected` (for a
    /// directory lihaaf found earlier in the run). `None` checks nothing.
    ///
    /// # Errors
    ///
    /// The I/O error of the open, or an error naming `path` when it now
    /// names another directory: something replaced it, or one of its
    /// ancestors, during the run.
    pub(crate) fn open_expected(path: &Path, expected: Option<FileIdentity>) -> io::Result<Self> {
        let dir = Self::open_root(path)?;
        match expected {
            Some(identity) if dir.identity != Some(identity) => Err(io::Error::other(format!(
                "`{}` is no longer the directory lihaaf found there when the run started; \
                 something replaced it during the run",
                path.display()
            ))),
            _ => Ok(dir),
        }
    }

    /// The opened directory's identity (`None` where the platform reports
    /// none).
    pub(crate) fn identity(&self) -> Option<FileIdentity> {
        self.identity
    }

    /// The directory's canonical path, checked (where the platform reports
    /// identities) to still name the opened directory.
    ///
    /// # Errors
    ///
    /// The I/O error of resolving the path, or an error naming it when it
    /// now names another directory.
    pub(crate) fn canonical_path(&self) -> io::Result<PathBuf> {
        let canonical = std::fs::canonicalize(&self.path)?;
        Self::open_expected(&canonical, self.identity)?;
        Ok(canonical)
    }

    /// Open the existing directory `name` in this directory without
    /// following a link at its name and without creating anything: `None`
    /// when nothing is at `name`, or something other than a real
    /// directory (a symbolic link, a file) is.
    ///
    /// # Errors
    ///
    /// The I/O error of the lookup or the open.
    pub(crate) fn open_existing_dir(&self, name: &OsStr) -> io::Result<Option<ManagedDir>> {
        check_name(name)?;
        let path = self.path.join(name);
        #[cfg(unix)]
        {
            if unix::entry_kind(&self.fd, name)? != Some(EntryKind::Directory) {
                return Ok(None);
            }
            match unix::open_dir(&self.fd, name, &path) {
                Ok(fd) => Ok(Some(ManagedDir {
                    path,
                    identity: Some(unix::identity(&fd)?),
                    fd,
                })),
                // Gone, or replaced by something other than a directory,
                // since the lookup.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            }
        }
        #[cfg(not(unix))]
        {
            Ok(
                (portable::entry_kind(&path)? == Some(EntryKind::Directory)).then(|| ManagedDir {
                    path,
                    identity: None,
                }),
            )
        }
    }

    /// What the entry `name` is, without following a link; `None` when
    /// it does not exist.
    ///
    /// # Errors
    ///
    /// The I/O error of the lookup.
    pub(crate) fn entry_kind(&self, name: &OsStr) -> io::Result<Option<EntryKind>> {
        check_name(name)?;
        #[cfg(unix)]
        {
            unix::entry_kind(&self.fd, name)
        }
        #[cfg(not(unix))]
        {
            portable::entry_kind(&self.path.join(name))
        }
    }

    /// The size of the regular file `name`, read without following a
    /// link; `None` when nothing exists at `name`.
    ///
    /// # Errors
    ///
    /// An error naming the entry when it is not a regular file (a symbolic
    /// link, a directory, a FIFO); the I/O error of the lookup otherwise.
    pub(crate) fn file_size(&self, name: &OsStr) -> io::Result<Option<u64>> {
        check_name(name)?;
        #[cfg(unix)]
        {
            unix::file_size(&self.fd, name, &self.path.join(name))
        }
        #[cfg(not(unix))]
        {
            portable::file_size(&self.path.join(name))
        }
    }

    /// The bytes of the regular file `name`; `None` when it does not
    /// exist. A symbolic link at `name` is not followed, and a FIFO or
    /// device is refused without waiting for a writer.
    ///
    /// # Errors
    ///
    /// An error naming the entry when it is not a regular file; the I/O
    /// error of the read otherwise.
    pub(crate) fn read_file(&self, name: &OsStr) -> io::Result<Option<Vec<u8>>> {
        check_name(name)?;
        let path = self.path.join(name);
        #[cfg(unix)]
        {
            unix::read_file(&self.fd, name, &path)
        }
        #[cfg(not(unix))]
        {
            portable::read_file(&path)
        }
    }

    /// Create the file `name` with `contents`, only if nothing exists at
    /// `name`: the bytes go to a new temporary file that is then linked
    /// at `name`, which fails rather than replacing an entry that appeared
    /// in the meantime.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] when `name` exists; the I/O error
    /// of the step that failed otherwise. The temporary file is removed
    /// either way.
    pub(crate) fn write_file_new(&self, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        check_name(name)?;
        #[cfg(unix)]
        {
            unix::write_file_new(&self.fd, name, contents)
        }
        #[cfg(not(unix))]
        {
            portable::write_file_new(&self.path, name, contents)
        }
    }

    /// Place `source` at `name` in this directory, never replacing an
    /// entry: as a hard link, verified to be `source`'s very file (a
    /// source replaced between its opening and the link is caught, and the
    /// link removed), or — when [`link_unsupported`] says the filesystem
    /// cannot link it there — as a copy read from `source`'s open handle
    /// into a new file, which is removed again when the copy fails.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Taken`] when `name` exists; [`PlaceError::Io`] for
    /// any other failure, with nothing left at `name`.
    pub(crate) fn place_file(
        &self,
        name: &OsStr,
        source: &SourceFile,
    ) -> Result<Placement, PlaceError> {
        self.place_file_with(name, source, |dir, name, source| {
            dir.hard_link(name, source)
        })
    }

    /// [`Self::place_file`] with the hard-link step supplied, so tests can
    /// make it fail as a filesystem without hard links would.
    pub(crate) fn place_file_with(
        &self,
        name: &OsStr,
        source: &SourceFile,
        hard_link: impl FnOnce(&ManagedDir, &OsStr, &SourceFile) -> io::Result<()>,
    ) -> Result<Placement, PlaceError> {
        check_name(name).map_err(PlaceError::Io)?;
        let link_error = match hard_link(self, name, source) {
            Ok(()) => return self.verify_link(name, source).map(|()| Placement::Linked),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(PlaceError::Taken);
            }
            Err(error) if link_unsupported(&error) => error,
            Err(error) => return Err(PlaceError::Io(error)),
        };
        match self.copy_new(name, source) {
            Ok(()) => Ok(Placement::Copied { link_error }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(PlaceError::Taken),
            Err(error) => Err(PlaceError::Io(error)),
        }
    }

    /// Hard-link `source`'s path at `name` without following a symbolic
    /// link at either end.
    fn hard_link(&self, name: &OsStr, source: &SourceFile) -> io::Result<()> {
        #[cfg(unix)]
        {
            Ok(rustix::fs::linkat(
                rustix::fs::CWD,
                &source.path,
                &self.fd,
                name,
                rustix::fs::AtFlags::empty(),
            )?)
        }
        #[cfg(not(unix))]
        {
            std::fs::hard_link(&source.path, self.path.join(name))
        }
    }

    /// Check that the link at `name` is `source`'s file; remove it when it
    /// is not.
    fn verify_link(&self, name: &OsStr, source: &SourceFile) -> Result<(), PlaceError> {
        let path = self.path.join(name);
        #[cfg(unix)]
        let linked = unix::open_regular_at(&self.fd, name, &path)
            .and_then(|file| unix::identity_of(&file))
            .map(Some);
        #[cfg(not(unix))]
        let linked = SourceFile::open(&path).map(|linked| linked.identity);
        match (linked, source.identity) {
            (Ok(linked), expected) if linked == expected => Ok(()),
            (result, _) => {
                // The entry at `name` is not the opened source: whatever
                // was linked goes again, and the mismatch is the error.
                let _cleanup: io::Result<()> = self.remove(name);
                Err(PlaceError::Io(result.err().unwrap_or_else(|| {
                    io::Error::other(format!(
                        "`{}` was replaced while lihaaf linked it",
                        source.path.display()
                    ))
                })))
            }
        }
    }

    /// Copy `source`'s bytes from its open handle into a new file `name`
    /// with `source`'s permissions; the new file is removed again when the
    /// copy fails.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] when `name` exists; the I/O error
    /// of the copy otherwise.
    pub(crate) fn copy_new(&self, name: &OsStr, source: &SourceFile) -> io::Result<()> {
        use std::io::{Seek, SeekFrom};

        check_name(name)?;
        #[cfg(unix)]
        let mut destination = unix::create_new(&self.fd, name)?;
        #[cfg(not(unix))]
        let mut destination = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))?;
        let copied = (|| {
            let mut reader = &source.file;
            reader.seek(SeekFrom::Start(0))?;
            io::copy(&mut reader, &mut destination)?;
            destination.set_permissions(source.file.metadata()?.permissions())
        })();
        if copied.is_err() {
            // A partly written copy must not stay behind under the
            // library's name.
            let _cleanup: io::Result<()> = self.remove(name);
        }
        copied
    }

    /// The names in this directory, without `.` and `..`.
    ///
    /// # Errors
    ///
    /// The I/O error of reading the directory.
    pub(crate) fn child_names(&self) -> io::Result<Vec<OsString>> {
        #[cfg(unix)]
        {
            unix::child_names(&self.fd)
        }
        #[cfg(not(unix))]
        {
            std::fs::read_dir(&self.path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        }
    }

    /// The target of the symbolic link `name` in this directory.
    ///
    /// # Errors
    ///
    /// The I/O error of reading the link (`name` is not a link, or is
    /// missing).
    pub(crate) fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        check_name(name)?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;

            let target = rustix::fs::readlinkat(&self.fd, name, Vec::new())?;
            Ok(PathBuf::from(OsString::from_vec(target.into_bytes())))
        }
        #[cfg(not(unix))]
        {
            std::fs::read_link(self.path.join(name))
        }
    }

    /// Create a symbolic link `name` in this directory pointing at
    /// `target`, never replacing an entry. (On Windows the link's kind —
    /// file or directory — follows what `target` is.)
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] when `name` exists; the I/O error
    /// otherwise.
    pub(crate) fn symlink(&self, name: &OsStr, target: &Path) -> io::Result<()> {
        check_name(name)?;
        #[cfg(unix)]
        {
            Ok(rustix::fs::symlinkat(target, &self.fd, name)?)
        }
        #[cfg(windows)]
        {
            if std::fs::metadata(target)?.is_dir() {
                std::os::windows::fs::symlink_dir(target, self.path.join(name))
            } else {
                std::os::windows::fs::symlink_file(target, self.path.join(name))
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "symbolic links are not supported on this platform",
            ))
        }
    }

    /// Wait for, then hold, an exclusive advisory lock on this directory
    /// until the returned guard drops. Every lihaaf process that takes it
    /// — and every thread, each through its own lock — is serialized; it
    /// does not stop a program that ignores it. On platforms without
    /// directory locks the guard holds nothing.
    ///
    /// # Errors
    ///
    /// The I/O error of opening or locking the directory.
    pub(crate) fn lock(&self) -> io::Result<DirLock> {
        #[cfg(unix)]
        {
            Ok(DirLock {
                _held: unix::lock(&self.fd)?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(DirLock {})
        }
    }

    /// A second handle to the same opened directory (not reopened by
    /// path, so it stays anchored to the same directory).
    ///
    /// # Errors
    ///
    /// The I/O error of duplicating the handle.
    pub(crate) fn try_clone(&self) -> io::Result<ManagedDir> {
        Ok(ManagedDir {
            path: self.path.clone(),
            #[cfg(unix)]
            fd: self.fd.try_clone()?,
            identity: self.identity,
        })
    }

    /// The directory's path, as the caller spelled it (for messages and
    /// subprocess arguments).
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open the directory `name` in this directory, creating it when it
    /// does not exist. An existing entry must be a real directory: a
    /// symbolic link or a file at `name` is refused, never followed or
    /// replaced.
    ///
    /// # Errors
    ///
    /// An error naming the entry when it is not a directory; the I/O
    /// error of the creation or open otherwise.
    pub(crate) fn ensure_dir(&self, name: &OsStr) -> io::Result<ManagedDir> {
        match self.create_dir_new(name) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let path = self.path.join(name);
                #[cfg(unix)]
                {
                    let fd = unix::open_dir(&self.fd, name, &path)?;
                    Ok(ManagedDir {
                        path,
                        identity: Some(unix::identity(&fd)?),
                        fd,
                    })
                }
                #[cfg(not(unix))]
                {
                    match portable::entry_kind(&path)? {
                        Some(EntryKind::Directory) => Ok(ManagedDir {
                            path,
                            identity: None,
                        }),
                        _ => Err(not_a_directory(&path)),
                    }
                }
            }
            other => other,
        }
    }

    /// Open the lock file `name` in this directory for writing, creating
    /// it when it does not exist and never truncating it. A symbolic link
    /// at `name` is refused, not followed, as is anything but a regular
    /// file.
    ///
    /// # Errors
    ///
    /// An error naming the entry when it is not a regular file; the I/O
    /// error of the open otherwise.
    #[cfg(unix)]
    pub(crate) fn open_lock_file(&self, name: &OsStr) -> io::Result<File> {
        check_name(name)?;
        unix::open_lock_file(&self.fd, name, &self.path.join(name))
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
            Ok(ManagedDir {
                path,
                identity: Some(unix::identity(&fd)?),
                fd,
            })
        }
        #[cfg(not(unix))]
        {
            portable::create_dir_new(&path)?;
            Ok(ManagedDir {
                path,
                identity: None,
            })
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

/// The error for an entry at `path` that lihaaf reads as a regular file
/// but is a symbolic link, a directory, a FIFO, or a device.
fn not_a_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "`{}` is not a regular file (it is a symbolic link, a directory, a FIFO, or a \
             device); lihaaf reads only regular files there",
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

    /// The identity of the open file `fd`.
    pub(super) fn identity(fd: &OwnedFd) -> io::Result<super::FileIdentity> {
        use std::os::unix::fs::MetadataExt;

        // A duplicate handle lends the standard library's `fstat` the
        // descriptor; it closes again at the end of this function.
        let metadata = File::from(fd.try_clone()?).metadata()?;
        Ok(super::FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub(super) fn entry_kind(dir: &OwnedFd, name: &OsStr) -> io::Result<Option<super::EntryKind>> {
        use rustix::fs::FileType;

        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => super::EntryKind::File,
            FileType::Directory => super::EntryKind::Directory,
            FileType::Symlink => super::EntryKind::Symlink,
            _ => super::EntryKind::Other,
        }))
    }

    pub(super) fn file_size(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<Option<u64>> {
        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::RegularFile {
            // A regular file's size is never negative.
            Ok(Some(u64::try_from(stat.st_size).unwrap_or(0)))
        } else {
            Err(super::not_a_regular_file(path))
        }
    }

    /// Open the entry `name` of `dir` for reading only when it is a
    /// regular file. `NONBLOCK` makes opening a FIFO return at once
    /// instead of waiting for a writer; it does not change reads of a
    /// regular file.
    pub(super) fn open_regular_at(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<File> {
        let fd = rustix::fs::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| match errno {
            Errno::LOOP | Errno::MLINK => super::not_a_regular_file(path),
            other => other.into(),
        })?;
        let file = File::from(fd);
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(super::not_a_regular_file(path))
        }
    }

    pub(super) fn read_file(
        dir: &OwnedFd,
        name: &OsStr,
        path: &Path,
    ) -> io::Result<Option<Vec<u8>>> {
        use std::io::Read;

        let mut file = match open_regular_at(dir, name, path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub(super) fn write_file_new(dir: &OwnedFd, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        let (temp, file) = create_temp(dir)?;
        let published = super::write_and_sync(file, contents).and_then(|()| {
            match rustix::fs::linkat(dir, &temp, dir, name, AtFlags::empty()) {
                Ok(()) => Ok(()),
                Err(Errno::EXIST) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the file appeared while lihaaf was writing it",
                )),
                // A filesystem without hard links: an exclusive rename
                // where the platform has one.
                #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
                // (`ENOTSUP` and `EOPNOTSUPP` are one value on some platforms.)
                Err(errno)
                    if [Errno::PERM, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS]
                        .contains(&errno) =>
                {
                    rustix::fs::renameat_with(
                        dir,
                        &temp,
                        dir,
                        name,
                        rustix::fs::RenameFlags::NOREPLACE,
                    )
                    .map_err(|errno| match errno {
                        Errno::EXIST => io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "the file appeared while lihaaf was writing it",
                        ),
                        other => other.into(),
                    })
                }
                Err(error) => Err(error.into()),
            }
        });
        // After a link, `name` holds the bytes and the temporary name is
        // redundant; after a failure, it is garbage. Either way the result
        // above is what matters, and a temporary that survives is hidden
        // and ignored by fixture discovery.
        let _cleanup: rustix::io::Result<()> = rustix::fs::unlinkat(dir, &temp, AtFlags::empty());
        published
    }

    pub(super) fn lock(dir: &OwnedFd) -> io::Result<OwnedFd> {
        // A lock belongs to an open file description: opening `.` again
        // gives this lock its own, so it conflicts with every other
        // holder, including another thread of this process, and ends when
        // the guard drops.
        let held = rustix::fs::openat(
            dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        loop {
            match rustix::fs::flock(&held, rustix::fs::FlockOperation::LockExclusive) {
                Ok(()) => return Ok(held),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Open `path` for reading only when it is a regular file, without
    /// following a symbolic link at its last component or waiting on a
    /// FIFO.
    pub(super) fn open_regular(path: &Path) -> io::Result<File> {
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| match errno {
            Errno::LOOP | Errno::MLINK => super::not_a_regular_file(path),
            other => other.into(),
        })?;
        let file = File::from(fd);
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(super::not_a_regular_file(path))
        }
    }

    /// The identity of the open file `file`.
    pub(super) fn identity_of(file: &File) -> io::Result<super::FileIdentity> {
        use std::os::unix::fs::MetadataExt;

        let metadata = file.metadata()?;
        Ok(super::FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    /// Create the new file `name` in `dir` for writing: exclusively,
    /// without following a link at the name.
    pub(super) fn create_new(dir: &OwnedFd, name: &OsStr) -> io::Result<File> {
        Ok(File::from(rustix::fs::openat(
            dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        )?))
    }

    pub(super) fn open_lock_file(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<File> {
        let fd = rustix::fs::openat(
            dir,
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
        )
        .map_err(|errno| match errno {
            Errno::LOOP | Errno::MLINK => super::not_a_regular_file(path),
            other => other.into(),
        })?;
        let file = File::from(fd);
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(super::not_a_regular_file(path))
        }
    }

    /// Open the directory `name` in `dir` without following a link;
    /// `path` names it in the error for anything other than a directory.
    pub(super) fn open_dir(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<OwnedFd> {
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
    pub(super) fn child_names(dir: &OwnedFd) -> io::Result<Vec<OsString>> {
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

    pub(super) fn require_directory(path: &Path) -> io::Result<()> {
        if std::fs::metadata(path)?.is_dir() {
            Ok(())
        } else {
            Err(super::not_a_directory(path))
        }
    }

    pub(super) fn entry_kind(path: &Path) -> io::Result<Option<super::EntryKind>> {
        let file_type = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(if file_type.is_symlink() {
            super::EntryKind::Symlink
        } else if file_type.is_dir() {
            super::EntryKind::Directory
        } else if file_type.is_file() {
            super::EntryKind::File
        } else {
            super::EntryKind::Other
        }))
    }

    pub(super) fn file_size(path: &Path) -> io::Result<Option<u64>> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => Ok(Some(metadata.len())),
            Ok(_) => Err(super::not_a_regular_file(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
        match entry_kind(path)? {
            None => Ok(None),
            Some(super::EntryKind::File) => std::fs::read(path).map(Some),
            Some(_) => Err(super::not_a_regular_file(path)),
        }
    }

    pub(super) fn write_file_new(dir: &Path, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        let (temp, file) = create_temp(dir)?;
        let temp = dir.join(temp);
        let published = super::write_and_sync(file, contents).and_then(|()| {
            std::fs::hard_link(&temp, dir.join(name)).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "the file appeared while lihaaf was writing it",
                    )
                } else {
                    error
                }
            })
        });
        // See the Unix implementation.
        let _cleanup: io::Result<()> = std::fs::remove_file(&temp);
        published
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

    /// `write_file_new` publishes only into an empty name: an existing
    /// file, or a symbolic link (dangling or not), stays as it was.
    #[test]
    fn exclusive_write_never_replaces_an_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        dir.write_file_new(OsStr::new("new"), b"first").unwrap();
        assert_eq!(std::fs::read(tmp.path().join("new")).unwrap(), b"first");
        let error = dir
            .write_file_new(OsStr::new("new"), b"second")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(tmp.path().join("new")).unwrap(), b"first");
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let dangling = outside.path().join("would-be-created");
            std::os::unix::fs::symlink(&dangling, tmp.path().join("link")).unwrap();
            dir.write_file_new(OsStr::new("link"), b"bytes")
                .unwrap_err();
            assert!(!dangling.exists());
        }
        assert!(temporaries(tmp.path()).is_empty());
    }

    /// Entry kinds come from the entry itself, never from a link target,
    /// and a read refuses anything but a regular file.
    #[cfg(unix)]
    #[test]
    fn entry_kinds_and_reads_do_not_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("file"), b"bytes").unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("file"), tmp.path().join("link")).unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        let kind = |name: &str| dir.entry_kind(OsStr::new(name)).unwrap();
        assert_eq!(kind("file"), Some(EntryKind::File));
        assert_eq!(kind("dir"), Some(EntryKind::Directory));
        assert_eq!(kind("link"), Some(EntryKind::Symlink));
        assert_eq!(kind("absent"), None);
        assert_eq!(
            dir.read_file(OsStr::new("file")).unwrap(),
            Some(b"bytes".to_vec())
        );
        assert_eq!(dir.read_file(OsStr::new("absent")).unwrap(), None);
        for refused in ["link", "dir"] {
            dir.read_file(OsStr::new(refused)).unwrap_err();
        }
    }

    /// Sizes come from the entry itself: a regular file's size, nothing
    /// for a missing name, and an error for a link (even to a file) or a
    /// directory.
    #[cfg(unix)]
    #[test]
    fn file_sizes_are_read_without_following_links() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("file"), b"12345").unwrap();
        std::fs::write(tmp.path().join("empty"), b"").unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("file"), tmp.path().join("link")).unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        assert_eq!(dir.file_size(OsStr::new("file")).unwrap(), Some(5));
        assert_eq!(dir.file_size(OsStr::new("empty")).unwrap(), Some(0));
        assert_eq!(dir.file_size(OsStr::new("absent")).unwrap(), None);
        for refused in ["link", "dir"] {
            let error = dir.file_size(OsStr::new(refused)).unwrap_err();
            assert!(
                error.to_string().contains("not a regular file"),
                "{refused}: {error}"
            );
        }
    }

    /// A source file opened for placement, holding `bytes`.
    fn source_with(dir: &Path, name: &str, bytes: &[u8]) -> SourceFile {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        SourceFile::open(&path).unwrap()
    }

    /// Hard links are the normal case; a taken name is never overwritten.
    #[test]
    fn placement_links_and_never_overwrites_a_taken_name() {
        let tmp = tempfile::tempdir().unwrap();
        let sources = tmp.path().join("src");
        let destination = tmp.path().join("dst");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let source = source_with(&sources, "liba.rlib", b"new bytes");
        let dir = ManagedDir::open_root(&destination).unwrap();

        assert!(matches!(
            dir.place_file(OsStr::new("libb.rlib"), &source),
            Ok(Placement::Linked)
        ));
        assert_eq!(
            std::fs::read(destination.join("libb.rlib")).unwrap(),
            b"new bytes"
        );
        std::fs::write(destination.join("liba.rlib"), b"old bytes").unwrap();
        assert!(matches!(
            dir.place_file(OsStr::new("liba.rlib"), &source),
            Err(PlaceError::Taken)
        ));
        assert_eq!(
            std::fs::read(destination.join("liba.rlib")).unwrap(),
            b"old bytes"
        );
    }

    /// A filesystem that cannot hard-link (simulated: another device)
    /// gets a copy with the source's permissions, and the link error is
    /// kept for the warning.
    #[cfg(unix)]
    #[test]
    fn placement_copies_when_the_filesystem_cannot_link() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("liba.so");
        std::fs::write(&path, b"library bytes").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let source = SourceFile::open(&path).unwrap();
        let destination = tmp.path().join("dst");
        std::fs::create_dir(&destination).unwrap();
        let dir = ManagedDir::open_root(&destination).unwrap();
        for (code, kind) in [
            (libc::EXDEV, io::ErrorKind::CrossesDevices),
            (libc::EPERM, io::ErrorKind::PermissionDenied),
            (libc::EMLINK, io::ErrorKind::TooManyLinks),
        ] {
            let name = format!("copy-{code}.so");
            match dir.place_file_with(OsStr::new(&name), &source, |_, _, _| {
                Err(io::Error::from_raw_os_error(code))
            }) {
                Ok(Placement::Copied { link_error }) => assert_eq!(link_error.kind(), kind),
                other => panic!("{code}: expected a copy, got {other:?}"),
            }
            let copy = destination.join(&name);
            assert_eq!(std::fs::read(&copy).unwrap(), b"library bytes");
            assert_eq!(
                std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }

    /// A link failure a copy cannot fix (here: missing permission) is an
    /// error, and nothing is created.
    #[cfg(unix)]
    #[test]
    fn placement_reports_other_link_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let source = source_with(tmp.path(), "liba.rlib", b"bytes");
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        match dir.place_file_with(OsStr::new("dst.rlib"), &source, |_, _, _| {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        }) {
            Err(PlaceError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied)
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert!(!tmp.path().join("dst.rlib").exists());
    }

    /// The copy fallback reads the opened source, not whatever its path
    /// names when the copy runs: a file swapped in after the source was
    /// checked is never copied.
    #[test]
    fn a_copy_reads_the_opened_source() {
        let tmp = tempfile::tempdir().unwrap();
        let source = source_with(tmp.path(), "liba.so", b"checked bytes");
        std::fs::write(tmp.path().join("other"), b"swapped bytes").unwrap();
        std::fs::rename(tmp.path().join("other"), tmp.path().join("liba.so")).unwrap();
        let destination = tmp.path().join("dst");
        std::fs::create_dir(&destination).unwrap();
        let dir = ManagedDir::open_root(&destination).unwrap();
        dir.place_file_with(OsStr::new("liba.so"), &source, |_, _, _| {
            Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "another device",
            ))
        })
        .unwrap();
        assert_eq!(
            std::fs::read(destination.join("liba.so")).unwrap(),
            b"checked bytes"
        );
    }

    /// A hard link must be the opened source's very file: when the path
    /// was replaced after the source was checked, the link is removed and
    /// the placement fails.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_replaced_source_is_refused_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let source = source_with(tmp.path(), "liba.so", b"checked bytes");
        std::fs::write(tmp.path().join("other"), b"swapped bytes").unwrap();
        std::fs::rename(tmp.path().join("other"), tmp.path().join("liba.so")).unwrap();
        let destination = tmp.path().join("dst");
        std::fs::create_dir(&destination).unwrap();
        let dir = ManagedDir::open_root(&destination).unwrap();
        match dir.place_file(OsStr::new("liba.so"), &source) {
            Err(PlaceError::Io(error)) => {
                assert!(error.to_string().contains("was replaced"), "{error}")
            }
            other => panic!("expected a refused link, got {other:?}"),
        }
        assert!(!destination.join("liba.so").exists());
    }

    /// A copy that fails part-way leaves nothing under the name.
    #[test]
    fn a_failed_copy_leaves_no_partial_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("liba.so");
        std::fs::write(&path, b"library bytes").unwrap();
        let source = SourceFile::unreadable_for_tests(&path).unwrap();
        let destination = tmp.path().join("dst");
        std::fs::create_dir(&destination).unwrap();
        let dir = ManagedDir::open_root(&destination).unwrap();
        let result = dir.place_file_with(OsStr::new("liba.so"), &source, |_, _, _| {
            Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "another device",
            ))
        });
        assert!(matches!(result, Err(PlaceError::Io(_))), "{result:?}");
        assert!(!destination.join("liba.so").exists());
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
    }

    /// A source that is a symbolic link, a directory, or a FIFO is refused
    /// when it is opened.
    #[cfg(unix)]
    #[test]
    fn sources_must_be_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("file"), b"bytes").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("file"), tmp.path().join("link")).unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            tmp.path().join("fifo"),
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        SourceFile::open(&tmp.path().join("file")).unwrap();
        for refused in ["link", "dir", "fifo"] {
            let error = SourceFile::open(&tmp.path().join(refused)).err().unwrap();
            assert!(
                error.to_string().contains("not a regular file"),
                "{refused}: {error}"
            );
        }
    }

    /// A located path is where it physically is: links resolved, inside
    /// every directory on its way by identity, and nothing at all — rather
    /// than an error — when it, or a directory on its way, does not exist
    /// or a file stands where a directory would.
    #[cfg(unix)]
    #[test]
    fn locations_resolve_links_and_know_their_enclosing_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree/inner");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();
        std::os::unix::fs::symlink(&tree, tmp.path().join("alias")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone"), tmp.path().join("dangling")).unwrap();

        let real = Located::find(&tree).unwrap().unwrap();
        let aliased = Located::find(&tmp.path().join("alias")).unwrap().unwrap();
        assert_eq!(aliased.canonical(), real.canonical());
        assert_eq!(aliased.identity(), real.identity());
        assert!(real.is_dir());
        let parent = ManagedDir::open_root(&tmp.path().join("tree"))
            .unwrap()
            .identity()
            .unwrap();
        assert!(real.is_within(parent) && aliased.is_within(parent));
        assert!(real.is_within(real.identity().unwrap()));
        let file = Located::find(&tmp.path().join("file")).unwrap().unwrap();
        assert!(!file.is_dir() && !file.is_within(parent));

        for absent in ["missing", "missing/below", "dangling", "file/below"] {
            assert!(
                Located::find(&tmp.path().join(absent)).unwrap().is_none(),
                "{absent}"
            );
        }
    }

    /// A directory on the way that cannot be searched is an error: lihaaf
    /// cannot tell what is there.
    #[cfg(unix)]
    #[test]
    fn a_location_behind_an_unsearchable_directory_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let locked = tmp.path().join("locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let searchable = std::fs::read_dir(&locked).is_ok();
        let found = Located::find(&locked.join("inner"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if searchable {
            // Permission bits do not stop this user (root).
            return;
        }
        assert_eq!(found.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    /// An existing directory opens without following a link and without
    /// creating anything; a link, a file, or nothing at the name is no
    /// directory. The canonical path is checked against the opened
    /// directory.
    #[cfg(unix)]
    #[test]
    fn existing_directories_open_without_following_or_creating() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("link")).unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();

        let opened = dir.open_existing_dir(OsStr::new("dir")).unwrap().unwrap();
        assert_eq!(
            opened.identity(),
            Located::find(&tmp.path().join("dir"))
                .unwrap()
                .unwrap()
                .identity()
        );
        for none in ["file", "link", "absent"] {
            assert!(
                dir.open_existing_dir(OsStr::new(none)).unwrap().is_none(),
                "{none}"
            );
        }
        assert!(!tmp.path().join("absent").exists());

        assert_eq!(
            opened.canonical_path().unwrap(),
            tmp.path().canonicalize().unwrap().join("dir")
        );
        std::fs::rename(tmp.path().join("dir"), tmp.path().join("moved")).unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        opened.canonical_path().unwrap_err();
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
