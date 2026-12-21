//! lihaaf's directories inside the target directory — `lihaaf/`, its
//! `cargo-probe/` and `deps[-<suite>]/`, `lihaaf-build[-<suite>]/` — are
//! reached from the target directory without following a symbolic link,
//! and lihaaf writes into or removes one only when it holds lihaaf's
//! `.lihaaf-owned` marker. Anything else at one of those names — a
//! directory without the marker, a link, a file — stops the session before
//! anything is written or removed, and nothing in it or behind it changes.
//!
//! The checks that stop before any build run without
//! `LIHAAF_RUN_CARGO_BUILD_TESTS` (they run `cargo metadata` only); the
//! ones that need a build are gated on it.
//!
//! The letter-case checks run in a directory whose filesystem folds case
//! when one is at hand — the temporary directory on macOS, or the
//! directory `LIHAAF_CASE_FOLDING_DIR` names — where a name in capitals
//! is the very directory lihaaf removes, and on the temporary directory's
//! filesystem otherwise.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// Write `contents` to `root/name`, creating parent directories.
fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// The name of the file that makes a directory lihaaf's own.
const MARKER: &str = ".lihaaf-owned";

/// The marker's contents, which the README and the specification give.
const MARKER_CONTENTS: &str =
    "lihaaf created this directory and may delete it, with everything in it.\n";

/// Make `dir` (created when missing) a directory holding lihaaf's marker,
/// as one left by an earlier run does.
fn mark(dir: &Path) {
    write(dir, MARKER, MARKER_CONTENTS);
}

/// Whether `dir` holds lihaaf's marker, exactly.
fn is_marked(dir: &Path) -> bool {
    fs::read_to_string(dir.join(MARKER)).is_ok_and(|contents| contents == MARKER_CONTENTS)
        && !dir.join(MARKER).symlink_metadata().unwrap().is_symlink()
}

/// A consumer crate with one passing fixture.
fn write_consumer(root: &Path) {
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures/compile_pass\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_pass/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
}

fn run_lihaaf(root: &Path, args: &[&str]) -> Output {
    run_lihaaf_in(root, &root.join("target"), args)
}

/// [`run_lihaaf`] with the target directory `target`.
fn run_lihaaf_in(root: &Path, target: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true")
        .arg("lihaaf")
        .args(args)
        .output()
        .unwrap()
}

/// Every entry under `dir`, recursively, as paths relative to it.
fn tree(dir: &Path) -> Vec<String> {
    let mut entries = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            entries.push(path.strip_prefix(dir).unwrap().display().to_string());
            if path.symlink_metadata().unwrap().is_dir() {
                pending.push(path);
            }
        }
    }
    entries.sort();
    entries
}

/// A directory outside the crate holding a sentinel tree shaped like what
/// lihaaf manages: `deps/precious` and `manifest.json`.
fn outside_tree() -> tempfile::TempDir {
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "deps/precious", "keep me");
    write(outside.path(), "manifest.json", "keep me");
    outside
}

fn assert_refused(output: &Output, link: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(stderr.contains(link), "{stderr}");
    assert!(
        stderr.contains("lihaaf does not follow links inside the directories it manages"),
        "{stderr}"
    );
    assert!(!stderr.contains("dylib in "), "nothing is built: {stderr}");
}

/// `target/lihaaf` as a link: 0.2 created the session lock behind it and,
/// with `--no-cache`, deleted `deps` there recursively.
#[test]
fn a_linked_lihaaf_directory_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let outside = outside_tree();
    let before = tree(outside.path());
    fs::create_dir_all(root.join("target")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("target/lihaaf")).unwrap();

    for args in [&["--no-cache"][..], &[]] {
        assert_refused(&run_lihaaf(root, args), "target/lihaaf");
        assert_eq!(tree(outside.path()), before, "lihaaf {args:?}");
    }
}

/// Fixtures inside a directory lihaaf removes and recreates — here
/// `target/lihaaf/` — could vanish during the run; `--no-cache` used to
/// delete them. The session stops before touching the target directory.
#[test]
fn fixtures_inside_a_managed_directory_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"target/lihaaf/fixtures\"]\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "target/lihaaf/fixtures/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    for args in [&["--no-cache"][..], &[]] {
        let output = run_lihaaf(root, args);
        assert_inputs_refused(&output, &["suite \"default\"'s fixture directory"]);
        assert!(root.join("target/lihaaf/fixtures/ok.rs").is_file());
    }
}

/// Every file under `dir`, recursively, with its bytes: what a refused
/// run must leave exactly as it was.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    tree(dir)
        .into_iter()
        .filter(|entry| dir.join(entry).is_file())
        .map(|entry| {
            let bytes = fs::read(dir.join(&entry)).unwrap();
            (entry, bytes)
        })
        .collect()
}

/// The session stopped with `CONFIG_INVALID` naming each of `inputs` as
/// inside a directory lihaaf manages, before anything was built.
fn assert_inputs_refused(output: &Output, inputs: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("inputs of the run inside a directory lihaaf manages:"),
        "{stderr}"
    );
    for input in inputs {
        assert!(stderr.contains(input), "{input}: {stderr}");
    }
    assert!(!stderr.contains("dylib in "), "nothing is built: {stderr}");
}

/// A consumer whose default suite runs `fixtures/compile_pass/ok.rs`,
/// with `extra` appended to its `[package.metadata.lihaaf]` table and
/// `default_dirs` as the default suite's further fixture directories.
fn write_consumer_with(root: &Path, default_dirs: &[&str], extra: &str) {
    let dirs = std::iter::once("fixtures/compile_pass")
        .chain(default_dirs.iter().copied())
        .map(|dir| format!("\"{dir}\""))
        .collect::<Vec<_>>()
        .join(", ");
    write(
        root,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
             extern_crates = [\"consumer\"]\nfixture_dirs = [{dirs}]\n{extra}"
        ),
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_pass/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
}

/// A suite the run does not select can keep its fixtures in a directory
/// lihaaf manages: `--no-cache` removed every suite's build directory, so
/// running only the default suite deleted the other suite's fixtures,
/// snapshots, and helpers. The session stops, selected suite or not.
#[test]
fn fixtures_of_an_unselected_suite_inside_a_managed_directory_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer_with(
        root,
        &[],
        "\n[[package.metadata.lihaaf.suite]]\nname = \"fast\"\n\
         fixture_dirs = [\"target/lihaaf-build-fast/cases\"]\n",
    );
    write(
        root,
        "target/lihaaf-build-fast/cases/fast.rs",
        "fn main() {}\n",
    );
    write(
        root,
        "target/lihaaf-build-fast/cases/helpers/mod.rs",
        "pub fn help() {}\n",
    );
    let before = contents(&root.join("target/lihaaf-build-fast"));
    for args in [
        &["--suite", "default", "--no-cache"][..],
        &["--suite", "default"],
    ] {
        assert_inputs_refused(
            &run_lihaaf(root, args),
            &["suite \"fast\"'s fixture directory \"target/lihaaf-build-fast/cases\""],
        );
        assert_eq!(
            contents(&root.join("target/lihaaf-build-fast")),
            before,
            "{args:?}"
        );
    }
}

/// `--filter` used to drop fixtures from the check as well as from the
/// run, so the recreated dependency directory deleted the fixtures it
/// filtered out. Directories that hold only helper modules, or nothing,
/// were never checked at all. The session stops for each, before anything
/// is built or removed.
#[test]
fn filtered_helper_only_and_empty_directories_inside_a_managed_directory_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer_with(
        root,
        &[
            "target/lihaaf/deps/cases",
            "target/lihaaf/deps/helpers",
            "target/lihaaf/cargo-probe/empty",
        ],
        "",
    );
    write(root, "target/lihaaf/deps/cases/other.rs", "fn main() {}\n");
    write(
        root,
        "target/lihaaf/deps/helpers/support/mod.rs",
        "pub fn help() {}\n",
    );
    fs::create_dir_all(root.join("target/lihaaf/cargo-probe/empty")).unwrap();
    // The inputs; the session lock beside them is lihaaf's own.
    let inputs = ["deps/cases", "deps/helpers", "cargo-probe/empty"]
        .map(|input| root.join("target/lihaaf").join(input));
    let before = inputs.each_ref().map(|input| contents(input));
    for args in [&["--filter", "ok"][..], &["--filter", "ok", "--no-cache"]] {
        assert_inputs_refused(
            &run_lihaaf(root, args),
            &[
                "fixture directory \"target/lihaaf/deps/cases\"",
                "fixture directory \"target/lihaaf/deps/helpers\"",
                "fixture directory \"target/lihaaf/cargo-probe/empty\"",
            ],
        );
        assert!(inputs.iter().all(|input| input.is_dir()), "{args:?}");
        assert_eq!(
            inputs.each_ref().map(|input| contents(input)),
            before,
            "{args:?}"
        );
    }
}

/// A fixture directory reached through a symbolic link into a directory
/// lihaaf manages is inside it: the check compares where directories are,
/// not how they are spelled — for a suite the run does not select too.
#[test]
fn a_fixture_directory_linked_into_a_managed_directory_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer_with(
        root,
        &[],
        "\n[[package.metadata.lihaaf.suite]]\nname = \"fast\"\nfixture_dirs = [\"fast-cases\"]\n",
    );
    write(root, "target/lihaaf-build/cases/fast.rs", "fn main() {}\n");
    std::os::unix::fs::symlink(
        root.join("target/lihaaf-build/cases"),
        root.join("fast-cases"),
    )
    .unwrap();
    let before = contents(&root.join("target/lihaaf-build"));
    assert_inputs_refused(
        &run_lihaaf(root, &["--suite", "default", "--no-cache"]),
        &["suite \"fast\"'s fixture directory \"fast-cases\""],
    );
    assert_eq!(contents(&root.join("target/lihaaf-build")), before);
}

/// A configured fixture directory lihaaf cannot inspect used to count as
/// absent, so it went unchecked; it could be inside a directory lihaaf
/// removes. The session stops naming it. (A missing one is no input.)
#[test]
fn a_fixture_directory_that_cannot_be_inspected_stops_the_session() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer_with(
        root,
        &[],
        "\n[[package.metadata.lihaaf.suite]]\nname = \"locked\"\n\
         fixture_dirs = [\"locked/cases\"]\n",
    );
    write(root, "locked/cases/x.rs", "fn main() {}\n");
    let locked = root.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let searchable = fs::read_dir(&locked).is_ok();
    let output = run_lihaaf(root, &["--suite", "default"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if searchable {
        // Permission bits do not stop this user (root): nothing to check.
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("inspecting suite \"locked\"'s fixture directory \"locked/cases\""),
        "{stderr}"
    );
    assert!(!root.join("target/lihaaf").exists(), "{stderr}");
    assert_eq!(
        fs::read(root.join("locked/cases/x.rs")).unwrap(),
        b"fn main() {}\n"
    );
}

/// What the checks leave alone: a suite whose directories do not exist,
/// when the run does not select it, and fixtures in the target directory
/// outside lihaaf's own directories — under `--no-cache` too.
#[test]
fn inputs_outside_lihaafs_directories_run() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer_with(
        root,
        &["target/fixtures-outside"],
        "\n[[package.metadata.lihaaf.suite]]\nname = \"later\"\n\
         fixture_dirs = [\"not/written/yet\"]\n",
    );
    write(
        root,
        "target/fixtures-outside/also_ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let output = run_lihaaf(root, &["--suite", "default", "--no-cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    assert!(root.join("target/fixtures-outside/also_ok.rs").is_file());
}

/// `target/lihaaf/cargo-probe` as a link, in a `target/lihaaf` an earlier
/// run created: the probe package used to be written, and built, behind
/// it.
#[test]
fn a_linked_probe_directory_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let outside = outside_tree();
    let before = tree(outside.path());
    mark(&root.join("target/lihaaf"));
    std::os::unix::fs::symlink(outside.path(), root.join("target/lihaaf/cargo-probe")).unwrap();

    assert_refused(&run_lihaaf(root, &[]), "target/lihaaf/cargo-probe");
    assert_eq!(tree(outside.path()), before);
}

/// `target/lihaaf-build` as a link: Cargo used to build behind it, and
/// `--no-cache` removed the link. A link is no directory holding lihaaf's
/// marker, so lihaaf refuses it either way, and the link and its target
/// stay as they were.
#[test]
fn a_linked_build_directory_is_refused_with_or_without_no_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let outside = outside_tree();
    let before = tree(outside.path());
    fs::create_dir_all(root.join("target")).unwrap();
    let link = root.join("target/lihaaf-build");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();

    for args in [&["--no-cache"][..], &[]] {
        assert_refused(&run_lihaaf(root, args), "target/lihaaf-build");
        assert_eq!(tree(outside.path()), before, "{args:?}");
        assert!(
            link.symlink_metadata().unwrap().is_symlink(),
            "{args:?}: the link stays"
        );
    }
}

/// The session stopped with `CONFIG_INVALID` naming `entry` as not marked
/// as lihaaf's own, before anything was built.
fn assert_not_lihaafs(output: &Output, entry: &Path) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(stderr.contains("not marked as lihaaf's own"), "{stderr}");
    assert!(
        stderr.contains(&format!("`{}`", entry.display())),
        "{}: {stderr}",
        entry.display()
    );
    assert!(stderr.contains("\nWhy this matters: "), "{stderr}");
    assert!(stderr.contains("\nFix: remove or rename"), "{stderr}");
    assert!(!stderr.contains("dylib in "), "nothing is built: {stderr}");
}

/// A directory of the adopter's at each name lihaaf removes or writes into
/// — `target/lihaaf`, the build directory of the suite that runs and of one
/// that does not, and inside a `target/lihaaf` an earlier run created, the
/// probe package and the fixture dependency directory — is not lihaaf's:
/// it holds no marker. `--no-cache` used to delete each with its contents,
/// and a run wrote into it. Now the session stops naming it, with or
/// without `--no-cache`, and every file in it stays.
#[test]
fn a_directory_without_the_marker_at_one_of_its_names_stops_the_session() {
    for name in [
        "lihaaf",
        "lihaaf-build",
        "lihaaf-build-fast",
        "lihaaf/cargo-probe",
        "lihaaf/deps",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_consumer_with(
            root,
            &[],
            "\n[[package.metadata.lihaaf.suite]]\nname = \"fast\"\n\
             fixture_dirs = [\"fast-cases\"]\n",
        );
        write(root, "fast-cases/fast.rs", "fn main() {}\n");
        if name.starts_with("lihaaf/") {
            mark(&root.join("target/lihaaf"));
        }
        let entry = root.join("target").join(name);
        write(&entry, "precious.txt", "keep me");
        write(&entry, "nested/precious.rs", "keep me too");
        let before = contents(&entry);
        for args in [
            &["--suite", "default", "--no-cache"][..],
            &["--suite", "default"],
        ] {
            assert_not_lihaafs(&run_lihaaf(root, args), &entry);
            assert_eq!(contents(&entry), before, "{name} {args:?}");
            assert!(!entry.join(MARKER).exists(), "{name} {args:?}");
        }
    }
}

/// A marker that is not lihaaf's — a link to a real marker elsewhere, a
/// directory of that name, or a file holding other bytes — does not make a
/// directory lihaaf's: `--no-cache` refuses to remove it, and its files
/// stay.
#[test]
fn a_marker_lihaaf_did_not_write_does_not_make_a_directory_lihaafs() {
    /// Puts something other than lihaaf's marker at the marker's name in
    /// a directory.
    type Plant<'a> = &'a dyn Fn(&Path);

    let elsewhere = tempfile::tempdir().unwrap();
    mark(elsewhere.path());
    let plant: [(&str, Plant<'_>); 3] = [
        ("a link", &|dir: &Path| {
            std::os::unix::fs::symlink(elsewhere.path().join(MARKER), dir.join(MARKER)).unwrap();
        }),
        ("a directory", &|dir: &Path| {
            fs::create_dir_all(dir.join(MARKER)).unwrap();
        }),
        ("other bytes", &|dir: &Path| {
            write(dir, MARKER, "lihaaf created this directory\n");
        }),
    ];
    for (what, plant) in plant {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_consumer(root);
        let build = root.join("target/lihaaf-build");
        write(&build, "precious.txt", "keep me");
        plant(&build);
        let before = contents(&build);
        assert_not_lihaafs(&run_lihaaf(root, &["--no-cache"]), &build);
        assert_eq!(contents(&build), before, "{what}");
    }
}

/// Directories left by a lihaaf release that wrote no marker —
/// `target/lihaaf/` with its manifest and fixture dependency directory,
/// and `target/lihaaf-build/` — stop the session naming both in one
/// message, which says to delete them once; nothing in them changes.
#[test]
fn directories_an_older_lihaaf_left_stop_the_session_with_the_upgrade_advice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    write(
        root,
        "target/lihaaf/manifest.json",
        "{\"lihaaf_version\":\"0.2.0\"}",
    );
    write(root, "target/lihaaf/deps/libconsumer.so", "an old copy");
    write(
        root,
        "target/lihaaf-build/release/libconsumer.so",
        "an old build",
    );
    let before = contents(&root.join("target"));
    for args in [&["--no-cache"][..], &[]] {
        let output = run_lihaaf(root, args);
        assert_not_lihaafs(&output, &root.join("target/lihaaf"));
        assert_not_lihaafs(&output, &root.join("target/lihaaf-build"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("lihaaf releases before 0.3.0 wrote no marker"),
            "{stderr}"
        );
        assert_eq!(contents(&root.join("target")), before, "{args:?}");
    }
}

/// What lihaaf creates carries its marker, so the next run — `--no-cache`
/// included — accepts it, and `--no-cache` removes what an earlier run
/// left in lihaaf's own build directory.
#[test]
fn the_directories_lihaaf_creates_are_its_own_on_the_next_run() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let output = run_lihaaf(root, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    for owned in [
        "lihaaf",
        "lihaaf/cargo-probe",
        "lihaaf/deps",
        "lihaaf-build",
    ] {
        assert!(is_marked(&root.join("target").join(owned)), "{owned}");
    }
    write(root, "target/lihaaf-build/left-behind.txt", "stale");
    let output = run_lihaaf(root, &["--no-cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(!root.join("target/lihaaf-build/left-behind.txt").exists());
    assert!(is_marked(&root.join("target/lihaaf-build")));
}

/// The packages a run builds are inputs of it: a workspace member — here
/// the dylib package — inside `target/lihaaf-build/`, and a path
/// dependency outside the workspace inside the build directory of a target
/// directory elsewhere, used to go unchecked, and `--no-cache` removed each
/// with the build directory. The session stops naming each package, and
/// their files stay.
#[test]
fn packages_inside_a_managed_directory_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"consumer-tests\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [workspace]\nmembers = [\"target/lihaaf-build/dylib\"]\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"dylib-pkg\"\n\
         extern_crates = [\"dylib-pkg\"]\nfixture_dirs = [\"fixtures\"]\n",
    );
    write(root, "src/lib.rs", "");
    write(
        root,
        "target/lihaaf-build/dylib/Cargo.toml",
        "[package]\nname = \"dylib-pkg\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        root,
        "target/lihaaf-build/dylib/src/lib.rs",
        "pub struct Marker;\n",
    );
    write(root, "target/lihaaf-build/dylib/notes.txt", "keep me");
    write(
        root,
        "fixtures/ok.rs",
        "fn main() { let _ = dylib_pkg::Marker; }",
    );
    let before = contents(&root.join("target/lihaaf-build/dylib"));
    for args in [&["--no-cache"][..], &[]] {
        assert_inputs_refused(
            &run_lihaaf(root, args),
            &["the directory of workspace member `dylib-pkg`: "],
        );
        assert_eq!(
            contents(&root.join("target/lihaaf-build/dylib")),
            before,
            "{args:?}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let target = dir.path().join("elsewhere");
    write(
        &root,
        "Cargo.toml",
        "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nleaf = { path = \"../elsewhere/lihaaf-build/leaf\" }\n\n\
         [workspace]\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
         extern_crates = [\"consumer\"]\nfixture_dirs = [\"fixtures\"]\n",
    );
    write(&root, "src/lib.rs", "pub use leaf::Marker;\n");
    write(
        &target,
        "lihaaf-build/leaf/Cargo.toml",
        "[package]\nname = \"leaf\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &target,
        "lihaaf-build/leaf/src/lib.rs",
        "pub struct Marker;\n",
    );
    write(
        &root,
        "fixtures/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let before = contents(&target.join("lihaaf-build/leaf"));
    for args in [&["--no-cache"][..], &[]] {
        assert_inputs_refused(
            &run_lihaaf_in(&root, &target, args),
            &["the directory of `leaf`, a path dependency of `consumer`: "],
        );
        assert_eq!(
            contents(&target.join("lihaaf-build/leaf")),
            before,
            "{args:?}"
        );
    }
}

/// A checkout holding the configuration package `app/` (its own
/// workspace) and the package `helper/`, which is no member of it: `app`
/// depends on `helper` by path, and `helper` declares `helper_deps`, the
/// body of its manifest after `[package]`. lihaaf's target directory is
/// `cache/`, beside them.
fn write_checkout_with_helper(checkout: &Path, helper_deps: &str) {
    write(
        checkout,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nhelper = { path = \"../helper\" }\n\n\
         [workspace]\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"app\"\n\
         extern_crates = [\"app\"]\nfixture_dirs = [\"fixtures\"]\n",
    );
    write(checkout, "app/src/lib.rs", "pub use helper::Marker;\n");
    write(
        checkout,
        "app/fixtures/ok.rs",
        "fn main() { let _ = app::Marker; }",
    );
    write(
        checkout,
        "helper/Cargo.toml",
        &format!(
            "[package]\nname = \"helper\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             {helper_deps}"
        ),
    );
    write(checkout, "helper/src/lib.rs", "pub use leaf::Marker;\n");
}

/// A path package with a sentinel file: `Marker`, and `notes.txt`.
fn write_leaf(root: &Path, dir: &str, name: &str) {
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n"),
    );
    write(root, &format!("{dir}/src/lib.rs"), "pub struct Marker;\n");
    write(root, &format!("{dir}/notes.txt"), "keep me");
}

/// A path dependency of a path dependency is an input too. `app` depends
/// on `helper`, which is no workspace member, and `helper` on `leaf`
/// inside the build directory of the target directory: only the path
/// dependencies the dylib and configuration packages declare themselves
/// were checked, so `--no-cache` removed `leaf`'s sources with the build
/// directory. Every table counts — `[dependencies]`, `[dev-dependencies]`,
/// `[build-dependencies]`, and a platform's, one Cargo never builds here
/// included: Cargo reads each of them, and every one is the adopter's
/// source. The session stops naming each package, and every file stays.
#[test]
fn transitive_path_dependencies_inside_a_managed_directory_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path();
    let target = checkout.join("cache");
    write_checkout_with_helper(
        checkout,
        "[dependencies]\nleaf = { path = \"../cache/lihaaf-build/leaf\" }\n\n\
         [dev-dependencies]\ndev-leaf = { path = \"../cache/lihaaf-build/dev-leaf\" }\n\n\
         [build-dependencies]\nbuild-leaf = { path = \"../cache/lihaaf/build-leaf\" }\n\n\
         [target.'cfg(any())'.dependencies]\n\
         never-leaf = { path = \"../cache/lihaaf-build-other/never-leaf\" }\n",
    );
    let leaves = [
        ("lihaaf-build/leaf", "leaf"),
        ("lihaaf-build/dev-leaf", "dev-leaf"),
        ("lihaaf/build-leaf", "build-leaf"),
        ("lihaaf-build-other/never-leaf", "never-leaf"),
    ];
    for (leaf_dir, name) in leaves {
        write_leaf(&target, leaf_dir, name);
    }
    let refused: Vec<String> = leaves
        .iter()
        .map(|(_, name)| format!("the directory of `{name}`, a path dependency of `helper`: "))
        .collect();
    let refused: Vec<&str> = refused.iter().map(String::as_str).collect();
    let before = leaves.map(|(leaf_dir, _)| contents(&target.join(leaf_dir)));
    for args in [&["--no-cache"][..], &[]] {
        assert_inputs_refused(
            &run_lihaaf_in(&checkout.join("app"), &target, args),
            &refused,
        );
        assert_eq!(
            leaves.map(|(leaf_dir, _)| contents(&target.join(leaf_dir))),
            before,
            "{args:?}"
        );
    }
}

/// What the walk over path dependencies leaves alone: a chain of path
/// packages outside lihaaf's directories — one of them in the target
/// directory, and one depending back on the package that reached it (a
/// cycle Cargo accepts for a dev-dependency) — runs under `--no-cache`,
/// and every file stays.
#[test]
fn transitive_path_dependencies_outside_lihaafs_directories_run() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path();
    let target = checkout.join("cache");
    write_checkout_with_helper(
        checkout,
        "[dependencies]\nleaf = { path = \"../cache/vendored/leaf\" }\n",
    );
    write_leaf(&target, "vendored/leaf", "leaf");
    write(
        &target,
        "vendored/leaf/Cargo.toml",
        "[package]\nname = \"leaf\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dev-dependencies]\nhelper = { path = \"../../../helper\" }\n",
    );
    let before = contents(&target.join("vendored/leaf"));
    let output = run_lihaaf_in(&checkout.join("app"), &target, &["--no-cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert_eq!(contents(&target.join("vendored/leaf")), before);
}

/// A package directory is an input however its manifest gets there. Here
/// `mirror`, a path dependency of `helper` in lihaaf's own build directory
/// (one an earlier run created), has a `Cargo.toml` that is a symbolic
/// link to `helper`'s: Cargo builds it from `mirror/` (its sources, and
/// path dependencies relative to it), but the walk over path dependencies
/// took it for `helper`, already read, so `--no-cache` deleted `mirror/`
/// with the build directory. The session stops naming it, and its files
/// stay.
#[test]
fn a_package_whose_manifest_links_to_another_is_an_input_by_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path();
    let target = checkout.join("cache");
    write_checkout_with_helper(
        checkout,
        "[target.'cfg(any())'.dependencies]\n\
         mirror = { path = \"../cache/lihaaf-build/mirror\", package = \"helper\" }\n",
    );
    mark(&target.join("lihaaf-build"));
    write(
        &target,
        "lihaaf-build/mirror/src/lib.rs",
        "pub struct Mirrored;\n",
    );
    write(&target, "lihaaf-build/mirror/notes.txt", "keep me");
    std::os::unix::fs::symlink(
        "../../../helper/Cargo.toml",
        target.join("lihaaf-build/mirror/Cargo.toml"),
    )
    .unwrap();
    let before = contents(&target.join("lihaaf-build/mirror"));
    for args in [&["--no-cache"][..], &[]] {
        assert_inputs_refused(
            &run_lihaaf_in(&checkout.join("app"), &target, args),
            &["the directory of `mirror`, a path dependency of `helper`: "],
        );
        assert_eq!(
            contents(&target.join("lihaaf-build/mirror")),
            before,
            "{args:?}"
        );
    }
}

/// A path dependency in another workspace that Cargo cannot load on its
/// own — a sparse checkout of it, whose `[workspace] members` names a
/// member that is not there — still builds as a dependency, which takes
/// its inherited values from the workspace root alone. The walk over path
/// dependencies used to stop the session with exit 65 on that `cargo
/// metadata` failure; it now reads the package's own manifest instead,
/// warns naming the package, and the session runs.
#[test]
fn a_path_dependency_cargo_cannot_load_on_its_own_warns_and_runs() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path();
    write(
        checkout,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nhelper = { path = \"../ws/helper\" }\n\n\
         [workspace]\n\n\
         [package.metadata.lihaaf]\ndylib_crate = \"app\"\n\
         extern_crates = [\"app\"]\nfixture_dirs = [\"fixtures\"]\n",
    );
    write(checkout, "app/src/lib.rs", "pub use helper::Marker;\n");
    write(
        checkout,
        "app/fixtures/ok.rs",
        "fn main() { let _ = app::Marker; }",
    );
    write(
        checkout,
        "ws/Cargo.toml",
        "[workspace]\nmembers = [\"helper\", \"not-checked-out\"]\nresolver = \"2\"\n\n\
         [workspace.package]\nversion = \"0.1.0\"\n\n\
         [workspace.dependencies]\nleaf = { path = \"../leaf\" }\n",
    );
    write(
        checkout,
        "ws/helper/Cargo.toml",
        "[package]\nname = \"helper\"\nversion.workspace = true\nedition = \"2021\"\n\n\
         [dependencies]\nleaf = { workspace = true }\n",
    );
    write(checkout, "ws/helper/src/lib.rs", "pub use leaf::Marker;\n");
    write_leaf(checkout, "leaf", "leaf");
    let before = contents(checkout);
    let output = run_lihaaf_in(&checkout.join("app"), &checkout.join("cache"), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(
        stderr.contains(
            "lihaaf: warning: `cargo metadata` could not read `helper`, a path dependency of \
             `app`"
        ),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("could not read `helper`").count(),
        1,
        "one warning: {stderr}"
    );
    let after: Vec<_> = contents(checkout)
        .into_iter()
        .filter(|(path, _)| !path.starts_with("cache/") && !path.ends_with("Cargo.lock"))
        .collect();
    let before: Vec<_> = before
        .into_iter()
        .filter(|(path, _)| !path.ends_with("Cargo.lock"))
        .collect();
    assert_eq!(after, before);
}

/// A temporary directory on a filesystem that folds letter case, when one
/// is at hand (see the module docs); `None` otherwise.
fn case_folding_tempdir() -> Option<tempfile::TempDir> {
    let folds = |dir: &Path| {
        fs::create_dir(dir.join("Probe")).unwrap();
        dir.join("probe").is_dir()
    };
    if let Some(base) = std::env::var_os("LIHAAF_CASE_FOLDING_DIR") {
        let dir = tempfile::tempdir_in(base).unwrap();
        assert!(
            folds(dir.path()),
            "LIHAAF_CASE_FOLDING_DIR names a directory whose filesystem does not fold case"
        );
        return Some(dir);
    }
    let dir = tempfile::tempdir().unwrap();
    folds(dir.path()).then_some(dir)
}

/// Fixtures inside `target/LIHAAF-BUILD`. Where the filesystem folds case,
/// that is the directory lihaaf removes as `target/lihaaf-build`, and
/// `--no-cache` deleted the fixtures: lihaaf compared names, and chose the
/// directories whose identities it compared, case-sensitively. A name of
/// lihaaf's in any letter case is lihaaf's, on any filesystem — the
/// session stops naming the fixture directory, and every file stays.
#[test]
fn fixtures_inside_a_managed_directory_in_capitals_stop_the_session() {
    let dir = case_folding_tempdir().unwrap_or_else(|| tempfile::tempdir().unwrap());
    let root = dir.path();
    write_consumer_with(root, &["target/LIHAAF-BUILD/cases"], "");
    write(
        root,
        "target/LIHAAF-BUILD/cases/sentinel.rs",
        "fn main() {}\n",
    );
    write(root, "target/LIHAAF-BUILD/notes.txt", "keep me");
    let before = contents(&root.join("target/LIHAAF-BUILD"));
    for args in [&["--no-cache"][..], &[]] {
        assert_inputs_refused(
            &run_lihaaf(root, args),
            &["suite \"default\"'s fixture directory \"target/LIHAAF-BUILD/cases\""],
        );
        assert_eq!(
            contents(&root.join("target/LIHAAF-BUILD")),
            before,
            "{args:?}"
        );
    }
}
