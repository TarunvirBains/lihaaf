//! A run must not shrink silently: a mistyped fixture directory, a
//! snapshot left without its fixture, an empty suite, or a `--filter`
//! that matches nothing ends the session with `CONFIG_INVALID` (exit 64)
//! before any build. These checks need no Cargo build, so the tests run
//! without `LIHAAF_RUN_CARGO_BUILD_TESTS`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// Write `contents` to `root/name`, creating parent directories.
fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A consumer crate whose `[package.metadata.lihaaf]` table is `metadata`.
fn write_consumer(root: &Path, metadata: &str) {
    write(
        root,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n\
             [package.metadata.lihaaf]\ndylib_crate = \"consumer\"\n\
             extern_crates = [\"consumer\"]\n{metadata}"
        ),
    );
    write(root, "src/lib.rs", "pub struct Marker;");
}

fn run_lihaaf(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .arg("lihaaf")
        .args(args)
        .output()
        .unwrap()
}

fn assert_config_invalid(output: &Output, expected: &[&str]) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("lihaaf: configuration invalid:"),
        "{stderr}"
    );
    for needle in expected {
        assert!(stderr.contains(needle), "missing {needle:?} in:\n{stderr}");
    }
    assert!(
        !build_started(output),
        "the session stops before building: {stderr}"
    );
}

/// Whether a suite build ran: the "built ... dylib in" progress line.
fn build_started(output: &Output) -> bool {
    String::from_utf8_lossy(&output.stderr).contains("dylib in ")
}

#[test]
fn a_mistyped_fixture_dir_beside_a_real_one_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(
        root,
        "fixture_dirs = [\"fixtures/compile_pass\", \"fixtures/compile_fial\"]\n",
    );
    write(
        root,
        "fixtures/compile_pass/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let output = run_lihaaf(root, &[]);
    assert_config_invalid(&output, &["\"fixtures/compile_fial\": does not exist"]);
    // `--list` applies the same checks.
    assert_config_invalid(
        &run_lihaaf(root, &["--list"]),
        &["\"fixtures/compile_fial\": does not exist"],
    );
}

#[test]
fn a_filter_that_matches_nothing_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root, "fixture_dirs = [\"fixtures/compile_pass\"]\n");
    write(
        root,
        "fixtures/compile_pass/uses_marker.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let expected = [
        "--filter \"no_such_fixture\" matched none of the 1 fixture in the selected suite \
         (\"default\")",
    ];
    assert_config_invalid(
        &run_lihaaf(root, &["--filter", "no_such_fixture"]),
        &expected,
    );
    assert_config_invalid(
        &run_lihaaf(root, &["--list", "--filter", "no_such_fixture"]),
        &expected,
    );

    // A filter that matches lists the fixture and exits 0.
    let listed = run_lihaaf(root, &["--list", "--filter", "uses_"]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        "fixtures/compile_pass/uses_marker.rs\n"
    );
}

#[test]
fn a_snapshot_without_its_fixture_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root, "fixture_dirs = [\"fixtures/compile_fail\"]\n");
    write(
        root,
        "fixtures/compile_fail/kept.rs",
        "fn main() { let _: u8 = consumer::Marker; }",
    );
    write(root, "fixtures/compile_fail/kept.stderr", "error\n");
    // The fixture was renamed with a typo; its snapshot stayed behind.
    write(
        root,
        "fixtures/compile_fail/renamed.rs.bak",
        "fn main() { let _: u16 = consumer::Marker; }",
    );
    write(root, "fixtures/compile_fail/renamed.stderr", "error\n");
    assert_config_invalid(
        &run_lihaaf(root, &[]),
        &["fixtures/compile_fail/renamed.stderr: a snapshot without a fixture"],
    );
}

/// On Unix a fixture directory literally named `..\..` used to be reported
/// as `../..`, and its work directory climbed out of the session's
/// temporary tree; its cleanup could delete a directory outside it. The
/// name is now rejected before anything is built or created.
#[cfg(unix)]
#[test]
fn a_backslash_in_a_fixture_directory_name_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root, "fixture_dirs = [\"fixtures/..\\\\..\"]\n");
    write(
        root,
        "fixtures/..\\../ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    let output = run_lihaaf(root, &[]);
    assert_config_invalid(
        &output,
        &["fixtures/..\\..: the directory name contains a backslash"],
    );
    assert!(
        !root.join("target").exists(),
        "nothing is created under the target directory"
    );
}

/// Two suites whose fixture directories are one directory on disk — here
/// through a symbolic link, which the configuration's lexical check cannot
/// see — would write each other's snapshots; 0.2 ran both.
#[cfg(unix)]
#[test]
fn two_suites_sharing_a_directory_through_a_link_stop_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(
        root,
        "fixture_dirs = [\"fixtures/shared\"]\n\n\
         [[package.metadata.lihaaf.suite]]\nname = \"other\"\n\
         fixture_dirs = [\"fixtures/alias\"]\n",
    );
    write(
        root,
        "fixtures/shared/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    std::os::unix::fs::symlink(root.join("fixtures/shared"), root.join("fixtures/alias")).unwrap();
    let expected = [
        "\"fixtures/alias\" in suite \"other\" and \"fixtures/shared\" in suite \"default\" are one \
         directory",
    ];
    assert_config_invalid(&run_lihaaf(root, &[]), &expected);
    // Also when only one of the two suites is selected.
    assert_config_invalid(&run_lihaaf(root, &["--suite", "other"]), &expected);
}

#[test]
fn a_suite_with_no_fixtures_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(
        root,
        "fixture_dirs = [\"fixtures/compile_pass\"]\n\n\
         [[package.metadata.lihaaf.suite]]\nname = \"empty\"\n\
         fixture_dirs = [\"fixtures/empty\"]\n",
    );
    write(
        root,
        "fixtures/compile_pass/ok.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    write(root, "fixtures/empty/README.md", "fixtures go here\n");
    assert_config_invalid(&run_lihaaf(root, &[]), &["suite \"empty\" has no fixtures"]);
}
