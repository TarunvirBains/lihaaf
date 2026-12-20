//! `.stderr` snapshot file I/O + `--bless` semantics.
//!
//! ## Byte-determinism
//!
//! Snapshots are written with LF line endings on every platform and a
//! final newline. They are rewritten in full (no append; no in-place
//! edit). [`bless()`] enforces both invariants.
//!
//! ## `--bless` is destructive
//!
//! Bless overwrites checked-in `.stderr` files. The harness expects
//! snapshot edits to flow through normal code review. It never writes
//! through a link, outside the fixture's directory, or over a snapshot that
//! changed after the comparison (see [`bless()`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::discovery::Fixture;
use crate::error::Error;
use crate::managed_fs::{EntryKind, ManagedDir};
use crate::util;

/// The `.stderr` sibling for a fixture.
pub fn snapshot_path(fixture_path: &Path) -> PathBuf {
    fixture_path.with_extension("stderr")
}

/// What a comparison found at a fixture's snapshot path, so `--bless` can
/// tell whether another writer changed the snapshot since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// No snapshot existed.
    Missing,
    /// A snapshot existed; its bytes had this SHA-256.
    Bytes(String),
}

/// Outcome of reading a snapshot file, distinguishing the three cases
/// that drive different verdict paths.
#[derive(Debug)]
pub enum ReadOutcome {
    /// File exists, was UTF-8 valid, and was normalized for comparison.
    Found {
        /// The snapshot, normalized for comparison.
        normalized: String,
        /// What was read, for [`bless`].
        seen: Seen,
    },
    /// File does not exist on disk. Caller emits `SNAPSHOT_MISSING`.
    Missing,
    /// File exists but failed UTF-8 validation. Caller emits
    /// `MALFORMED_DIAGNOSTIC` with the carried byte offset (the index
    /// of the first invalid byte, equal to `Utf8Error::valid_up_to()`).
    Malformed {
        /// Byte offset of the first invalid byte. `0` means the file
        /// began with an invalid sequence.
        byte_offset: usize,
        /// Total byte length of the file.
        total_bytes: usize,
    },
}

/// The directory of the fixture's snapshot, required to be the one found
/// with it (see [`crate::discovery::SnapshotHome::dir_identity`]), and
/// the snapshot's and its anchor's names in it.
fn snapshot_dir(fx: &Fixture) -> std::io::Result<(ManagedDir, OsString, OsString)> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a snapshot's anchor path names a file in a directory",
        )
    };
    let anchor = &fx.snapshot.anchor;
    let dir_path = anchor.parent().ok_or_else(invalid)?;
    let anchor_name = anchor.file_name().ok_or_else(invalid)?.to_os_string();
    let snapshot_name = snapshot_path(anchor)
        .file_name()
        .ok_or_else(invalid)?
        .to_os_string();
    let dir = ManagedDir::open_expected(dir_path, fx.snapshot.dir_identity)?;
    Ok((dir, snapshot_name, anchor_name))
}

/// Read the snapshot for `fx` and classify the outcome.
///
/// The snapshot is read only as a regular file in its own directory (see
/// [`Fixture::snapshot`]): a symbolic link, a FIFO (never waited on), or a
/// directory at its path is an error, as is a directory replaced since it
/// was found. Snapshot UTF-8 validation: valid bytes normalize into
/// `Found`, while invalid UTF-8 stays a typed `Malformed` outcome with the
/// exact `Utf8Error::valid_up_to()` offset.
pub fn try_read(fx: &Fixture) -> Result<ReadOutcome, Error> {
    let p = fx.snapshot_path();
    let bytes = snapshot_dir(fx)
        .and_then(|(dir, snapshot_name, _)| dir.read_file(&snapshot_name))
        .map_err(|e| Error::io(e, "reading snapshot", Some(p)))?;
    let Some(bytes) = bytes else {
        return Ok(ReadOutcome::Missing);
    };
    match std::str::from_utf8(&bytes) {
        Ok(s) => Ok(ReadOutcome::Found {
            normalized: normalize_for_compare(s),
            seen: Seen::Bytes(util::sha256_bytes(&bytes)),
        }),
        Err(e) => Ok(ReadOutcome::Malformed {
            byte_offset: e.valid_up_to(),
            total_bytes: bytes.len(),
        }),
    }
}

/// `--bless`: write `normalized_stderr` as `fx`'s snapshot with LF line
/// endings, a final newline, and full rewrite, when the snapshot is still
/// what the comparison saw (`seen`).
///
/// Under an exclusive lock on the snapshot's directory (another lihaaf
/// session blessing in the same directory, even with another target
/// directory, waits), the write checks that the directory is the one
/// found with the fixture, that the snapshot's anchor (the fixture, or
/// in compat mode its staged copy) is still a regular file there (a
/// snapshot must not outlive its fixture), and that the snapshot is
/// unchanged since the comparison: a snapshot another writer changed or
/// created in the meantime is never overwritten with output that was
/// compared against something else. A missing snapshot is then created
/// only if nothing appeared at its path; an existing one is replaced
/// atomically (see [`ManagedDir::write_file_atomic`]).
///
/// # Errors
///
/// [`Error::Io`] naming the snapshot when any check fails or the write
/// does; the snapshot is unchanged.
pub fn bless(fx: &Fixture, normalized_stderr: &str, seen: &Seen) -> Result<PathBuf, Error> {
    bless_checked(fx, normalized_stderr, seen, || {})
}

/// [`bless`], running `after_checks` under the lock between the checks
/// and the write. A writer that ignores lihaaf's lock (an editor, another
/// tool) can still create the snapshot in that window, which the write
/// itself must then refuse; tests put a file there through this hook.
fn bless_checked(
    fx: &Fixture,
    normalized_stderr: &str,
    seen: &Seen,
    after_checks: impl FnOnce(),
) -> Result<PathBuf, Error> {
    let p = fx.snapshot_path();
    let mut bytes: Vec<u8> = normalized_stderr.bytes().collect();
    // Ensure exactly one trailing LF.
    while bytes.last().copied() == Some(b'\n') {
        bytes.pop();
    }
    bytes.push(b'\n');

    let blessed = (|| {
        let (dir, snapshot_name, anchor_name) = snapshot_dir(fx)?;
        let _lock = dir.lock()?;
        if dir.entry_kind(&anchor_name)? != Some(EntryKind::File) {
            return Err(std::io::Error::other(
                "the fixture is no longer a regular file in its directory, so its snapshot \
                 would have no fixture",
            ));
        }
        let current = match dir.read_file(&snapshot_name)? {
            None => Seen::Missing,
            Some(existing) => Seen::Bytes(util::sha256_bytes(&existing)),
        };
        if current != *seen {
            return Err(std::io::Error::other(
                "the snapshot changed after lihaaf compared against it (another run wrote it); \
                 run again to compare against the current snapshot",
            ));
        }
        after_checks();
        match seen {
            Seen::Missing => dir.write_file_new(&snapshot_name, &bytes),
            Seen::Bytes(_) => dir.write_file_atomic(&snapshot_name, &bytes),
        }
    })();
    blessed.map_err(|e| Error::io(e, "blessing snapshot", Some(p.clone())))?;
    Ok(p)
}

/// Snapshot-side normalization for COMPARISON only: unify line endings
/// to LF and strip a single trailing LF if present. Mirrors the
/// `normalize::normalize` final shape so mixed line endings on disk stay
/// easy to compare.
fn normalize_for_compare(s: &str) -> String {
    let mut s = s.replace("\r\n", "\n").replace('\r', "\n");
    while s.ends_with('\n') {
        s.pop();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::FixtureKind;
    use tempfile::tempdir;

    /// A compile_fail fixture `<stem>.rs` written in `dir`, carrying the
    /// directory's identity as discovery records it.
    fn fixture_in(dir: &Path, stem: &str) -> Fixture {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{stem}.rs"));
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let dir_identity = ManagedDir::open_root(dir).unwrap().identity();
        Fixture {
            snapshot: crate::discovery::SnapshotHome::beside(&path, dir_identity),
            path,
            relative_path: format!("tests/{stem}.rs"),
            stem: stem.into(),
            kind: FixtureKind::CompileFail,
            dir_identity,
        }
    }

    fn seen_bytes(bytes: &[u8]) -> Seen {
        Seen::Bytes(util::sha256_bytes(bytes))
    }

    #[test]
    fn snapshot_path_swaps_extension() {
        assert_eq!(
            snapshot_path(Path::new("foo/bar.rs")),
            PathBuf::from("foo/bar.stderr")
        );
    }

    #[test]
    fn bless_then_read_round_trips() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "fixture");
        let p = bless(&fixture, "alpha\nbeta", &Seen::Missing).unwrap();
        assert_eq!(p, tmp.path().join("fixture.stderr"));
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(bytes, b"alpha\nbeta\n".to_vec());
        match try_read(&fixture).unwrap() {
            ReadOutcome::Found { normalized, seen } => {
                assert_eq!(normalized, "alpha\nbeta");
                assert_eq!(seen, seen_bytes(b"alpha\nbeta\n"));
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    /// A fixture whose snapshot lives elsewhere (compat mode's staged
    /// copy): the comparison reads, and `--bless` writes, the snapshot
    /// beside its anchor, and the directory of the fixture itself is never
    /// read or written; with the anchor gone, nothing is blessed.
    #[test]
    fn a_snapshot_away_from_its_fixture_is_read_and_blessed_at_its_home() {
        let tmp = tempdir().unwrap();
        let source_dir = tmp.path().join("checkout/tests/ui");
        let mut fixture = fixture_in(&source_dir, "away");
        std::fs::write(source_dir.join("away.stderr"), b"adopter's\n").unwrap();
        let staged = tmp.path().join("staged/tests/ui");
        std::fs::create_dir_all(&staged).unwrap();
        let anchor = staged.join("away.rs");
        std::fs::copy(&fixture.path, &anchor).unwrap();
        std::fs::write(staged.join("away.stderr"), b"staged\n").unwrap();
        fixture.snapshot = crate::discovery::SnapshotHome {
            anchor,
            dir_identity: ManagedDir::open_root(&staged).unwrap().identity(),
        };

        match try_read(&fixture).unwrap() {
            ReadOutcome::Found { normalized, .. } => assert_eq!(normalized, "staged"),
            other => panic!("expected Found, got {other:?}"),
        }
        let written = bless(&fixture, "blessed", &seen_bytes(b"staged\n")).unwrap();
        assert_eq!(written, staged.join("away.stderr"));
        assert_eq!(std::fs::read(&written).unwrap(), b"blessed\n");
        assert_eq!(
            std::fs::read(source_dir.join("away.stderr")).unwrap(),
            b"adopter's\n",
            "the fixture's own directory is untouched"
        );

        std::fs::remove_file(staged.join("away.rs")).unwrap();
        bless(&fixture, "again", &seen_bytes(b"blessed\n")).unwrap_err();
        assert_eq!(std::fs::read(&written).unwrap(), b"blessed\n");
    }

    #[test]
    fn bless_strips_then_appends_single_trailing_newline() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "x");
        bless(&fixture, "alpha\n\n\n", &Seen::Missing).unwrap();
        let bytes = std::fs::read(tmp.path().join("x.stderr")).unwrap();
        assert_eq!(bytes, b"alpha\n".to_vec());
    }

    #[test]
    fn try_read_returns_missing_when_absent() {
        let tmp = tempdir().unwrap();
        match try_read(&fixture_in(tmp.path(), "absent")).unwrap() {
            ReadOutcome::Missing => {}
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn try_read_normalizes_crlf() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "crlf");
        std::fs::write(tmp.path().join("crlf.stderr"), b"a\r\nb\r\n").unwrap();
        match try_read(&fixture).unwrap() {
            ReadOutcome::Found { normalized, .. } => assert_eq!(normalized, "a\nb"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn try_read_returns_malformed_with_correct_offset() {
        // Snapshot UTF-8 failure surfaces as
        // MALFORMED_DIAGNOSTIC with the precise byte offset of the
        // first invalid byte. `0xFE` is invalid as a UTF-8 leading
        // byte; placing it after 5 valid bytes gives a deterministic
        // expected offset of 5.
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "badbytes");
        let mut payload: Vec<u8> = b"hello".to_vec();
        payload.push(0xFE);
        payload.extend_from_slice(b"world");
        std::fs::write(tmp.path().join("badbytes.stderr"), &payload).unwrap();
        match try_read(&fixture).unwrap() {
            ReadOutcome::Malformed {
                byte_offset,
                total_bytes,
            } => {
                assert_eq!(byte_offset, 5, "first invalid byte is at offset 5");
                assert_eq!(total_bytes, payload.len());
            }
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn try_read_malformed_at_offset_zero_when_first_byte_invalid() {
        // Edge case: `0xFE` at position 0 — `valid_up_to()` returns 0.
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "badfirst");
        std::fs::write(tmp.path().join("badfirst.stderr"), [0xFE]).unwrap();
        match try_read(&fixture).unwrap() {
            ReadOutcome::Malformed {
                byte_offset,
                total_bytes,
            } => {
                assert_eq!(byte_offset, 0);
                assert_eq!(total_bytes, 1);
            }
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    /// A symbolic link at the snapshot's path is not followed: the
    /// comparison never reads, and `--bless` never writes, the file it
    /// points at.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_snapshot_is_neither_read_nor_written_through() {
        let tmp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let sentinel = outside.path().join("sentinel");
        std::fs::write(&sentinel, b"precious").unwrap();
        let fixture = fixture_in(tmp.path(), "linked");
        std::os::unix::fs::symlink(&sentinel, tmp.path().join("linked.stderr")).unwrap();

        let error = try_read(&fixture).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
        bless(&fixture, "error: new", &seen_bytes(b"precious")).unwrap_err();
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"precious");
    }

    /// A FIFO at the snapshot's path used to make the read wait for a
    /// writer forever; it is refused at once.
    #[cfg(unix)]
    #[test]
    fn a_fifo_snapshot_is_refused_without_waiting() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "fifo");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            tmp.path().join("fifo.stderr"),
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(try_read(&fixture).map(|_| ()));
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("reading a FIFO snapshot must not wait for a writer");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    /// A snapshot another writer changed after the comparison is not
    /// overwritten: the bytes the other writer recorded stay.
    #[test]
    fn bless_refuses_a_snapshot_changed_since_the_comparison() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "raced");
        let snapshot = tmp.path().join("raced.stderr");
        std::fs::write(&snapshot, b"error: compared\n").unwrap();
        let seen = seen_bytes(b"error: compared\n");
        std::fs::write(&snapshot, b"error: written by another run\n").unwrap();

        let error = bless(&fixture, "error: mine", &seen).unwrap_err();
        assert!(
            error.to_string().contains("the snapshot changed"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&snapshot).unwrap(),
            b"error: written by another run\n"
        );

        // Unchanged since the comparison: replaced.
        let seen = seen_bytes(b"error: written by another run\n");
        bless(&fixture, "error: mine", &seen).unwrap();
        assert_eq!(std::fs::read(&snapshot).unwrap(), b"error: mine\n");
    }

    /// A snapshot that appeared after the comparison found none is caught
    /// by the check under the lock, and left as it is.
    #[test]
    fn bless_refuses_a_snapshot_that_appeared_before_its_checks() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "appeared");
        let snapshot = tmp.path().join("appeared.stderr");
        std::fs::write(&snapshot, b"error: theirs\n").unwrap();
        bless(&fixture, "error: mine", &Seen::Missing).unwrap_err();
        assert_eq!(std::fs::read(&snapshot).unwrap(), b"error: theirs\n");
    }

    /// A snapshot created after the checks passed — by a writer that does
    /// not take lihaaf's lock — is never replaced: a missing snapshot is
    /// written only where nothing exists, so the write itself refuses.
    #[test]
    fn bless_never_replaces_a_snapshot_created_after_its_checks() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "late");
        let snapshot = tmp.path().join("late.stderr");
        let error = bless_checked(&fixture, "error: mine", &Seen::Missing, || {
            std::fs::write(&snapshot, b"error: theirs\n").unwrap();
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("appeared while lihaaf was writing it"),
            "{error}"
        );
        assert_eq!(std::fs::read(&snapshot).unwrap(), b"error: theirs\n");
    }

    /// A snapshot must not outlive its fixture: when the fixture is gone,
    /// nothing is written.
    #[test]
    fn bless_refuses_when_the_fixture_is_gone() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "gone");
        std::fs::remove_file(&fixture.path).unwrap();
        let error = bless(&fixture, "error: new", &Seen::Missing).unwrap_err();
        assert!(
            error.to_string().contains("no longer a regular file"),
            "{error}"
        );
        assert!(!tmp.path().join("gone.stderr").exists());
    }

    /// A fixture directory replaced during the run — here by a symbolic
    /// link to another directory holding a fixture of the same name — is
    /// never read from or written into.
    #[cfg(unix)]
    #[test]
    fn a_replaced_fixture_directory_is_neither_read_nor_written() {
        let tmp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let dir = tmp.path().join("compile_fail");
        let fixture = fixture_in(&dir, "x");
        std::fs::write(outside.path().join("x.rs"), b"fn main() {}\n").unwrap();
        std::fs::write(outside.path().join("x.stderr"), b"precious\n").unwrap();
        std::fs::rename(&dir, tmp.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &dir).unwrap();

        let error = try_read(&fixture).unwrap_err().to_string();
        assert!(error.contains("no longer the directory"), "{error}");
        bless(&fixture, "error: new", &seen_bytes(b"precious\n")).unwrap_err();
        assert_eq!(
            std::fs::read(outside.path().join("x.stderr")).unwrap(),
            b"precious\n"
        );
    }

    /// Blessing waits for another holder of the directory's lock, so two
    /// writers never check and write one snapshot at the same time.
    #[cfg(unix)]
    #[test]
    fn bless_waits_for_the_directory_lock() {
        let tmp = tempdir().unwrap();
        let fixture = fixture_in(tmp.path(), "locked");
        let dir = ManagedDir::open_root(tmp.path()).unwrap();
        let held = dir.lock().unwrap();
        let writer = std::thread::spawn(move || bless(&fixture, "error: new", &Seen::Missing));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !tmp.path().join("locked.stderr").exists(),
            "bless must wait for the lock"
        );
        drop(held);
        writer.join().unwrap().unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("locked.stderr")).unwrap(),
            b"error: new\n"
        );
    }
}
