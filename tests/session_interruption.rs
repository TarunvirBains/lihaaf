//! A session-level failure while fixtures run keeps the verdicts already
//! reached: `lihaaf::run` returns `Error::Interrupted` carrying the
//! outcome and a report of the finished suites, including snapshots they
//! blessed, and accounts for every selected fixture without a verdict —
//! the one whose environment failed, the ones that never started (also in
//! a later suite) — exactly once.
//!
//! The broken environment is simulated with a `rustc` wrapper placed
//! first on `PATH` that fails every fixture compile of the second suite
//! with an E0463 for the dylib crate and runs the real compiler for
//! everything else. With `RUSTC` unset, `lihaaf::run` runs `rustc` from
//! the process `PATH` and hands the same program to Cargo, so the wrapper
//! sees the dylib build and every fixture. This test sets the process
//! environment; it is the only test in this binary, so no other test can
//! observe it. Like the other end-to-end tests it runs only when
//! `LIHAAF_RUN_CARGO_BUILD_TESTS` is set.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn dispatch_failure_returns_the_report_of_finished_suites() {
    if std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_none() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        r#"[package]
name = "consumer"
version = "0.0.0"
edition = "2021"

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["fixtures/compile_fail"]

[[package.metadata.lihaaf.suite]]
name = "second"
fixture_dirs = ["fixtures/second/compile_pass"]

[[package.metadata.lihaaf.suite]]
name = "third"
fixture_dirs = ["fixtures/third/compile_pass"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_fail/mismatch.rs",
        "fn main() { let _: u8 = consumer::Marker; }",
    );
    write(
        root,
        "fixtures/second/compile_pass/uses_consumer.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    // Dispatched after the failing fixture with `-j 1`: it never starts.
    write(
        root,
        "fixtures/second/compile_pass/z_after.rs",
        "fn main() {}",
    );
    write(root, "fixtures/third/compile_pass/later.rs", "fn main() {}");

    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let real_rustc =
        PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin/rustc");
    let bin = root.join("fake-bin");
    write(
        root,
        "fake-bin/e0463.json",
        concat!(
            r#"{"$message_type":"diagnostic","message":"can't find crate for `consumer`","#,
            r#""code":{"code":"E0463","explanation":null},"level":"error","spans":[],"#,
            r#""children":[],"rendered":"error[E0463]: can't find crate for `consumer`\n"}"#,
            "\n",
        ),
    );
    write(
        root,
        "fake-bin/rustc",
        "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 */fixtures/second/*) cat \"$LIHAAF_TEST_DIR/fake-bin/e0463.json\" >&2; exit 1 ;;\n\
               esac\n\
             done\n\
             exec \"$LIHAAF_TEST_REAL_RUSTC\" \"$@\"\n",
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    // SAFETY: this binary holds exactly one test, which runs on one
    // thread; no other thread reads or writes the environment while these
    // variables change.
    unsafe {
        std::env::set_var("PATH", &path);
        // Neither may name a compiler, or lihaaf would run it instead of
        // the wrapper on `PATH`.
        std::env::remove_var("RUSTC");
        std::env::remove_var("CARGO_BUILD_RUSTC");
        std::env::set_var("CARGO_TARGET_DIR", root.join("target"));
        std::env::set_var("CARGO_NET_OFFLINE", "true");
        // The wrapper's payload and the real compiler, passed to it
        // through the environment rather than written into the script.
        std::env::set_var("LIHAAF_TEST_DIR", root);
        std::env::set_var("LIHAAF_TEST_REAL_RUSTC", &real_rustc);
    }

    let cli = lihaaf::cli::parse_from(vec![
        "cargo-lihaaf".to_string(),
        "--manifest-path".to_string(),
        root.join("Cargo.toml").to_string_lossy().into_owned(),
        "--bless".to_string(),
        "-j".to_string(),
        "1".to_string(),
        "--quiet".to_string(),
    ])
    .unwrap();
    let error = lihaaf::run(cli).expect_err("the second suite cannot load its crates");
    assert_eq!(error.exit_code(), lihaaf::ExitCode::CrateLoadFailed);
    let lihaaf::Error::Interrupted {
        outcome, report, ..
    } = error
    else {
        panic!("expected Error::Interrupted, got {error:?}");
    };
    assert!(
        matches!(&outcome, lihaaf::Outcome::CrateLoadFailed { suite, .. } if suite == "second"),
        "{outcome:?}"
    );
    assert_eq!(report.suites_run, ["default"]);
    assert_eq!(report.results.len(), 1, "{:?}", report.results);
    assert!(
        matches!(report.results[0].verdict, lihaaf::Verdict::Blessed { .. }),
        "{:?}",
        report.results[0]
    );
    // The first suite's snapshot really was written before the failure.
    let snapshot = fs::read_to_string(root.join("fixtures/compile_fail/mismatch.stderr")).unwrap();
    assert!(snapshot.contains("error[E0308]"), "{snapshot}");

    // Every other selected fixture is accounted for, once, with its reason.
    let unfinished: Vec<(&str, &str, &lihaaf::verdict::Unfinished)> = report
        .unfinished
        .iter()
        .map(|fixture| {
            (
                fixture.suite.as_str(),
                fixture.relative_path.as_str(),
                &fixture.reason,
            )
        })
        .collect();
    assert_eq!(unfinished.len(), 3, "{unfinished:?}");
    assert!(
        matches!(
            unfinished[0],
            (
                "second",
                "fixtures/second/compile_pass/uses_consumer.rs",
                lihaaf::verdict::Unfinished::EnvironmentFailure { .. }
            )
        ),
        "{unfinished:?}"
    );
    assert!(
        matches!(
            unfinished[1],
            (
                "second",
                "fixtures/second/compile_pass/z_after.rs",
                lihaaf::verdict::Unfinished::NotStarted
            )
        ),
        "{unfinished:?}"
    );
    assert!(
        matches!(
            unfinished[2],
            (
                "third",
                "fixtures/third/compile_pass/later.rs",
                lihaaf::verdict::Unfinished::NotStarted
            )
        ),
        "{unfinished:?}"
    );
}
