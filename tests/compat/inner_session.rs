//! A compat run reaches its inner lihaaf session's fixtures.
//!
//! The compat driver writes the converted trybuild fixtures where the
//! inner session — whose crate root is the staged overlay package — can
//! discover them. Discovery accepts fixture directories only inside the
//! crate root, and the converted tree used to sit beside the overlay
//! (`<crate>/target/lihaaf-compat-converted/`), so every inner session
//! stopped with `CONFIG_INVALID` ("zero existing directories") and the
//! report counted no lihaaf verdicts at all.
//!
//! Runs real compat sessions (the baseline step is a no-op command, so
//! no trybuild install is needed); like the other end-to-end tests they
//! run only when `LIHAAF_RUN_CARGO_BUILD_TESTS` is set.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.email=lihaaf@example.invalid",
            "-c",
            "user.name=lihaaf",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// Whether the end-to-end tests run (see the module docs).
fn enabled() -> bool {
    std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_some()
}

/// Commit everything under `root` as a fresh repository, as a fork CI
/// checkout would be.
fn commit_all(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "fixture crate"]);
}

/// The envelope a compat run wrote at `report`.
fn read_envelope(report: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(report).unwrap()).unwrap()
}

#[test]
fn compat_inner_session_runs_the_converted_fixtures() {
    if !enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatprobe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "tests/trybuild.rs",
        "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
         t.compile_fail(\"tests/ui/*.rs\");\n    t.pass(\"tests/pass/*.rs\");\n}\n",
    );
    // No snapshot: the inner session reports SNAPSHOT_MISSING, a failing
    // verdict, which is enough to show the fixture ran.
    write(
        root,
        "tests/ui/mismatch.rs",
        "fn main() { let _: u8 = compatprobe::Marker; }\n",
    );
    write(
        root,
        "tests/pass/uses_marker.rs",
        "fn main() { let _ = compatprobe::Marker; }\n",
    );
    write(root, ".gitignore", "target/\n");
    commit_all(root);

    let report = root.join("target/compat-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(&report)
        // The baseline (`cargo test` with trybuild) is not under test.
        .args(["--compat-cargo-test-argv", r#"["true"]"#])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");

    let envelope = read_envelope(&report);
    let lihaaf = &envelope["results"]["lihaaf"];
    let errors = &envelope["errors"];
    assert_eq!(
        (lihaaf["pass"].as_u64(), lihaaf["fail"].as_u64()),
        (Some(1), Some(1)),
        "both converted fixtures ran: {lihaaf}\nerrors: {errors}\n{stderr}"
    );
    assert_ne!(lihaaf["exit_code"].as_i64(), Some(64), "{errors}");
    assert_eq!(
        errors.as_array().map(Vec::len),
        Some(0),
        "no inner-session failure: {errors}"
    );
}

/// The installed rustup toolchain, other than the one `rustc` resolves
/// to outside any toolchain file, that a `rust-toolchain.toml` can pin: its
/// channel name and the release line its `rustc` reports. `None` when
/// rustup is missing or only one toolchain is installed.
fn other_installed_toolchain(outside: &Path) -> Option<(String, String)> {
    let release_line = |toolchain: &str| -> Option<String> {
        let output = Command::new("rustup")
            .current_dir(outside)
            .env_remove("RUSTUP_TOOLCHAIN")
            .env_remove("RUSTUP_TOOLCHAIN_SOURCE")
            .args(["run", toolchain, "rustc", "--version"])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let default = Command::new("rustc")
        .current_dir(outside)
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTUP_TOOLCHAIN_SOURCE")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())?;
    let listed = Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .ok()?;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    // `1.95.0-x86_64-unknown-linux-gnu`: a versioned toolchain, pinned by
    // its version. The newest one first: it builds what lihaaf's own
    // minimum supported version builds.
    let mut versions: Vec<(Vec<u64>, &str)> = listed
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|name| name.split('-').next())
        .filter_map(|version| {
            let parts = version
                .split('.')
                .map(|part| part.parse::<u64>().ok())
                .collect::<Option<Vec<u64>>>()?;
            (parts.as_slice() >= [1, 95].as_slice()).then_some((parts, version))
        })
        .collect();
    versions.sort();
    versions.into_iter().rev().find_map(|(_, version)| {
        let line = release_line(version)?;
        (line != default).then(|| (version.to_string(), line))
    })
}

/// Every lihaaf `manifest.json` under `dir`: the inner session writes one
/// per suite in the target directory Cargo reports for the overlay.
fn lihaaf_manifests(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            found.extend(lihaaf_manifests(&path));
        } else if path.file_name().is_some_and(|n| n == "manifest.json")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "lihaaf")
        {
            found.push(path);
        }
    }
    found
}

/// The inner session runs where the baseline does: in the compat root,
/// whatever directory `cargo lihaaf --compat` was started in. Cargo reads
/// its configuration from the directory it starts in, so a session
/// started elsewhere built the dylib without the compat root's
/// `.cargo/config.toml` flags (here a `--cfg` the fixture's import needs),
/// and a rustup proxy picked the toolchain of that other directory
/// instead of the compat root's `rust-toolchain.toml` — while the
/// baseline `cargo test` and the recorded toolchain used the compat
/// root's.
#[test]
fn compat_inner_session_runs_in_the_compat_root() {
    if !enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("crate");
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    write(
        &root,
        "Cargo.toml",
        "[package]\nname = \"compatcfg\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "src/lib.rs",
        "#[cfg(compat_root_config)]\npub fn marker() {}\n",
    );
    write(
        &root,
        ".cargo/config.toml",
        "[build]\nrustflags = [\"--cfg\", \"compat_root_config\"]\n",
    );
    write(
        &root,
        "tests/trybuild.rs",
        "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
         t.pass(\"tests/pass/*.rs\");\n}\n",
    );
    write(
        &root,
        "tests/pass/uses_marker.rs",
        "fn main() { compatcfg::marker(); }\n",
    );
    let pinned = other_installed_toolchain(&elsewhere);
    if let Some((version, _)) = &pinned {
        write(
            &root,
            "rust-toolchain.toml",
            &format!("[toolchain]\nchannel = \"{version}\"\n"),
        );
    }
    write(&root, ".gitignore", "target/\n");
    commit_all(&root);

    let report = root.join("target/compat-report.json");
    let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"));
    command
        .current_dir(&elsewhere)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR");
    // Nothing but the compat root may choose the compiler, Cargo, or the
    // flags: a rustup proxy started by Cargo passes its toolchain on in
    // `RUSTUP_TOOLCHAIN`, and `CARGO` names that toolchain's Cargo.
    for variable in [
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_TOOLCHAIN_SOURCE",
        "CARGO",
        "RUSTC",
        "CARGO_BUILD_RUSTC",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ] {
        command.env_remove(variable);
    }
    let output = command
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(&root)
        .arg("--compat-report")
        .arg(&report)
        .args(["--compat-cargo-test-argv", r#"["true"]"#])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");

    let envelope = read_envelope(&report);
    let lihaaf = &envelope["results"]["lihaaf"];
    assert_eq!(
        (lihaaf["pass"].as_u64(), lihaaf["fail"].as_u64()),
        (Some(1), Some(0)),
        "the fixture compiled against a dylib built with the compat root's flags: {lihaaf}\n\
         errors: {}\n{stderr}",
        envelope["errors"]
    );

    if let Some((version, release_line)) = pinned {
        let manifests = lihaaf_manifests(&root.join("target"));
        assert!(!manifests.is_empty(), "the inner session wrote a manifest");
        for manifest in manifests {
            let manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
            assert_eq!(
                manifest["rustc_release"].as_str(),
                Some(release_line.as_str()),
                "the inner session compiled with the compat root's pinned toolchain"
            );
        }
        let toolchain = envelope["results"]["lihaaf"]["toolchain"]
            .as_str()
            .unwrap_or_default();
        assert!(
            toolchain.starts_with(&version),
            "the recorded toolchain is the compat root's: {toolchain}"
        );
    }
}

/// Run `cargo lihaaf --compat` on `root` with a no-op baseline and
/// `extra` arguments; the envelope it wrote.
fn run_compat(root: &Path, extra: &[&str]) -> serde_json::Value {
    let report = root.join("target/compat-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(&report)
        .args(["--compat-cargo-test-argv", r#"["true"]"#])
        .args(extra)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    read_envelope(&report)
}

/// A crate whose two trybuild fixtures share the file name `check.rs`:
/// `tests/a/check.rs` passes only when its `mod helper;` and
/// `include!("../common/body.rs")` resolve beside it, and
/// `tests/b/check.rs` fails to compile against a snapshot that does not
/// match.
fn two_checks(root: &Path) {
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compattwo\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "tests/trybuild.rs",
        "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
         t.pass(\"tests/a/check.rs\");\n    t.compile_fail(\"tests/b/check.rs\");\n}\n",
    );
    write(
        root,
        "tests/a/check.rs",
        "mod helper;\ninclude!(\"../common/body.rs\");\n\
         fn main() { helper::f(); body(); let _ = compattwo::Marker; }\n",
    );
    write(root, "tests/a/helper.rs", "pub fn f() {}\n");
    write(root, "tests/common/body.rs", "fn body() {}\n");
    write(
        root,
        "tests/b/check.rs",
        "fn main() { let _: u8 = compattwo::Marker; }\n",
    );
    write(root, "tests/b/check.stderr", "error: not what rustc says\n");
    write(root, ".gitignore", "target/\n");
    commit_all(root);
}

/// Each fixture compiles where it lives, so its relative `mod` and
/// `include!` inputs resolve as under trybuild; two fixtures named
/// `check.rs` both run, each against its own snapshot; and `--bless`
/// writes only the staged snapshot, never the checkout's. Conversion used
/// to copy fixtures into one flat directory by file name, so the relative
/// inputs were missing and the second `check.rs` stopped the run.
#[test]
fn compat_fixtures_compile_where_they_live() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    two_checks(root);

    let envelope = run_compat(root, &["--bless"]);
    let lihaaf = &envelope["results"]["lihaaf"];
    assert_eq!(
        lihaaf["pass"].as_u64().unwrap_or(0) + lihaaf["fail"].as_u64().unwrap_or(0),
        2,
        "both check.rs fixtures ran: {envelope}"
    );
    assert_eq!(
        fs::read_to_string(root.join("tests/b/check.stderr")).unwrap(),
        "error: not what rustc says\n",
        "--bless never writes the checkout's snapshot"
    );
    let staged =
        root.join("target/lihaaf-overlay/target/lihaaf-compat-converted/tests/b/check.stderr");
    let blessed = fs::read_to_string(&staged).unwrap();
    assert!(blessed.contains("E0308"), "{blessed}");
    assert!(
        !envelope["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["error_type"] == "lihaaf_session_failed"),
        "{envelope}"
    );
}

/// `--compat-filter` selects fixtures by their path in the checkout, and
/// every other fixture is excluded with that reason. It used to be
/// matched against the converted copies' paths, so `tests/b/` selected
/// nothing and the inner session stopped with `CONFIG_INVALID`.
#[test]
fn compat_filter_selects_by_the_fixture_path() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    two_checks(root);

    let envelope = run_compat(root, &["--compat-filter", "tests/b/"]);
    let lihaaf = &envelope["results"]["lihaaf"];
    assert_ne!(lihaaf["exit_code"].as_i64(), Some(64), "{envelope}");
    assert_eq!(
        lihaaf["pass"].as_u64().unwrap_or(0) + lihaaf["fail"].as_u64().unwrap_or(0),
        1,
        "only tests/b/check.rs ran: {envelope}"
    );
    assert_eq!(
        envelope["excluded_fixtures"],
        serde_json::json!([{
            "fixture": "tests/a/check.rs",
            "reason": "not selected by --compat-filter"
        }])
    );
}
