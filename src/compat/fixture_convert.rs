//! Trybuild → lihaaf fixture conversion for compat mode.
//!
//! Walks the [`crate::compat::discovery::DiscoveryOutput`] produced by
//! the syn-AST discovery pass and copies each fixture (`.rs` file plus
//! matching `.stderr` snapshot if present) into the converted-fixtures
//! tree under
//! `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/{compile_pass,
//! compile_fail}/` (see [`converted_fixtures_root`]). The destination
//! directory lives under the cargo-owned `target/` so the dirty-worktree
//! rule (§3.2.3) never fires, and inside the staged overlay package, the
//! inner session's crate root, whose discovery accepts fixtures only
//! inside the crate it runs on.
//!
//! ## Why `target/`?
//!
//! `<compat_root>/target/` is the cargo-owned directory cargo itself
//! treats as transient. Placing the converted-fixtures tree there means:
//!
//! 1. The dirty-worktree rule (§3.2.3) never fires — cargo's own
//!    `.gitignore` semantics cover the directory.
//! 2. The cleanup classifier (`classify` in `compat::cleanup`)
//!    reports the path as `Ignored` without invoking git, so the §3.3
//!    envelope's `generated_paths` entry is uniform across fork-CI
//!    environments that may or may not have git available.
//! 3. The directory is removed by the usual `cargo clean` workflow,
//!    matching adopter expectations for build-artifact cleanup.
//!
//! ## What gets copied
//!
//! For each `DiscoveredFixture`:
//!
//! - `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/<subdir>/<basename>.rs` —
//!   the fixture's `.rs` source. `<subdir>` is `compile_pass` or
//!   `compile_fail` depending on the fixture's
//!   [`crate::compat::discovery::FixtureKind`].
//! - `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/<subdir>/<basename>.stderr` —
//!   only present if the source fixture had a matching `.stderr`
//!   sibling. Snapshots are needed for `compile_fail` fixtures; the
//!   conversion still copies a `.stderr` for `compile_pass` if the
//!   adopter happened to ship one.
//!
//! ## Determinism
//!
//! The output list is sorted by `dest_path` ASCII byte order before
//! being returned. Two runs from clean state produce the same vector.
//!
//! ## Errors
//!
//! Returns `Error::Io` on the first filesystem failure (mkdir / copy).
//! Partial state may remain on disk — the cleanup guard's Drop safety
//! net removes whatever was tracked before the failure, so the
//! adopter's converted-fixtures tree stays consistent
//! with the on-exit envelope.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::compat::cleanup::CleanupGuard;
use crate::compat::discovery::{DiscoveredFixture, FixtureKind};
use crate::error::Error;

/// Where converted fixtures live for the package rooted at `member_root`:
/// `<member_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`.
///
/// The directory sits inside the staged overlay package (the inner
/// session's crate root), because the inner session's discovery accepts
/// only fixture directories inside its crate root: fixtures and the
/// snapshots written beside them must not escape the package lihaaf
/// runs on. Inside the overlay it lives under `target/`, which the overlay
/// mirror never reconciles against the upstream tree and no upstream
/// entry can shadow.
pub(crate) fn converted_fixtures_root(member_root: &Path) -> PathBuf {
    crate::compat::overlay::staged_overlay_dir(member_root)
        .join("target")
        .join("lihaaf-compat-converted")
}

/// One converted fixture entry. The pair `(src_path, dest_path)` is
/// preserved so the §3.3 envelope's `fixture` field can render the
/// adopter-facing source path while lihaaf's per-fixture worker reads
/// from `dest_path`.
#[derive(Debug, Clone)]
// `src_path`, `dest_stderr`, and `kind` are not consumed by the
// in-tree compat driver (which only reads `dest_path`), but the
// `#[doc(hidden)]` re-export makes the full struct available to
// integration tests and out-of-tree CI runners. Kept on the struct so
// downstream envelope-consumers and any surface that joins per-fixture
// verdicts have the data they need without a re-walk.
#[allow(dead_code)]
pub struct ConvertedFixture {
    /// Absolute path to the original trybuild fixture (the
    /// [`DiscoveredFixture::fixture_path`] verbatim).
    pub src_path: PathBuf,
    /// Absolute path to the copied fixture under
    /// `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/<subdir>/`.
    pub dest_path: PathBuf,
    /// `Some(absolute path)` when a matching `.stderr` snapshot was
    /// also copied; `None` otherwise. Compile_fail fixtures typically
    /// have one; compile_pass typically do not.
    pub dest_stderr: Option<PathBuf>,
    /// Pass / compile_fail classification, preserved from the discovery
    /// output so the [`crate::discovery`] walker can re-classify
    /// the copied fixture against its parent directory's name
    /// (`compile_pass/` vs `compile_fail/`) without re-running the syn
    /// visitor.
    pub kind: FixtureKind,
}

/// Convert every fixture in `fixtures` into the lihaaf-compatible
/// `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/{compile_pass,
/// compile_fail}/` tree.
///
/// `cleanup` tracks every produced path so the dirty-worktree guard
/// cleans up the tree on exit (the path lives under `target/` so
/// classification is `Ignored`; the tracking still produces the
/// `generated_paths` envelope entry the operator may inspect).
///
/// The root directory `<compat_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`
/// is REMOVED at the start of every call and recreated from scratch.
/// Without this, a previous run's `<basename>.stderr` could outlive
/// its source: if the adopter deletes or renames the upstream
/// `.stderr` between runs, the conversion's "source missing → don't
/// copy" path would leave the stale converted `.stderr` in place, and
/// the inner `lihaaf::run` would pick it up via `snapshot_path` and
/// corrupt verdicts. Recreating from scratch every run guarantees
/// idempotency — the converted tree always matches the current
/// fixture set.
///
/// The tree is removed, recreated, and filled through the staged overlay
/// directory, opened without following links (see
/// [`crate::compat::overlay::open_staged_overlay`]): a symbolic link at
/// `target/lihaaf-overlay`, its `target`, or the converted tree is
/// removed as a link or refused, never followed. Each fixture and snapshot
/// is opened once as a regular file and copied from that open file into a
/// new file.
///
/// **Errors.** Returns `Error::Io` on the first directory-creation or
/// file-copy failure; the partial tree is left behind for the cleanup
/// guard's Drop safety net to remove on exit. Two recognized fixtures (or
/// snapshots) that would be copied to the same converted file are an
/// error naming both: neither is overwritten by the other.
pub fn convert_fixtures(
    compat_root: &Path,
    fixtures: &[DiscoveredFixture],
    cleanup: &CleanupGuard,
) -> Result<Vec<ConvertedFixture>, Error> {
    let converted_root = converted_fixtures_root(compat_root);
    let compile_pass_dir = converted_root.join("compile_pass");
    let compile_fail_dir = converted_root.join("compile_fail");
    let io =
        |e, context: &str, path: &Path| Error::io(e, context.to_string(), Some(path.to_path_buf()));

    let overlay = crate::compat::overlay::open_staged_overlay(compat_root)?;
    let overlay_target = overlay.ensure_dir(OsStr::new("target")).map_err(|e| {
        io(
            e,
            "opening the staged overlay's target directory",
            &converted_root,
        )
    })?;
    let converted_name = OsStr::new("lihaaf-compat-converted");

    // Nuke the previous run's converted tree. Idempotency: the new
    // run rebuilds exactly the fixture set present today, so any
    // child file/dir that existed before this call must go. Without
    // this, a `.stderr` whose source was deleted or renamed would
    // linger and corrupt the inner session's snapshot read. A tree
    // that is already absent is a no-op, so a clean-state first run
    // still works.
    overlay_target.remove(converted_name).map_err(|e| {
        io(
            e,
            "clearing prior compat-converted tree before re-conversion",
            &converted_root,
        )
    })?;
    let converted = overlay_target
        .create_dir_new(converted_name)
        .map_err(|e| io(e, "creating the compat-converted tree", &converted_root))?;
    let pass_dir = converted
        .create_dir_new(OsStr::new("compile_pass"))
        .map_err(|e| {
            io(
                e,
                "creating compat-converted compile_pass directory",
                &compile_pass_dir,
            )
        })?;
    cleanup.track(compile_pass_dir.clone(), compat_root);
    let fail_dir = converted
        .create_dir_new(OsStr::new("compile_fail"))
        .map_err(|e| {
            io(
                e,
                "creating compat-converted compile_fail directory",
                &compile_fail_dir,
            )
        })?;
    cleanup.track(compile_fail_dir.clone(), compat_root);
    cleanup.track(converted_root.clone(), compat_root);

    // Converted path → the fixture copied there, to name both when a
    // second one would need the same file.
    let mut copied_from: std::collections::BTreeMap<PathBuf, PathBuf> =
        std::collections::BTreeMap::new();
    let mut copy_into = |dir: &crate::managed_fs::ManagedDir,
                         name: &OsStr,
                         source: &crate::managed_fs::SourceFile,
                         source_path: &Path|
     -> Result<PathBuf, Error> {
        let dest = dir.path().join(name);
        match dir.copy_new(name, source) {
            Ok(()) => {
                copied_from.insert(dest.clone(), source_path.to_path_buf());
                Ok(dest)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(io(
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "`{}` and `{}` convert to the same file; lihaaf does not overwrite one \
                         fixture with another",
                        copied_from
                            .get(&dest)
                            .map_or_else(|| "another fixture".into(), |p| p.display().to_string()),
                        source_path.display()
                    ),
                ),
                "copying trybuild fixture to compat-converted tree",
                &dest,
            )),
            Err(e) => Err(io(
                e,
                "copying trybuild fixture to compat-converted tree",
                source_path,
            )),
        }
    };

    let mut out: Vec<ConvertedFixture> = Vec::with_capacity(fixtures.len());
    for fixture in fixtures {
        let subdir = match fixture.kind {
            FixtureKind::Pass => &pass_dir,
            FixtureKind::CompileFail => &fail_dir,
        };
        let basename = fixture.fixture_path.file_name().ok_or_else(|| {
            Error::io(
                std::io::Error::other("fixture path has no file name"),
                "deriving fixture basename for compat conversion",
                Some(fixture.fixture_path.clone()),
            )
        })?;

        // The fixture is the adopter's file: a symbolic link to it is
        // followed, but it must be a regular file (never a FIFO the copy
        // would wait on).
        let source =
            crate::managed_fs::SourceFile::open_following(&fixture.fixture_path).map_err(|e| {
                io(
                    e,
                    "copying trybuild fixture to compat-converted tree",
                    &fixture.fixture_path,
                )
            })?;
        let dest_path = copy_into(subdir, basename, &source, &fixture.fixture_path)?;
        cleanup.track(dest_path.clone(), compat_root);

        // Copy the `.stderr` snapshot when present. A missing one is the
        // expected case for compile_pass fixtures and an acceptable no-op
        // for compile_fail fixtures whose snapshot was deleted mid-run;
        // opening (rather than checking first) leaves no window between
        // the check and the copy.
        let mut dest_stderr: Option<PathBuf> = None;
        let src_stderr = fixture.fixture_path.with_extension("stderr");
        match crate::managed_fs::SourceFile::open_following(&src_stderr) {
            Ok(source) => {
                let stderr_name = Path::new(basename).with_extension("stderr");
                let copied = copy_into(subdir, stderr_name.as_os_str(), &source, &src_stderr)?;
                cleanup.track(copied.clone(), compat_root);
                dest_stderr = Some(copied);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::io(
                    e,
                    "copying trybuild .stderr snapshot to compat-converted tree",
                    Some(src_stderr.clone()),
                ));
            }
        }

        out.push(ConvertedFixture {
            src_path: fixture.fixture_path.clone(),
            dest_path,
            dest_stderr,
            kind: fixture.kind,
        });
    }

    out.sort_by(|a, b| a.dest_path.cmp(&b.dest_path));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::discovery::CallSite;

    fn dummy_call_site(file: PathBuf) -> CallSite {
        CallSite {
            file,
            line: 1,
            enclosing_test_fn: None,
        }
    }

    #[test]
    fn convert_copies_pass_fixture_into_compile_pass_subdir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let compat_root = tmp.path();
        let src_dir = compat_root.join("tests").join("ui");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        let src = src_dir.join("good.rs");
        std::fs::write(&src, b"fn main() {}").expect("write fixture");

        let cleanup = CleanupGuard::new(false);
        let fixtures = vec![DiscoveredFixture {
            fixture_path: src.clone(),
            relative_path: "tests/ui/good.rs".into(),
            kind: FixtureKind::Pass,
            call_site: dummy_call_site(src_dir.join("trybuild.rs")),
            registrations: Vec::new(),
            trybuild_paths: Vec::new(),
            unsupported: None,
        }];

        let out = convert_fixtures(compat_root, &fixtures, &cleanup).expect("convert");
        assert_eq!(out.len(), 1);
        let dest = converted_fixtures_root(compat_root)
            .join("compile_pass")
            .join("good.rs");
        assert!(
            dest.exists(),
            "compile_pass fixture must be copied to {dest:?}"
        );
        assert_eq!(out[0].dest_path, dest);
        assert_eq!(out[0].dest_stderr, None);
    }

    #[test]
    fn convert_copies_compile_fail_with_stderr_snapshot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let compat_root = tmp.path();
        let src_dir = compat_root.join("tests").join("ui");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        let src_rs = src_dir.join("bad.rs");
        let src_stderr = src_dir.join("bad.stderr");
        std::fs::write(&src_rs, b"compile error here").expect("write rs");
        std::fs::write(&src_stderr, b"expected: error[E0...]").expect("write stderr");

        let cleanup = CleanupGuard::new(false);
        let fixtures = vec![DiscoveredFixture {
            fixture_path: src_rs.clone(),
            relative_path: "tests/ui/bad.rs".into(),
            kind: FixtureKind::CompileFail,
            call_site: dummy_call_site(src_dir.join("trybuild.rs")),
            registrations: Vec::new(),
            trybuild_paths: Vec::new(),
            unsupported: None,
        }];

        let out = convert_fixtures(compat_root, &fixtures, &cleanup).expect("convert");
        assert_eq!(out.len(), 1);
        let dest_rs = converted_fixtures_root(compat_root)
            .join("compile_fail")
            .join("bad.rs");
        let dest_stderr = dest_rs.with_extension("stderr");
        assert!(
            dest_rs.exists(),
            "compile_fail fixture must be copied to {dest_rs:?}"
        );
        assert!(
            dest_stderr.exists(),
            "stderr snapshot must be copied to {dest_stderr:?}"
        );
        assert_eq!(out[0].dest_path, dest_rs);
        assert_eq!(out[0].dest_stderr.as_ref(), Some(&dest_stderr));
    }

    #[test]
    fn convert_sorts_output_by_dest_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let compat_root = tmp.path();
        let src_dir = compat_root.join("tests").join("ui");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        let src_z = src_dir.join("z.rs");
        let src_a = src_dir.join("a.rs");
        std::fs::write(&src_z, b"").expect("write z");
        std::fs::write(&src_a, b"").expect("write a");

        let cleanup = CleanupGuard::new(false);
        let fixtures = vec![
            DiscoveredFixture {
                fixture_path: src_z.clone(),
                relative_path: "tests/ui/z.rs".into(),
                kind: FixtureKind::Pass,
                call_site: dummy_call_site(src_dir.join("trybuild.rs")),
                registrations: Vec::new(),
                trybuild_paths: Vec::new(),
                unsupported: None,
            },
            DiscoveredFixture {
                fixture_path: src_a.clone(),
                relative_path: "tests/ui/a.rs".into(),
                kind: FixtureKind::Pass,
                call_site: dummy_call_site(src_dir.join("trybuild.rs")),
                registrations: Vec::new(),
                trybuild_paths: Vec::new(),
                unsupported: None,
            },
        ];

        let out = convert_fixtures(compat_root, &fixtures, &cleanup).expect("convert");
        assert_eq!(out.len(), 2);
        assert!(
            out[0].dest_path < out[1].dest_path,
            "output must be sorted; got {:?} then {:?}",
            out[0].dest_path,
            out[1].dest_path,
        );
    }

    /// Two recognized fixtures with one basename and kind used to be
    /// copied to one converted file, the later overwriting the earlier
    /// (keeping the earlier's snapshot beside it). The conversion now stops
    /// naming both, and the first copy is left as it was.
    #[test]
    fn two_fixtures_converting_to_one_file_are_an_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let compat_root = tmp.path();
        let fixture = |dir: &str, body: &str| {
            let src_dir = compat_root.join("tests").join(dir);
            std::fs::create_dir_all(&src_dir).expect("create src dir");
            let src = src_dir.join("check.rs");
            std::fs::write(&src, body).expect("write fixture");
            DiscoveredFixture {
                fixture_path: src,
                relative_path: format!("tests/{dir}/check.rs"),
                kind: FixtureKind::Pass,
                call_site: dummy_call_site(src_dir.join("trybuild.rs")),
                registrations: Vec::new(),
                trybuild_paths: Vec::new(),
                unsupported: None,
            }
        };
        let fixtures = vec![fixture("a", "// first"), fixture("b", "// second")];
        let cleanup = CleanupGuard::new(false);
        let error = convert_fixtures(compat_root, &fixtures, &cleanup)
            .expect_err("two fixtures need one converted file");
        let rendered = error.to_string();
        assert!(
            rendered.contains("tests/a/check.rs") && rendered.contains("tests/b/check.rs"),
            "{rendered}"
        );
        let dest = converted_fixtures_root(compat_root)
            .join("compile_pass")
            .join("check.rs");
        assert_eq!(std::fs::read_to_string(dest).unwrap(), "// first");
    }

    #[test]
    fn convert_removes_stale_stderr_when_source_disappears() {
        // Setup: a previous run converted `bad.rs` + `bad.stderr` into
        // the compat-converted tree. The adopter then deletes the
        // upstream `.stderr` (e.g. expected behavior shifted and the
        // fixture now compiles cleanly). On rerun, the new conversion
        // sees no source `.stderr` to copy. Without the recreate-from-
        // scratch behavior, the old converted `.stderr` lingers and
        // the inner `lihaaf::run` would pick it up via
        // `snapshot_path(fixture_path)`, corrupting verdicts.
        let tmp = tempfile::tempdir().expect("tempdir");
        let compat_root = tmp.path();
        let src_dir = compat_root.join("tests").join("ui");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        let src_rs = src_dir.join("bad.rs");
        let src_stderr = src_dir.join("bad.stderr");
        std::fs::write(&src_rs, b"compile error here").expect("write rs");
        std::fs::write(&src_stderr, b"expected: error[E0...]").expect("write stderr");

        // First run: both .rs and .stderr land in the converted tree.
        let cleanup1 = CleanupGuard::new(false);
        let fixtures = vec![DiscoveredFixture {
            fixture_path: src_rs.clone(),
            relative_path: "tests/ui/bad.rs".into(),
            kind: FixtureKind::CompileFail,
            call_site: dummy_call_site(src_dir.join("trybuild.rs")),
            registrations: Vec::new(),
            trybuild_paths: Vec::new(),
            unsupported: None,
        }];
        let out1 = convert_fixtures(compat_root, &fixtures, &cleanup1).expect("first convert");
        let dest_stderr = converted_fixtures_root(compat_root)
            .join("compile_fail")
            .join("bad.stderr");
        assert!(
            dest_stderr.exists(),
            "first run must produce converted stderr at {dest_stderr:?}",
        );
        assert_eq!(out1[0].dest_stderr.as_ref(), Some(&dest_stderr));

        // Adopter deletes the upstream .stderr (e.g. fixture now
        // compile_pass'es, or the .stderr was renamed). The discovery
        // pass still sees the .rs and yields the same DiscoveredFixture.
        std::fs::remove_file(&src_stderr).expect("delete upstream stderr");

        // Second run: dest_stderr must NOT linger.
        let cleanup2 = CleanupGuard::new(false);
        let out2 = convert_fixtures(compat_root, &fixtures, &cleanup2).expect("second convert");
        assert_eq!(out2[0].dest_stderr, None, "no stderr should be tracked");
        assert!(
            !dest_stderr.exists(),
            "stale converted stderr must be removed when upstream stderr is gone; \
             {dest_stderr:?} still exists",
        );
    }
}
