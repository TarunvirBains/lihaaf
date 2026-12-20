//! Fixture discovery.
//!
//! Walk `fixture_dirs` non-recursively, collect `*.rs` files, classify
//! each as compile_pass or compile_fail by directory marker, and sort
//! results lexicographically for deterministic output.
//!
//! ## Why non-recursive
//!
//! The flat walk keeps fixture intent obvious and avoids ambiguity in
//! marker handling. If a project wants deep fixture trees, each sub-dir
//! is listed explicitly in `fixture_dirs`. Subdirectories and files other
//! than `.rs` fixtures and `.stderr` snapshots are not fixtures (helper
//! modules, READMEs) and are left alone.
//!
//! ## Nothing is skipped silently
//!
//! A configured directory that does not exist, a symlinked fixture, a
//! snapshot whose fixture is gone, and a suite with no fixtures are all
//! `CONFIG_INVALID` (see [`collect`]): each would otherwise shrink the run
//! without a trace.
//!
//! ## Filtering
//!
//! `--filter <substr>` is applied by [`filter`]. Multiple filters
//! are OR'd. Substring match against the relative path from the
//! crate root (forward-slash form for cross-OS determinism).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::config::Suite;
use crate::error::{Error, Outcome};
use crate::managed_fs::{EntryKind, FileIdentity, Located, ManagedDir};
use crate::util;

/// One discovered fixture.
#[derive(Debug, Clone)]
pub struct Fixture {
    /// Absolute path to the `.rs` file.
    pub path: PathBuf,
    /// Relative path from the crate root, forward-slash form. Used for
    /// `--filter`, the report, and the snapshot's relative-path
    /// rendering.
    pub relative_path: String,
    /// Stem (filename without extension). It only labels the fixture's
    /// work directory for a reader (see `worker::work_dir_name`).
    pub stem: String,
    /// Whether the fixture is compile_pass or compile_fail (per the
    /// directory-name marker).
    pub kind: FixtureKind,
    /// The identity of the fixture's directory when discovery read it
    /// (`None` where the platform reports none). The fixture is checked
    /// against it right before its rustc runs, so a directory replaced
    /// during the run — by a symbolic link elsewhere, say — is noticed.
    pub dir_identity: Option<FileIdentity>,
    /// Where the fixture's `.stderr` snapshot is read and blessed: beside
    /// the fixture for every fixture discovery finds; in compat mode, in
    /// the staged tree, so a compat run never writes into the adopter's
    /// checkout.
    pub snapshot: SnapshotHome,
}

impl Fixture {
    /// The path of the fixture's `.stderr` snapshot (see
    /// [`SnapshotHome`]).
    pub fn snapshot_path(&self) -> PathBuf {
        crate::snapshot::snapshot_path(&self.snapshot.anchor)
    }
}

/// Where a fixture's snapshot lives: beside its anchor, a file whose
/// extension, swapped for `stderr`, names the snapshot.
#[derive(Debug, Clone)]
pub struct SnapshotHome {
    /// The file the snapshot belongs to: the fixture itself for a fixture
    /// discovery finds, the staged copy of a trybuild fixture in compat
    /// mode. `--bless` writes a snapshot only while its anchor is still a
    /// regular file in its directory, so a snapshot never outlives the
    /// file it belongs to.
    pub anchor: PathBuf,
    /// The identity of the anchor's directory when it was found (`None`
    /// where the platform reports none). Reading and blessing the
    /// snapshot require the directory to still be that one, so a
    /// directory replaced during the run is never written into.
    pub dir_identity: Option<FileIdentity>,
}

impl SnapshotHome {
    /// The snapshot home of a fixture found at `path` in the directory
    /// whose identity is `dir_identity`: the snapshot sits beside it.
    pub fn beside(path: &Path, dir_identity: Option<FileIdentity>) -> Self {
        Self {
            anchor: path.to_path_buf(),
            dir_identity,
        }
    }
}

/// Compile-pass vs compile-fail classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureKind {
    /// Adopter expects rustc to exit 0.
    CompilePass,
    /// Adopter expects rustc to exit non-zero AND the normalized stderr
    /// to match the sibling `.stderr` snapshot.
    CompileFail,
}

/// Collect every fixture under `suite.fixture_dirs`, sorted
/// lexicographically by relative path. `--filter` is applied separately
/// by [`filter`], so the caller can tell an empty suite from a filter that
/// matched nothing.
///
/// `crate_root` is the directory containing the consumer crate's
/// `Cargo.toml`. Relative `fixture_dirs` resolve against it.
///
/// Each suite's discovery runs independently — fixtures from different
/// suites never appear in the same returned vector. The session orchestrator
/// loops over suites and aggregates per-suite results into a final report.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`], naming every offending path, when:
///
/// - a `fixture_dirs` entry does not exist, is not a directory, resolves
///   outside the crate root, or names a directory another entry already
///   names. Only the default directories — used when the default suite
///   sets no `fixture_dirs` — may be absent, and at least one directory
///   must exist;
/// - a fixture directory holds a `.rs` entry that is not a regular file
///   (a symlink, say) or whose name is not UTF-8, or a `.stderr` snapshot
///   with no `.rs` fixture beside it;
/// - the suite's directories hold no fixture at all.
///
/// Each of these would otherwise drop fixtures from the run without
/// notice: a mistyped directory, a fixture renamed away from its
/// snapshot, an empty suite. [`Error::Io`] when a directory cannot be
/// read.
pub fn collect(suite: &Suite, crate_root: &Path) -> Result<Vec<Fixture>, Error> {
    let canonical_crate_root = crate_root.canonicalize().map_err(|e| {
        Error::io(
            e,
            "canonicalizing crate_root",
            Some(crate_root.to_path_buf()),
        )
    })?;

    let existing_dirs = resolve_fixture_dirs(suite, crate_root, &canonical_crate_root)?;

    let marker = suite.compile_fail_marker.as_str();
    let mut fixtures: Vec<Fixture> = Vec::new();
    let mut problems: Vec<String> = Vec::new();

    for dir in &existing_dirs {
        let kind = classify_dir(dir, marker);
        // `resolve_fixture_dirs` keeps only directories inside the root.
        let relative_dir = dir.strip_prefix(&canonical_crate_root).unwrap_or(dir);
        let reported_dir = match report_name(relative_dir, "directory") {
            Ok(name) => name,
            Err(problem) => {
                problems.push(format!("{}: {problem}", message_path(relative_dir)));
                continue;
            }
        };
        let dir_identity = directory_identity(dir)?;
        let entries = std::fs::read_dir(dir)
            .map_err(|e| Error::io(e, "reading fixture_dirs", Some(dir.clone())))?;
        // Stems of every `.rs` entry and of every `.stderr` entry, to find
        // snapshots whose fixture is gone.
        let mut fixture_stems: BTreeSet<OsString> = BTreeSet::new();
        let mut snapshots: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| Error::io(e, "iterating fixture_dirs", Some(dir.clone())))?;
            let p = entry.path();
            let (Some(stem), Some(extension)) = (p.file_stem(), p.extension()) else {
                continue;
            };
            if extension != "stderr" && extension != "rs" {
                // Not a fixture: helper modules live in subdirectories,
                // and READMEs or `.gitkeep` files may sit beside fixtures.
                continue;
            }
            let shown = display_path(&p, &canonical_crate_root);
            // The entry's own type: a symbolic link is not followed.
            let file_type = entry
                .file_type()
                .map_err(|e| Error::io(e, "reading a fixture's file type", Some(p.clone())))?;
            if extension == "stderr" {
                if !file_type.is_file() {
                    problems.push(format!(
                        "{shown}: a snapshot that is not a regular file (a symlink, directory, or \
                         FIFO); lihaaf reads and blesses only regular snapshot files"
                    ));
                }
                snapshots.push(p.clone());
                continue;
            }
            fixture_stems.insert(stem.to_os_string());
            if !file_type.is_file() {
                problems.push(format!(
                    "{shown}: not a regular file (a symlink or directory); a fixture must be a \
                     file in its fixture directory, because its snapshot is written beside it"
                ));
                continue;
            }
            let Some(stem) = stem.to_str() else {
                problems.push(format!(
                    "{shown}: the file name is not UTF-8; fixture names appear in reports, \
                     `--filter`, and snapshot paths"
                ));
                continue;
            };
            let file_name = match report_name(Path::new(entry.file_name().as_os_str()), "file") {
                Ok(name) => name,
                Err(problem) => {
                    problems.push(format!(
                        "{}: {problem}",
                        message_path(&relative_dir.join(entry.file_name()))
                    ));
                    continue;
                }
            };
            let p = util::canonicalize_within_base(dir, &p).map_err(|e| {
                Error::io(
                    e,
                    "resolving a fixture inside its directory",
                    Some(p.clone()),
                )
            })?;
            fixtures.push(Fixture {
                snapshot: SnapshotHome::beside(&p, dir_identity),
                path: p,
                relative_path: if reported_dir.is_empty() {
                    file_name
                } else {
                    format!("{reported_dir}/{file_name}")
                },
                stem: stem.to_string(),
                kind,
                dir_identity,
            });
        }
        // The directory listed must be the one whose identity the fixtures
        // carry.
        if directory_identity(dir)? != dir_identity {
            return Err(Error::io(
                std::io::Error::other("the directory was replaced while lihaaf read it"),
                "reading fixture_dirs",
                Some(dir.clone()),
            ));
        }
        for snapshot in snapshots {
            if snapshot
                .file_stem()
                .is_some_and(|stem| !fixture_stems.contains(stem))
            {
                problems.push(format!(
                    "{}: a snapshot without a fixture (no `{}` beside it)",
                    display_path(&snapshot, &canonical_crate_root),
                    snapshot.with_extension("rs").file_name().map_or_else(
                        || String::from("<fixture>.rs"),
                        |name| name.to_string_lossy().into_owned()
                    ),
                ));
            }
        }
    }

    if !problems.is_empty() {
        problems.sort();
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{}\": fixture directory entries lihaaf cannot use:\n{}\nWhy this \
                 matters: lihaaf would skip each of these silently — a fixture renamed away from \
                 its snapshot, or a snapshot left behind by a deleted fixture, would make a run \
                 that tests less look like a pass, and a name that reports cannot show exactly \
                 would let two fixtures pass for one.\nFix: rename or restore the fixture beside \
                 each snapshot, delete snapshots whose fixture is gone, and make each fixture a \
                 regular `.rs` file whose path from the crate root is UTF-8 and has no \
                 backslash.",
                suite.name,
                bullet_list(&problems),
            ),
        }));
    }

    if fixtures.is_empty() {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{}\" has no fixtures: its fixture directories ({}) hold no `.rs` \
                 files.\nWhy this matters: a suite that runs nothing would pass and hide the \
                 mistake.\nFix: add fixtures, point `fixture_dirs` at the directories that hold \
                 them, or (for a named suite) remove the suite.",
                suite.name,
                existing_dirs
                    .iter()
                    .map(|dir| display_path(dir, &canonical_crate_root))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        }));
    }

    // Sort lexicographically by relative path for deterministic
    // emission.
    fixtures.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    Ok(fixtures)
}

/// One `fixture_dirs` entry of a suite that names something on disk (see
/// [`configured_fixture_dirs`]).
#[derive(Debug, Clone)]
pub(crate) struct ConfiguredDir {
    /// The entry as configured.
    pub(crate) configured: PathBuf,
    /// Where it is.
    pub(crate) located: Located,
}

/// Every `suite.fixture_dirs` entry that names something: each joined to
/// `crate_root` and located, with symbolic links followed (see
/// [`Located::find`]). An entry that names nothing — it, or a directory on
/// the way to it, does not exist — is left out: only a suite that runs
/// needs its directories, and [`collect`] reports them for it.
///
/// The session reads these for every suite, selected or not: two suites
/// may not share a directory, and no directory lihaaf removes or recreates
/// may hold one.
///
/// # Errors
///
/// [`Error::Io`] naming the entry when lihaaf cannot tell whether it names
/// anything (a directory on the way to it cannot be searched, say): it
/// could be one of those cases.
pub(crate) fn configured_fixture_dirs(
    suite: &Suite,
    crate_root: &Path,
) -> Result<Vec<ConfiguredDir>, Error> {
    let mut found = Vec::new();
    for dir in &suite.fixture_dirs {
        let joined = if dir.is_absolute() {
            dir.clone()
        } else {
            crate_root.join(dir)
        };
        let located = Located::find(&joined).map_err(|e| {
            Error::io(
                e,
                format!(
                    "inspecting suite \"{}\"'s fixture directory \"{}\" (lihaaf checks every \
                     suite's fixture directories, selected or not, before it removes or recreates \
                     its own directories)",
                    suite.name,
                    dir.display()
                ),
                Some(joined.clone()),
            )
        })?;
        if let Some(located) = located {
            found.push(ConfiguredDir {
                configured: dir.clone(),
                located,
            });
        }
    }
    Ok(found)
}

/// Recheck `fixtures` (one suite's selection) right before they are
/// dispatched: each must still be a regular file in the directory
/// discovery read, which must still be that directory. Returns one line
/// per fixture that changed.
///
/// A build can take minutes; a fixture renamed or deleted meanwhile, or a
/// directory replaced, would otherwise reach rustc as a missing file whose
/// error output could be compared, or blessed, as a diagnostic.
pub fn changed_since_discovery(fixtures: &[Fixture]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut dirs: Vec<(PathBuf, Result<ManagedDir, String>)> = Vec::new();
    for fixture in fixtures {
        let (Some(parent), Some(name)) = (fixture.path.parent(), fixture.path.file_name()) else {
            continue;
        };
        let index = match dirs.iter().position(|(path, _)| path == parent) {
            Some(index) => index,
            None => {
                let opened = ManagedDir::open_expected(parent, fixture.dir_identity)
                    .map_err(|e| e.to_string());
                dirs.push((parent.to_path_buf(), opened));
                dirs.len() - 1
            }
        };
        let problem = match &dirs[index].1 {
            Err(error) => Some(format!("its directory changed: {error}")),
            Ok(dir) => entry_problem(dir, name),
        };
        if let Some(problem) = problem {
            problems.push(format!("{}: {problem}", fixture.relative_path));
        }
    }
    problems
}

/// Check one fixture right before its rustc runs: it must still be a
/// regular file in the directory discovery read, which must still be that
/// directory (see [`changed_since_discovery`]).
///
/// # Errors
///
/// What changed, when the fixture or its directory did.
pub fn still_discovered(fixture: &Fixture) -> Result<(), String> {
    let (Some(parent), Some(name)) = (fixture.path.parent(), fixture.path.file_name()) else {
        return Err("its path names no file in a directory".to_string());
    };
    let dir = ManagedDir::open_expected(parent, fixture.dir_identity)
        .map_err(|error| format!("its directory changed: {error}"))?;
    match entry_problem(&dir, name) {
        None => Ok(()),
        Some(problem) => Err(problem),
    }
}

/// What is wrong with the fixture entry `name` of `dir`, if anything: it
/// must be a regular file.
fn entry_problem(dir: &ManagedDir, name: &std::ffi::OsStr) -> Option<String> {
    match dir.entry_kind(name) {
        Ok(Some(EntryKind::File)) => None,
        Ok(None) => Some("it no longer exists".to_string()),
        Ok(Some(_)) => Some("it is no longer a regular file".to_string()),
        Err(error) => Some(format!("it cannot be inspected ({error})")),
    }
}

/// Keep the fixtures whose relative path contains any of `filters`
/// (`--filter`, OR'd, case-sensitive substring match). No filters keeps
/// every fixture.
pub fn filter(mut fixtures: Vec<Fixture>, filters: &[String]) -> Vec<Fixture> {
    if !filters.is_empty() {
        fixtures.retain(|f| filters.iter().any(|sub| f.relative_path.contains(sub)));
    }
    fixtures
}

/// Resolve and check `suite.fixture_dirs` (see [`collect`]): the canonical
/// directories, in configuration order.
fn resolve_fixture_dirs(
    suite: &Suite,
    crate_root: &Path,
    canonical_crate_root: &Path,
) -> Result<Vec<PathBuf>, Error> {
    let defaulted = suite.inherited.default_fixture_dirs;
    let mut existing_dirs: Vec<PathBuf> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for dir in &suite.fixture_dirs {
        let resolved = if dir.is_absolute() {
            dir.clone()
        } else {
            crate_root.join(dir)
        };
        let entry = format!("\"{}\"", dir.display());

        let canonical = match resolved.canonicalize() {
            Ok(canonical) => canonical,
            // A symbolic link whose target is gone is not an absent
            // directory: following it was meant to find fixtures.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && resolved
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.file_type().is_symlink()) =>
            {
                problems.push(format!(
                    "{entry}: is a symbolic link whose target does not exist (looked for {})",
                    resolved.display()
                ));
                continue;
            }
            // lihaaf's default directories are a convention, not a
            // requirement: a crate may have only one of them.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && defaulted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                problems.push(format!(
                    "{entry}: does not exist (looked for {})",
                    resolved.display()
                ));
                continue;
            }
            Err(e) => {
                return Err(Error::io(
                    e,
                    "resolving a fixture_dirs entry",
                    Some(resolved),
                ));
            }
        };
        // The kind is read from the directory's name. Through a link, the
        // configured name and the resolved one must agree on it.
        let marker = suite.compile_fail_marker.as_str();
        let kinds_disagree = dir.file_name().is_some_and(|configured| {
            classify_name(configured.to_str().unwrap_or(""), marker)
                != classify_dir(&canonical, marker)
        });
        if !canonical.is_dir() {
            problems.push(format!("{entry}: is not a directory"));
        } else if kinds_disagree {
            problems.push(format!(
                "{entry}: its name and the name of the directory it resolves to ({}) disagree \
                 on whether they contain \"{marker}\", so its fixtures could be read as \
                 compile_fail or compile_pass; name the link and its target alike",
                canonical.display()
            ));
        } else if !canonical.starts_with(canonical_crate_root) {
            problems.push(format!(
                "{entry}: resolves to {}, outside the crate root {}; fixtures and their \
                 snapshots must live inside the crate",
                canonical.display(),
                canonical_crate_root.display()
            ));
        } else if existing_dirs.contains(&canonical) {
            problems.push(format!(
                "{entry}: names the same directory as an earlier entry, so its fixtures would \
                 run twice"
            ));
        } else {
            existing_dirs.push(canonical);
        }
    }

    if !problems.is_empty() {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{}\".fixture_dirs has entries that do not name a fixture directory \
                 inside the crate root {}:\n{}\nWhy this matters: lihaaf runs only the fixtures \
                 it finds; a mistyped or misplaced directory would drop its fixtures from the \
                 run without notice.\nFix: correct each entry, or remove it when the suite \
                 lists other directories. Only the default directories ({}), used when the \
                 default suite sets no `fixture_dirs`, may be absent.",
                suite.name,
                crate_root.display(),
                bullet_list(&problems),
                crate::config::DEFAULT_FIXTURE_DIRS.join(", "),
            ),
        }));
    }

    if existing_dirs.is_empty() {
        return Err(Error::Session(Outcome::ConfigInvalid {
            message: format!(
                "suite \"{}\".fixture_dirs resolves to zero existing directories under {}.\nWhy \
                 this matters: nothing to test.\n  Configured: {:?}\nFix: create one of these \
                 directories and put the suite's fixtures in it, or set `fixture_dirs` to the \
                 directories that hold them.",
                suite.name,
                crate_root.display(),
                suite.fixture_dirs
            ),
        }));
    }
    Ok(existing_dirs)
}

/// The report name of `relative`, a path inside the crate root: its
/// components joined with `/`. Reports, `--filter`, and the session's
/// bookkeeping identify a fixture by this name, so it must name exactly
/// one path. `what` ("directory" or "file") words the problem.
///
/// # Errors
///
/// A component that is not UTF-8 (it could reach a report only lossily, so
/// two paths could share a name), or — on Unix, where it is an ordinary
/// file-name byte — one containing a backslash, which reports read as a
/// separator (`a\b` and `a/b` would share a name, and `..\..` would look
/// like a path that climbs out of the directory).
pub(crate) fn report_name(relative: &Path, what: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            return Err(format!(
                "the {what} path is not a plain path inside the crate root"
            ));
        };
        let Some(part) = component.to_str() else {
            return Err(format!(
                "the {what} name is not UTF-8; fixture paths appear in reports and `--filter`"
            ));
        };
        if cfg!(unix) && part.contains('\\') {
            return Err(format!(
                "the {what} name contains a backslash, which reports and `--filter` read as a \
                 path separator"
            ));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// `relative` for a message: its components joined with `/`, each shown
/// as written (lossily when it is not UTF-8). Unlike a report name it may
/// be ambiguous; it only has to point a reader at the entry.
fn message_path(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `path` relative to the crate root for messages, or as given when it
/// lies outside it.
fn display_path(path: &Path, canonical_crate_root: &Path) -> String {
    util::relative_to(path, canonical_crate_root)
        .unwrap_or_else(|_| util::to_forward_slash(&path.to_string_lossy()))
}

/// The identity of the fixture directory `dir` (canonical).
fn directory_identity(dir: &Path) -> Result<Option<FileIdentity>, Error> {
    ManagedDir::open_root(dir)
        .map(|opened| opened.identity())
        .map_err(|e| Error::io(e, "opening a fixture directory", Some(dir.to_path_buf())))
}

/// One `  - item` line per entry.
fn bullet_list(items: &[String]) -> String {
    items
        .iter()
        .map(|item| format!("  - {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Classify a fixture directory by name: a fixture is
/// compile_fail if its enclosing directory name (relative to crate
/// root) contains the `compile_fail_marker` substring; otherwise
/// compile_pass.
///
/// Classification is by the directory's filename (the leaf segment), not the
/// full path — the marker ought to be discriminating at the leaf, and
/// fixture authors shouldn't accidentally have a parent path
/// containing the marker (e.g., a `tests/compile_fail/sub/` adopter
/// who wants the `sub/` to be compile_pass).
fn classify_dir(dir: &Path, marker: &str) -> FixtureKind {
    classify_name(
        dir.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        marker,
    )
}

/// [`classify_dir`] for a directory name.
fn classify_name(leaf: &str, marker: &str) -> FixtureKind {
    if leaf.contains(marker) {
        FixtureKind::CompileFail
    } else {
        FixtureKind::CompilePass
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn suite(name: &str, dirs: Vec<&str>, marker: &str) -> Suite {
        Suite {
            name: name.to_string(),
            extern_crates: vec!["consumer".into()],
            fixture_dirs: dirs.into_iter().map(PathBuf::from).collect(),
            features: vec![],
            allow_lints: vec![],
            edition: "2021".into(),
            dev_deps: vec![],
            build_targets: Default::default(),
            compile_fail_marker: marker.to_string(),
            fixture_timeout_secs: 90,
            per_fixture_memory_mb: 1024,
            extra_substitutions: vec![],
            strip_lines: vec![],
            strip_line_prefixes: vec![],
            keep_foreign_span_bodies: false,
            inherited: Default::default(),
        }
    }

    #[test]
    fn classification_matches_directory_marker() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        let cp = tmp.path().join("tests/lihaaf/compile_pass");
        fs::create_dir_all(&cf).unwrap();
        fs::create_dir_all(&cp).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        fs::write(cp.join("b.rs"), "").unwrap();

        let s = suite(
            "default",
            vec!["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pass"],
            "compile_fail",
        );
        let fixtures = collect(&s, tmp.path()).unwrap();
        assert_eq!(fixtures.len(), 2);
        let a = fixtures.iter().find(|f| f.stem == "a").unwrap();
        let b = fixtures.iter().find(|f| f.stem == "b").unwrap();
        assert_eq!(a.kind, FixtureKind::CompileFail);
        assert_eq!(b.kind, FixtureKind::CompilePass);
    }

    #[test]
    fn sort_is_lexicographic() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        for name in ["zeta.rs", "alpha.rs", "mu.rs"] {
            fs::write(cf.join(name), "").unwrap();
        }
        let s = suite("default", vec!["tests/lihaaf/compile_fail"], "compile_fail");
        let fixtures = collect(&s, tmp.path()).unwrap();
        let stems: Vec<_> = fixtures.iter().map(|f| f.stem.clone()).collect();
        assert_eq!(stems, vec!["alpha".to_string(), "mu".into(), "zeta".into()]);
    }

    #[test]
    fn filter_or_match_against_relative_path() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("derive_aaa.rs"), "").unwrap();
        fs::write(cf.join("attr_bbb.rs"), "").unwrap();
        fs::write(cf.join("unrelated.rs"), "").unwrap();
        let s = suite("default", vec!["tests/lihaaf/compile_fail"], "compile_fail");
        let all = collect(&s, tmp.path()).unwrap();
        assert_eq!(all.len(), 3, "collect applies no filter");
        let fixtures = filter(all, &["derive".to_string(), "attr".to_string()]);
        assert_eq!(fixtures.len(), 2);
        assert!(
            filter(fixtures.clone(), &[]).len() == 2,
            "no filter keeps all"
        );
        assert!(
            filter(fixtures, &["DERIVE".to_string()]).is_empty(),
            "case-sensitive"
        );
    }

    /// The message of a `CONFIG_INVALID` error, which must say why and
    /// how to fix it.
    #[track_caller]
    fn config_invalid_message(err: Error) -> String {
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => {
                crate::error::assert_config_diagnostic(&message);
                message
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    #[test]
    fn missing_explicit_fixture_dirs_name_every_entry() {
        let tmp = tempdir().unwrap();
        let s = suite(
            "default",
            vec!["nope/never/exists", "also/missing"],
            "compile_fail",
        );
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        // The diagnostic names the offending suite so multi-suite
        // adopters can locate the typo without grepping.
        assert!(message.contains("\"default\""), "{message}");
        assert!(
            message.contains("\"nope/never/exists\": does not exist"),
            "{message}"
        );
        assert!(
            message.contains("\"also/missing\": does not exist"),
            "{message}"
        );
    }

    #[test]
    fn missing_fixture_dir_diagnostic_includes_named_suite() {
        // Multi-suite diagnostic surface: when a NAMED suite's
        // fixture_dirs entry is missing, the failure message must include
        // that suite's name so adopters know where to look.
        let tmp = tempdir().unwrap();
        let s = suite("spatial", vec!["tests/spatial/missing"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(message.contains("\"spatial\""), "{message}");
    }

    /// A mistyped directory beside a correct one used to be skipped: the
    /// run tested fewer fixtures and still passed.
    #[test]
    fn one_mistyped_explicit_dir_among_existing_ones_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        let s = suite(
            "default",
            vec!["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pas"],
            "compile_fail",
        );
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("\"tests/lihaaf/compile_pas\": does not exist"),
            "{message}"
        );
        assert!(
            !message.contains("\"tests/lihaaf/compile_fail\""),
            "only the bad entry is named: {message}"
        );
    }

    /// The default directories are a convention: a crate may have only one
    /// of them, as long as at least one exists.
    #[test]
    fn absent_default_dirs_are_allowed_when_one_exists() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        let mut s = suite(
            "default",
            crate::config::DEFAULT_FIXTURE_DIRS.to_vec(),
            "compile_fail",
        );
        s.inherited.default_fixture_dirs = true;
        let fixtures = collect(&s, tmp.path()).unwrap();
        assert_eq!(fixtures.len(), 1);

        // Spelled out explicitly, the same directories must all exist.
        s.inherited.default_fixture_dirs = false;
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("\"tests/lihaaf/compile_pass\": does not exist"),
            "{message}"
        );
    }

    /// A default directory that is a symbolic link to nothing used to
    /// count as absent, so a broken link silently dropped its fixtures.
    #[cfg(unix)]
    #[test]
    fn a_dangling_default_dir_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("gone"),
            tmp.path().join("tests/lihaaf/compile_pass"),
        )
        .unwrap();
        let mut s = suite(
            "default",
            crate::config::DEFAULT_FIXTURE_DIRS.to_vec(),
            "compile_fail",
        );
        s.inherited.default_fixture_dirs = true;
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains(
                "\"tests/lihaaf/compile_pass\": is a symbolic link whose target does not exist"
            ),
            "{message}"
        );
    }

    /// A fixture directory reached through a link whose own name and whose
    /// target's name disagree about the marker used to be classified by
    /// the target alone, silently reversing what the configuration reads
    /// as.
    #[cfg(unix)]
    #[test]
    fn a_marker_that_names_and_targets_disagree_on_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("a.rs"), "").unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("tests/passing")).unwrap();
        let s = suite("default", vec!["tests/passing"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains(
                "\"tests/passing\": its name and the name of the directory it resolves to"
            ),
            "{message}"
        );

        // Both names carry the marker: one kind, so it is fine.
        std::os::unix::fs::symlink(&real, tmp.path().join("tests/compile_fail_link")).unwrap();
        let s = suite("default", vec!["tests/compile_fail_link"], "compile_fail");
        let fixtures = collect(&s, tmp.path()).unwrap();
        assert_eq!(fixtures[0].kind, FixtureKind::CompileFail);
    }

    #[test]
    fn no_existing_default_dir_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let mut s = suite(
            "default",
            crate::config::DEFAULT_FIXTURE_DIRS.to_vec(),
            "compile_fail",
        );
        s.inherited.default_fixture_dirs = true;
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(message.contains("zero existing directories"), "{message}");
    }

    #[test]
    fn a_file_or_a_repeated_directory_is_not_a_fixture_dir() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        fs::write(tmp.path().join("tests/notes.txt"), "").unwrap();
        let s = suite(
            "default",
            vec![
                "tests/compile_fail",
                "tests/notes.txt",
                "./tests/compile_fail",
            ],
            "compile_fail",
        );
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("\"tests/notes.txt\": is not a directory"),
            "{message}"
        );
        assert!(
            message.contains("\"./tests/compile_fail\": names the same directory"),
            "{message}"
        );
    }

    #[test]
    fn existing_dirs_without_fixtures_are_config_invalid() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(cf.join("helpers")).unwrap();
        fs::write(cf.join("README.md"), "").unwrap();
        fs::write(cf.join("helpers/mod.rs"), "").unwrap();
        let s = suite("spatial", vec!["tests/compile_fail"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("suite \"spatial\" has no fixtures"),
            "{message}"
        );
        assert!(message.contains("tests/compile_fail"), "{message}");
    }

    /// A snapshot whose fixture was renamed, deleted, or given a mistyped
    /// extension: the fixture no longer runs, so the run must not pass.
    #[test]
    fn a_snapshot_without_a_fixture_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("kept.rs"), "").unwrap();
        fs::write(cf.join("kept.stderr"), "").unwrap();
        fs::write(cf.join("renamed.r"), "").unwrap();
        fs::write(cf.join("renamed.stderr"), "").unwrap();
        let s = suite("default", vec!["tests/compile_fail"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains(
                "tests/compile_fail/renamed.stderr: a snapshot without a fixture (no \
                 `renamed.rs` beside it)"
            ),
            "{message}"
        );
        assert!(!message.contains("kept"), "{message}");

        fs::remove_file(cf.join("renamed.stderr")).unwrap();
        let fixtures = collect(&s, tmp.path()).unwrap();
        let stems: Vec<_> = fixtures.iter().map(|f| f.stem.clone()).collect();
        assert_eq!(stems, ["kept"], "other files are not fixtures");
    }

    /// Each discovery error's fix validates when followed.
    #[test]
    fn discovery_fixes_validate_when_followed() {
        let tmp = tempdir().unwrap();
        // No default directory exists: create one with a fixture.
        let mut defaulted = suite(
            "default",
            crate::config::DEFAULT_FIXTURE_DIRS.to_vec(),
            "compile_fail",
        );
        defaulted.inherited.default_fixture_dirs = true;
        let message = config_invalid_message(collect(&defaulted, tmp.path()).unwrap_err());
        assert!(
            message.contains("Fix: create one of these directories"),
            "{message}"
        );
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("a.rs"), "").unwrap();
        assert_eq!(collect(&defaulted, tmp.path()).unwrap().len(), 1);

        // A mistyped entry beside a correct one: remove it.
        let mut typo = suite(
            "default",
            vec!["tests/lihaaf/compile_fail", "tests/lihaaf/compile_fial"],
            "compile_fail",
        );
        let message = config_invalid_message(collect(&typo, tmp.path()).unwrap_err());
        assert!(
            message.contains("Fix: correct each entry, or remove it when the suite lists other"),
            "{message}"
        );
        typo.fixture_dirs.pop();
        assert_eq!(collect(&typo, tmp.path()).unwrap().len(), 1);

        // A named suite with an empty directory: add a fixture.
        fs::create_dir_all(tmp.path().join("tests/empty")).unwrap();
        let empty = suite("named", vec!["tests/empty"], "compile_fail");
        let message = config_invalid_message(collect(&empty, tmp.path()).unwrap_err());
        assert!(
            message.contains("or (for a named suite) remove the suite"),
            "{message}"
        );
        fs::write(tmp.path().join("tests/empty/b.rs"), "").unwrap();
        assert_eq!(collect(&empty, tmp.path()).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_fixture_dir_outside_crate_root_is_rejected() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let crate_root = tmp.path().join("crate");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&crate_root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("escape.rs"), "").unwrap();

        let linked = crate_root.join("fixtures-link");
        symlink(&outside, &linked).unwrap();

        let s = suite("default", vec!["fixtures-link"], "compile_fail");
        let message = config_invalid_message(collect(&s, &crate_root).unwrap_err());
        assert!(
            message.contains("\"fixtures-link\": resolves to")
                && message.contains("outside the crate root"),
            "{message}"
        );
    }

    /// A symlinked fixture used to be skipped without notice; its snapshot
    /// would be written beside the link target.
    #[cfg(unix)]
    #[test]
    fn symlinked_fixture_file_is_config_invalid() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let crate_root = tmp.path().join("crate");
        let fixture_dir = crate_root.join("tests/lihaaf/compile_fail");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&fixture_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(fixture_dir.join("local.rs"), "").unwrap();
        fs::write(outside.join("escape.rs"), "").unwrap();

        symlink(
            outside.join("escape.rs"),
            fixture_dir.join("linked_escape.rs"),
        )
        .unwrap();

        let s = suite("default", vec!["tests/lihaaf/compile_fail"], "compile_fail");
        let message = config_invalid_message(collect(&s, &crate_root).unwrap_err());
        assert!(
            message.contains("tests/lihaaf/compile_fail/linked_escape.rs: not a regular file"),
            "{message}"
        );
    }

    /// A `.stderr` entry that is not a regular file used to pass
    /// discovery: the comparison then followed a symbolic link out of the
    /// directory or waited forever on a FIFO, and `--bless` wrote through
    /// the link.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_that_is_not_a_regular_file_is_config_invalid() {
        let tmp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        for stem in ["linked", "fifo", "dir"] {
            fs::write(cf.join(format!("{stem}.rs")), "").unwrap();
        }
        fs::write(outside.path().join("target.stderr"), "error\n").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("target.stderr"),
            cf.join("linked.stderr"),
        )
        .unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            cf.join("fifo.stderr"),
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        fs::create_dir(cf.join("dir.stderr")).unwrap();
        let s = suite("default", vec!["tests/compile_fail"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        for stem in ["linked", "fifo", "dir"] {
            assert!(
                message.contains(&format!(
                    "tests/compile_fail/{stem}.stderr: a snapshot that is not a regular file"
                )),
                "{message}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_fixture_name_that_is_not_utf8_is_config_invalid() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        fs::write(cf.join("ok.rs"), "").unwrap();
        let name = std::ffi::OsStr::from_bytes(b"bad\xff.rs");
        if fs::write(cf.join(name), "").is_err() {
            // The filesystem refuses non-UTF-8 names; nothing to check.
            return;
        }
        let s = suite("default", vec!["tests/compile_fail"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(message.contains("the file name is not UTF-8"), "{message}");
    }

    /// On Unix a backslash is an ordinary file-name byte, but reports,
    /// `--filter`, and the work directory used to read it as a separator:
    /// a directory literally named `..\..` made a fixture's work directory
    /// climb out of the session's temporary tree, and `a\b` and `a/b`
    /// shared a report name.
    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_fixture_path_is_config_invalid() {
        let tmp = tempdir().unwrap();
        for dir in ["tests/..\\..", "tests/a\\b"] {
            let fixture_dir = tmp.path().join(dir);
            fs::create_dir_all(&fixture_dir).unwrap();
            fs::write(fixture_dir.join("x.rs"), "").unwrap();
            let s = suite("default", vec![dir], "compile_fail");
            let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
            assert!(
                message.contains(&format!("{dir}: the directory name contains a backslash")),
                "{message}"
            );
        }

        let ok = tmp.path().join("tests/ok");
        fs::create_dir_all(&ok).unwrap();
        fs::write(ok.join("fine.rs"), "").unwrap();
        fs::write(ok.join("back\\slash.rs"), "").unwrap();
        let s = suite("default", vec!["tests/ok"], "compile_fail");
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("tests/ok/back\\slash.rs: the file name contains a backslash"),
            "{message}"
        );
        fs::remove_file(ok.join("back\\slash.rs")).unwrap();
        assert_eq!(collect(&s, tmp.path()).unwrap().len(), 1);
    }

    /// A directory whose name is not UTF-8 used to reach reports through a
    /// lossy conversion, so two different directories could share a name.
    #[cfg(unix)]
    #[test]
    fn a_fixture_directory_name_that_is_not_utf8_is_config_invalid() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempdir().unwrap();
        let name = std::ffi::OsStr::from_bytes(b"bad\xff");
        let dir = tmp.path().join("tests").join(name);
        if fs::create_dir_all(&dir).is_err() {
            // The filesystem refuses non-UTF-8 names; nothing to check.
            return;
        }
        fs::write(dir.join("x.rs"), "").unwrap();
        let mut s = suite("default", vec![], "compile_fail");
        s.fixture_dirs = vec![PathBuf::from("tests").join(name)];
        let message = config_invalid_message(collect(&s, tmp.path()).unwrap_err());
        assert!(
            message.contains("the directory name is not UTF-8"),
            "{message}"
        );
    }

    /// Names that are unusual but unambiguous stay fixtures, reported as
    /// written. rustc takes some of these stems for no crate name; the
    /// worker names those fixtures' crates itself, so they compile as
    /// themselves.
    #[test]
    fn unusual_but_unambiguous_fixture_names_are_kept() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/with space/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        for name in ["...rs", "a.b.rs", "ünïcode.rs"] {
            fs::write(cf.join(name), "").unwrap();
        }
        let s = suite(
            "default",
            vec!["tests/with space/compile_fail"],
            "compile_fail",
        );
        let reported: Vec<String> = collect(&s, tmp.path())
            .unwrap()
            .into_iter()
            .map(|f| f.relative_path)
            .collect();
        assert_eq!(
            reported,
            [
                "tests/with space/compile_fail/...rs",
                "tests/with space/compile_fail/a.b.rs",
                "tests/with space/compile_fail/ünïcode.rs",
            ]
        );
    }

    /// A fixture deleted, turned into a directory, or whose directory was
    /// replaced after discovery is reported before its suite runs; an
    /// unchanged selection reports nothing.
    #[test]
    fn changes_after_discovery_are_reported() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/compile_fail");
        fs::create_dir_all(&cf).unwrap();
        for stem in ["kept", "deleted", "dir"] {
            fs::write(cf.join(format!("{stem}.rs")), "").unwrap();
        }
        let s = suite("default", vec!["tests/compile_fail"], "compile_fail");
        let fixtures = collect(&s, tmp.path()).unwrap();
        assert!(changed_since_discovery(&fixtures).is_empty());

        fs::remove_file(cf.join("deleted.rs")).unwrap();
        fs::remove_file(cf.join("dir.rs")).unwrap();
        fs::create_dir(cf.join("dir.rs")).unwrap();
        assert_eq!(
            changed_since_discovery(&fixtures),
            [
                "tests/compile_fail/deleted.rs: it no longer exists",
                "tests/compile_fail/dir.rs: it is no longer a regular file",
            ]
        );

        #[cfg(unix)]
        {
            fs::rename(&cf, tmp.path().join("moved")).unwrap();
            fs::create_dir(&cf).unwrap();
            fs::write(cf.join("kept.rs"), "").unwrap();
            let changed = changed_since_discovery(&fixtures);
            assert_eq!(changed.len(), 3, "{changed:?}");
            assert!(
                changed
                    .iter()
                    .all(|line| line.contains("its directory changed")),
                "{changed:?}"
            );
        }
    }

    #[test]
    fn non_recursive_within_each_dir() {
        let tmp = tempdir().unwrap();
        let cf = tmp.path().join("tests/lihaaf/compile_fail");
        let nested = cf.join("subdir");
        fs::create_dir_all(&nested).unwrap();
        fs::write(cf.join("flat.rs"), "").unwrap();
        fs::write(nested.join("deep.rs"), "").unwrap();
        let s = suite("default", vec!["tests/lihaaf/compile_fail"], "compile_fail");
        let fixtures = collect(&s, tmp.path()).unwrap();
        let stems: Vec<_> = fixtures.iter().map(|f| f.stem.clone()).collect();
        assert_eq!(stems, vec!["flat".to_string()]);
    }
}
