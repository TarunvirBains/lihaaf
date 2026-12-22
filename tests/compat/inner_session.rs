//! End-to-end compat runs: the inner lihaaf session runs exactly the
//! recognized trybuild fixtures, where they live and in the compat root,
//! and the report joins its verdicts with the baseline's results fixture
//! by fixture.
//!
//! Runs real compat sessions. The baseline step is a scripted command
//! printing the per-fixture result lines trybuild prints, so no trybuild
//! build is needed and each test fixes the baseline side exactly. Like the
//! other end-to-end tests they run only when `LIHAAF_RUN_CARGO_BUILD_TESTS`
//! is set.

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

/// A baseline argv that prints `lines` to stderr as trybuild prints its
/// per-fixture results, and exits 0: the comparison under test is lihaaf's
/// side, not trybuild's (which would need trybuild built).
fn scripted_baseline(lines: &[&str]) -> String {
    let script = lines
        .iter()
        .map(|line| format!("printf '%s\\n' '{line}' >&2"))
        .collect::<Vec<_>>()
        .join("; ");
    serde_json::to_string(&["sh", "-c", script.as_str()]).unwrap()
}

/// `(fixture, baseline, lihaaf, outcome)` of every evidence entry.
fn outcomes(envelope: &serde_json::Value) -> Vec<(String, String, String, String)> {
    envelope["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let field = |name: &str| f[name].as_str().unwrap_or_default().to_string();
            (
                field("fixture"),
                field("baseline"),
                field("lihaaf"),
                field("outcome"),
            )
        })
        .collect()
}

fn owned(entries: &[(&str, &str, &str, &str)]) -> Vec<(String, String, String, String)> {
    entries
        .iter()
        .map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d.to_string()))
        .collect()
}

/// The comparison runs exactly the recognized fixtures and reports each
/// by its path in the checkout, with both sides' results and the exact
/// status: here a compile_fail fixture without a snapshot (lihaaf
/// `SNAPSHOT_MISSING`, trybuild `wip`: both fail, a match) and a passing
/// one. The report used to count only `OK` verdicts, synthesize exit 0
/// or 1, and accept any inner failure but `CONFIG_INVALID`.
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

    let baseline = scripted_baseline(&[
        "test tests/pass/uses_marker.rs [should pass] ... ok",
        "test tests/ui/mismatch.rs [should fail to compile] ... wip",
    ]);
    let envelope = run_compat(root, &["--compat-cargo-test-argv", &baseline]);
    assert_eq!(
        outcomes(&envelope),
        owned(&[
            ("tests/pass/uses_marker.rs", "pass", "OK", "match"),
            ("tests/ui/mismatch.rs", "fail", "SNAPSHOT_MISSING", "match"),
        ]),
        "{envelope}"
    );
    let results = &envelope["results"];
    assert_eq!(results["baseline"]["pass"], 1);
    assert_eq!(results["baseline"]["fail"], 1);
    assert_eq!(results["lihaaf"]["pass"], 1);
    assert_eq!(results["lihaaf"]["fail"], 1);
    // SNAPSHOT_MISSING: the session's own exit code, not a 0/1 summary.
    assert_eq!(results["lihaaf"]["exit_code"], 2);
    assert_eq!(results["mismatch_count"], 0);
    assert_eq!(envelope["errors"], serde_json::json!([]), "{envelope}");
}

/// `--list` runs no fixture: the envelope is written (the process exits 0,
/// as for every written envelope) but cannot score — an error says the
/// run only listed, and every fixture is incomplete. A list used to look
/// like a clean comparison of nothing.
#[test]
fn compat_list_mode_cannot_score() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    two_checks(root);
    let baseline = scripted_baseline(&[
        "test tests/a/check.rs [should pass] ... ok",
        "test tests/b/check.rs [should fail to compile] ... mismatch",
    ]);
    let envelope = run_compat(root, &["--list", "--compat-cargo-test-argv", &baseline]);
    let types: Vec<&str> = envelope["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["error_type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(types, ["lihaaf_list_mode"], "{envelope}");
    assert_eq!(
        outcomes(&envelope),
        owned(&[
            ("tests/a/check.rs", "pass", "not_run", "incomplete"),
            ("tests/b/check.rs", "fail", "not_run", "incomplete"),
        ])
    );
}

/// A checkout with no trybuild fixture runs no session; the envelope says
/// why, with the inner exit code a session selecting nothing ends with
/// (`CONFIG_INVALID`), and the process still exits 0 because the envelope
/// was written.
#[cfg(unix)]
#[test]
fn compat_with_nothing_to_compare_writes_an_unscoreable_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatnone\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "\n");
    let envelope = run_compat(root, &["--compat-cargo-test-argv", r#"["true"]"#]);
    assert_eq!(envelope["results"]["lihaaf"]["exit_code"], 64);
    assert_eq!(envelope["fixtures"], serde_json::json!([]));
    let errors = envelope["errors"].as_array().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e["error_type"] == "lihaaf_session_failed"
                && e["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("recognized no trybuild fixture"))),
        "{envelope}"
    );
}

/// Compat mode is experimental, and every compat run says so first, on
/// stderr — under `--quiet` too — while the report it writes carries no
/// trace of it: its bytes stay what they were.
#[cfg(unix)]
#[test]
fn every_compat_run_starts_by_warning_that_compat_mode_is_experimental() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatwarns\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "\n");
    let report = root.join("target/compat-report.json");
    for extra in [&[][..], &["--quiet"]] {
        let mut args = vec!["--compat-cargo-test-argv", r#"["true"]"#];
        args.extend_from_slice(extra);
        let output = compat_output(root, &report, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{extra:?}: {stderr}");
        assert_eq!(
            stderr.lines().next(),
            Some("lihaaf: warning: compat mode is experimental"),
            "{extra:?}: {stderr}"
        );
        assert_eq!(
            stderr.matches("compat mode is experimental").count(),
            1,
            "{extra:?}: {stderr}"
        );
        let written = fs::read_to_string(&report).unwrap();
        assert!(!written.contains("experimental"), "{extra:?}: {written}");
    }
}

/// The outer process exits 0 exactly when it wrote the envelope: a run
/// that cannot write it exits non-zero, so a consumer that checks the
/// exit status never reads a report some earlier run left at the path.
/// (Runs that wrote one exit 0 whatever they found; the other tests here
/// cover that through `run_compat`.)
#[cfg(unix)]
#[test]
fn compat_exits_nonzero_when_it_writes_no_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatnowrite\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "\n");
    // The report's parent is a regular file, so no report can be written.
    write(root, "blocker", "not a directory\n");
    let report = root.join("blocker/compat-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(&report)
        .args(["--compat-cargo-test-argv", r#"["true"]"#])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    // It failed writing the envelope, not before the run.
    assert!(stderr.contains("blocker"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("blocker")).unwrap(),
        "not a directory\n"
    );
}

/// Run `cargo lihaaf --compat` on `root`, writing the report to `report`,
/// with `extra` arguments; the process's output.
fn compat_output(root: &Path, report: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(report)
        .args(extra)
        .output()
        .unwrap()
}

/// Every file under `dir` but its `target/` directory, with its bytes.
fn checkout_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path != dir.join("target") {
                    pending.push(path);
                }
            } else {
                let bytes = fs::read(&path).unwrap();
                files.push((path, bytes));
            }
        }
    }
    files.sort();
    files
}

/// A checkout whose trybuild test registers `registered` (each a pass
/// fixture written with a body) and the compile_fail fixture
/// `tests/ui/x.rs` with a snapshot.
fn checkout_registering(root: &Path, registered: &[&str]) {
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatowned\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "Cargo.lock", "# the lockfile\n");
    write(root, "src/lib.rs", "pub struct Marker;\n");
    let passes: String = registered
        .iter()
        .map(|path| format!("    t.pass(\"{path}\");\n"))
        .collect();
    write(
        root,
        "tests/trybuild.rs",
        &format!(
            "#[test]\nfn ui() {{\n    let t = trybuild::TestCases::new();\n{passes}    \
             t.compile_fail(\"tests/ui/*.rs\");\n}}\n"
        ),
    );
    for path in registered {
        write(root, path, "fn main() {}\n");
    }
    write(
        root,
        "tests/ui/x.rs",
        "fn main() { let _: u8 = compatowned::Marker; }\n",
    );
    write(root, "tests/ui/x.stderr", "error[E0308]: recorded\n");
}

/// A trybuild fixture inside the staged overlay — among the converted
/// fixtures, or anywhere else compat mode regenerates — used to be
/// deleted when the run staged the overlay and cleared the converted
/// tree. The run stops before it writes anything, naming each fixture,
/// and every file stays.
#[cfg(unix)]
#[test]
fn compat_refuses_fixtures_inside_the_staged_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let inside = [
        "target/lihaaf-overlay/target/lihaaf-compat-converted/kept.rs",
        "target/lihaaf-overlay/tests/also.rs",
    ];
    checkout_registering(root, &inside);
    let before: Vec<Vec<u8>> = inside
        .iter()
        .map(|path| fs::read(root.join(path)).unwrap())
        .collect();
    let output = compat_output(
        root,
        &root.join("target/compat-report.json"),
        &["--compat-cargo-test-argv", r#"["true"]"#],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("compat mode would overwrite or remove inputs of the comparison"),
        "{stderr}"
    );
    for path in inside {
        assert!(
            stderr.contains(&format!("the trybuild fixture {path}")),
            "{path}: {stderr}"
        );
    }
    let after: Vec<Vec<u8>> = inside
        .iter()
        .map(|path| fs::read(root.join(path)).unwrap())
        .collect();
    assert_eq!(after, before);
    assert!(!root.join("target/lihaaf-overlay/Cargo.toml").exists());
    assert!(!root.join("target/compat-report.json").exists());
}

/// `--compat-report` naming a fixture, a snapshot (one that exists, or
/// one trybuild would write), a manifest, the lockfile, or compat mode's
/// own sidecar used to be replaced by the report when the comparison
/// ended. The run stops before it writes anything, and the checkout keeps
/// its bytes.
#[cfg(unix)]
#[test]
fn compat_refuses_a_report_that_would_replace_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    checkout_registering(root, &["tests/pass/ok.rs"]);
    write(root, "target/lihaaf-compat-baseline.json", "{}\n");
    let before = checkout_files(root);
    for (report, names) in [
        (
            "tests/ui/x.stderr",
            "names the snapshot of the trybuild fixture tests/ui/x.rs",
        ),
        (
            "tests/pass/ok.stderr",
            "names the snapshot of the trybuild fixture tests/pass/ok.rs",
        ),
        ("tests/ui/x.rs", "names the trybuild fixture tests/ui/x.rs"),
        ("Cargo.toml", "names the package manifest"),
        ("Cargo.lock", "names the lockfile"),
        (
            "target/lihaaf-compat-baseline.json",
            "names the baseline sidecar",
        ),
    ] {
        let output = compat_output(
            root,
            &root.join(report),
            &["--compat-cargo-test-argv", r#"["true"]"#],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{report}: {stderr}");
        assert!(stderr.contains(names), "{report}: {stderr}");
        assert_eq!(checkout_files(root), before, "{report}");
        assert_eq!(
            fs::read_to_string(root.join("target/lihaaf-compat-baseline.json")).unwrap(),
            "{}\n",
            "{report}"
        );
        assert!(
            !root.join("target/lihaaf-overlay").exists(),
            "{report}: nothing was staged"
        );
    }
}

/// A trybuild fixture `--compat-filter` leaves out is a file of the
/// checkout all the same. With the checkout's own target directory given
/// (`CARGO_TARGET_DIR`), one in `target/lihaaf-build/` — the inner
/// session's build directory, which `--no-cache` removes — used to be
/// deleted, because the inner session protected only the fixtures it ran.
/// It protects every fixture compat mode discovered: the session stops,
/// the report says why, and the fixture keeps its bytes.
#[cfg(unix)]
#[test]
fn compat_protects_fixtures_its_filter_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let filtered = "target/lihaaf-build/cases/filtered_out.rs";
    checkout_registering(root, &["tests/pass/kept.rs", filtered]);
    write(root, "target/lihaaf-build/cases/notes.txt", "keep me");
    let before = fs::read(root.join(filtered)).unwrap();
    let target = root.join("target");
    let envelope = run_compat_with(
        root,
        &[
            "--no-cache",
            "--compat-filter",
            "kept",
            "--compat-cargo-test-argv",
            r#"["true"]"#,
        ],
        &[("CARGO_TARGET_DIR", target.to_str().unwrap())],
    );
    let refused = envelope["errors"].as_array().unwrap().iter().any(|error| {
        error["detail"].as_str().is_some_and(|detail| {
            detail.contains("inputs of the run inside a directory lihaaf manages")
                && detail.contains(&format!("the trybuild fixture {filtered}: "))
        })
    });
    assert!(refused, "{envelope}");
    assert_eq!(fs::read(root.join(filtered)).unwrap(), before);
    assert_eq!(
        fs::read_to_string(root.join("target/lihaaf-build/cases/notes.txt")).unwrap(),
        "keep me"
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
            (parts.as_slice() >= [1, 88].as_slice()).then_some((parts, version))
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

/// Run `cargo lihaaf --compat` on `root` with `extra` arguments (a
/// baseline argv among them); the envelope it wrote. The process exits 0
/// whenever it wrote the envelope, whatever the comparison found.
fn run_compat(root: &Path, extra: &[&str]) -> serde_json::Value {
    run_compat_with(root, extra, &[])
}

/// [`run_compat`] with the variables `env` set for the run.
fn run_compat_with(root: &Path, extra: &[&str], env: &[(&str, &str)]) -> serde_json::Value {
    let report = root.join("target/compat-report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("LIHAAF_OVERWRITE")
        .envs(env.iter().copied())
        .args(["lihaaf", "--compat", "--compat-root"])
        .arg(root)
        .arg("--compat-report")
        .arg(&report)
        .args(extra)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    read_envelope(&report)
}

/// trybuild builds each fixture as a binary of its own, so a fixture's
/// file name need not be a crate name. lihaaf names such a fixture's crate
/// itself, so the comparison sees the fixture's own result — and, under
/// `--bless` and `LIHAAF_OVERWRITE=1` alike, the staged snapshot records
/// the fixture's own error — never rustc's refusal of the file name, which
/// the passing fixture used to fail on and the staged snapshot used to
/// record.
#[test]
fn compat_fixtures_named_unlike_crates_compile_as_themselves() {
    if !enabled() {
        return;
    }
    for (flags, env) in [
        (&["--bless"][..], &[][..]),
        (&[][..], &[("LIHAAF_OVERWRITE", "1")][..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"compatnames\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        );
        write(root, "src/lib.rs", "pub struct Marker;\n");
        write(
            root,
            "tests/trybuild.rs",
            "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
             t.pass(\"tests/pass/*.rs\");\n    t.compile_fail(\"tests/ui/*.rs\");\n}\n",
        );
        write(
            root,
            "tests/pass/dotted.pass.rs",
            "fn main() { let _ = compatnames::Marker; }\n",
        );
        write(
            root,
            "tests/ui/dotted.fail.rs",
            "fn main() { let _: u8 = compatnames::Marker; }\n",
        );
        write(root, ".gitignore", "target/\n");
        commit_all(root);

        let baseline = scripted_baseline(&[
            "test tests/pass/dotted.pass.rs [should pass] ... ok",
            "test tests/ui/dotted.fail.rs [should fail to compile] ... wip",
        ]);
        let mut args = flags.to_vec();
        args.extend(["--compat-cargo-test-argv", baseline.as_str()]);
        let envelope = run_compat_with(root, &args, env);
        assert_eq!(
            outcomes(&envelope),
            owned(&[
                ("tests/pass/dotted.pass.rs", "pass", "OK", "match"),
                ("tests/ui/dotted.fail.rs", "fail", "BLESSED", "match"),
            ]),
            "{flags:?} {env:?}: {envelope}"
        );
        let staged = root.join(
            "target/lihaaf-overlay/target/lihaaf-compat-converted/tests/ui/dotted.fail.stderr",
        );
        let blessed = fs::read_to_string(&staged).unwrap();
        assert!(
            blessed.contains("E0308") && !blessed.contains("crate name"),
            "{flags:?} {env:?}: {blessed}"
        );
        assert!(
            !root.join("tests/ui/dotted.fail.stderr").exists(),
            "blessing never writes the checkout"
        );
    }
}

/// trybuild's results for [`two_checks`]: `tests/a/check.rs` passes, and
/// `tests/b/check.rs` does not match its snapshot.
fn two_checks_baseline() -> String {
    scripted_baseline(&[
        "test tests/a/check.rs [should pass] ... ok",
        "test tests/b/check.rs [should fail to compile] ... mismatch",
    ])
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

    let baseline = two_checks_baseline();
    let envelope = run_compat(root, &["--bless", "--compat-cargo-test-argv", &baseline]);
    // `BLESSED` passes (and against trybuild's failure it agrees); its
    // staged snapshot holds rustc's real output.
    assert_eq!(
        outcomes(&envelope),
        owned(&[
            ("tests/a/check.rs", "pass", "OK", "match"),
            ("tests/b/check.rs", "fail", "BLESSED", "match"),
        ]),
        "{envelope}"
    );
    assert_eq!(envelope["results"]["lihaaf"]["pass"], 2);
    assert_eq!(envelope["results"]["lihaaf"]["exit_code"], 0);
    assert_eq!(envelope["errors"], serde_json::json!([]), "{envelope}");
    assert_eq!(
        fs::read_to_string(root.join("tests/b/check.stderr")).unwrap(),
        "error: not what rustc says\n",
        "--bless never writes the checkout's snapshot"
    );
    let staged =
        root.join("target/lihaaf-overlay/target/lihaaf-compat-converted/tests/b/check.stderr");
    let blessed = fs::read_to_string(&staged).unwrap();
    assert!(blessed.contains("E0308"), "{blessed}");
}

/// trybuild names a fixture's directory on span lines relative to the
/// package (`tests/ui/foo.rs`, what trybuild writes today) or, in
/// snapshots older trybuild versions wrote, as `$DIR/tests/ui/foo.rs` or
/// `$DIR/foo.rs`, and accepts all three. lihaaf names it `$DIR`, so a
/// snapshot trybuild accepts must compare equal whichever form it uses:
/// each fixture's snapshot here is lihaaf's own output rewritten into one
/// of the forms, and every one matches. Compat used to compare the
/// relative form as written, so every snapshot trybuild wrote recently
/// was a `SNAPSHOT_DIFF`.
#[test]
fn compat_compares_every_trybuild_form_of_the_fixture_path() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"compatforms\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    );
    write(root, "src/lib.rs", "pub struct Marker;\n");
    write(
        root,
        "tests/trybuild.rs",
        "#[test]\nfn ui() {\n    let t = trybuild::TestCases::new();\n    \
         t.compile_fail(\"tests/ui/*.rs\");\n}\n",
    );
    let forms = ["relative", "dir_relative", "dir"];
    for form in forms {
        write(
            root,
            &format!("tests/ui/{form}.rs"),
            "fn main() { let _: u8 = compatforms::Marker; }\n",
        );
    }
    write(root, ".gitignore", "target/\n");
    commit_all(root);
    let lines: Vec<String> = forms
        .iter()
        .map(|form| format!("test tests/ui/{form}.rs [should fail to compile] ... ok"))
        .collect();
    let baseline = scripted_baseline(&lines.iter().map(String::as_str).collect::<Vec<_>>());

    // lihaaf's own output for each fixture, as `--bless` stages it.
    run_compat(root, &["--bless", "--compat-cargo-test-argv", &baseline]);
    let staged = root.join("target/lihaaf-overlay/target/lihaaf-compat-converted/tests/ui");
    for form in forms {
        let lihaaf = fs::read_to_string(staged.join(format!("{form}.stderr"))).unwrap();
        assert!(lihaaf.contains(&format!("--> $DIR/{form}.rs:")), "{lihaaf}");
        let recorded = match form {
            "relative" => lihaaf.replace("$DIR/", "tests/ui/"),
            "dir_relative" => lihaaf.replace("$DIR/", "$DIR/tests/ui/"),
            _ => lihaaf,
        };
        write(root, &format!("tests/ui/{form}.stderr"), &recorded);
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "trybuild snapshots"]);

    let envelope = run_compat(root, &["--compat-cargo-test-argv", &baseline]);
    assert_eq!(
        outcomes(&envelope),
        owned(&[
            ("tests/ui/dir.rs", "pass", "OK", "match"),
            ("tests/ui/dir_relative.rs", "pass", "OK", "match"),
            ("tests/ui/relative.rs", "pass", "OK", "match"),
        ]),
        "{envelope}"
    );
    assert_eq!(envelope["results"]["lihaaf"]["exit_code"], 0);
    assert_eq!(envelope["errors"], serde_json::json!([]), "{envelope}");
    assert!(
        fs::read_to_string(root.join("tests/ui/relative.stderr"))
            .unwrap()
            .contains("--> tests/ui/relative.rs:"),
        "the checkout's snapshot is never rewritten"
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

    let baseline = two_checks_baseline();
    let envelope = run_compat(
        root,
        &[
            "--compat-filter",
            "tests/b/",
            "--compat-cargo-test-argv",
            &baseline,
        ],
    );
    assert_eq!(
        outcomes(&envelope),
        owned(&[
            ("tests/a/check.rs", "pass", "not_run", "excluded"),
            ("tests/b/check.rs", "fail", "SNAPSHOT_DIFF", "match"),
        ]),
        "{envelope}"
    );
    // SNAPSHOT_DIFF: exit 1; the excluded fixture accounts for the totals.
    assert_eq!(envelope["results"]["lihaaf"]["exit_code"], 1);
    assert_eq!(envelope["errors"], serde_json::json!([]), "{envelope}");
    assert_eq!(
        envelope["excluded_fixtures"],
        serde_json::json!([{
            "fixture": "tests/a/check.rs",
            "reason": "not selected by --compat-filter"
        }])
    );
}
