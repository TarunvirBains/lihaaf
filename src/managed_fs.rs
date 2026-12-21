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
//! ## Ownership
//!
//! lihaaf removes a directory with its contents, and keeps writing into
//! one across runs, only when the directory holds lihaaf's marker: an
//! [`OwnedDir`], one holding [`OWNERSHIP_MARKER`] as a regular file with
//! exactly [`OWNERSHIP_MARKER_CONTENTS`]. The marker is written into a
//! directory before the directory appears at its name
//! ([`ManagedDir::create_owned_dir`]), so no lihaaf directory is ever seen
//! without it, and it is checked on the opened directory itself
//! ([`ManagedDir::ownership`]), so on a filesystem that folds letter case
//! the check is on whichever directory the name opens. Anything else at a
//! name where lihaaf expects a directory of its own — a directory without
//! the marker, a symbolic link, a file — is never removed, followed, or
//! written into ([`NotOwned`]).
//!
//! That is all the marker establishes: whose a directory is, not where its
//! contents came from. A directory holding it is lihaaf's to remove with
//! everything in it, as a target directory is Cargo's to `cargo clean`,
//! including entries placed in it after lihaaf created it. The marker
//! guards against accidents — a directory of the user's, or one an earlier
//! release left, at one of lihaaf's names — not against a program that
//! writes the marker into a directory of its own, or that renames or
//! replaces directories while lihaaf works on them. The session's check
//! that no input of a run lies inside lihaaf's directories is a second,
//! best-effort safeguard: it covers the inputs it can read.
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

/// The name of the file that marks a directory as lihaaf's own (see
/// [`OwnedDir`]). Hidden and without an extension, so fixture discovery
/// and the crate locators of Cargo and rustc pass it by.
pub(crate) const OWNERSHIP_MARKER: &str = ".lihaaf-owned";

/// The ownership marker's contents: one fixed line naming no release, so a
/// directory one release created is a later release's too.
pub(crate) const OWNERSHIP_MARKER_CONTENTS: &[u8] =
    b"lihaaf created this directory and may delete it, with everything in it.\n";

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
                (portable::entry_kind(&path)? == Some(EntryKind::Directory)).then_some(
                    ManagedDir {
                        path,
                        identity: None,
                    },
                ),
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
    /// entry: as a hard link — on Unix verified, by device and inode, to be
    /// `source`'s very file (a source replaced between its opening and the
    /// link is caught, and the link removed); elsewhere, without file
    /// identities, made from `source`'s path and checked only to be a
    /// regular file — or, when [`link_unsupported`] says the filesystem
    /// cannot link it there, as a copy read from `source`'s open handle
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
                let _cleanup: io::Result<()> = self.remove_file(name);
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
            let _cleanup: io::Result<()> = self.remove_file(name);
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
    fn create_unique_dir(&self, prefix: &str) -> io::Result<(OsString, ManagedDir)> {
        for _ in 0..TEMP_ATTEMPTS {
            let name = unique_name(prefix);
            match self.create_dir_new(&name) {
                Ok(dir) => return Ok((name, dir)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(no_temp_name())
    }

    /// Remove the entry `name` of this directory when it is not a
    /// directory: a file, or a symbolic link — removed as a link, so
    /// nothing it points at is touched. A missing entry is not an error.
    /// A directory is never removed this way (see
    /// [`Self::remove_owned_dir`]).
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::IsADirectory`] when `name` is a real directory; the
    /// I/O error of the lookup or the removal otherwise.
    pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        check_name(name)?;
        if self.entry_kind(name)? == Some(EntryKind::Directory) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!(
                    "`{}` is a directory, where lihaaf removes only a file or a link",
                    self.path.join(name).display()
                ),
            ));
        }
        #[cfg(unix)]
        {
            unix::remove_non_directory(&self.fd, name)
        }
        #[cfg(not(unix))]
        {
            portable::remove_non_directory(&self.path.join(name))
        }
    }

    /// What is at `name` in this directory by lihaaf's ownership rule (see
    /// the module docs): nothing, a directory holding lihaaf's marker —
    /// opened, its marker read through the open handle — or anything else
    /// ([`Found`] says what). Nothing is followed, created, or changed.
    ///
    /// # Errors
    ///
    /// The I/O error of the lookup, of opening the directory, or of reading
    /// its marker (one lihaaf may not read, say): lihaaf cannot tell whose
    /// the directory is. An entry that changes kind while it is looked at
    /// is an error too.
    pub(crate) fn ownership(&self, name: &OsStr) -> io::Result<Ownership> {
        check_name(name)?;
        let path = self.path.join(name);
        let not_owned = |found| Ok(Ownership::NotOwned(NotOwned { path, found }));
        match self.entry_kind(name)? {
            None => return Ok(Ownership::Absent),
            Some(EntryKind::Symlink) => return not_owned(Found::Symlink),
            Some(EntryKind::File | EntryKind::Other) => return not_owned(Found::NotADirectory),
            Some(EntryKind::Directory) => {}
        }
        let Some(dir) = self.open_existing_dir(name)? else {
            return Err(io::Error::other(format!(
                "`{}` changed while lihaaf looked at it",
                self.path.join(name).display()
            )));
        };
        match dir.marker_problem()? {
            None => Ok(Ownership::Owned(OwnedDir { dir })),
            // A removal interrupted between the marker's removal and the
            // directory's leaves the directory empty and without the
            // marker; its description says so, since such a directory can
            // be deleted with nothing lost. A listing that fails shows
            // nothing of the kind, and the plainer description stands.
            Some(Found::Unmarked) if matches!(dir.child_names(), Ok(names) if names.is_empty()) => {
                not_owned(Found::EmptyUnmarked)
            }
            Some(found) => not_owned(found),
        }
    }

    /// Create the directory `name` in this directory as lihaaf's own: a new
    /// directory holding the ownership marker, made complete under a
    /// temporary name and then renamed to `name`. Nobody ever sees it at
    /// `name` without its marker — a concurrent session that finds it finds
    /// lihaaf's directory.
    ///
    /// The rename refuses a taken name in one step where the platform and
    /// the filesystem have an exclusive rename (Linux's `RENAME_NOREPLACE`,
    /// Apple's `RENAME_EXCL`). Elsewhere — a filesystem without one, such as
    /// NFS, and other platforms — the name is looked up first, and an entry
    /// that another program creates at `name` between the lookup and the
    /// rename can be replaced: on Unix only an empty directory can be (see
    /// `unix::rename_after_lookup`), and on other platforms it is up to the
    /// platform's rename. lihaaf keeps that fallback rather than refuse to
    /// run on such filesystems: on Unix no file can be lost through it, and
    /// two lihaaf sessions never replace each other's directories.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] when `name` exists; the I/O error
    /// of the step that failed otherwise. The temporary directory is
    /// removed either way.
    pub(crate) fn create_owned_dir(&self, name: &OsStr) -> io::Result<OwnedDir> {
        check_name(name)?;
        let (temp_name, temp) = self.create_unique_dir(TEMP_PREFIX)?;
        let published = temp
            .write_marker()
            .and_then(|()| self.rename_new(&temp_name, name));
        if let Err(error) = published {
            // The temporary directory holds the marker at most; neither
            // step of its removal needs to recurse.
            temp.discard_empty(self, &temp_name);
            return Err(error);
        }
        // The handle is the renamed directory's: a rename moves the entry,
        // not the directory.
        Ok(OwnedDir {
            dir: ManagedDir {
                path: self.path.join(name),
                #[cfg(unix)]
                fd: temp.fd,
                identity: temp.identity,
            },
        })
    }

    /// Create a directory of lihaaf's own (see [`Self::create_owned_dir`])
    /// named `prefix` followed by random hex digits; returns its name and
    /// the directory.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::create_owned_dir`], and
    /// [`io::ErrorKind::AlreadyExists`] when every random name tried was
    /// taken.
    pub(crate) fn create_unique_owned_dir(&self, prefix: &str) -> io::Result<(OsString, OwnedDir)> {
        for _ in 0..TEMP_ATTEMPTS {
            let name = unique_name(prefix);
            match self.create_owned_dir(&name) {
                Ok(dir) => return Ok((name, dir)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(no_temp_name())
    }

    /// Open the directory `name` in this directory as lihaaf's own,
    /// creating it (see [`Self::create_owned_dir`]) when nothing is there.
    ///
    /// # Errors
    ///
    /// [`OwnedDirError::NotOwned`] when anything but a directory holding
    /// lihaaf's marker is at `name` — nothing in it is touched;
    /// [`OwnedDirError::Io`] for the I/O error of the lookup or the creation.
    pub(crate) fn ensure_owned_dir(&self, name: &OsStr) -> Result<OwnedDir, OwnedDirError> {
        // Another session can create the directory between the lookup and
        // the creation; it is complete when it appears, so looking again
        // finds it. A name that keeps appearing and vanishing is an error.
        for _ in 0..TEMP_ATTEMPTS {
            match self.ownership(name)? {
                Ownership::Owned(dir) => return Ok(dir),
                Ownership::NotOwned(entry) => return Err(OwnedDirError::NotOwned(entry)),
                Ownership::Absent => match self.create_owned_dir(name) {
                    Ok(dir) => return Ok(dir),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(OwnedDirError::Io(error)),
                },
            }
        }
        Err(OwnedDirError::Io(io::Error::other(format!(
            "`{}` kept appearing and disappearing while lihaaf opened it",
            self.path.join(name).display()
        ))))
    }

    /// Remove the directory `name` of this directory, with everything in
    /// it, only when it is lihaaf's own: its marker is read through the
    /// opened directory, its entries are removed relative to that handle
    /// (a symbolic link inside it as a link, so nothing outside it is
    /// touched), the marker last (a name that spells the marker's in
    /// another letter case counts as the marker, which it is on a
    /// filesystem that folds case; see [`RemovalOrder`]), and then the
    /// directory itself, while `name` still names the directory that was
    /// opened (see [`Self::remove_emptied`] for what that check cannot
    /// rule out). Everything in the directory goes, whoever put it there:
    /// the marker says whose the directory is, not where its entries came
    /// from. A missing entry is not an error.
    ///
    /// A removal that fails before it reaches the marker leaves the marker
    /// in place; one that fails after that puts the marker back. Either
    /// way the directory stays lihaaf's and the next removal finishes it,
    /// unless the marker cannot be put back, which the error then says.
    ///
    /// # Errors
    ///
    /// [`OwnedDirError::NotOwned`] when anything but a directory holding
    /// lihaaf's marker is at `name`: nothing is removed.
    /// [`OwnedDirError::Io`] for the first I/O error otherwise; entries
    /// removed before it stay removed. Its kind is the kind of that error,
    /// also when it says that the marker could not be put back
    /// ([`MarkerNotRestored`]).
    pub(crate) fn remove_owned_dir(&self, name: &OsStr) -> Result<(), OwnedDirError> {
        self.remove_owned_dir_with(name, |dir, entry| dir.remove_tree(entry))
    }

    /// [`Self::remove_owned_dir`] with the removal of each entry of the
    /// directory supplied — called in the order of [`removal_order`] — so
    /// tests can see that order, make a step fail, or act as a filesystem
    /// that folds letter case does.
    fn remove_owned_dir_with(
        &self,
        name: &OsStr,
        mut remove: impl FnMut(&ManagedDir, &OsStr) -> io::Result<()>,
    ) -> Result<(), OwnedDirError> {
        let owned = match self.ownership(name)? {
            Ownership::Absent => return Ok(()),
            Ownership::NotOwned(entry) => return Err(OwnedDirError::NotOwned(entry)),
            Ownership::Owned(owned) => owned,
        };
        let order = removal_order(owned.child_names()?);
        // The marker is untouched until every other entry is gone, so a
        // failure here leaves the directory lihaaf's as it is.
        for entry in &order.entries {
            remove(&owned, entry)?;
        }
        // From the first spelling of the marker's name on, the marker may
        // be gone, and every failure puts it back: without it the directory
        // would be refused by every later run.
        order
            .marker
            .iter()
            .try_for_each(|entry| remove(&owned, entry))
            .and_then(|()| self.remove_emptied(name, &owned))
            .map_err(|error| OwnedDirError::Io(self.restore_marker(name, &owned, error)))
    }

    /// Remove the directory `name`, the one `emptied` opened and emptied,
    /// only while `name` still names it: a directory swapped in at the
    /// name meanwhile is not lihaaf's to remove. The check and the removal
    /// are two steps, so an empty directory swapped in between them would
    /// be removed instead; nothing in one is lost, since a directory that
    /// holds anything cannot be removed this way.
    fn remove_emptied(&self, name: &OsStr, emptied: &OwnedDir) -> io::Result<()> {
        let replaced = || {
            io::Error::other(format!(
                "`{}` was replaced while lihaaf removed it",
                self.path.join(name).display()
            ))
        };
        match self.entry_kind(name)? {
            None => return Ok(()),
            Some(EntryKind::Directory) => match self.open_existing_dir(name)? {
                Some(dir) if dir.identity == emptied.identity => {}
                _ => return Err(replaced()),
            },
            Some(_) => return Err(replaced()),
        }
        #[cfg(unix)]
        {
            unix::remove_empty_dir(&self.fd, name)
        }
        #[cfg(not(unix))]
        {
            portable::remove_empty_dir(&self.path.join(name))
        }
    }

    /// `error`, a failure of the removal of `owned` — the directory `name`
    /// of this directory — at a point where the removal may have taken the
    /// marker away, once the marker is back: it is written again when it is
    /// missing, so the directory stays lihaaf's and the next removal
    /// finishes it. A marker that can be neither found nor written again
    /// makes the error a [`MarkerNotRestored`], which says so, how to clear
    /// the directory where it is still at its name, and that it could not
    /// tell where the directory is when the lookup of its name fails, with
    /// the kind of `error`.
    fn restore_marker(&self, name: &OsStr, owned: &OwnedDir, error: io::Error) -> io::Error {
        let restore = match owned.write_marker() {
            Ok(()) => return error,
            // Something is at the marker's name: the marker itself when the
            // step that failed came before the marker was removed.
            Err(written) if written.kind() == io::ErrorKind::AlreadyExists => {
                match owned.marker_problem() {
                    Ok(None) => return error,
                    Ok(Some(found)) => io::Error::other(
                        NotOwned {
                            path: owned.path().to_path_buf(),
                            found,
                        }
                        .to_string(),
                    ),
                    Err(read) => read,
                }
            }
            Err(written) => written,
        };
        // Whether `name` still names the directory, so the error can tell
        // the user to delete what is there. A lookup that fails says
        // neither that the directory is there nor that it is gone, and the
        // error then says that it could not tell.
        let whereabouts = Whereabouts::of(self.open_existing_dir(name), owned.identity);
        io::Error::new(
            error.kind(),
            MarkerNotRestored {
                path: owned.path().to_path_buf(),
                whereabouts,
                error,
                restore,
            },
        )
    }

    /// Why this directory is not lihaaf's own, by its marker: `None` when
    /// it holds the marker, as a regular file with exactly
    /// [`OWNERSHIP_MARKER_CONTENTS`].
    fn marker_problem(&self) -> io::Result<Option<Found>> {
        let name = OsStr::new(OWNERSHIP_MARKER);
        match self.entry_kind(name)? {
            None => return Ok(Some(Found::Unmarked)),
            Some(EntryKind::File) => {}
            Some(_) => return Ok(Some(Found::MarkerNotAFile)),
        }
        #[cfg(unix)]
        let contents = unix::read_marker(&self.fd, name, &self.path.join(name));
        #[cfg(not(unix))]
        let contents = portable::read_marker(&self.path.join(name));
        match contents {
            Ok(contents) if contents == OWNERSHIP_MARKER_CONTENTS => Ok(None),
            Ok(_) => Ok(Some(Found::MarkerMismatch)),
            // Replaced by something other than a regular file since the
            // lookup.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                Ok(Some(Found::MarkerNotAFile))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(Found::Unmarked)),
            Err(error) => Err(error),
        }
    }

    /// Write the ownership marker into this directory, created exclusively
    /// and flushed to the device.
    fn write_marker(&self) -> io::Result<()> {
        let name = OsStr::new(OWNERSHIP_MARKER);
        #[cfg(unix)]
        let file = unix::create_new(&self.fd, name)?;
        #[cfg(not(unix))]
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))?;
        write_and_sync(file, OWNERSHIP_MARKER_CONTENTS)
    }

    /// Rename this directory's entry `from` to `to` only if nothing is at
    /// `to` (see [`Self::create_owned_dir`] for the one exception, an empty
    /// directory that appears at `to` on a filesystem without exclusive
    /// renames).
    fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        #[cfg(unix)]
        {
            unix::rename_new(&self.fd, from, to)
        }
        #[cfg(not(unix))]
        {
            portable::rename_new(&self.path, from, to)
        }
    }

    /// Remove this directory — `name` in `parent` — when it holds nothing
    /// but the marker, best effort: the temporary directory of a creation
    /// that failed.
    fn discard_empty(&self, parent: &ManagedDir, name: &OsStr) {
        let _marker: io::Result<()> = self.remove_file(OsStr::new(OWNERSHIP_MARKER));
        #[cfg(unix)]
        let _dir: io::Result<()> = unix::remove_empty_dir(&parent.fd, name);
        #[cfg(not(unix))]
        let _dir: io::Result<()> = portable::remove_empty_dir(&parent.path.join(name));
    }

    /// Remove the entry `name` of this directory, whatever it is: a
    /// directory with its contents, entry by entry relative to its own
    /// open handle; a symbolic link as a link, and nothing it points at —
    /// also when the link sits inside a directory being removed. A missing
    /// entry is not an error. Only lihaaf's own directories reach this
    /// (see [`OwnedDir::remove_entry`] and [`Self::remove_owned_dir`]).
    fn remove_tree(&self, name: &OsStr) -> io::Result<()> {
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

/// A directory of lihaaf's: one holding the ownership marker,
/// [`OWNERSHIP_MARKER`], as a regular file with exactly
/// [`OWNERSHIP_MARKER_CONTENTS`] (see the module docs).
///
/// Every directory lihaaf keeps between runs or removes on its own is one
/// (the directories inside it are not, and go with it), so a directory of
/// the adopter's that sits at one of lihaaf's names — or one an older
/// release created without a marker — is never changed. Only [`ManagedDir::create_owned_dir`],
/// [`ManagedDir::create_unique_owned_dir`], [`ManagedDir::ensure_owned_dir`],
/// and [`ManagedDir::ownership`] make one: the marker was written before
/// the directory appeared at its name, or read through its open handle. It
/// is a [`ManagedDir`] in every other respect.
pub(crate) struct OwnedDir {
    dir: ManagedDir,
}

impl std::ops::Deref for OwnedDir {
    type Target = ManagedDir;

    fn deref(&self) -> &ManagedDir {
        &self.dir
    }
}

impl std::fmt::Debug for OwnedDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedDir")
            .field("path", &self.dir.path)
            .finish_non_exhaustive()
    }
}

impl OwnedDir {
    /// Remove the entry `name` of this directory, whatever it is — a
    /// directory with everything in it, entry by entry relative to its own
    /// handle; a symbolic link as a link — since everything in a directory
    /// that holds lihaaf's marker is lihaaf's to reconcile (compat mode's
    /// staged overlay replaces stale entries this way). A missing entry is
    /// not an error.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::InvalidInput`] for the marker itself — named in any
    /// letter case, which on a filesystem that folds case is the marker —
    /// which only [`ManagedDir::remove_owned_dir`] removes (last); the
    /// first I/O error of the removal otherwise.
    pub(crate) fn remove_entry(&self, name: &OsStr) -> io::Result<()> {
        if name.eq_ignore_ascii_case(OWNERSHIP_MARKER) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "`{}` is lihaaf's ownership marker, removed only with its directory",
                    self.dir.path.join(name).display()
                ),
            ));
        }
        self.dir.remove_tree(name)
    }
}

/// What [`ManagedDir::ownership`] found at a name.
#[derive(Debug)]
pub(crate) enum Ownership {
    /// Nothing.
    Absent,
    /// A directory holding lihaaf's marker, opened.
    Owned(OwnedDir),
    /// Anything else: an entry that is not a directory holding the marker.
    NotOwned(NotOwned),
}

/// An entry at a name where lihaaf would open, create, or remove a
/// directory of its own that is not one: no directory holding lihaaf's
/// marker, whether it is someone else's or lihaaf's own with the marker
/// taken away by a removal that was interrupted (see
/// [`Found::EmptyUnmarked`]). lihaaf leaves it as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotOwned {
    /// The entry's path.
    pub(crate) path: PathBuf,
    /// What is there.
    pub(crate) found: Found,
}

/// What a [`NotOwned`] entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    /// A directory without the ownership marker that holds something.
    Unmarked,
    /// A directory without the ownership marker that holds nothing: what a
    /// removal of lihaaf's leaves behind when it is interrupted between the
    /// marker's removal and the directory's (or an empty directory created
    /// there otherwise). Deleting it loses nothing.
    EmptyUnmarked,
    /// A directory whose marker entry is not a regular file (a symbolic
    /// link, a directory, a FIFO).
    MarkerNotAFile,
    /// A directory whose marker file holds other bytes.
    MarkerMismatch,
    /// A symbolic link (on Windows, also a junction).
    Symlink,
    /// A file, FIFO, socket, or device.
    NotADirectory,
}

impl std::fmt::Display for NotOwned {
    /// The entry and what it is: `` `/w/target/lihaaf` is a directory
    /// without lihaaf's `.lihaaf-owned` marker ``.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path.display();
        match self.found {
            Found::Unmarked => write!(
                f,
                "`{path}` is a directory without lihaaf's `{OWNERSHIP_MARKER}` marker"
            ),
            Found::EmptyUnmarked => write!(
                f,
                "`{path}` is an empty directory without lihaaf's `{OWNERSHIP_MARKER}` marker (a \
                 removal by lihaaf that is interrupted after it takes the marker away leaves one \
                 behind; it holds nothing: delete it by hand)"
            ),
            Found::MarkerNotAFile => write!(
                f,
                "`{path}` is a directory whose `{OWNERSHIP_MARKER}` is not a regular file"
            ),
            Found::MarkerMismatch => write!(
                f,
                "`{path}` is a directory whose `{OWNERSHIP_MARKER}` is not the marker lihaaf \
                 writes"
            ),
            Found::Symlink => write!(
                f,
                "`{path}` is a symbolic link (lihaaf does not follow links inside the \
                 directories it manages)"
            ),
            Found::NotADirectory => write!(f, "`{path}` is a file, not a directory"),
        }
    }
}

/// Why lihaaf did not open, create, or remove a directory of its own.
#[derive(Debug)]
pub(crate) enum OwnedDirError {
    /// Something other than a directory of lihaaf's is at the name;
    /// nothing in it, or behind it, was touched.
    NotOwned(NotOwned),
    /// An I/O error.
    Io(io::Error),
}

impl From<io::Error> for OwnedDirError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for OwnedDirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOwned(entry) => write!(f, "{entry}; lihaaf leaves it as it is"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

/// Where the directory a removal was working on is, as far as a lookup of
/// the name it had can tell (see [`Whereabouts::of`]).
#[derive(Debug)]
enum Whereabouts {
    /// The name names the directory.
    AtName,
    /// The name no longer names the directory: nothing is there, or
    /// another entry is.
    NotAtName,
    /// The lookup failed, so whether the directory is still at the name is
    /// not known; the error says why.
    Unverified(io::Error),
}

impl Whereabouts {
    /// Where the directory whose identity was `identity` is, given
    /// `lookup`, the result of opening the directory now at the name it
    /// had ([`ManagedDir::open_existing_dir`]): the directory is at the
    /// name when the one there has its identity (where the platform reports
    /// no identities, any directory there counts), and not at it when
    /// nothing, another kind of entry, or another directory is, or the
    /// lookup finds the name missing. Any other failure of the lookup says
    /// nothing about where the directory is.
    fn of(lookup: io::Result<Option<ManagedDir>>, identity: Option<FileIdentity>) -> Self {
        match lookup {
            Ok(Some(dir)) if dir.identity == identity => Self::AtName,
            Ok(_) => Self::NotAtName,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::NotAtName,
            Err(error) => Self::Unverified(error),
        }
    }
}

/// A removal of a directory of lihaaf's that failed after it may have
/// taken the directory's marker away, and that could not put the marker
/// back. Without its marker the directory is refused by every later run,
/// so the message says how to clear it where the directory is still at its
/// name, and says so where that could not be told.
/// [`ManagedDir::remove_owned_dir`] returns it as the payload of an I/O
/// error of the removal's kind.
#[derive(Debug)]
struct MarkerNotRestored {
    /// The directory, as lihaaf named it.
    path: PathBuf,
    /// Whether that name still names the directory.
    whereabouts: Whereabouts,
    /// Why the removal failed.
    error: io::Error,
    /// Why the marker could not be put back.
    restore: io::Error,
}

impl std::fmt::Display for MarkerNotRestored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            path,
            whereabouts,
            error,
            restore,
        } = self;
        let path = path.display();
        match whereabouts {
            Whereabouts::AtName => write!(
                f,
                "{error}; and lihaaf could not put its `{OWNERSHIP_MARKER}` marker back into \
                 `{path}` ({restore}), so it now refuses that directory as one without its \
                 marker: delete the directory by hand (anything left in it is what lihaaf was \
                 removing) and run again"
            ),
            Whereabouts::NotAtName => write!(
                f,
                "{error}; and lihaaf could not put its `{OWNERSHIP_MARKER}` marker back into \
                 the directory it was removing, which is no longer at `{path}` ({restore})"
            ),
            Whereabouts::Unverified(lookup) => write!(
                f,
                "{error}; and lihaaf could not put its `{OWNERSHIP_MARKER}` marker back into \
                 the directory it was removing ({restore}), and could not verify whether that \
                 directory is still at `{path}` ({lookup}): if it is, lihaaf refuses it as one \
                 without its marker until it is deleted"
            ),
        }
    }
}

/// Its message includes the underlying errors, so it names no source.
impl std::error::Error for MarkerNotRestored {}

/// The entries of a directory of lihaaf's, in the order its removal
/// ([`ManagedDir::remove_owned_dir`]) takes them.
#[derive(Debug, PartialEq, Eq)]
struct RemovalOrder {
    /// Every entry but the marker, in the order listed.
    entries: Vec<OsString>,
    /// Every name that spells [`OWNERSHIP_MARKER`] in another letter case,
    /// in the order listed, then the marker's own name. On a filesystem
    /// that folds case such a name is the marker itself (the listing
    /// shows the name in the case it was created in), so none of them goes
    /// before an entry of `entries`. The marker's own name is last even
    /// when the listing does not show it; removing it then finds nothing.
    marker: Vec<OsString>,
}

/// Sort `names`, the entries of a directory of lihaaf's, for its removal
/// (see [`RemovalOrder`]).
fn removal_order(names: Vec<OsString>) -> RemovalOrder {
    let own = OsStr::new(OWNERSHIP_MARKER);
    let (mut marker, entries): (Vec<OsString>, Vec<OsString>) = names
        .into_iter()
        .filter(|name| name != own)
        .partition(|name| name.eq_ignore_ascii_case(own));
    marker.push(own.to_os_string());
    RemovalOrder { entries, marker }
}

/// `prefix` followed by 16 random hex digits (see [`temp_name`]).
fn unique_name(prefix: &str) -> OsString {
    let random = temp_name();
    let suffix = random.to_string_lossy();
    OsString::from(format!(
        "{prefix}{}",
        suffix.trim_start_matches(TEMP_PREFIX)
    ))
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

    /// Remove the entry `name` of `dir`, which is not a directory, as
    /// itself: a symbolic link as a link.
    pub(super) fn remove_non_directory(dir: &OwnedFd, name: &OsStr) -> io::Result<()> {
        match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Remove the empty directory `name` of `dir`; a directory that is not
    /// empty is an error, never emptied here.
    pub(super) fn remove_empty_dir(dir: &OwnedFd, name: &OsStr) -> io::Result<()> {
        match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// The bytes of the regular file `name` of `dir` (`path` names it in
    /// the error for anything else), at most one more than the ownership
    /// marker holds, so a large file is never read whole.
    pub(super) fn read_marker(dir: &OwnedFd, name: &OsStr, path: &Path) -> io::Result<Vec<u8>> {
        use std::io::Read;

        let limit = super::OWNERSHIP_MARKER_CONTENTS.len() + 1;
        let mut bytes = Vec::with_capacity(limit);
        open_regular_at(dir, name, path)?
            .take(limit as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Rename the entry `from` of `dir` to `to` only when nothing is at
    /// `to`: in one exclusive rename where the platform and the filesystem
    /// have one (Linux's `RENAME_NOREPLACE`, Apple's `RENAME_EXCL`), and
    /// otherwise as [`rename_after_lookup`] does — which can replace an
    /// empty directory that another program creates at `to` at the same
    /// moment.
    pub(super) fn rename_new(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        match rename_exclusive(dir, from, to) {
            Some(renamed) => renamed,
            None => rename_after_lookup(dir, from, to),
        }
    }

    /// [`rename_new`] for a filesystem or platform without exclusive
    /// renames: `to` is looked up, and `from` renamed to it when nothing is
    /// there. Between the two steps another program can create an entry at
    /// `to`. If that entry is a file, a symbolic link, or a directory that
    /// holds anything, the rename fails and replaces nothing; if it is an
    /// empty directory — the only entry a rename can replace with a
    /// directory — the rename replaces it, and nothing is lost. A directory
    /// lihaaf creates holds its marker from the start and is never empty,
    /// so lihaaf sessions never replace one another's this way.
    pub(super) fn rename_after_lookup(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        rename_after_lookup_with(dir, from, to, || {})
    }

    /// [`rename_after_lookup`] with `between` run between the lookup and
    /// the rename, so tests can stand in for another program there.
    pub(super) fn rename_after_lookup_with(
        dir: &OwnedFd,
        from: &OsStr,
        to: &OsStr,
        between: impl FnOnce(),
    ) -> io::Result<()> {
        if entry_kind(dir, to)?.is_some() {
            return Err(name_taken());
        }
        between();
        match rustix::fs::renameat(dir, from, dir, to) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR | Errno::ISDIR) => Err(name_taken()),
            Err(error) => Err(error.into()),
        }
    }

    /// The error for a rename onto a name that is taken.
    fn name_taken() -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the name was taken while lihaaf created its directory",
        )
    }

    /// [`rename_new`] as one exclusive rename; `None` when the filesystem
    /// has none.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn rename_exclusive(dir: &OwnedFd, from: &OsStr, to: &OsStr) -> Option<io::Result<()>> {
        match rustix::fs::renameat_with(dir, from, dir, to, rustix::fs::RenameFlags::NOREPLACE) {
            Ok(()) => Some(Ok(())),
            Err(Errno::EXIST) => Some(Err(name_taken())),
            // A filesystem without the flag. (`ENOTSUP` and `EOPNOTSUPP`
            // are one value on some platforms.)
            Err(errno)
                if [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP]
                    .contains(&errno) =>
            {
                None
            }
            Err(error) => Some(Err(error.into())),
        }
    }

    /// [`rename_new`] as one exclusive rename: this platform has none.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    fn rename_exclusive(_: &OwnedFd, _: &OsStr, _: &OsStr) -> Option<io::Result<()>> {
        None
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

    pub(super) fn remove_non_directory(path: &Path) -> io::Result<()> {
        let removed = match entry_kind(path)? {
            None => return Ok(()),
            // Windows removes a link to a directory as a directory; the
            // second attempt reports the error when neither applies.
            Some(super::EntryKind::Symlink) => {
                std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
            }
            Some(_) => std::fs::remove_file(path),
        };
        match removed {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    pub(super) fn remove_empty_dir(path: &Path) -> io::Result<()> {
        match std::fs::remove_dir(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    pub(super) fn read_marker(path: &Path) -> io::Result<Vec<u8>> {
        use std::io::Read;

        if entry_kind(path)? != Some(super::EntryKind::File) {
            return Err(super::not_a_regular_file(path));
        }
        let limit = super::OWNERSHIP_MARKER_CONTENTS.len() + 1;
        let mut bytes = Vec::with_capacity(limit);
        File::open(path)?
            .take(limit as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// See the Unix implementation; here the lookup always precedes the
    /// rename, and what the rename does with an entry that appears at `to`
    /// in between is the platform's (see `std::fs::rename`).
    pub(super) fn rename_new(dir: &Path, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let destination = dir.join(to);
        let taken = || {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the name was taken while lihaaf created its directory",
            )
        };
        if entry_kind(&destination)?.is_some() {
            return Err(taken());
        }
        match std::fs::rename(dir.join(from), &destination) {
            // Taken between the lookup and the rename.
            Err(_) if matches!(entry_kind(&destination), Ok(Some(_))) => Err(taken()),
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

    /// Removal deletes lihaaf's tree but never what a link inside it
    /// points at; a link at a name is removed as a link.
    #[cfg(unix)]
    #[test]
    fn removal_does_not_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("sentinel"), b"precious").unwrap();
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        dir.create_owned_dir(OsStr::new("tree")).unwrap();
        let tree = tmp.path().join("tree/nested");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("file"), b"bytes").unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("top-link")).unwrap();

        dir.remove_owned_dir(OsStr::new("tree")).unwrap();
        dir.remove_file(OsStr::new("top-link")).unwrap();
        dir.remove_owned_dir(OsStr::new("absent")).unwrap();
        dir.remove_file(OsStr::new("absent")).unwrap();

        assert!(!tmp.path().join("tree").exists());
        assert!(tmp.path().join("top-link").symlink_metadata().is_err());
        assert_eq!(
            std::fs::read(outside.path().join("sentinel")).unwrap(),
            b"precious"
        );
    }

    /// The handle keeps naming the directory that was opened: replacing a
    /// path component afterwards cannot redirect a removal, even to a
    /// directory that carries the marker too.
    #[cfg(unix)]
    #[test]
    fn operations_stay_in_the_opened_directory_when_its_path_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        ManagedDir::open_root(outside.path())
            .unwrap()
            .create_owned_dir(OsStr::new("victim"))
            .unwrap();
        std::fs::write(outside.path().join("victim/sentinel"), b"precious").unwrap();
        let managed = tmp.path().join("managed");
        std::fs::create_dir(&managed).unwrap();

        let dir = ManagedDir::open_root(&managed).unwrap();
        dir.create_owned_dir(OsStr::new("victim")).unwrap();
        std::fs::rename(&managed, tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &managed).unwrap();
        dir.remove_owned_dir(OsStr::new("victim")).unwrap();

        assert!(!tmp.path().join("moved/victim").exists());
        assert_eq!(
            std::fs::read(outside.path().join("victim/sentinel")).unwrap(),
            b"precious"
        );
    }

    /// Entries of `dir`, sorted.
    fn names(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<OsString> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    /// A directory lihaaf creates holds the marker, exactly, from the
    /// moment it appears; its temporary name is gone; a taken name is
    /// refused (a file, a link, a directory, lihaaf's or not) and leaves
    /// nothing behind.
    #[test]
    fn owned_directories_hold_the_marker_from_the_moment_they_appear() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let owned = root.create_owned_dir(OsStr::new("owned")).unwrap();
        assert_eq!(owned.path(), tmp.path().join("owned"));
        assert_eq!(
            std::fs::read(tmp.path().join("owned").join(OWNERSHIP_MARKER)).unwrap(),
            OWNERSHIP_MARKER_CONTENTS
        );
        assert_eq!(names(&tmp.path().join("owned")), [OWNERSHIP_MARKER]);
        // The handle is the directory at its own name.
        owned.write_file_new(OsStr::new("inside"), b"x").unwrap();
        assert!(tmp.path().join("owned/inside").is_file());

        std::fs::write(tmp.path().join("a-file"), b"").unwrap();
        std::fs::create_dir(tmp.path().join("a-dir")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("gone"), tmp.path().join("a-link")).unwrap();
        for taken in ["owned", "a-file", "a-dir", "a-link"] {
            if cfg!(not(unix)) && taken == "a-link" {
                continue;
            }
            let error = root.create_owned_dir(OsStr::new(taken)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{taken}");
        }
        assert!(!tmp.path().join("a-dir").join(OWNERSHIP_MARKER).exists());
        assert!(!tmp.path().join("gone").exists());

        let (name, unique) = root.create_unique_owned_dir("lihaaf-session-").unwrap();
        assert!(
            name.to_string_lossy().starts_with("lihaaf-session-"),
            "{name:?}"
        );
        assert_eq!(unique.path(), tmp.path().join(&name));
        assert!(matches!(
            root.ownership(&name).unwrap(),
            Ownership::Owned(_)
        ));
        assert!(
            temporaries(tmp.path()).is_empty(),
            "{:?}",
            names(tmp.path())
        );
    }

    /// Whose a directory is, read from the opened directory: the marker
    /// must be a regular file holding exactly lihaaf's line — not a link to
    /// one, a directory, a FIFO, another line, or lihaaf's line with more
    /// after it — and a link or a file at the name is no directory of
    /// lihaaf's.
    #[cfg(unix)]
    #[test]
    fn ownership_is_read_from_the_marker_of_the_opened_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        root.create_owned_dir(OsStr::new("owned")).unwrap();
        let real_marker = tmp.path().join("owned").join(OWNERSHIP_MARKER);
        let seed = |name: &str, marker: &dyn Fn(&Path)| {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            marker(&dir.join(OWNERSHIP_MARKER));
        };
        seed("unmarked", &|marker| {
            std::fs::write(marker.with_file_name("kept"), b"").unwrap();
        });
        seed("empty", &|_| {});
        seed("linked-marker", &|marker| {
            std::os::unix::fs::symlink(&real_marker, marker).unwrap();
        });
        seed("marker-dir", &|marker| std::fs::create_dir(marker).unwrap());
        seed("marker-fifo", &|marker| {
            rustix::fs::mkfifoat(rustix::fs::CWD, marker, rustix::fs::Mode::RUSR).unwrap();
        });
        seed("other-line", &|marker| {
            std::fs::write(marker, b"lihaaf created this directory\n").unwrap();
        });
        seed("longer", &|marker| {
            let mut bytes = OWNERSHIP_MARKER_CONTENTS.to_vec();
            bytes.extend_from_slice(b"and more\n");
            std::fs::write(marker, bytes).unwrap();
        });
        std::os::unix::fs::symlink(tmp.path().join("owned"), tmp.path().join("link")).unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();

        let found = |name: &str| match root.ownership(OsStr::new(name)).unwrap() {
            Ownership::NotOwned(entry) => {
                assert_eq!(entry.path, tmp.path().join(name));
                Some(entry.found)
            }
            Ownership::Owned(dir) => {
                assert_eq!(dir.path(), tmp.path().join(name));
                None
            }
            Ownership::Absent => panic!("{name} is there"),
        };
        assert_eq!(found("owned"), None);
        assert_eq!(found("unmarked"), Some(Found::Unmarked));
        assert_eq!(found("empty"), Some(Found::EmptyUnmarked));
        assert_eq!(found("linked-marker"), Some(Found::MarkerNotAFile));
        assert_eq!(found("marker-dir"), Some(Found::MarkerNotAFile));
        assert_eq!(found("marker-fifo"), Some(Found::MarkerNotAFile));
        assert_eq!(found("other-line"), Some(Found::MarkerMismatch));
        assert_eq!(found("longer"), Some(Found::MarkerMismatch));
        assert_eq!(found("link"), Some(Found::Symlink));
        assert_eq!(found("file"), Some(Found::NotADirectory));
        assert!(matches!(
            root.ownership(OsStr::new("absent")).unwrap(),
            Ownership::Absent
        ));
    }

    /// Only lihaaf's own directories are removed with their contents.
    /// Anything else at the name — a directory without the marker, a link
    /// to lihaaf's directory, a file — is refused, and every byte in it or
    /// behind it stays.
    #[cfg(unix)]
    #[test]
    fn only_lihaafs_own_directories_are_removed_with_their_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let owned = root.create_owned_dir(OsStr::new("owned")).unwrap();
        owned
            .write_file_new(OsStr::new("kept"), b"precious")
            .unwrap();
        std::fs::create_dir(tmp.path().join("unmarked")).unwrap();
        std::fs::write(tmp.path().join("unmarked/sentinel"), b"precious").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("owned"), tmp.path().join("link")).unwrap();
        std::fs::write(tmp.path().join("file"), b"precious").unwrap();

        for (name, found) in [
            ("unmarked", Found::Unmarked),
            ("link", Found::Symlink),
            ("file", Found::NotADirectory),
        ] {
            match root.remove_owned_dir(OsStr::new(name)) {
                Err(OwnedDirError::NotOwned(entry)) => {
                    assert_eq!(entry.found, found, "{name}");
                    assert!(entry.to_string().contains(name), "{entry}");
                }
                other => panic!("{name}: expected NotOwned, got {other:?}"),
            }
        }
        assert_eq!(
            std::fs::read(tmp.path().join("unmarked/sentinel")).unwrap(),
            b"precious"
        );
        assert!(
            tmp.path()
                .join("link")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(tmp.path().join("owned/kept")).unwrap(),
            b"precious"
        );
        assert_eq!(std::fs::read(tmp.path().join("file")).unwrap(), b"precious");

        drop(owned);
        root.remove_owned_dir(OsStr::new("owned")).unwrap();
        assert!(!tmp.path().join("owned").exists());
        root.remove_owned_dir(OsStr::new("owned")).unwrap();
    }

    /// A removal that stops part-way — an entry that cannot be removed —
    /// leaves the marker, so the directory is still lihaaf's, and the next
    /// removal finishes it.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_stops_part_way_leaves_the_marker() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` reads no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not stop root, so the removal cannot be
            // made to fail this way.
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        root.create_owned_dir(OsStr::new("owned")).unwrap();
        let stuck = tmp.path().join("owned/stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("file"), b"").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = root.remove_owned_dir(OsStr::new("owned"));
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(failed, Err(OwnedDirError::Io(_))), "{failed:?}");
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::Owned(_)
        ));
        root.remove_owned_dir(OsStr::new("owned")).unwrap();
        assert!(!tmp.path().join("owned").exists());
    }

    /// A name that spells the marker's in another letter case is the marker
    /// on a filesystem that folds case, so a removal takes it after every
    /// other entry, with the other spellings; the marker's own name comes
    /// last, also when the listing spells it otherwise.
    #[test]
    fn removal_order_puts_every_spelling_of_the_marker_after_every_other_entry() {
        let names =
            |names: &[&str]| -> Vec<OsString> { names.iter().map(OsString::from).collect() };
        assert_eq!(
            removal_order(names(&[
                ".LIHAAF-OWNED",
                "a",
                OWNERSHIP_MARKER,
                "b",
                ".Lihaaf-Owned",
                ".lihaaf-owned-not",
            ])),
            RemovalOrder {
                entries: names(&["a", "b", ".lihaaf-owned-not"]),
                marker: names(&[".LIHAAF-OWNED", ".Lihaaf-Owned", OWNERSHIP_MARKER]),
            }
        );
        // As a filesystem that folds case lists the marker it created in
        // another case.
        assert_eq!(
            removal_order(names(&["a", ".LIHAAF-OWNED"])),
            RemovalOrder {
                entries: names(&["a"]),
                marker: names(&[".LIHAAF-OWNED", OWNERSHIP_MARKER]),
            }
        );
        assert_eq!(
            removal_order(Vec::new()),
            RemovalOrder {
                entries: Vec::new(),
                marker: names(&[OWNERSHIP_MARKER]),
            }
        );
    }

    /// Removes the entry `entry` of `dir` as a filesystem that folds letter
    /// case does: a name that spells the marker's in another case is the
    /// marker, so removing it removes the marker too.
    fn remove_folding_case(dir: &ManagedDir, entry: &OsStr) -> io::Result<()> {
        dir.remove_tree(entry)?;
        if entry.eq_ignore_ascii_case(OWNERSHIP_MARKER) {
            dir.remove_tree(OsStr::new(OWNERSHIP_MARKER))?;
        }
        Ok(())
    }

    /// Whether names in `dir` that differ only in letter case are one name,
    /// as on a filesystem that folds case (the default on macOS and
    /// Windows): found by creating a file there and looking for it under
    /// its name in capitals, then removing it. `dir` is left as it was.
    fn folds_letter_case(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        std::fs::write(&probe, b"").unwrap();
        let folds = dir.join("CASE-PROBE").symlink_metadata().is_ok();
        std::fs::remove_file(&probe).unwrap();
        folds
    }

    /// On a filesystem that folds case (simulated), the marker may be
    /// listed in another case. A removal still takes it after every other
    /// entry, so one that fails on any other entry leaves the directory
    /// lihaaf's — every spelling of the marker in place — and the next
    /// removal finishes it.
    ///
    /// Another spelling of the marker's name is an entry of its own only
    /// where names are case-sensitive. Where the filesystem folds case it
    /// would be the marker itself — writing it would collide with the
    /// marker, or truncate it — so none is written: the marker is the only
    /// spelling listed, and the order of its removal is still checked.
    #[test]
    fn a_removal_takes_the_marker_last_in_every_letter_case() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let owned = root.create_owned_dir(OsStr::new("owned")).unwrap();
        // Spellings of the marker, each written after the entry whose number
        // is given, among enough other entries that no listing order puts
        // them after all of those by chance.
        let spellings: Vec<(usize, &str)> = if folds_letter_case(owned.path()) {
            Vec::new()
        } else {
            vec![(3, ".LIHAAF-OWNED"), (7, ".Lihaaf-Owned")]
        };
        let others: Vec<String> = (0..12).map(|n| format!("entry-{n}")).collect();
        for (n, name) in others.iter().enumerate() {
            owned.write_file_new(OsStr::new(name), b"").unwrap();
            for (_, spelling) in spellings.iter().filter(|(after, _)| *after == n) {
                owned.write_file_new(OsStr::new(spelling), b"").unwrap();
            }
        }
        drop(owned);

        let is_marker = |name: &OsStr| name.eq_ignore_ascii_case(OWNERSHIP_MARKER);
        // A failure on whichever other entry comes first.
        let mut failed_on = None;
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            if !is_marker(entry) && failed_on.is_none() {
                failed_on = Some(entry.to_os_string());
                return Err(io::Error::other("cannot remove it"));
            }
            remove_folding_case(dir, entry)
        });
        assert!(matches!(failed, Err(OwnedDirError::Io(_))), "{failed:?}");
        assert!(failed_on.is_some());
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::Owned(_)
        ));
        for (_, spelling) in &spellings {
            assert!(
                tmp.path().join("owned").join(spelling).exists(),
                "{spelling}"
            );
        }
        assert_marked(&tmp.path().join("owned"));

        let mut seen = Vec::new();
        root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            seen.push(entry.to_os_string());
            remove_folding_case(dir, entry)
        })
        .unwrap();
        assert!(!tmp.path().join("owned").exists());
        let first_marker = seen
            .iter()
            .position(|name| is_marker(name))
            .expect("the marker is removed");
        assert!(
            seen[..first_marker].iter().all(|name| !is_marker(name))
                && seen[first_marker..].iter().all(|name| is_marker(name)),
            "{seen:?}"
        );
        assert_eq!(first_marker, others.len(), "{seen:?}");
        assert_eq!(
            seen.last().map(OsString::as_os_str),
            Some(OsStr::new(OWNERSHIP_MARKER))
        );
    }

    /// A directory `owned` of lihaaf's under `root`, holding `entry`.
    fn owned_with_an_entry(root: &ManagedDir) {
        root.create_owned_dir(OsStr::new("owned"))
            .unwrap()
            .write_file_new(OsStr::new("entry"), b"")
            .unwrap();
    }

    /// The marker of the directory at `path` is lihaaf's, exactly.
    fn assert_marked(path: &Path) {
        assert_eq!(
            std::fs::read(path.join(OWNERSHIP_MARKER)).unwrap(),
            OWNERSHIP_MARKER_CONTENTS,
            "{}",
            path.display()
        );
    }

    /// A removal that fails after taking the marker away puts the marker
    /// back, whichever step failed, so the directory stays lihaaf's and the
    /// next removal finishes it: the directory that cannot be removed
    /// (something was written into it meanwhile), a step after a spelling
    /// of the marker that was the marker (on a filesystem that folds case),
    /// and a directory moved away from its name — whose marker goes back
    /// into it wherever it is, while what took its name is left alone.
    #[cfg(unix)]
    #[test]
    fn a_removal_that_fails_after_taking_the_marker_puts_it_back() {
        let own = OsStr::new(OWNERSHIP_MARKER);

        // The directory gains an entry once the marker is gone.
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            dir.remove_tree(entry)?;
            if entry == own {
                dir.write_file_new(OsStr::new("late"), b"")?;
            }
            Ok(())
        });
        match failed {
            Err(OwnedDirError::Io(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{error}")
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert_marked(&tmp.path().join("owned"));
        assert!(tmp.path().join("owned/late").exists());
        root.remove_owned_dir(OsStr::new("owned")).unwrap();
        assert!(!tmp.path().join("owned").exists());

        // On a filesystem that folds case (simulated), the marker went with
        // its other spelling; the step for its own name fails. Where the
        // filesystem folds case, that spelling would be the marker itself,
        // and writing it would truncate the marker: none is written, and
        // the step for the marker's own name takes it and then fails.
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        let folds = folds_letter_case(&tmp.path().join("owned"));
        if !folds {
            std::fs::write(tmp.path().join("owned/.LIHAAF-OWNED"), b"").unwrap();
        }
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            if entry == own {
                if folds {
                    dir.remove_tree(entry)?;
                }
                return Err(io::Error::other("cannot remove the marker"));
            }
            remove_folding_case(dir, entry)
        });
        match failed {
            Err(OwnedDirError::Io(error)) => {
                assert_eq!(error.to_string(), "cannot remove the marker")
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert_marked(&tmp.path().join("owned"));
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::Owned(_)
        ));

        // The directory is moved away, and another takes its name, once the
        // marker is gone.
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            dir.remove_tree(entry)?;
            if entry == own {
                std::fs::rename(tmp.path().join("owned"), tmp.path().join("moved"))?;
                std::fs::create_dir(tmp.path().join("owned"))?;
            }
            Ok(())
        });
        match failed {
            Err(OwnedDirError::Io(error)) => {
                assert!(error.to_string().contains("was replaced"), "{error}")
            }
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert_marked(&tmp.path().join("moved"));
        assert_eq!(names(&tmp.path().join("owned")), Vec::<OsString>::new());
    }

    /// When the marker can be neither found nor written back, the error of
    /// the removal says so, as well as what failed. When the directory is
    /// still at its name, the error says lihaaf now refuses it and that it
    /// must be deleted by hand; when something else took the name, it does
    /// not point at that.
    #[cfg(unix)]
    #[test]
    fn a_marker_that_cannot_be_put_back_is_part_of_the_error() {
        let own = OsStr::new(OWNERSHIP_MARKER);
        // Once the marker is gone, a directory takes its name — so the
        // directory cannot be removed, and no marker can be written there.
        let block_the_marker = |dir: &ManagedDir| -> io::Result<()> {
            dir.create_dir_new(own)?
                .write_file_new(OsStr::new("inside"), b"")
        };

        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            dir.remove_tree(entry)?;
            if entry == own {
                block_the_marker(dir)?;
            }
            Ok(())
        });
        let error = match failed {
            Err(OwnedDirError::Io(error)) => error,
            other => panic!("expected an I/O error, got {other:?}"),
        };
        assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty, "{error}");
        let message = error.to_string();
        let path = tmp.path().join("owned");
        for expected in [
            "irectory not empty".to_string(),
            format!("could not put its `{OWNERSHIP_MARKER}` marker back"),
            format!("`{}`", path.display()),
            "is not a regular file".to_string(),
            "delete the directory by hand".to_string(),
        ] {
            assert!(message.contains(&expected), "{expected:?} in: {message}");
        }
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::NotOwned(_)
        ));

        // The directory moved away and another took its name.
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            dir.remove_tree(entry)?;
            if entry == own {
                block_the_marker(dir)?;
                std::fs::rename(tmp.path().join("owned"), tmp.path().join("moved"))?;
                std::fs::create_dir(tmp.path().join("owned"))?;
            }
            Ok(())
        });
        let message = match failed {
            Err(OwnedDirError::Io(error)) => error.to_string(),
            other => panic!("expected an I/O error, got {other:?}"),
        };
        for expected in ["was replaced", "could not put its", "no longer at"] {
            assert!(message.contains(expected), "{expected:?} in: {message}");
        }
        assert!(!message.contains("by hand"), "{message}");
        assert_eq!(names(&tmp.path().join("owned")), Vec::<OsString>::new());
    }

    /// Where a directory is is told from the lookup of the name it had: at
    /// the name when the directory found there has its identity (where the
    /// platform reports one); not at it when nothing, a file, another
    /// directory, or a missing name is found; and not known when the lookup
    /// fails any other way.
    #[test]
    fn whereabouts_follow_the_lookup_of_the_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let owned = root.create_owned_dir(OsStr::new("owned")).unwrap();
        std::fs::create_dir(tmp.path().join("other")).unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();
        let whereabouts =
            |lookup: io::Result<Option<ManagedDir>>| Whereabouts::of(lookup, owned.identity());
        let lookup = |name: &str| root.open_existing_dir(OsStr::new(name));

        assert!(matches!(whereabouts(lookup("owned")), Whereabouts::AtName));
        for name in ["absent", "file"] {
            assert!(
                matches!(whereabouts(lookup(name)), Whereabouts::NotAtName),
                "{name}"
            );
        }
        assert!(matches!(
            whereabouts(Err(io::ErrorKind::NotFound.into())),
            Whereabouts::NotAtName
        ));
        // Only a platform that reports identities tells two directories
        // apart.
        if owned.identity().is_some() {
            assert!(matches!(
                whereabouts(lookup("other")),
                Whereabouts::NotAtName
            ));
        }
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
            match whereabouts(Err(kind.into())) {
                Whereabouts::Unverified(error) => assert_eq!(error.kind(), kind),
                other => panic!("{kind:?}: expected the lookup's error, got {other:?}"),
            }
        }
    }

    /// The error of a marker that cannot be put back says where the
    /// directory is, as far as that could be told: still at its name, with
    /// how to clear it; no longer there; or not verified, which claims
    /// neither that it is there nor that it is gone.
    #[test]
    fn a_marker_that_cannot_be_put_back_says_where_the_directory_is() {
        let message = |whereabouts| {
            MarkerNotRestored {
                path: PathBuf::from("/w/target/lihaaf"),
                whereabouts,
                error: io::Error::other("cannot remove it"),
                restore: io::Error::other("cannot write it"),
            }
            .to_string()
        };
        let common = [
            "cannot remove it".to_string(),
            format!("could not put its `{OWNERSHIP_MARKER}` marker back"),
            "cannot write it".to_string(),
            "`/w/target/lihaaf`".to_string(),
        ];

        let at_name = message(Whereabouts::AtName);
        for expected in common.iter().map(String::as_str).chain([
            "refuses that directory",
            "delete the directory by hand",
            "run again",
        ]) {
            assert!(at_name.contains(expected), "{expected:?} in: {at_name}");
        }
        for unexpected in ["no longer at", "verify"] {
            assert!(
                !at_name.contains(unexpected),
                "{unexpected:?} in: {at_name}"
            );
        }

        let not_at_name = message(Whereabouts::NotAtName);
        for expected in common
            .iter()
            .map(String::as_str)
            .chain(["is no longer at `/w/target/lihaaf`"])
        {
            assert!(
                not_at_name.contains(expected),
                "{expected:?} in: {not_at_name}"
            );
        }
        for unexpected in ["by hand", "verify"] {
            assert!(
                !not_at_name.contains(unexpected),
                "{unexpected:?} in: {not_at_name}"
            );
        }

        let unverified = message(Whereabouts::Unverified(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot look it up",
        )));
        for expected in common.iter().map(String::as_str).chain([
            "could not verify whether that directory is still at `/w/target/lihaaf`",
            "cannot look it up",
            "if it is, lihaaf refuses it",
        ]) {
            assert!(
                unverified.contains(expected),
                "{expected:?} in: {unverified}"
            );
        }
        for unexpected in ["no longer at", "by hand"] {
            assert!(
                !unverified.contains(unexpected),
                "{unexpected:?} in: {unverified}"
            );
        }
    }

    /// When the marker cannot be put back and the lookup of the directory's
    /// name fails, the error says that it could not verify where the
    /// directory is: neither that it is gone nor that it is there to be
    /// deleted.
    #[cfg(unix)]
    #[test]
    fn a_marker_that_cannot_be_put_back_says_when_the_directory_cannot_be_found() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` reads no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not stop root, so the lookup cannot be
            // made to fail this way.
            return;
        }
        let own = OsStr::new(OWNERSHIP_MARKER);
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        owned_with_an_entry(&root);
        // Once the marker is gone, a directory takes its name, so no marker
        // can be written back, and the directory that holds lihaaf's can no
        // longer be searched, so the lookup of its name fails.
        let failed = root.remove_owned_dir_with(OsStr::new("owned"), |dir, entry| {
            dir.remove_tree(entry)?;
            if entry == own {
                dir.create_dir_new(own)?
                    .write_file_new(OsStr::new("inside"), b"")?;
                std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        });
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = match failed {
            Err(OwnedDirError::Io(error)) => error,
            other => panic!("expected an I/O error, got {other:?}"),
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        let message = error.to_string();
        let path = tmp.path().join("owned");
        for expected in [
            format!("could not put its `{OWNERSHIP_MARKER}` marker back"),
            format!(
                "could not verify whether that directory is still at `{}`",
                path.display()
            ),
            "ermission denied".to_string(),
        ] {
            assert!(message.contains(&expected), "{expected:?} in: {message}");
        }
        for unexpected in ["no longer at", "by hand"] {
            assert!(
                !message.contains(unexpected),
                "{unexpected:?} in: {message}"
            );
        }
        // Nothing was changed but the marker's place: the directory is
        // still there, refused as one without its marker.
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::NotOwned(_)
        ));
    }

    /// An empty directory without the marker — what a removal interrupted
    /// between the marker's removal and the directory's leaves behind — is
    /// refused like any directory without the marker, but its description
    /// says what leaves one and that it can be deleted by hand. A directory
    /// without the marker that holds anything is not described so. Neither
    /// is changed.
    #[test]
    fn an_empty_directory_without_the_marker_says_how_to_clear_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        // What the interrupted removal leaves: no entry, no marker. The
        // directories are named for nothing the message says, so that what
        // it says is not found in the path it names.
        root.create_owned_dir(OsStr::new("hollow")).unwrap();
        std::fs::remove_file(tmp.path().join("hollow").join(OWNERSHIP_MARKER)).unwrap();
        std::fs::create_dir(tmp.path().join("unmarked")).unwrap();
        std::fs::write(tmp.path().join("unmarked/kept"), b"precious").unwrap();

        let refused = |name: &str| match root.ownership(OsStr::new(name)).unwrap() {
            Ownership::NotOwned(entry) => entry,
            Ownership::Owned(_) => panic!("{name} is not lihaaf's"),
            Ownership::Absent => panic!("{name} is there"),
        };
        let hollow = refused("hollow");
        assert_eq!(hollow.found, Found::EmptyUnmarked);
        let message = hollow.to_string();
        for expected in [
            format!("`{}`", tmp.path().join("hollow").display()),
            "is an empty directory without".to_string(),
            "a removal by lihaaf that is interrupted after it takes the marker away leaves one \
             behind"
                .to_string(),
            "it holds nothing: delete it by hand".to_string(),
        ] {
            assert!(message.contains(&expected), "{expected:?} in: {message}");
        }
        let unmarked = refused("unmarked");
        assert_eq!(unmarked.found, Found::Unmarked);
        for unexpected in ["interrupted", "empty directory", "by hand"] {
            assert!(
                !unmarked.to_string().contains(unexpected),
                "{unexpected:?} in: {unmarked}"
            );
        }

        for name in ["hollow", "unmarked"] {
            assert!(
                matches!(
                    root.remove_owned_dir(OsStr::new(name)),
                    Err(OwnedDirError::NotOwned(_))
                ),
                "{name}"
            );
            assert!(
                matches!(
                    root.ensure_owned_dir(OsStr::new(name)),
                    Err(OwnedDirError::NotOwned(_))
                ),
                "{name}"
            );
        }
        assert_eq!(names(&tmp.path().join("hollow")), Vec::<OsString>::new());
        assert_eq!(names(&tmp.path().join("unmarked")), ["kept"]);
    }

    /// `ensure_owned_dir` creates lihaaf's directory once and opens it
    /// afterwards; anything else at the name is refused, never followed.
    #[cfg(unix)]
    #[test]
    fn ensured_directories_are_lihaafs_own_or_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let first = root.ensure_owned_dir(OsStr::new("owned")).unwrap();
        let again = root.ensure_owned_dir(OsStr::new("owned")).unwrap();
        assert!(first.identity().is_some());
        assert_eq!(first.identity(), again.identity());
        std::fs::create_dir(tmp.path().join("unmarked")).unwrap();
        std::fs::write(tmp.path().join("unmarked/kept"), b"").unwrap();
        std::fs::create_dir(tmp.path().join("empty")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("link")).unwrap();
        for (name, found) in [
            ("unmarked", Found::Unmarked),
            ("empty", Found::EmptyUnmarked),
            ("link", Found::Symlink),
        ] {
            match root.ensure_owned_dir(OsStr::new(name)) {
                Err(OwnedDirError::NotOwned(entry)) => assert_eq!(entry.found, found),
                other => panic!("{name}: expected NotOwned, got {other:?}"),
            }
        }
        assert_eq!(names(&tmp.path().join("unmarked")), ["kept"]);
        assert_eq!(names(&tmp.path().join("empty")), Vec::<OsString>::new());
        assert_eq!(names(outside.path()), Vec::<OsString>::new());
    }

    /// Sessions that create one directory at once all get lihaaf's
    /// directory: none ever sees it without its marker, and one directory
    /// is all that remains.
    #[test]
    fn concurrent_creators_all_get_the_one_marked_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let barrier = std::sync::Barrier::new(8);
        let identities: Vec<Option<FileIdentity>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let root = ManagedDir::open_root(tmp.path()).unwrap();
                        barrier.wait();
                        root.ensure_owned_dir(OsStr::new("lihaaf"))
                            .unwrap()
                            .identity()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert!(identities.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(names(tmp.path()), ["lihaaf"]);
        assert_eq!(names(&tmp.path().join("lihaaf")), [OWNERSHIP_MARKER]);
    }

    /// On a filesystem without exclusive renames, the name is looked up
    /// first: a file, a link, or a directory there is refused, and a free
    /// name is renamed to.
    #[cfg(unix)]
    #[test]
    fn the_rename_without_an_exclusive_flag_refuses_a_taken_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        std::fs::create_dir(tmp.path().join("from")).unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();
        std::fs::create_dir(tmp.path().join("empty-dir")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone"), tmp.path().join("link")).unwrap();
        for taken in ["file", "empty-dir", "link"] {
            let error = unix::rename_after_lookup(&root.fd, OsStr::new("from"), OsStr::new(taken))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{taken}");
        }
        unix::rename_after_lookup(&root.fd, OsStr::new("from"), OsStr::new("to")).unwrap();
        assert!(tmp.path().join("to").is_dir());
        assert!(tmp.path().join("empty-dir").is_dir());
    }

    /// On a filesystem without exclusive renames, the name is looked up
    /// before the rename, and another program can create an entry there in
    /// between (simulated). As documented, the rename then refuses a file,
    /// a symbolic link, or a directory that holds anything, each left as it
    /// was, and replaces only an empty directory.
    #[cfg(unix)]
    #[test]
    fn the_rename_without_an_exclusive_flag_replaces_only_an_empty_directory_that_appears() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        // lihaaf's directory as `create_owned_dir` renames it: never empty.
        let from = tmp.path().join("from");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join(OWNERSHIP_MARKER), OWNERSHIP_MARKER_CONTENTS).unwrap();
        let refused = |name: &str, appear: &dyn Fn(&Path)| {
            let to = tmp.path().join(name);
            let error = unix::rename_after_lookup_with(
                &root.fd,
                OsStr::new("from"),
                OsStr::new(name),
                || appear(&to),
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{name}");
        };
        refused("file", &|path| std::fs::write(path, b"theirs").unwrap());
        refused("link", &|path| {
            std::os::unix::fs::symlink(tmp.path().join("gone"), path).unwrap()
        });
        refused("full-dir", &|path| {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("theirs"), b"theirs").unwrap();
        });
        assert_eq!(std::fs::read(tmp.path().join("file")).unwrap(), b"theirs");
        assert!(
            tmp.path()
                .join("link")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
        assert_eq!(names(&tmp.path().join("full-dir")), ["theirs"]);
        assert_eq!(names(&from), [OWNERSHIP_MARKER]);

        let to = tmp.path().join("empty-dir");
        unix::rename_after_lookup_with(
            &root.fd,
            OsStr::new("from"),
            OsStr::new("empty-dir"),
            || std::fs::create_dir(&to).unwrap(),
        )
        .unwrap();
        assert_eq!(names(&to), [OWNERSHIP_MARKER]);
        assert!(!from.exists());
    }

    /// A file is removed as itself; a directory never is.
    #[test]
    fn remove_file_never_removes_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::fs::write(tmp.path().join("dir/kept"), b"").unwrap();
        std::fs::write(tmp.path().join("file"), b"").unwrap();
        let error = root.remove_file(OsStr::new("dir")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        assert!(tmp.path().join("dir/kept").exists());
        root.remove_file(OsStr::new("file")).unwrap();
        assert!(!tmp.path().join("file").exists());
    }

    /// Inside lihaaf's own directory, a stale entry of any kind is removed
    /// as itself — a tree with everything in it — but the marker is not
    /// an entry lihaaf removes on its own.
    #[test]
    fn an_owned_directory_removes_its_entries_but_not_its_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = ManagedDir::open_root(tmp.path()).unwrap();
        let owned = root.create_owned_dir(OsStr::new("owned")).unwrap();
        std::fs::create_dir_all(tmp.path().join("owned/stale/nested")).unwrap();
        std::fs::write(tmp.path().join("owned/stale/nested/file"), b"").unwrap();
        owned.remove_entry(OsStr::new("stale")).unwrap();
        assert!(!tmp.path().join("owned/stale").exists());
        // In another letter case too: on a filesystem that folds case,
        // that name is the marker.
        for marker in [OWNERSHIP_MARKER, ".LIHAAF-OWNED", ".Lihaaf-Owned"] {
            let error = owned.remove_entry(OsStr::new(marker)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{marker}");
        }
        assert!(matches!(
            root.ownership(OsStr::new("owned")).unwrap(),
            Ownership::Owned(_)
        ));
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
