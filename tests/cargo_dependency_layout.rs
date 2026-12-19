//! Exercise both Cargo build paths against real, relocated library
//! artifacts, and the session's handling of dependency resolution
//! failures.
//!
//! Every test here runs real `cargo` builds of a tiny temp project, so
//! they only run when `LIHAAF_RUN_CARGO_BUILD_TESTS` is set (CI sets it).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn cargo_build_tests_enabled() -> bool {
    std::env::var_os("LIHAAF_RUN_CARGO_BUILD_TESTS").is_some()
}

/// Write `contents` to `root/name`, creating parent directories.
fn write(root: &Path, name: &str, contents: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A path-dependency package with one `pub struct Marker;`.
fn write_marker_package(root: &Path, dir: &str, package: &str) {
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = '{package}'\nversion = '0.0.0'\nedition = '2021'\n"),
    );
    write(root, &format!("{dir}/src/lib.rs"), "pub struct Marker;");
}

/// Run `cargo lihaaf <args>` in `root` with a private target dir and a
/// relocated build dir, offline.
fn run_lihaaf(root: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cargo-lihaaf"));
    cmd.current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", root.join("build cache"))
        .env("CARGO_NET_OFFLINE", "true")
        .arg("lihaaf")
        .args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

#[test]
fn ordinary_and_staged_suites_resolve_dependencies_outside_the_target_directory() {
    if !cargo_build_tests_enabled() {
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

[dependencies]
leaf = { path = "leaf" }

[dev-dependencies]
fixture-helper = { path = "helper" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer"]
fixture_dirs = ["ordinary"]

[[package.metadata.lihaaf.suite]]
name = "staged"
build_targets = ["tests"]
dev_deps = ["fixture-helper"]
fixture_dirs = ["staged"]
"#,
    );
    write(root, "src/lib.rs", "pub use leaf::Marker;");
    write_marker_package(root, "leaf", "leaf");
    write_marker_package(root, "helper", "fixture-helper");
    write(
        root,
        "ordinary/link.rs",
        "fn main() { let _ = consumer::Marker; }",
    );
    write(
        root,
        "staged/link.rs",
        "fn main() { let _ = (consumer::Marker, fixture_helper::Marker); }",
    );

    // The second run exercises cached compiler-artifact messages.
    for _ in 0..2 {
        let output = run_lihaaf(root, &[], &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(stderr.contains("2 ok, 0 failed"), "{stderr}");
    }
}

/// A crate used by both the dylib and one of its proc macros is built
/// twice by Cargo: once for the dylib and once, with the
/// `build-override` profile, for the proc macro. A fixture that names
/// the crate in `dev_deps` must receive the dylib's copy — with the other
/// copy, `leaf::Marker` and the dylib's re-export are different types.
#[test]
fn dev_dep_resolves_to_the_copy_the_dylib_links() {
    if !cargo_build_tests_enabled() {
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

[dependencies]
leaf = { path = "leaf" }
consumer-macros = { path = "macros" }

[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros"]
dev_deps = ["leaf"]
fixture_dirs = ["fixtures/compile_pass"]
"#,
    );
    write(
        root,
        "src/lib.rs",
        "pub use consumer_macros::passthrough;\npub use leaf::Marker;\n",
    );
    write_marker_package(root, "leaf", "leaf");
    write(
        root,
        "macros/Cargo.toml",
        r#"[package]
name = "consumer-macros"
version = "0.0.0"
edition = "2021"

[lib]
proc-macro = true

[dependencies]
leaf = { path = "../leaf" }
"#,
    );
    write(
        root,
        "macros/src/lib.rs",
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn passthrough(input: TokenStream) -> TokenStream {\n\
             let _ = leaf::Marker;\n\
             input\n\
         }\n",
    );
    write(
        root,
        "fixtures/compile_pass/same_leaf.rs",
        "fn main() {\n\
             let marker: consumer::Marker = leaf::Marker;\n\
             let _ = consumer_macros::passthrough!(marker);\n\
         }\n",
    );

    let output = run_lihaaf(root, &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("1 ok, 0 failed"), "{stderr}");
    assert!(
        !stderr.contains("lihaaf: warning:"),
        "the profile rule resolves this graph without ambiguity: {stderr}"
    );
}

/// A `dev_deps` entry the build graph does not contain stops the session
/// with CONFIG_INVALID before any fixture runs, instead of handing
/// fixtures a crate-resolution error to compare or bless.
#[test]
fn dev_dep_missing_from_the_graph_is_config_invalid() {
    if !cargo_build_tests_enabled() {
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
dev_deps = ["absent"]
fixture_dirs = ["fixtures/compile_fail"]
"#,
    );
    write(root, "src/lib.rs", "pub struct Marker;");
    write(
        root,
        "fixtures/compile_fail/uses_absent.rs",
        "fn main() { let _ = absent::Thing; }",
    );

    let output = run_lihaaf(root, &["--bless"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    assert!(
        stderr.contains("dev_deps entry \"absent\" matches no library"),
        "{stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/uses_absent.stderr")
            .exists(),
        "no snapshot may be blessed when resolution fails"
    );
}

/// The real rustc of the active toolchain (absolute path).
#[cfg(unix)]
fn real_rustc() -> PathBuf {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let rustc = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim()).join("bin/rustc");
    assert!(rustc.is_file(), "{}", rustc.display());
    rustc
}

/// Install a `rustc` wrapper at `root/fake-bin/rustc` and return the
/// environment that puts it first on `PATH`.
///
/// The wrapper runs `fixture_script` (POSIX shell) for every fixture
/// compile — the only rustc invocations with `--crate-type=bin` — and
/// hands everything else (toolchain capture, freshness checks) to the
/// real rustc. Cargo's own build uses the real rustc through `RUSTC`.
#[cfg(unix)]
fn fake_rustc_env(root: &Path, fixture_script: &str) -> Vec<(&'static str, std::ffi::OsString)> {
    use std::os::unix::fs::PermissionsExt;

    let real = real_rustc();
    let bin = root.join("fake-bin");
    write(
        root,
        "fake-bin/rustc",
        &format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do\n\
               if [ \"$arg\" = \"--crate-type=bin\" ]; then\n\
                 {fixture_script}\n\
               fi\n\
             done\n\
             exec '{real}' \"$@\"\n",
            real = real.display(),
        ),
    );
    fs::set_permissions(bin.join("rustc"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    vec![("PATH", path), ("RUSTC", real.into_os_string())]
}

/// `fake_rustc_env` in the borrowed shape `run_lihaaf` takes.
#[cfg(unix)]
fn env_refs<'a>(
    env: &'a [(&'static str, std::ffi::OsString)],
) -> Vec<(&'static str, &'a std::ffi::OsStr)> {
    env.iter().map(|(k, v)| (*k, v.as_os_str())).collect()
}

/// A single-crate consumer whose default suite holds the compile_fail
/// fixtures named in `fixtures` (each `fn main() { let _ = consumer::Marker; }`).
#[cfg(unix)]
fn write_single_crate_consumer(root: &Path, fixtures: &[&str]) {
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
    for name in fixtures {
        write(
            root,
            &format!("fixtures/compile_fail/{name}.rs"),
            "fn main() { let _ = consumer::Marker; }",
        );
    }
}

/// When rustc cannot load a crate lihaaf supplies, the session stops
/// with CRATE_LOAD_FAILED (exit 68) — in check mode even when the
/// committed snapshot recorded that very failure, and in bless mode
/// without touching any snapshot.
///
/// The broken environment is simulated by a `rustc` wrapper that answers
/// every fixture compile with an E0463 for the dylib crate.
#[cfg(unix)]
#[test]
fn crate_load_failures_stop_the_session_and_are_never_blessed() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["a_recorded", "b_unrecorded"]);
    let recorded = "error[E0463]: can't find crate for `consumer`\n";
    write(root, "fixtures/compile_fail/a_recorded.stderr", recorded);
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
    let env = fake_rustc_env(
        root,
        &format!(
            "cat '{}' >&2; exit 1",
            root.join("fake-bin/e0463.json").display()
        ),
    );

    for args in [&["-j", "1"][..], &["-j", "1", "--bless"][..]] {
        let output = run_lihaaf(root, args, &env_refs(&env));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(68), "{args:?}: {stderr}");
        assert!(stderr.contains("CRATE_LOAD_FAILED"), "{stderr}");
        assert!(
            stderr.contains("rustc could not find a crate lihaaf supplies"),
            "{stderr}"
        );
        assert!(
            stderr.contains("fixture fixtures/compile_fail/a_recorded.rs"),
            "{stderr}"
        );
        assert!(!stderr.contains("BLESSED"), "{stderr}");
        assert_eq!(
            fs::read_to_string(root.join("fixtures/compile_fail/a_recorded.stderr")).unwrap(),
            recorded
        );
        assert!(
            !root
                .join("fixtures/compile_fail/b_unrecorded.stderr")
                .exists()
        );
    }
}

/// A rustc run that fails without reporting any error diagnostic (here:
/// plain text about an unreadable argument, as rustc prints before its
/// JSON emitter is up) is an environment failure: exit 68, nothing
/// blessed, instead of a snapshot holding rustc's complaint.
#[cfg(unix)]
#[test]
fn rustc_failing_without_a_diagnostic_stops_the_session() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["unrecorded"]);
    let env = fake_rustc_env(
        root,
        "echo 'error: Failed to load argument file: IO Error: missing' >&2; exit 1",
    );

    let output = run_lihaaf(root, &["-j", "1", "--bless"], &env_refs(&env));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(68), "{stderr}");
    assert!(
        stderr.contains("rustc failed without reporting a compiler diagnostic"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Failed to load argument file"),
        "rustc's own output is shown: {stderr}"
    );
    assert!(
        !root
            .join("fixtures/compile_fail/unrecorded.stderr")
            .exists(),
        "{stderr}"
    );
}

/// `--bless` records the output of the rustc run that was classified and
/// never runs rustc a second time. The wrapper numbers its fixture runs,
/// so a second run would show up both in the snapshot and in the count.
#[cfg(unix)]
#[test]
fn bless_records_the_classified_run_without_rerunning_rustc() {
    if !cargo_build_tests_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_single_crate_consumer(root, &["drifted"]);
    write(
        root,
        "fixtures/compile_fail/drifted.stderr",
        "error: stale\n",
    );
    let counter = root.join("fake-bin/runs");
    let env = fake_rustc_env(
        root,
        &format!(
            "n=$(cat '{counter}' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{counter}'; \
             printf '{{\"$message_type\":\"diagnostic\",\"message\":\"run %s\",\"code\":null,\
             \"level\":\"error\",\"spans\":[],\"children\":[],\"rendered\":\"error: run %s\\\\n\"}}\\n' \
             $n $n >&2; exit 1",
            counter = counter.display(),
        ),
    );

    let output = run_lihaaf(root, &["-j", "1", "--bless"], &env_refs(&env));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("BLESSED"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("fixtures/compile_fail/drifted.stderr")).unwrap(),
        "error: run 1\n"
    );
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "1");
}
