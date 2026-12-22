//! A session's verdicts and snapshot bytes do not depend on the directory
//! `cargo lihaaf` is started in.
//!
//! Cargo compiles a workspace member with source paths relative to the
//! workspace root, and a fixture's rustc quotes such a source in a
//! diagnostic only when the relative path resolves from its own working
//! directory. lihaaf runs every Cargo and compiler command of a session in
//! the workspace root, so a fixture whose diagnostic points into the dylib
//! crate's source records the same snapshot whether the session starts
//! there, in a member, or in an unrelated directory.
//!
//! These tests run real `cargo` builds, so they only run when
//! `LIHAAF_RUN_CARGO_BUILD_TESTS` is set (CI sets it).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// Write `contents` to `root/name`, creating parent directories.
fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// Run `cargo lihaaf --manifest-path <manifest> <args>` started in
/// `start`, with a private target directory, offline, and without the
/// caller's compiler flags.
fn run_lihaaf(start: &Path, manifest: &Path, target: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(start)
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .arg("lihaaf")
        .arg("--manifest-path")
        .arg(manifest)
        .args(args)
        .output()
        .unwrap()
}

/// The verdict lines of a run's stderr (`lihaaf: <VERDICT> <fixture> (...)`),
/// without their timings, sorted: workers report in the order their
/// fixtures finish.
fn verdict_lines(output: &Output) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.contains(" fixtures/"))
        .map(|line| match line.rfind(" (") {
            Some(timing) if line.ends_with(" ms)") => line[..timing].trim().to_string(),
            _ => line.trim().to_string(),
        })
        .collect();
    lines.sort();
    lines
}

#[test]
fn verdicts_and_snapshots_are_the_same_from_any_starting_directory() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let target = dir.path().join("target");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"consumer\"]\nresolver = \"2\"\n",
    );
    write(
        &root,
        "consumer/Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/compile_fail", "fixtures/compile_pass"]
"#,
    );
    write(
        &root,
        "consumer/src/lib.rs",
        "/// Takes a byte.\npub fn takes_byte(_byte: u8) {}\n",
    );
    // rustc's error names the function's definition in the dylib crate's
    // source: `consumer/src/lib.rs`, relative to the workspace root.
    write(
        &root,
        "consumer/fixtures/compile_fail/wrong_argument.rs",
        "fn main() {\n    consumer::takes_byte(\"not a byte\");\n}\n",
    );
    write(
        &root,
        "consumer/fixtures/compile_pass/right_argument.rs",
        "fn main() {\n    consumer::takes_byte(1);\n}\n",
    );
    let manifest = root.join("consumer/Cargo.toml");
    let snapshot = root.join("consumer/fixtures/compile_fail/wrong_argument.stderr");

    // Blessed from the workspace root, a member, and an unrelated
    // directory: one snapshot, which quotes the dylib crate's source.
    let mut blessed = Vec::new();
    for start in [&root, &root.join("consumer"), &elsewhere] {
        if snapshot.exists() {
            fs::remove_file(&snapshot).unwrap();
        }
        let output = run_lihaaf(start, &manifest, &target, &["--bless"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}: {stderr}",
            start.display()
        );
        blessed.push(fs::read_to_string(&snapshot).unwrap());
    }
    // rustc names the definition by the path the dylib crate was compiled
    // with. rustc 1.95 records it relative to the workspace root, and the
    // snapshot quotes the source only because rustc runs there; rustc 1.92
    // and earlier record the absolute path, which lihaaf normalizes (and
    // whose quoted body it collapses), the same from any directory.
    if blessed[0].contains("--> consumer/src/lib.rs") {
        assert!(
            blessed[0].contains("pub fn takes_byte(_byte: u8) {}"),
            "the snapshot quotes the dylib crate's source: {}",
            blessed[0]
        );
    } else {
        assert!(
            blessed[0].contains("--> $WORKSPACE/src/lib.rs"),
            "the snapshot names the dylib crate's source: {}",
            blessed[0]
        );
    }
    assert_eq!(blessed[1], blessed[0], "blessed from the member directory");
    assert_eq!(
        blessed[2], blessed[0],
        "blessed from an unrelated directory"
    );

    // Compared from each directory: the same verdicts, every one OK.
    let mut verdicts = Vec::new();
    for start in [&root, &root.join("consumer"), &elsewhere] {
        let output = run_lihaaf(start, &manifest, &target, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}: {stderr}",
            start.display()
        );
        assert!(stderr.contains("lihaaf: 2 ok, 0 failed"), "{stderr}");
        verdicts.push(verdict_lines(&output));
    }
    assert_eq!(verdicts[0].len(), 2, "{:?}", verdicts[0]);
    assert_eq!(verdicts[1], verdicts[0]);
    assert_eq!(verdicts[2], verdicts[0]);
}
