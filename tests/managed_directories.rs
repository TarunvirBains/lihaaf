//! lihaaf's directories inside the target directory — `lihaaf/`, its
//! `cargo-probe/` and `deps[-<suite>]/`, `lihaaf-build[-<suite>]/` — are
//! reached from the target directory without following a symbolic link. A
//! link planted at one of those names stops the session before anything is
//! written or removed through it, and nothing outside the target directory
//! changes.
//!
//! The checks that stop before any build run without
//! `LIHAAF_RUN_CARGO_BUILD_TESTS` (they run `cargo metadata` only); the
//! one that needs the probe build is gated on it.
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
    Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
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
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{stderr}");
        assert!(
            stderr.contains("fixture directories inside a directory lihaaf manages"),
            "{stderr}"
        );
        assert!(root.join("target/lihaaf/fixtures/ok.rs").is_file());
    }
}

/// `target/lihaaf/cargo-probe` as a link: the probe package used to be
/// written, and built, behind it.
#[test]
fn a_linked_probe_directory_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let outside = outside_tree();
    let before = tree(outside.path());
    fs::create_dir_all(root.join("target/lihaaf")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("target/lihaaf/cargo-probe")).unwrap();

    assert_refused(&run_lihaaf(root, &[]), "target/lihaaf/cargo-probe");
    assert_eq!(tree(outside.path()), before);
}

/// `target/lihaaf-build` as a link: Cargo used to build behind it.
/// `--no-cache` removes the link itself and leaves its target alone.
#[test]
fn a_linked_build_directory_is_refused_or_removed_as_a_link() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_consumer(root);
    let outside = outside_tree();
    let before = tree(outside.path());
    fs::create_dir_all(root.join("target")).unwrap();
    let link = root.join("target/lihaaf-build");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();

    assert_refused(&run_lihaaf(root, &[]), "target/lihaaf-build");
    assert_eq!(tree(outside.path()), before);

    let output = run_lihaaf(root, &["--no-cache"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert_eq!(tree(outside.path()), before);
    assert!(!link.symlink_metadata().unwrap().is_symlink());
}
