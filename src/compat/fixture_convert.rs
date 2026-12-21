//! Trybuild → lihaaf fixture conversion for compat mode: the conversion
//! manifest.
//!
//! Discovery ([`crate::compat::discovery`]) lists every fixture file
//! trybuild runs, named relative to the compat root. Conversion decides,
//! for each, whether the inner lihaaf session runs it, and stages what a
//! run needs; the resulting [`ConversionManifest`] is the one list the
//! compat driver filters, hands to the inner session, joins with the
//! baseline, and reports.
//!
//! ## Fixtures compile where they live
//!
//! A trybuild fixture compiles as the crate root of its own binary, at
//! its own path: its `mod helper;` declarations, `include!` /
//! `include_str!` files, and `#[path]` modules resolve beside it. Compat
//! compiles each fixture from the same path — its directory resolved, as
//! discovery names it — so every relative input resolves as it does under
//! trybuild, and `$DIR` in its normalized output is that directory.
//!
//! ## Snapshots are staged
//!
//! The snapshot a fixture is compared with, and the one `--bless` writes,
//! live in the staged tree, never in the adopter's checkout:
//! `<member_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`
//! (see [`converted_fixtures_root`]) holds, at each fixture's report path,
//! a copy of the fixture (the file its snapshot belongs to) and a copy of
//! its `.stderr` snapshot when it has one. Two fixtures with one file name
//! in different directories stay apart, each with its own snapshot.
//!
//! The snapshot copy names the fixture's directory as lihaaf does,
//! `$DIR`. trybuild names it on span lines relative to the package it
//! runs in (`tests/ui/foo.rs`), or — in snapshots older trybuild versions
//! wrote, which it still accepts — `$DIR/tests/ui/foo.rs` or `$DIR/foo.rs`;
//! the first two are rewritten to the third (see
//! [`name_fixture_dir_as_lihaaf`]), so a snapshot trybuild accepts
//! compares equal to lihaaf's output of the same diagnostic. Nothing else
//! in the copy changes.
//!
//! The tree lives under the cargo-owned `target/` of the staged overlay
//! package (the inner session's crate root), so the dirty-worktree rule
//! (§3.2.3) never fires, the cleanup classifier reports it `ignored`
//! without asking git, and `cargo clean` removes it. It is removed and
//! recreated on every run, so a snapshot whose source is gone never
//! survives into the next comparison.
//!
//! ## What is not run
//!
//! A fixture discovery marked unsupported, and one no `--compat-filter`
//! substring selects (filters match the fixture's report name), is
//! excluded: listed in the manifest with the reason, and not staged.
//!
//! ## Errors
//!
//! Returns `Error::Io` on the first filesystem failure (directory
//! creation, a read, a copy). Partial state may remain on disk — the
//! cleanup guard's Drop safety net handles whatever was tracked before
//! the failure.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::compat::cleanup::CleanupGuard;
use crate::compat::discovery::{DiscoveredFixture, FixtureKind};
use crate::error::Error;
use crate::managed_fs::{FileIdentity, ManagedDir};

/// Where staged snapshots live for the package rooted at `member_root`:
/// `<member_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`.
///
/// The directory sits inside the staged overlay package (the inner
/// session's crate root). Inside the overlay it lives under `target/`,
/// which the overlay mirror never reconciles against the upstream tree
/// and no upstream entry can shadow.
pub(crate) fn converted_fixtures_root(member_root: &Path) -> PathBuf {
    crate::compat::overlay::staged_overlay_dir(member_root)
        .join("target")
        .join("lihaaf-compat-converted")
}

/// Why a recognized fixture is not run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Exclusion {
    /// No `--compat-filter` substring matches its report name: the
    /// adopter selected other fixtures.
    NotSelected,
    /// Compat cannot run it one-to-one (see
    /// [`DiscoveredFixture::unsupported`]); the reason.
    Unsupported(String),
}

impl Exclusion {
    /// The reason, as the report's `excluded_fixtures` entry states it.
    pub fn reason(&self) -> String {
        match self {
            Self::NotSelected => "not selected by --compat-filter".to_string(),
            Self::Unsupported(why) => format!("unsupported: {why}"),
        }
    }
}

/// One recognized fixture, as compat runs it or excludes it. `pub` (with
/// the parent module pinned at `pub(crate)`) so the crate root can
/// `#[doc(hidden)]` re-export it for the integration tests; not part of
/// any stability contract.
#[derive(Debug, Clone)]
pub struct ConvertedFixture {
    /// The fixture's report name: its path relative to the compat root,
    /// forward-slash ([`DiscoveredFixture::relative_path`]).
    pub fixture: String,
    /// Pass or compile_fail, as trybuild runs it.
    pub kind: FixtureKind,
    /// The file compiled, where it lives.
    pub source: PathBuf,
    /// The paths trybuild prints for the fixture (the baseline matches
    /// its result lines by them).
    pub trybuild_paths: Vec<String>,
    /// Where it is staged: `None` for an excluded fixture.
    pub staged: Option<StagedFixture>,
    /// Why it is not run: `None` for a fixture the inner session runs.
    pub excluded: Option<Exclusion>,
}

/// What conversion staged for a fixture it runs.
#[derive(Debug, Clone)]
pub struct StagedFixture {
    /// The staged copy of the fixture: the file its staged snapshot
    /// belongs to (see [`crate::discovery::SnapshotHome`]).
    pub anchor: PathBuf,
    /// The identity of the directory holding the staged copy.
    dir_identity: Option<FileIdentity>,
    /// The identity of the directory holding the fixture itself.
    source_dir_identity: Option<FileIdentity>,
}

/// Every recognized fixture, run or excluded, sorted by report name.
#[derive(Debug, Clone, Default)]
pub struct ConversionManifest {
    /// The fixtures, sorted by [`ConvertedFixture::fixture`] (ASCII byte
    /// order).
    pub fixtures: Vec<ConvertedFixture>,
}

impl ConversionManifest {
    /// Every recognized fixture — excluded ones too — as the baseline's
    /// output is searched for it: trybuild runs them all, and an excluded
    /// fixture's baseline result still counts toward the baseline totals.
    pub(crate) fn baseline_ids(&self) -> Vec<crate::compat::baseline::FixtureId> {
        self.fixtures
            .iter()
            .map(|fixture| crate::compat::baseline::FixtureId {
                fixture: fixture.fixture.clone(),
                trybuild_paths: fixture.trybuild_paths.clone(),
                kind: fixture.kind,
            })
            .collect()
    }

    /// The fixtures the inner session runs, as the session takes them:
    /// each compiled where it lives, named by its report name, with its
    /// snapshot in the staged tree.
    pub(crate) fn units(&self) -> Vec<crate::discovery::Fixture> {
        self.fixtures
            .iter()
            .filter_map(|fixture| {
                let staged = fixture.staged.as_ref()?;
                if fixture.excluded.is_some() {
                    return None;
                }
                Some(crate::discovery::Fixture {
                    path: fixture.source.clone(),
                    relative_path: fixture.fixture.clone(),
                    stem: fixture
                        .source
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    kind: match fixture.kind {
                        FixtureKind::Pass => crate::discovery::FixtureKind::CompilePass,
                        FixtureKind::CompileFail => crate::discovery::FixtureKind::CompileFail,
                    },
                    dir_identity: staged.source_dir_identity,
                    snapshot: crate::discovery::SnapshotHome {
                        anchor: staged.anchor.clone(),
                        dir_identity: staged.dir_identity,
                    },
                })
            })
            .collect()
    }
}

/// Build the conversion manifest for `fixtures` (discovery's output for
/// the package at `member_root`) and stage what the selected, supported
/// ones need: under [`converted_fixtures_root`], at each fixture's report
/// path, a copy of the fixture and of its `.stderr` snapshot when it has
/// one.
///
/// `filters` are the `--compat-filter` substrings: a fixture whose report
/// name contains none of them is excluded (none given selects every
/// fixture). `cleanup` tracks every staged path so the envelope's
/// `generated_paths` lists it.
///
/// The staged tree is removed and recreated through the staged overlay
/// directory, opened without following links (see
/// [`crate::compat::overlay::open_staged_overlay`]), and only as lihaaf's
/// own (it holds lihaaf's marker; see [`crate::managed_fs::OwnedDir`]): a
/// symbolic link at `target/lihaaf-overlay`, its `target`, or the staged
/// tree is refused, never followed, and so is a staged tree without the
/// marker. Each fixture is read from its directory as a regular file
/// (never through a link); a snapshot is the adopter's file, read through
/// links as trybuild reads it but required to be a regular file (a FIFO is
/// never waited on).
///
/// # Errors
///
/// [`crate::Outcome::ConfigInvalid`] when what is found at the name of the
/// staged overlay or of the staged tree is not a directory holding lihaaf's
/// marker; [`Error::Io`] on the first directory-creation, read, or write
/// failure, or when two fixtures would be staged at one path (a
/// case-insensitive filesystem folding two names): the message names both.
pub fn convert_fixtures(
    member_root: &Path,
    fixtures: &[DiscoveredFixture],
    filters: &[String],
    cleanup: &CleanupGuard,
) -> Result<ConversionManifest, Error> {
    let converted_root = converted_fixtures_root(member_root);
    let io =
        |e, context: &str, path: &Path| Error::io(e, context.to_string(), Some(path.to_path_buf()));

    let overlay = crate::compat::overlay::open_staged_overlay(member_root)?;
    let overlay_target = overlay.ensure_dir(OsStr::new("target")).map_err(|e| {
        io(
            e,
            "opening the staged overlay's target directory",
            &converted_root,
        )
    })?;
    let converted_name = OsStr::new("lihaaf-compat-converted");
    // The previous run's tree goes: the tree holds exactly this run's
    // fixtures, so a snapshot whose source was deleted or renamed never
    // reaches the comparison. A tree already absent is a no-op; one that
    // holds no marker stops the run instead.
    overlay_target
        .remove_owned_dir(converted_name)
        .map_err(|e| {
            Error::owned_dir(
                e,
                "clearing prior compat-converted tree before re-conversion",
                converted_root.clone(),
            )
        })?;
    let converted = overlay_target
        .create_owned_dir(converted_name)
        .map_err(|e| io(e, "creating the compat-converted tree", &converted_root))?;
    cleanup.track(converted_root.clone(), member_root);

    let mut manifest = ConversionManifest::default();
    for fixture in fixtures {
        let excluded = match &fixture.unsupported {
            Some(why) => Some(Exclusion::Unsupported(why.clone())),
            None if !selected(&fixture.relative_path, filters) => Some(Exclusion::NotSelected),
            None => None,
        };
        let staged = match excluded {
            Some(_) => None,
            None => Some(stage(&converted, fixture, cleanup, member_root)?),
        };
        manifest.fixtures.push(ConvertedFixture {
            fixture: fixture.relative_path.clone(),
            kind: fixture.kind,
            source: fixture.fixture_path.clone(),
            trybuild_paths: fixture.trybuild_paths.clone(),
            staged,
            excluded,
        });
    }
    manifest
        .fixtures
        .sort_by(|a, b| a.fixture.as_bytes().cmp(b.fixture.as_bytes()));
    Ok(manifest)
}

/// Whether `fixture` (a report name) is selected by `filters` (the
/// `--compat-filter` substrings): it contains one of them, or none is
/// given.
pub(crate) fn selected(fixture: &str, filters: &[String]) -> bool {
    filters.is_empty()
        || filters
            .iter()
            .any(|filter| fixture.contains(filter.as_str()))
}

/// Stage `fixture` under `converted` at its report path: a copy of the
/// fixture, and of its snapshot when it has one.
fn stage(
    converted: &ManagedDir,
    fixture: &DiscoveredFixture,
    cleanup: &CleanupGuard,
    member_root: &Path,
) -> Result<StagedFixture, Error> {
    let io =
        |e, context: &str, path: &Path| Error::io(e, context.to_string(), Some(path.to_path_buf()));
    let source = &fixture.fixture_path;
    let (Some(source_dir), Some(name)) = (source.parent(), source.file_name()) else {
        return Err(io(
            std::io::Error::other("the fixture path names no file in a directory"),
            "staging a trybuild fixture",
            source,
        ));
    };

    // The fixture is read from its directory as a regular file; the
    // directory's identity is what the inner session checks right before
    // the fixture's rustc runs.
    let source_dir_handle = ManagedDir::open_root(source_dir)
        .map_err(|e| io(e, "opening a trybuild fixture's directory", source_dir))?;
    let bytes = source_dir_handle
        .read_file(name)
        .map_err(|e| io(e, "reading a trybuild fixture", source))?
        .ok_or_else(|| {
            io(
                std::io::Error::new(std::io::ErrorKind::NotFound, "the fixture is gone"),
                "reading a trybuild fixture",
                source,
            )
        })?;

    // The staged directory mirrors the report path's directories, each
    // created (or opened) without following a link.
    let mut dir = converted
        .try_clone()
        .map_err(|e| io(e, "opening the compat-converted tree", converted.path()))?;
    let mut components: Vec<&str> = fixture.relative_path.split('/').collect();
    let staged_name = components.pop().unwrap_or_default();
    for component in components {
        dir = dir
            .ensure_dir(OsStr::new(component))
            .map_err(|e| io(e, "creating a compat-converted directory", converted.path()))?;
    }
    let anchor = dir.path().join(staged_name);
    match dir.write_file_new(OsStr::new(staged_name), &bytes) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(io(
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "`{}` is staged at a path another fixture already took (the \
                         filesystem folds names that differ only in letter case); lihaaf does \
                         not overwrite one fixture with another",
                        fixture.relative_path
                    ),
                ),
                "staging a trybuild fixture",
                &anchor,
            ));
        }
        Err(e) => return Err(io(e, "staging a trybuild fixture", &anchor)),
    }
    cleanup.track(anchor.clone(), member_root);

    // The snapshot trybuild compares with: the fixture's path with the
    // extension `stderr`. A missing one is the expected case for a pass
    // fixture; opening (rather than checking first) leaves no window
    // between the check and the read.
    let source_snapshot = crate::snapshot::snapshot_path(source);
    let staged_snapshot = crate::snapshot::snapshot_path(&anchor);
    match crate::managed_fs::SourceFile::open_following(&source_snapshot) {
        Ok(file) => {
            let bytes = file
                .read_all()
                .map_err(|e| io(e, "reading a trybuild snapshot", &source_snapshot))?;
            // trybuild names the fixture's directory relative to the
            // package it ran in; lihaaf names it `$DIR`.
            let bytes = match package_relative_dir(source_dir, member_root) {
                Some(dir) => name_fixture_dir_as_lihaaf(&bytes, &dir),
                None => bytes,
            };
            let snapshot_name = staged_snapshot.file_name().unwrap_or_default();
            dir.write_file_new(snapshot_name, &bytes)
                .map_err(|e| io(e, "staging a trybuild snapshot", &staged_snapshot))?;
            cleanup.track(staged_snapshot, member_root);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(e, "reading a trybuild snapshot", &source_snapshot)),
    }

    Ok(StagedFixture {
        anchor,
        dir_identity: dir.identity(),
        source_dir_identity: source_dir_handle.identity(),
    })
}

/// The fixture directory `dir` relative to the package at `member_root`,
/// `/`-separated (`tests/ui`; empty for the package directory itself), or
/// `None` when `dir` lies outside it or a component is not Unicode.
/// trybuild runs in that package, and its snapshots name the fixture's
/// directory this way.
fn package_relative_dir(dir: &Path, member_root: &Path) -> Option<String> {
    let relative = dir.strip_prefix(member_root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// `snapshot`, a trybuild snapshot of a fixture in the directory `dir`
/// (relative to the package trybuild runs in, `/`-separated, empty for
/// the package directory), with that directory named as lihaaf names it:
/// `$DIR`.
///
/// trybuild accepts a snapshot written by any of its normalizations, and
/// on a `-->` / `:::` line they name the fixture's directory three ways:
/// relative to the package (`tests/ui/foo.rs`, what trybuild writes
/// today), `$DIR/tests/ui/foo.rs`, and `$DIR/foo.rs`. lihaaf compiles each
/// fixture where it lives and names that directory `$DIR`, so the first
/// two become the third, and a snapshot trybuild accepts compares equal to
/// lihaaf's output of the same diagnostic. Every other line and path is
/// unchanged; a snapshot that is not UTF-8 is returned as it is (the
/// comparison reports it).
pub(crate) fn name_fixture_dir_as_lihaaf(snapshot: &[u8], dir: &str) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(snapshot) else {
        return snapshot.to_vec();
    };
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let Some(path) = trimmed
            .strip_prefix("--> ")
            .or_else(|| trimmed.strip_prefix("::: "))
        else {
            out.push_str(line);
            continue;
        };
        let marker_end = indent + 4;
        let rest = if dir.is_empty() {
            // A fixture in the package directory: trybuild's form is the
            // bare file name, which holds no `/` and is not a placeholder
            // (`$DIR/...`) or a rustc pseudo-path (`<...>`).
            let name = path.split(':').next().unwrap_or("");
            (!name.is_empty() && !name.contains('/') && !name.starts_with(['$', '<']))
                .then_some(path)
        } else {
            path.strip_prefix(dir)
                .or_else(|| {
                    path.strip_prefix("$DIR/")
                        .and_then(|after| after.strip_prefix(dir))
                })
                .and_then(|after| after.strip_prefix('/'))
        };
        match rest {
            Some(rest) => {
                out.push_str(&line[..marker_end]);
                out.push_str("$DIR/");
                out.push_str(rest);
            }
            None => out.push_str(line),
        }
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::discovery::CallSite;

    /// A crate at `root` with `files` (path, contents) and a fixture
    /// registered for each `(path, kind)` of `fixtures`, as discovery
    /// reports it.
    fn discovered(root: &Path, path: &str, kind: FixtureKind) -> DiscoveredFixture {
        let call_site = CallSite {
            file: root.join("tests/trybuild.rs"),
            line: 1,
            enclosing_test_fn: None,
        };
        DiscoveredFixture {
            fixture_path: root.join(path).canonicalize().unwrap(),
            relative_path: path.to_string(),
            kind,
            call_site: call_site.clone(),
            registrations: vec![call_site],
            trybuild_paths: vec![path.to_string()],
            unsupported: None,
        }
    }

    fn write(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// Two fixtures with one file name in different directories are both
    /// run, each staged at its own report path with its own snapshot (or
    /// none): conversion used to flatten them by name, so one replaced the
    /// other, or kept the other's snapshot beside it.
    #[test]
    fn fixtures_with_one_name_stay_apart_with_their_own_snapshots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "tests/a/check.rs", "// a\n");
        write(root, "tests/a/check.stderr", "error: a\n");
        write(root, "tests/b/check.rs", "// b\n");
        let fixtures = [
            discovered(root, "tests/a/check.rs", FixtureKind::CompileFail),
            discovered(root, "tests/b/check.rs", FixtureKind::CompileFail),
        ];
        let cleanup = CleanupGuard::new(false);
        let manifest = convert_fixtures(root, &fixtures, &[], &cleanup).expect("convert");

        let staged_root = converted_fixtures_root(root);
        assert!(manifest.fixtures.iter().all(|f| f.excluded.is_none()));
        let a = &manifest.fixtures[0];
        let b = &manifest.fixtures[1];
        assert_eq!(
            (a.fixture.as_str(), b.fixture.as_str()),
            ("tests/a/check.rs", "tests/b/check.rs")
        );
        let staged_a = a.staged.as_ref().unwrap();
        let staged_b = b.staged.as_ref().unwrap();
        assert_eq!(staged_a.anchor, staged_root.join("tests/a/check.rs"));
        assert_eq!(std::fs::read_to_string(&staged_a.anchor).unwrap(), "// a\n");
        assert_eq!(
            std::fs::read_to_string(staged_root.join("tests/a/check.stderr")).unwrap(),
            "error: a\n"
        );
        assert_eq!(staged_b.anchor, staged_root.join("tests/b/check.rs"));
        assert!(!staged_root.join("tests/b/check.stderr").exists());
    }

    /// The units the inner session runs compile each fixture where it
    /// lives, named by its report name, with its snapshot in the staged
    /// tree.
    #[test]
    fn units_compile_the_fixture_in_place_with_a_staged_snapshot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "tests/ui/bad.rs", "mod helper;\n");
        write(root, "tests/ui/bad.stderr", "error\n");
        let fixtures = [discovered(
            root,
            "tests/ui/bad.rs",
            FixtureKind::CompileFail,
        )];
        let cleanup = CleanupGuard::new(false);
        let manifest = convert_fixtures(root, &fixtures, &[], &cleanup).expect("convert");
        let units = manifest.units();
        assert_eq!(units.len(), 1);
        let unit = &units[0];
        assert_eq!(
            unit.path,
            root.join("tests/ui/bad.rs").canonicalize().unwrap()
        );
        assert_eq!(unit.relative_path, "tests/ui/bad.rs");
        assert_eq!(unit.kind, crate::discovery::FixtureKind::CompileFail);
        assert_eq!(
            unit.snapshot.anchor,
            converted_fixtures_root(root).join("tests/ui/bad.rs")
        );
        assert_eq!(
            unit.snapshot_path(),
            converted_fixtures_root(root).join("tests/ui/bad.stderr")
        );
        assert!(unit.dir_identity.is_some() || cfg!(not(unix)));
    }

    /// `--compat-filter` selects by report name — the fixture's path in
    /// the checkout — and every other fixture is excluded, not staged; an
    /// unsupported fixture is excluded with its reason.
    #[test]
    fn filters_and_unsupported_fixtures_exclude_with_a_reason() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "tests/a/one.rs", "\n");
        write(root, "tests/b/two.rs", "\n");
        write(root, "tests/b/three.rs", "\n");
        let mut unsupported = discovered(root, "tests/b/three.rs", FixtureKind::Pass);
        unsupported.unsupported = Some("trybuild runs it 2 times".into());
        let fixtures = [
            discovered(root, "tests/a/one.rs", FixtureKind::Pass),
            discovered(root, "tests/b/two.rs", FixtureKind::Pass),
            unsupported,
        ];
        let cleanup = CleanupGuard::new(false);
        let manifest = convert_fixtures(root, &fixtures, &["tests/b/".to_string()], &cleanup)
            .expect("convert");
        let summary: Vec<(&str, Option<String>)> = manifest
            .fixtures
            .iter()
            .map(|f| {
                (
                    f.fixture.as_str(),
                    f.excluded.as_ref().map(Exclusion::reason),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "tests/a/one.rs",
                    Some("not selected by --compat-filter".to_string())
                ),
                (
                    "tests/b/three.rs",
                    Some("unsupported: trybuild runs it 2 times".to_string())
                ),
                ("tests/b/two.rs", None),
            ]
        );
        let staged_root = converted_fixtures_root(root);
        assert!(!staged_root.join("tests/a/one.rs").exists());
        assert!(!staged_root.join("tests/b/three.rs").exists());
        assert!(staged_root.join("tests/b/two.rs").is_file());
        assert_eq!(manifest.units().len(), 1);
    }

    /// A snapshot whose fixture lost it between runs does not survive into
    /// the next comparison: the staged tree is recreated every run.
    #[test]
    fn a_stale_staged_snapshot_is_removed_on_the_next_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "tests/ui/bad.rs", "\n");
        write(root, "tests/ui/bad.stderr", "error\n");
        let fixtures = [discovered(
            root,
            "tests/ui/bad.rs",
            FixtureKind::CompileFail,
        )];
        convert_fixtures(root, &fixtures, &[], &CleanupGuard::new(false)).unwrap();
        let staged_snapshot = converted_fixtures_root(root).join("tests/ui/bad.stderr");
        assert!(staged_snapshot.is_file());

        std::fs::remove_file(root.join("tests/ui/bad.stderr")).unwrap();
        convert_fixtures(root, &fixtures, &[], &CleanupGuard::new(false)).unwrap();
        assert!(!staged_snapshot.exists());
    }

    /// The staged tree is recreated only as lihaaf's own: a symbolic link
    /// planted at its name, or a directory there that holds no marker,
    /// stops the run instead of being followed or removed, and nothing in
    /// it or behind it is touched.
    #[cfg(unix)]
    #[test]
    fn a_staged_tree_without_the_marker_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(root, "tests/ui/ok.rs", "\n");
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("sentinel"), "precious").unwrap();
        let staged_root = converted_fixtures_root(root);
        let fixtures = [discovered(root, "tests/ui/ok.rs", FixtureKind::Pass)];
        // An earlier run's tree is lihaaf's, and is recreated.
        convert_fixtures(root, &fixtures, &[], &CleanupGuard::new(false)).unwrap();
        assert!(staged_root.join("tests/ui/ok.rs").is_file());
        convert_fixtures(root, &fixtures, &[], &CleanupGuard::new(false)).unwrap();
        assert!(staged_root.join("tests/ui/ok.rs").is_file());

        let refused =
            |what: &str| match convert_fixtures(root, &fixtures, &[], &CleanupGuard::new(false)) {
                Err(Error::Session(crate::Outcome::ConfigInvalid { message })) => {
                    assert!(
                        message.contains("not marked as lihaaf's own"),
                        "{what}: {message}"
                    )
                }
                other => panic!("{what}: expected CONFIG_INVALID, got {other:?}"),
            };
        std::fs::remove_dir_all(&staged_root).unwrap();
        std::os::unix::fs::symlink(outside.path(), &staged_root).unwrap();
        refused("a link");
        assert!(
            std::fs::symlink_metadata(&staged_root)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        std::fs::remove_file(&staged_root).unwrap();
        write(&staged_root, "kept.rs", "precious");
        refused("an unmarked directory");
        assert_eq!(
            std::fs::read_to_string(staged_root.join("kept.rs")).unwrap(),
            "precious"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("sentinel")).unwrap(),
            "precious"
        );
    }

    /// Every form in which trybuild names the fixture's directory on a
    /// span line becomes lihaaf's `$DIR`; other paths, other lines, and the
    /// rest of each line stay as written.
    #[test]
    fn trybuild_names_of_the_fixture_directory_become_dir() {
        let snapshot = "error[E0308]: mismatched types\n \
                        --> tests/ui/foo.rs:3:5\n  |\n\
                        3 |     let _: u8 = \"x\";\n  |\n\
                        note: defined here\n   \
                        ::: tests/ui/helper.rs:1:1\n  \
                        --> $DIR/tests/ui/foo.rs:4:1\n  \
                        --> $DIR/foo.rs:5:1\n  \
                        --> tests/uix/foo.rs:6:1\n  \
                        --> src/lib.rs:7:1\n  \
                        --> $WORKSPACE/tests/ui/other.rs:8:1\n\
                        note: tests/ui/foo.rs is mentioned in prose\r\n  \
                        --> tests/ui/foo.rs:9:1\r\n";
        let named =
            String::from_utf8(name_fixture_dir_as_lihaaf(snapshot.as_bytes(), "tests/ui")).unwrap();
        assert_eq!(
            named,
            "error[E0308]: mismatched types\n \
             --> $DIR/foo.rs:3:5\n  |\n\
             3 |     let _: u8 = \"x\";\n  |\n\
             note: defined here\n   \
             ::: $DIR/helper.rs:1:1\n  \
             --> $DIR/foo.rs:4:1\n  \
             --> $DIR/foo.rs:5:1\n  \
             --> tests/uix/foo.rs:6:1\n  \
             --> src/lib.rs:7:1\n  \
             --> $WORKSPACE/tests/ui/other.rs:8:1\n\
             note: tests/ui/foo.rs is mentioned in prose\r\n  \
             --> $DIR/foo.rs:9:1\r\n"
        );
    }

    /// A fixture in the package directory itself: trybuild names it by its
    /// file name alone, which becomes `$DIR/<name>`; placeholders and rustc
    /// pseudo-paths are not file names in that directory.
    #[test]
    fn a_fixture_in_the_package_directory_is_named_by_its_file_name() {
        let snapshot = " --> foo.rs:1:1\n --> $DIR/foo.rs:2:1\n --> <anon>:3:1\n \
                        --> src/lib.rs:4:1\n";
        assert_eq!(
            String::from_utf8(name_fixture_dir_as_lihaaf(snapshot.as_bytes(), "")).unwrap(),
            " --> $DIR/foo.rs:1:1\n --> $DIR/foo.rs:2:1\n --> <anon>:3:1\n --> src/lib.rs:4:1\n"
        );
    }

    /// A snapshot that is not UTF-8 is staged unchanged, for the comparison
    /// to report.
    #[test]
    fn a_snapshot_that_is_not_utf8_is_unchanged() {
        let bytes = b" --> tests/ui/foo.rs:1:1\n\xff\n";
        assert_eq!(
            name_fixture_dir_as_lihaaf(bytes, "tests/ui"),
            bytes.to_vec()
        );
    }

    /// The fixture's directory is named relative to the package trybuild
    /// runs in, and not at all when it lies outside.
    #[test]
    fn the_fixture_directory_is_relative_to_the_package() {
        let root = Path::new("/w/member");
        assert_eq!(
            package_relative_dir(Path::new("/w/member/tests/ui"), root).as_deref(),
            Some("tests/ui")
        );
        assert_eq!(
            package_relative_dir(Path::new("/w/member"), root).as_deref(),
            Some("")
        );
        assert_eq!(
            package_relative_dir(Path::new("/w/other/tests"), root),
            None
        );
    }

    /// Staging rewrites the copy, never the adopter's snapshot.
    #[test]
    fn the_staged_snapshot_names_the_fixture_directory_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().unwrap();
        write(&root, "tests/ui/foo.rs", "fn main() {}\n");
        let recorded = "error: e\n --> tests/ui/foo.rs:1:1\n";
        write(&root, "tests/ui/foo.stderr", recorded);

        let fixtures = [discovered(
            &root,
            "tests/ui/foo.rs",
            FixtureKind::CompileFail,
        )];
        convert_fixtures(&root, &fixtures, &[], &CleanupGuard::new(false)).unwrap();
        let staged = converted_fixtures_root(&root).join("tests/ui/foo.stderr");
        assert_eq!(
            std::fs::read_to_string(staged).unwrap(),
            "error: e\n --> $DIR/foo.rs:1:1\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("tests/ui/foo.stderr")).unwrap(),
            recorded
        );
    }
}
