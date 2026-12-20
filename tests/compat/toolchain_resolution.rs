//! Compat mode's active-toolchain capture (§3.4 of
//! `docs/compatibility-plan.md`) — integration tests for its entry point.
//!
//! Each test in this file reaches `lihaaf::compat_capture_active_toolchain`
//! (and the `_with_program` variant) through the `#[doc(hidden)]`
//! re-exports declared in `src/lib.rs`. The re-exports exist exclusively
//! for this test crate (and for the compat driver). The
//! supported entry to compat mode is `cargo lihaaf --compat`, not the
//! Rust API.
//!
//! ## Test choices
//!
//! - **`captures_active_toolchain_when_rustup_present`** calls the
//!   public entry with the integration-test crate root and asserts on
//!   the SHAPE of the returned identifier (lowercase ASCII, no
//!   whitespace, non-empty) rather than a fixed string. CI runners may
//!   have different `rustup default` values; a shape assertion bites if
//!   the parser regresses (e.g. forgets to trim the `(default)` suffix)
//!   without coupling the test to a specific toolchain pin. Gated with
//!   a runtime `rustup --version` probe; the test exits cleanly when
//!   rustup is absent.
//!
//! - **`falls_back_to_rustc_release_when_rustup_absent`** invokes the
//!   `_with_program` variant with an absolute path to a binary that
//!   does not exist. This exercises the spawn-error branch of the
//!   fallback without mutating `PATH` (a process-global mutation
//!   would race with parallel tests). Asserts the returned string is
//!   a rustc release line (starts with `"rustc "`).
//!
//! - **`respects_compat_root_param`** writes a `rust-toolchain.toml` to
//!   a tempdir, passes that path as the `compat_root` parameter to the
//!   public entry, and asserts the returned identifier reflects the pin.
//!   The fix in this commit moved `rustup show active-toolchain`'s cwd
//!   from "the test runner's cwd" to "the explicit `compat_root`
//!   parameter"; without this test bites, a regression that re-introduced
//!   the cwd-based resolution would silently re-record the wrong
//!   toolchain. The test no longer mutates process cwd, so no
//!   serialization mutex is needed. The pin uses `stable` so the test
//!   does not depend on `rustup` having `nightly` installed.
//!
//! - **`captures_name_the_compiler_the_compat_root_selects`** pins a
//!   second installed toolchain in a compat root's `rust-toolchain.toml`
//!   and runs both captures from another directory, in a child process
//!   (this test binary again, through `capture_probe`) without the
//!   `RUSTUP_TOOLCHAIN` that `cargo test`'s rustup proxy sets — that
//!   variable chooses the toolchain whatever the compat root says, so in
//!   this process both captures would report it. Both must name the
//!   pinned compiler: the recorded toolchain, and the fallback release
//!   line, which used to identify the compiler in the directory
//!   `cargo lihaaf` started in. Skips without rustup or a second
//!   toolchain.
//!
//! ## Why no PATH mutation
//!
//! Mutating `PATH` (or any environment variable) inside a test is
//! process-wide and races with other tests in the same binary. The
//! `_with_program` indirection in `src/compat/rustup.rs` lets the
//! fallback test exercise the spawn-error path through a localized
//! argument override, not a global state change.

use std::path::PathBuf;
use std::process::Command;

use lihaaf::{compat_capture_active_toolchain, compat_capture_with_program};

/// True if `rustup --version` returns a successful exit. Used to gate
/// the rustup-dependent tests so CI runners without rustup still get a
/// clean pass on the rest of the file.
fn rustup_available() -> bool {
    Command::new("rustup")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn captures_active_toolchain_when_rustup_present() {
    if !rustup_available() {
        eprintln!("rustup not available; skipping");
        return;
    }
    // Use the test crate's own checkout root as the compat_root —
    // every contributor / CI machine has rustup configured here, so
    // the call resolves the same active toolchain it would for the
    // unit-test runner itself.
    let compat_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let captured = compat_capture_active_toolchain(&compat_root)
        .expect("rustup is on PATH and rustc is on PATH; capture must succeed");
    assert!(
        !captured.is_empty(),
        "rustup-present capture must return a non-empty identifier"
    );
    assert!(
        !captured.contains(char::is_whitespace),
        "first-space trim must drop the `(default)` suffix; got {captured:?}"
    );
    assert!(
        !captured.contains("(default)"),
        "first-space trim must drop the `(default)` suffix; got {captured:?}"
    );
    // The trim head is the rustup toolchain identifier, which rustup
    // always renders in lowercase (`stable`, `nightly`, `1.95.0`, with
    // a `-<host-triple>` suffix). An uppercase byte would indicate the
    // parser picked up a different line than expected.
    assert!(
        captured.bytes().all(|b| !b.is_ascii_uppercase()),
        "rustup identifiers are lowercase; got {captured:?}"
    );
}

#[test]
fn falls_back_to_rustc_release_when_rustup_absent() {
    // Use an absolute path that cannot exist so the spawn fails with
    // ENOENT (Unix) / file-not-found (Windows). This drives the spawn
    // error branch of the fallback without mutating `PATH`.
    #[cfg(unix)]
    let missing = "/lihaaf-phase9-rustup-does-not-exist";
    #[cfg(windows)]
    let missing = r"C:\lihaaf-phase9-rustup-does-not-exist.exe";

    let compat_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let captured = compat_capture_with_program(missing, &compat_root)
        .expect("rustc is on PATH; fallback to rustc release line must succeed");
    assert!(
        captured.starts_with("rustc "),
        "fallback must return the rustc release line (starts with `rustc `); got {captured:?}"
    );
    // The release line embeds a version triple like `1.95.0`; assert
    // a digit appears so a future regression that captured only the
    // word `rustc` bites here.
    assert!(
        captured.bytes().any(|b| b.is_ascii_digit()),
        "rustc release line must contain a version digit; got {captured:?}"
    );
}

#[test]
fn respects_compat_root_param() {
    if !rustup_available() {
        eprintln!("rustup not available; skipping");
        return;
    }
    // The pin uses `stable` because every rustup install on a contributor
    // or CI machine has the default toolchain ready. Pinning `nightly`
    // would skip on machines without nightly installed; pinning a fixed
    // version like `1.95.0` would break when the runner image rolls.
    let pin = "stable";

    let temp = tempfile::tempdir().expect("tempdir for rust-toolchain.toml pin");
    let manifest = temp.path().join("rust-toolchain.toml");
    std::fs::write(&manifest, format!("[toolchain]\nchannel = \"{pin}\"\n"))
        .expect("write rust-toolchain.toml");

    // Pass the tempdir as the compat_root parameter — no cwd mutation
    // required. The fix in this commit moved the rustup-resolution cwd
    // from the test runner's cwd to this explicit parameter; if a
    // regression drops the `current_dir(compat_root)` call on the
    // subprocess, the capture would record the test runner's pinned
    // toolchain instead of `stable` (the test runner pins lihaaf's own
    // toolchain, typically a fixed version like `1.95.0`).
    let captured = compat_capture_active_toolchain(temp.path())
        .expect("rustup capture under pinned compat_root must succeed");
    assert!(
        captured.starts_with(pin),
        "captured toolchain {captured:?} must start with the pinned channel {pin:?}; the \
         compat_root-based resolution did not take effect"
    );
    // `temp` is dropped here — TempDir's Drop cleans the directory.
    drop(temp);
}

/// A path that names no program, so the capture takes its fallback.
#[cfg(unix)]
const NO_RUSTUP: &str = "/lihaaf-rustup-does-not-exist";
#[cfg(windows)]
const NO_RUSTUP: &str = r"C:\lihaaf-rustup-does-not-exist.exe";

/// The capture named by `LIHAAF_CAPTURE_PROBE` (`rustup` or `fallback`),
/// run for the compat root `LIHAAF_CAPTURE_ROOT` and printed; a no-op
/// unless both are set. The tests below run this test binary again with
/// them set and without the toolchain variables `cargo test`'s rustup
/// proxy put in this process's environment (`RUSTUP_TOOLCHAIN` would
/// choose the toolchain whatever the compat root says).
#[test]
fn capture_probe() {
    let (Some(kind), Some(root)) = (
        std::env::var_os("LIHAAF_CAPTURE_PROBE"),
        std::env::var_os("LIHAAF_CAPTURE_ROOT"),
    ) else {
        return;
    };
    let root = PathBuf::from(root);
    let captured = match kind.to_str() {
        Some("rustup") => compat_capture_active_toolchain(&root),
        Some("fallback") => compat_capture_with_program(NO_RUSTUP, &root),
        other => panic!("unknown LIHAAF_CAPTURE_PROBE {other:?}"),
    }
    .expect("capture");
    println!("LIHAAF_CAPTURED={captured}");
}

/// Run [`capture_probe`] for `kind` and `root` in a child started in
/// `cwd`, with no toolchain chosen by the environment.
fn capture_in_child(kind: &str, root: &std::path::Path, cwd: &std::path::Path) -> String {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .current_dir(cwd)
        .args([
            "capture_probe",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LIHAAF_CAPTURE_PROBE", kind)
        .env("LIHAAF_CAPTURE_ROOT", root);
    for variable in ["RUSTUP_TOOLCHAIN", "RUSTUP_TOOLCHAIN_SOURCE", "RUSTC"] {
        command.env_remove(variable);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
        .lines()
        // libtest prints `test capture_probe ... ` before the probe's own
        // output, on the same line.
        .find_map(|line| line.split_once("LIHAAF_CAPTURED=").map(|(_, value)| value))
        .unwrap_or_else(|| panic!("the probe printed no capture: {stdout}"))
        .to_string()
}

/// An installed versioned toolchain whose compiler is not the one a
/// directory without a toolchain file (`neutral`) resolves to, with its
/// release line; `None` without rustup or such a toolchain.
fn other_toolchain(neutral: &std::path::Path) -> Option<(String, String)> {
    let version_line = |command: &mut Command| -> Option<String> {
        let output = command
            .current_dir(neutral)
            .env_remove("RUSTUP_TOOLCHAIN")
            .env_remove("RUSTUP_TOOLCHAIN_SOURCE")
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let default = version_line(Command::new("rustc").arg("--version"))?;
    let listed = Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|name| name.split('-').next())
        .find_map(|version| {
            let line =
                version_line(Command::new("rustup").args(["run", version, "rustc", "--version"]))?;
            (line != default).then(|| (version.to_string(), line))
        })
}

/// Both captures name the compiler the compat root's
/// `rust-toolchain.toml` selects, whatever directory the capture starts
/// in: the inner session runs every compiler in the compat root, so that
/// is the toolchain it uses. The fallback (no rustup program) used to
/// identify the compiler in the directory `cargo lihaaf` started in.
#[test]
fn captures_name_the_compiler_the_compat_root_selects() {
    if !rustup_available() {
        eprintln!("rustup not available; skipping");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let neutral = temp.path().join("elsewhere");
    let root = temp.path().join("crate");
    std::fs::create_dir_all(&neutral).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let Some((version, release_line)) = other_toolchain(&neutral) else {
        eprintln!("no second installed toolchain; skipping");
        return;
    };
    std::fs::write(
        root.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{version}\"\n"),
    )
    .unwrap();

    let fallback = capture_in_child("fallback", &root, &neutral);
    assert_eq!(fallback, release_line, "pinned {version}");
    let recorded = capture_in_child("rustup", &root, &neutral);
    assert!(
        recorded.starts_with(&format!("{version}-")),
        "pinned {version}, recorded {recorded:?}"
    );
}
