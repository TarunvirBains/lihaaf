//! What a compat run reads, checked against what it writes, before it
//! writes anything.
//!
//! A compat run regenerates the staged overlay,
//! `<member_root>/target/lihaaf-overlay/` (the converted fixtures live
//! inside it), on every run, and writes the baseline sidecar and the
//! report when the comparison ends, each replacing whatever is at its
//! path. None of them may hold or be an input of the comparison — a
//! trybuild fixture, its snapshot (one trybuild would read, existing or
//! not), the package or workspace manifest, a lockfile — nor may the
//! report be one of compat mode's own files: an input there would be
//! deleted or overwritten, and a report written as a fixture's snapshot
//! becomes what trybuild compares against next.
//!
//! Paths are compared where they are, not as they are spelled: through
//! symbolic links and `..` by canonical path, and — where the platform
//! reports identities — by the identity of the directories on the way, so
//! another letter case on a filesystem that folds case is the same
//! directory. File names are compared ignoring letter case, which on a
//! filesystem that does not fold case refuses a few names it could keep.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::compat::discovery::DiscoveredFixture;
use crate::compat::overlay::DualRoot;
use crate::error::{ConfigDiagnostic, Error};
use crate::managed_fs::{FileIdentity, Located, ManagedDir};

/// Where a path is, or would be once created.
#[derive(Debug, Clone)]
struct Prospect {
    /// The canonical path of the nearest directory on the way that exists,
    /// followed by the rest of the path.
    canonical: PathBuf,
    /// Where that nearest existing directory is.
    nearest: Option<Located>,
    /// Whether the path itself exists (it is `nearest`).
    exists: bool,
}

/// [`Prospect`] of `path`, an absolute path.
///
/// # Errors
///
/// The I/O error of a directory on the way lihaaf cannot inspect.
fn prospect(path: &Path) -> std::io::Result<Prospect> {
    let mut existing = path;
    let mut rest: Vec<&OsStr> = Vec::new();
    loop {
        if let Some(located) = Located::find(existing)? {
            let mut canonical = located.canonical().to_path_buf();
            for part in rest.iter().rev() {
                canonical.push(part);
            }
            return Ok(Prospect {
                canonical,
                exists: rest.is_empty(),
                nearest: Some(located),
            });
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => {
                return Ok(Prospect {
                    canonical: path.to_path_buf(),
                    nearest: None,
                    exists: false,
                });
            }
        }
    }
}

/// A directory compat mode regenerates: its canonical path and, when it
/// exists as a real directory, its identity.
#[derive(Debug)]
struct Generated {
    canonical: PathBuf,
    identity: Option<FileIdentity>,
}

impl Generated {
    /// Whether `prospect` is, or would be, inside this directory.
    fn holds(&self, prospect: &Prospect) -> bool {
        prospect.canonical.starts_with(&self.canonical)
            || self.identity.is_some_and(|identity| {
                prospect
                    .nearest
                    .as_ref()
                    .is_some_and(|nearest| nearest.is_within(identity))
            })
    }
}

/// Whether two directories are one: the same canonical path, or — both
/// existing — the same identity.
fn same_directory(a: &Prospect, b: &Prospect) -> bool {
    a.canonical == b.canonical
        || (a.exists
            && b.exists
            && a.nearest
                .as_ref()
                .and_then(Located::identity)
                .is_some_and(|identity| {
                    b.nearest.as_ref().and_then(Located::identity) == Some(identity)
                }))
}

/// Whether two file names may name one entry: equal ignoring letter case.
fn same_name(a: &OsStr, b: &OsStr) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Refuse a compat run whose inputs lie where it writes (see the module
/// docs). `fixtures` is discovery's output, `report` the `--compat-report`
/// path (absolute), and `own_files` compat mode's own fixed files with
/// what they are (the baseline sidecar, the run locks).
///
/// # Errors
///
/// [`crate::Outcome::ConfigInvalid`] naming every input in the staged
/// overlay and every input or own file the report would replace;
/// [`Error::Io`] when a path cannot be inspected.
pub(crate) fn check(
    dual_root: &DualRoot,
    fixtures: &[DiscoveredFixture],
    report: &Path,
    own_files: &[(&str, PathBuf)],
) -> Result<(), Error> {
    let inspecting = |path: &Path| {
        let path = path.to_path_buf();
        move |e| {
            Error::io(
                e,
                "inspecting an input of the comparison (compat mode checks its inputs against \
                 what it writes before it writes anything)",
                Some(path),
            )
        }
    };

    // The staged overlay, where it is: inside the member's `target/`
    // (symbolic links on the way are the adopter's), at a name that must
    // be a real directory.
    let member_target = dual_root.member_root.join("target");
    let target = ManagedDir::open_root(&member_target).map_err(inspecting(&member_target))?;
    let overlay_name = OsStr::new("lihaaf-overlay");
    let overlay = Generated {
        canonical: target
            .canonical_path()
            .map_err(inspecting(&member_target))?
            .join(overlay_name),
        identity: target
            .open_existing_dir(overlay_name)
            .map_err(inspecting(&member_target.join(overlay_name)))?
            .and_then(|dir| dir.identity()),
    };

    let mut inputs: Vec<(String, PathBuf)> = Vec::new();
    for fixture in fixtures {
        inputs.push((
            format!("the trybuild fixture {}", fixture.relative_path),
            fixture.fixture_path.clone(),
        ));
        inputs.push((
            format!(
                "the snapshot of the trybuild fixture {}",
                fixture.relative_path
            ),
            crate::snapshot::snapshot_path(&fixture.fixture_path),
        ));
    }
    inputs.push((
        "the package manifest".to_string(),
        dual_root.member_manifest.clone(),
    ));
    if dual_root.workspace_root_manifest != dual_root.member_manifest {
        inputs.push((
            "the workspace manifest".to_string(),
            dual_root.workspace_root_manifest.clone(),
        ));
    }
    inputs.push((
        "the lockfile".to_string(),
        dual_root.workspace_root.join("Cargo.lock"),
    ));
    if dual_root.member_root != dual_root.workspace_root {
        inputs.push((
            "the package's lockfile".to_string(),
            dual_root.member_root.join("Cargo.lock"),
        ));
    }

    let mut problems: Vec<String> = Vec::new();
    for (what, path) in &inputs {
        if let Some(located) = Located::find(path).map_err(inspecting(path))? {
            let prospect = Prospect {
                canonical: located.canonical().to_path_buf(),
                nearest: Some(located),
                exists: true,
            };
            if overlay.holds(&prospect) {
                problems.push(format!(
                    "{what} ({}) is inside the staged overlay {}, which compat mode regenerates \
                     on every run",
                    path.display(),
                    overlay.canonical.display()
                ));
            }
        }
    }

    // Compat mode writes its own files (the baseline replaces its
    // sidecar): no input may be one.
    let mut directories = Directories::default();
    for (own, own_path) in own_files {
        let Some((own_dir, own_name)) =
            directories.entry(own_path).map_err(inspecting(own_path))?
        else {
            continue;
        };
        for (what, path) in &inputs {
            let Some((dir, name)) = directories.entry(path).map_err(inspecting(path))? else {
                continue;
            };
            if same_directory(&own_dir, &dir) && same_name(own_name, name) {
                problems.push(format!(
                    "{what} ({}) is {own} ({}), which compat mode writes",
                    path.display(),
                    own_path.display()
                ));
            }
        }
    }

    let (Some(report_dir), Some(report_name)) = (report.parent(), report.file_name()) else {
        // `util::write_file_atomic` refuses a report path without a file
        // name when it writes the report.
        return finish(problems);
    };
    let report_dir = prospect(report_dir).map_err(inspecting(report_dir))?;
    if overlay.holds(&report_dir) {
        problems.push(format!(
            "--compat-report {} is inside the staged overlay {}, which compat mode regenerates \
             on every run",
            report.display(),
            overlay.canonical.display()
        ));
    }
    let protected = inputs
        .iter()
        .map(|(what, path)| (what.as_str(), path))
        .chain(own_files.iter().map(|(what, path)| (*what, path)));
    for (what, path) in protected {
        let Some((dir, name)) = directories.entry(path).map_err(inspecting(path))? else {
            continue;
        };
        if same_directory(&report_dir, &dir) && same_name(report_name, name) {
            problems.push(format!(
                "--compat-report {} names {what} ({})",
                report.display(),
                path.display()
            ));
        }
    }
    finish(problems)
}

/// The directories of entries, each located once (fixtures share theirs).
#[derive(Debug, Default)]
struct Directories(BTreeMap<PathBuf, Prospect>);

impl Directories {
    /// Where the directory of `path` is, and its file name; `None` for a
    /// path without both.
    ///
    /// # Errors
    ///
    /// The I/O error of a directory lihaaf cannot inspect.
    fn entry<'p>(&mut self, path: &'p Path) -> std::io::Result<Option<(Prospect, &'p OsStr)>> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(None);
        };
        if let Some(found) = self.0.get(dir) {
            return Ok(Some((found.clone(), name)));
        }
        let found = prospect(dir)?;
        self.0.insert(dir.to_path_buf(), found.clone());
        Ok(Some((found, name)))
    }
}

/// `Ok` without problems, else the `CONFIG_INVALID` error listing them.
fn finish(problems: Vec<String>) -> Result<(), Error> {
    if problems.is_empty() {
        return Ok(());
    }
    Err(ConfigDiagnostic::new(
        format!(
            "compat mode would overwrite or remove inputs of the comparison:\n{}",
            problems
                .iter()
                .map(|line| format!("  - {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        "compat mode regenerates the staged overlay `target/lihaaf-overlay/` (with the converted \
         fixtures) on every run, and writes the baseline sidecar and the report when the \
         comparison ends, each replacing what is at its path: a fixture, snapshot, manifest, or \
         lockfile there would be deleted or overwritten, and a report written as a fixture's \
         snapshot would become what trybuild compares against.",
        "keep fixtures out of `target/lihaaf-overlay/`, and give `--compat-report` a path of its \
         own, for example `target/compat-report.json`.",
    )
    .into_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dual root for a single crate at `root`.
    fn single(root: &Path) -> DualRoot {
        let root = root.canonicalize().unwrap();
        DualRoot {
            workspace_root: root.clone(),
            workspace_root_manifest: root.join("Cargo.toml"),
            member_root: root.clone(),
            member_manifest: root.join("Cargo.toml"),
            workspace_member_context: None,
        }
    }

    fn fixture(root: &Path, relative: &str) -> DiscoveredFixture {
        let path = root.canonicalize().unwrap().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "fn main() {}\n").unwrap();
        DiscoveredFixture {
            fixture_path: path,
            relative_path: relative.to_string(),
            kind: crate::compat::discovery::FixtureKind::CompileFail,
            call_site: crate::compat::discovery::CallSite {
                file: root.join("tests/trybuild.rs"),
                line: 1,
                enclosing_test_fn: None,
            },
            registrations: Vec::new(),
            trybuild_paths: vec![relative.to_string()],
            unsupported: None,
        }
    }

    fn message(result: Result<(), Error>) -> String {
        match result {
            Err(Error::Session(crate::Outcome::ConfigInvalid { message })) => {
                crate::error::assert_config_diagnostic(&message);
                message
            }
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        }
    }

    /// The report may not replace an input or one of compat mode's own
    /// files, however its path is spelled, nor land in the staged overlay;
    /// a report path of its own is fine.
    #[test]
    fn a_report_path_naming_an_input_or_an_own_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "").unwrap();
        let fixtures = [
            fixture(root, "tests/ui/x.rs"),
            fixture(root, "tests/ui/y.rs"),
        ];
        std::fs::write(root.join("tests/ui/x.stderr"), "error: recorded\n").unwrap();
        let own = [(
            "the baseline sidecar",
            root.join("target/lihaaf-compat-baseline.json"),
        )];
        let dual = single(root);
        let check = |report: &str| check(&dual, &fixtures, &root.join(report), &own);
        for (report, names) in [
            (
                "tests/ui/x.stderr",
                "names the snapshot of the trybuild fixture tests/ui/x.rs",
            ),
            // A snapshot trybuild would read, though none exists yet.
            (
                "tests/ui/y.stderr",
                "names the snapshot of the trybuild fixture tests/ui/y.rs",
            ),
            ("tests/ui/X.RS", "names the trybuild fixture tests/ui/x.rs"),
            (
                "tests/../tests/ui/x.rs",
                "names the trybuild fixture tests/ui/x.rs",
            ),
            ("Cargo.toml", "names the package manifest"),
            ("Cargo.lock", "names the lockfile"),
            (
                "target/lihaaf-compat-baseline.json",
                "names the baseline sidecar",
            ),
            (
                "target/lihaaf-overlay/report.json",
                "is inside the staged overlay",
            ),
            (
                "target/lihaaf-overlay/not/yet/report.json",
                "is inside the staged overlay",
            ),
        ] {
            let message = message(check(report));
            assert!(message.contains(names), "{report}: {message}");
        }
        for fine in [
            "target/compat-report.json",
            "tests/ui/report.json",
            "elsewhere/report.json",
        ] {
            check(fine).unwrap_or_else(|e| panic!("{fine}: {e}"));
        }
    }

    /// A report path reached through a symbolic link is where the link
    /// leads.
    #[cfg(unix)]
    #[test]
    fn a_report_path_through_a_link_is_compared_where_it_leads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("crate");
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        let fixtures = [fixture(&root, "tests/ui/x.rs")];
        std::os::unix::fs::symlink(root.join("tests/ui"), tmp.path().join("ui-alias")).unwrap();
        let dual = single(&root);
        let message = message(check(
            &dual,
            &fixtures,
            &tmp.path().join("ui-alias/x.stderr"),
            &[],
        ));
        assert!(
            message.contains("names the snapshot of the trybuild fixture tests/ui/x.rs"),
            "{message}"
        );
    }

    /// An input may not be one of compat mode's own files either: the
    /// baseline replaces its sidecar.
    #[test]
    fn an_input_at_an_own_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        let fixtures = [
            fixture(root, "target/lihaaf-compat-baseline.json"),
            fixture(root, "tests/ui/fine.rs"),
        ];
        let own = [(
            "the baseline sidecar",
            root.join("target/lihaaf-compat-baseline.json"),
        )];
        let message = message(check(
            &single(root),
            &fixtures,
            &root.join("target/compat-report.json"),
            &own,
        ));
        assert!(
            message.contains("the trybuild fixture target/lihaaf-compat-baseline.json (")
                && message.contains(") is the baseline sidecar ("),
            "{message}"
        );
        assert!(!message.contains("fine.rs"), "{message}");
    }

    /// A fixture, its snapshot, or a manifest inside the staged overlay
    /// would be deleted when compat mode regenerates it; one elsewhere in
    /// `target/` is safe.
    #[test]
    fn inputs_inside_the_staged_overlay_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        let fixtures = [
            fixture(
                root,
                "target/lihaaf-overlay/target/lihaaf-compat-converted/kept.rs",
            ),
            fixture(root, "target/lihaaf-overlay/tests/also.rs"),
            fixture(root, "target/elsewhere/fine.rs"),
        ];
        let message = message(check(
            &single(root),
            &fixtures,
            &root.join("target/compat-report.json"),
            &[],
        ));
        assert!(
            message.contains(
                "the trybuild fixture target/lihaaf-overlay/target/lihaaf-compat-converted/kept.rs"
            ) && message.contains("the trybuild fixture target/lihaaf-overlay/tests/also.rs"),
            "{message}"
        );
        assert!(!message.contains("fine.rs"), "{message}");
    }
}
