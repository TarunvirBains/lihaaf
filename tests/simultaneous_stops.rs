//! Two reasons to stop met in one dispatch: one fixture's run shows a
//! broken environment (`CRATE_LOAD_FAILED`, 68) while a freshness check
//! beside it finds the managed dylib changed (a drift, 67). The session
//! exits with the more severe 68, names the failing fixture, prints the
//! drift after it instead of dropping it, and accounts for every fixture
//! without a verdict.
//!
//! A `rustc` wrapper placed first on `PATH` runs the real compiler for
//! Cargo's dylib build and scripts the two fixtures that run: `a_env`
//! starts, waits until `b_touch` has moved the managed dylib's mtime
//! backward, gives the other worker time to find the drift before the next
//! fixture, and then reports an E0463 for the dylib crate. With two
//! workers, the drift is found while `a_env` still runs. The wrapper and
//! the environment are given to the `cargo-lihaaf` child process only.
//! Like the other end-to-end tests it runs only when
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
fn an_environment_failure_beside_a_drift_exits_crate_load_failed_and_reports_both() {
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
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    for stem in ["a_env", "b_touch", "c_later", "d_later"] {
        write(
            root,
            &format!("fixtures/compile_fail/{stem}.rs"),
            "fn main() { let _: u8 = consumer::Marker; }",
        );
    }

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
        "fake-bin/genuine.json",
        concat!(
            r#"{"$message_type":"diagnostic","message":"mismatched types","#,
            r#""code":{"code":"E0308","explanation":null},"level":"error","spans":[{}],"#,
            r#""children":[],"rendered":"error[E0308]: mismatched types\n"}"#,
            "\n",
        ),
    );
    // Each wait gives up after a minute, so a broken ordering fails the
    // test instead of hanging it.
    let wait_for = |marker: &str| {
        format!(
            "i=0; while [ ! -e \"$LIHAAF_TEST_DIR/{marker}\" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done",
        )
    };
    write(
        root,
        "fake-bin/rustc",
        &format!(
            "#!/bin/sh\n\
             dylib=\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 --extern=consumer=*) dylib=\"${{arg#--extern=consumer=}}\" ;;\n\
               esac\n\
             done\n\
             for arg in \"$@\"; do\n\
               case \"$arg\" in\n\
                 */fixtures/compile_fail/a_env.rs)\n\
                   : > \"$LIHAAF_TEST_DIR/a_started\"\n\
                   {wait_touched}\n\
                   sleep 3\n\
                   cat \"$LIHAAF_TEST_DIR/fake-bin/e0463.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/b_touch.rs)\n\
                   {wait_started}\n\
                   touch -t 200001010000 \"$dylib\"\n\
                   : > \"$LIHAAF_TEST_DIR/touched\"\n\
                   cat \"$LIHAAF_TEST_DIR/fake-bin/genuine.json\" >&2; exit 1 ;;\n\
                 */fixtures/compile_fail/*) echo \"unexpected run: $arg\" >&2; exit 1 ;;\n\
               esac\n\
             done\n\
             exec \"$LIHAAF_TEST_REAL_RUSTC\" \"$@\"\n",
            wait_touched = wait_for("touched"),
            wait_started = wait_for("a_started"),
        ),
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"))
        .current_dir(root)
        .env("PATH", &path)
        // Neither may name a compiler, or lihaaf would run it instead of
        // the wrapper on `PATH`.
        .env_remove("RUSTC")
        .env_remove("CARGO_BUILD_RUSTC")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_NET_OFFLINE", "true")
        // The wrapper's files and the real compiler, passed to it through
        // the environment rather than written into the script.
        .env("LIHAAF_TEST_DIR", root)
        .env("LIHAAF_TEST_REAL_RUSTC", &real_rustc)
        .args(["lihaaf", "-j", "2"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(68), "{stderr}");
    let outcome = stderr
        .find("CRATE_LOAD_FAILED")
        .unwrap_or_else(|| panic!("no CRATE_LOAD_FAILED outcome in:\n{stderr}"));
    assert!(
        stderr[outcome..].contains("fixtures/compile_fail/a_env.rs"),
        "the outcome names the failing fixture:\n{stderr}"
    );
    let concurrent = stderr
        .find(
            "lihaaf: at the same time, dispatch found this as well (the exit code follows the \
             failure above):",
        )
        .unwrap_or_else(|| panic!("the concurrent drift is not printed:\n{stderr}"));
    assert!(
        concurrent > outcome,
        "the drift follows the outcome:\n{stderr}"
    );
    assert!(
        stderr[concurrent..].contains("freshness invariant `dylib_mtime` drifted mid-session"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "1 fixture verdict recorded and 0 snapshots blessed before the failure; 3 fixtures \
             without a verdict: 2 not started, 1 environment failure."
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("unexpected run"), "{stderr}");
    assert!(!root.join("fixtures/compile_fail/a_env.stderr").exists());
}
