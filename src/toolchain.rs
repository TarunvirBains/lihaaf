//! Toolchain capture (stage 2 of a session, spec §4.1).
//!
//! `rustc --version --verbose` produces a multi-line text block, parsed
//! into a [`Toolchain`] struct; the parsed scalars
//! `(release_line, host, commit_hash, sysroot)` form the drift-detection
//! key (spec §4.6). Any single dimension changing trips the hard-fail.
//!
//! ## Sample output
//!
//! ```text
//! rustc 1.95.0 (59807616e 2026-04-14)
//! binary: rustc
//! commit-hash: 59807616e2031c7c44a76b1b0c1bbd0fed9a07cf
//! commit-date: 2026-04-14
//! host: x86_64-unknown-linux-gnu
//! release: 1.95.0
//! LLVM version: 22.1.2
//! ```
//!
//! The release line is the first line; the rest are `key: value` pairs.
//! Missing or reordered keys are tolerated — only `release` and `host` are
//! load-bearing for parser success. `commit-hash` is optional (custom
//! rustc builds omit it). `LLVM version:` is intentionally NOT captured
//! into the drift key — LLVM is fingerprinted into rustc's commit-hash,
//! so an LLVM swap implies a commit-hash swap on any stable-channel
//! rustc; see `matches` for the documented caveat.
//!
//! ## One compiler for the build and the fixtures
//!
//! Cargo picks its compiler from `RUSTC`, then `build.rustc` (which the
//! `CARGO_BUILD_RUSTC` variable sets), then `rustc` on `PATH`. lihaaf
//! compiles fixtures itself, so it reads the same two variables, falls
//! back to `rustc` on `PATH`, and passes its choice to every Cargo run it
//! starts as `RUSTC`: the suite build, `cargo metadata`, toolchain capture,
//! and every fixture use one compiler. That overrides a `build.rustc` set
//! in a Cargo configuration file — set `RUSTC` instead; a session where
//! plain `cargo` would resolve a different compiler says so (see
//! [`crate::cargo_probe::CargoCompiler::warning`]). Cargo itself is the `CARGO` variable, which Cargo sets when it
//! runs `cargo lihaaf`, or `cargo` on `PATH`; so `cargo +1.95.0 lihaaf`
//! and a Cargo binary run by path both drive the session with that Cargo.
//!
//! Cargo still applies `RUSTC_WRAPPER` / `RUSTC_WORKSPACE_WRAPPER` (and
//! their `build.*` settings) to the suite build. lihaaf runs toolchain
//! capture and fixtures with the compiler itself, never through a
//! wrapper: a caching wrapper gains nothing on one-off fixture compiles,
//! and a wrapper that changed the compiler's output would change
//! snapshots.
//!
//! Cargo ignores a `RUSTC` that is not valid Unicode (and cannot read a
//! `CARGO_BUILD_RUSTC` that is not), so the build would use another
//! compiler than the fixtures: lihaaf rejects such a value instead.
//!
//! ## One directory for every run
//!
//! A [`Toolchain`] also records the directory a session runs in
//! ([`Toolchain::cwd`]): for a normal session, the root of the workspace
//! Cargo reports for the configuration package, whatever directory lihaaf
//! was started in; for compat mode's inner session, the compat root.
//! Cargo finds its configuration files from the directory it starts in —
//! the compiler flags it resolves, its `build.target-dir` — a rustup
//! proxy finds the toolchain to run from it (`rust-toolchain.toml`), and a
//! fixture's rustc opens the sources of the crates it links (which Cargo
//! records relative to the workspace root) from it, to quote them in
//! diagnostics. Every Cargo and compiler run of a session is built by
//! [`Toolchain::cargo_command`] or [`rustc_command_in`] and starts there:
//! toolchain capture, the probe of Cargo's flags, `cargo metadata`, the
//! suite builds, the drift checks, and every fixture. So a session's
//! verdicts and snapshot bytes are the same from any starting directory.
//!
//! ## Why parse, not just stash the raw output
//!
//! The drift check compares each of the four key scalars
//! independently, not the full raw block. Parsing once at startup and
//! re-running rustc per dispatch lets `matches` compare four `String`
//! / `PathBuf` equalities rather than normalizing whole multi-line
//! blocks every dispatch. The release line stays in the key (it's the
//! canonical user-visible identifier), but it is no longer the sole
//! comparator — `host`, `commit_hash`, and `sysroot` close the
//! same-release-line / different-toolchain gap that a release-only key
//! left open.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{ConfigDiagnostic, Error};

/// Parsed `rustc --version --verbose` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// First line verbatim (`rustc 1.95.0 (...)`). The drift-detection
    /// key — the drift check compares this line.
    pub release_line: String,
    /// `release: 1.95.0` parsed value.
    pub release: String,
    /// `host: x86_64-unknown-linux-gnu`. Used by the dylib path lookup.
    pub host: String,
    /// `commit-hash: <40-hex>` if present; empty string when absent
    /// (e.g., custom rustc builds).
    pub commit_hash: String,
    /// Sysroot from `rustc --print sysroot`. Captured separately because
    /// `--version --verbose` does not include it.
    pub sysroot: PathBuf,
    /// The compiler program this identity was captured from: `RUSTC`,
    /// else `CARGO_BUILD_RUSTC`, else `rustc` (looked up on `PATH` when
    /// run). Fixtures, re-captures, and Cargo (as `RUSTC`) all use it; see
    /// the module docs. Not part of the drift key.
    pub rustc: OsString,
    /// The Cargo program for suite builds and `cargo metadata`: `CARGO`,
    /// else `cargo`. Not part of the drift key.
    pub cargo: OsString,
    /// The directory every Cargo and compiler run of the session starts in:
    /// the configuration package's workspace root, or compat mode's compat
    /// root (see the module docs). Not part of the drift key.
    pub cwd: PathBuf,
}

impl Toolchain {
    /// A `cargo` command that builds with this toolchain's compiler: it
    /// runs in [`Self::cwd`], and Cargo receives the compiler as `RUSTC`,
    /// so the suite build and the fixtures use one compiler.
    pub(crate) fn cargo_command(&self) -> Command {
        cargo_command_in(&self.cargo, &self.rustc, &self.cwd)
    }

    /// A `cargo` command in [`Self::cwd`] that leaves Cargo to resolve its
    /// own compiler, as a plain `cargo` command there would (see
    /// [`crate::cargo_probe`]).
    pub(crate) fn plain_cargo_command(&self) -> Command {
        let mut cmd = Command::new(&self.cargo);
        cmd.current_dir(&self.cwd);
        cmd
    }
}

/// A command running the Cargo program `cargo` in `cwd` with the compiler
/// `rustc` as `RUSTC`: [`Toolchain::cargo_command`], and the one Cargo run
/// that happens before a session has a toolchain (finding the workspace
/// root, [`crate::declarations::workspace_root`]).
pub(crate) fn cargo_command_in(cargo: &OsStr, rustc: &OsStr, cwd: &Path) -> Command {
    let mut cmd = Command::new(cargo);
    cmd.current_dir(cwd).env("RUSTC", rustc);
    cmd
}

/// A command running the compiler `rustc` in `cwd`: every compiler run of
/// a session (toolchain capture, the drift checks, each fixture) starts in
/// the session's directory ([`Toolchain::cwd`]).
pub(crate) fn rustc_command_in(rustc: &OsStr, cwd: &Path) -> Command {
    let mut cmd = Command::new(rustc);
    cmd.current_dir(cwd);
    cmd
}

#[cfg(test)]
impl Toolchain {
    /// A fixed toolchain for unit tests: a 1.95.0 identity run as `rustc`
    /// and `cargo` from `PATH`, in the test's current directory.
    pub(crate) fn for_tests() -> Self {
        Self {
            release_line: "rustc 1.95.0 (59807616e 2026-04-14)".into(),
            release: "1.95.0".into(),
            host: "x86_64-unknown-linux-gnu".into(),
            commit_hash: "59807616e2031c7c44a76b1b0c1bbd0fed9a07cf".into(),
            sysroot: PathBuf::from("/usr/local/rustup/toolchains/stable-x86_64"),
            rustc: OsString::from("rustc"),
            cargo: OsString::from("cargo"),
            cwd: std::env::current_dir().expect("the test's current directory"),
        }
    }
}

/// The `rustc` and `cargo` programs a session runs, from the environment
/// (see the module docs): `(rustc, cargo)`.
///
/// # Errors
///
/// [`crate::error::Outcome::ConfigInvalid`] when `RUSTC` or
/// `CARGO_BUILD_RUSTC` is set to a value that is not valid Unicode.
pub(crate) fn programs_from_env() -> Result<(OsString, OsString), Error> {
    programs_from_values(
        std::env::var_os("RUSTC").as_deref(),
        std::env::var_os("CARGO_BUILD_RUSTC").as_deref(),
        std::env::var_os("CARGO").as_deref(),
    )
}

/// [`programs_from_env`] for given variable values. An empty value counts
/// as unset.
///
/// Cargo reads `RUSTC` only when it is valid Unicode (it ignores any other
/// value and falls back to `build.rustc`), and reads `CARGO_BUILD_RUSTC`,
/// a configuration value, only as Unicode. lihaaf passes its compiler to
/// Cargo as `RUSTC`, so such a value would leave the suite build on another
/// compiler than the fixtures; it is an error instead. `CARGO` names the
/// program lihaaf runs itself and may be any path.
fn programs_from_values(
    rustc: Option<&OsStr>,
    build_rustc: Option<&OsStr>,
    cargo: Option<&OsStr>,
) -> Result<(OsString, OsString), Error> {
    for (variable, value) in [("RUSTC", rustc), ("CARGO_BUILD_RUSTC", build_rustc)] {
        if let Some(value) = value
            && value.to_str().is_none()
        {
            return Err(ConfigDiagnostic::new(
                format!(
                    "{variable} is set to `{}`, which is not valid Unicode.",
                    Path::new(value).display()
                ),
                "Cargo ignores a compiler path that is not valid Unicode, so the suite build \
                 would use another compiler than the fixtures lihaaf compiles.",
                format!(
                    "set {variable} to the compiler's path in valid Unicode (move or link the \
                     toolchain to such a path), or unset it."
                ),
            )
            .into_error());
        }
    }
    let set = |value: Option<&OsStr>| value.filter(|v| !v.is_empty()).map(OsStr::to_os_string);
    Ok((
        set(rustc)
            .or_else(|| set(build_rustc))
            .unwrap_or_else(|| OsString::from("rustc")),
        set(cargo).unwrap_or_else(|| OsString::from("cargo")),
    ))
}

/// [`capture_in`] the test's current directory.
#[cfg(test)]
pub(crate) fn capture() -> Result<Toolchain, Error> {
    let cwd =
        std::env::current_dir().map_err(|e| Error::io(e, "reading the current directory", None))?;
    capture_in(cwd)
}

/// Capture the toolchain the environment selects (see
/// [`programs_from_env`]) for a session whose Cargo and compiler runs all
/// start in `cwd`: the compiler is identified there, where a rustup proxy
/// picks its toolchain, and `cwd` becomes the toolchain's
/// [`Toolchain::cwd`].
///
/// Invokes `rustc --version --verbose` and `rustc --print sysroot`. Both
/// must succeed; either failure is a [`Error::SubprocessSpawn`] or a
/// `ConfigInvalid` outcome (the user's environment cannot find rustc).
pub(crate) fn capture_in(cwd: PathBuf) -> Result<Toolchain, Error> {
    let (rustc, cargo) = programs_from_env()?;
    capture_with(rustc, cargo, cwd)
}

/// Capture `original`'s compiler again, for the drift checks: the same
/// program in the same directory, whatever the environment says now.
///
/// # Errors
///
/// As [`capture_in`].
pub fn recapture(original: &Toolchain) -> Result<Toolchain, Error> {
    capture_with(
        original.rustc.clone(),
        original.cargo.clone(),
        original.cwd.clone(),
    )
}

/// What `rustc --version --verbose` says about a compiler: the fields
/// two compilers are compared by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustcIdentity {
    /// The first line (`rustc 1.95.0 (59807616e 2026-04-14)`).
    pub(crate) release_line: String,
    /// `release:`.
    pub(crate) release: String,
    /// `host:`.
    pub(crate) host: String,
    /// `commit-hash:`, empty when absent (custom builds).
    pub(crate) commit_hash: String,
}

impl RustcIdentity {
    /// Whether two compilers are the same build: same release, host, and
    /// commit hash, whatever their paths (a rustup proxy and the toolchain
    /// binary it runs are one compiler).
    pub(crate) fn same_compiler(&self, other: &RustcIdentity) -> bool {
        self.release == other.release
            && self.host == other.host
            && self.commit_hash == other.commit_hash
    }
}

/// Run `rustc --version --verbose` for `rustc`, in `cwd` (where a rustup
/// proxy picks the toolchain it runs), and parse it.
///
/// # Errors
///
/// [`Error::SubprocessSpawn`] when it cannot be run, and
/// [`crate::error::Outcome::ConfigInvalid`] when it fails or its output
/// lacks `release:` or `host:`.
pub(crate) fn identify(rustc: &OsStr, cwd: &Path) -> Result<RustcIdentity, Error> {
    let program = Path::new(rustc).display().to_string();
    let version_out = rustc_command_in(rustc, cwd)
        .args(["--version", "--verbose"])
        .output()
        .map_err(|e| Error::SubprocessSpawn {
            program: program.clone(),
            source: e,
        })?;

    if !version_out.status.success() {
        return Err(ConfigDiagnostic::new(
            format!(
                "`{program} --version --verbose` exited {} (stderr: {}).",
                version_out.status,
                String::from_utf8_lossy(&version_out.stderr).trim()
            ),
            "lihaaf needs the active toolchain identity to detect drift.",
            COMPILER_FIX,
        )
        .into_error());
    }

    let text = String::from_utf8_lossy(&version_out.stdout);
    parse_version_verbose(&text).ok_or_else(|| {
        ConfigDiagnostic::new(
            format!(
                "`{program} --version --verbose` did not include `release:` and/or `host:` \
                 lines.\n  output:\n{text}"
            ),
            "lihaaf identifies the compiler by its release and host, to detect drift and to \
             find the standard library fixtures link against.",
            COMPILER_FIX,
        )
        .into_error()
    })
}

/// The fix of every error about a compiler that cannot report what lihaaf
/// needs from it.
const COMPILER_FIX: &str = "point RUSTC (or Cargo's `build.rustc`) at a working rustc, or \
                            install the toolchain the rustup proxy selects in this directory.";

/// Parse `rustc --version --verbose` output; `None` without `release:`
/// or `host:`. The first line is the release line; the rest are
/// `key: value` pairs, in any order.
fn parse_version_verbose(text: &str) -> Option<RustcIdentity> {
    let mut identity = RustcIdentity {
        release_line: String::new(),
        release: String::new(),
        host: String::new(),
        commit_hash: String::new(),
    };
    for (idx, line) in text.lines().enumerate() {
        if idx == 0 {
            identity.release_line = line.trim().to_string();
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().to_string();
            match key.trim() {
                "release" => identity.release = value,
                "host" => identity.host = value,
                "commit-hash" => identity.commit_hash = value,
                _ => {}
            }
        }
    }
    (!identity.release.is_empty() && !identity.host.is_empty()).then_some(identity)
}

/// Capture the identity of the compiler `rustc` run in `cwd`, recording
/// `cargo` as the session's Cargo.
pub(crate) fn capture_with(
    rustc: OsString,
    cargo: OsString,
    cwd: PathBuf,
) -> Result<Toolchain, Error> {
    let program = Path::new(&rustc).display().to_string();
    let RustcIdentity {
        release_line,
        release,
        host,
        commit_hash,
    } = identify(&rustc, &cwd)?;

    let sysroot_out = rustc_command_in(&rustc, &cwd)
        .args(["--print", "sysroot"])
        .output()
        .map_err(|e| Error::SubprocessSpawn {
            program: program.clone(),
            source: e,
        })?;

    if !sysroot_out.status.success() {
        return Err(ConfigDiagnostic::new(
            format!(
                "`{program} --print sysroot` exited {}.\n  stderr: {}",
                sysroot_out.status,
                String::from_utf8_lossy(&sysroot_out.stderr).trim()
            ),
            "fixtures find the standard library through the compiler's sysroot.",
            COMPILER_FIX,
        )
        .into_error());
    }

    let sysroot = printed_path(&sysroot_out.stdout).ok_or_else(|| {
        ConfigDiagnostic::new(
            format!(
                "`{program} --print sysroot` printed no path lihaaf can use: {:?}.",
                String::from_utf8_lossy(&sysroot_out.stdout)
            ),
            "fixtures find the standard library through the compiler's sysroot.",
            COMPILER_FIX,
        )
        .into_error()
    })?;

    Ok(Toolchain {
        release_line,
        release,
        host,
        commit_hash,
        sysroot,
        rustc,
        cargo,
        cwd,
    })
}

/// The path a program printed as its only line, exactly as printed: on
/// Unix every byte of it (a sysroot need not be Unicode), elsewhere its
/// Unicode text. Only the line ending is removed — a path may itself end
/// in whitespace. `None` for empty output, more than one line, or (off
/// Unix) output that is not Unicode.
fn printed_path(stdout: &[u8]) -> Option<PathBuf> {
    let line = stdout.strip_suffix(b"\n").unwrap_or(stdout);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() || line.contains(&b'\n') {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(line)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(line).ok().map(PathBuf::from)
    }
}

/// True if `current` matches `original` on every field of the
/// drift-detection key: `release_line`, `host`, `commit_hash`, and
/// `sysroot`. The hard-fail policy treats any inequality as drift.
///
/// The `release` field is not separately checked — `release_line`
/// already embeds it (e.g. `rustc 1.95.0 (59807616e 2026-04-14)`
/// includes `1.95.0`), so `release_line` equality implies `release`
/// equality for any toolchain rustc could plausibly emit.
///
/// **Known weakness (custom rustc builds):** When `rustc` is a custom
/// local build, `commit-hash:` is absent and [`Toolchain::commit_hash`]
/// is the empty string. Two different custom builds with the same
/// release line and host both have `commit_hash == ""` and will compare
/// equal on that field; the `sysroot` comparison usually catches this
/// in practice because two custom-build installs typically have
/// different sysroots, but the gap is real. Users running custom rustc
/// builds operate outside the stable-channel safety net by design.
///
/// LLVM-version drift is not part of the key: LLVM is fingerprinted
/// into rustc's commit_hash, so LLVM drift between two
/// same-`(release_line, host, commit_hash, sysroot)` toolchains is
/// implausible. If a real regression surfaces, a follow-up issue
/// should add LLVM-version capture to [`capture_in`].
pub fn matches(original: &Toolchain, current: &Toolchain) -> bool {
    original.release_line == current.release_line
        && original.host == current.host
        && original.commit_hash == current.commit_hash
        && original.sysroot == current.sysroot
}

/// Render the four-field drift key as a stable multi-line string for
/// diagnostics. Used by [`crate::error::Outcome::ToolchainDrift`]'s
/// Display impl so the boundary message names every captured dimension
/// — without this, a host/commit_hash/sysroot drift with an identical
/// release line would print indistinguishable "original" and "current"
/// lines, defeating the purpose of widening the comparator.
///
/// Format is byte-deterministic so adopter CI scripts can grep on it:
///
/// ```text
/// release_line: rustc X.Y.Z (...)
/// host: x86_64-unknown-linux-gnu
/// commit_hash: <40-hex or empty>
/// sysroot: /path/to/toolchain
/// ```
pub(crate) fn format_drift_key(t: &Toolchain) -> String {
    format!(
        "release_line: {rl}\nhost: {host}\ncommit_hash: {ch}\nsysroot: {sr}",
        rl = t.release_line,
        host = t.host,
        ch = t.commit_hash,
        sr = t.sysroot.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_matches_real_rustc_block_shape() {
        let captured = "\
rustc 1.95.0 (59807616e 2026-04-14)
binary: rustc
commit-hash: 59807616e2031c7c44a76b1b0c1bbd0fed9a07cf
commit-date: 2026-04-14
host: x86_64-unknown-linux-gnu
release: 1.95.0
LLVM version: 22.1.2";
        let identity = parse_version_verbose(captured).unwrap();
        assert_eq!(identity.release_line, "rustc 1.95.0 (59807616e 2026-04-14)");
        assert_eq!(identity.release, "1.95.0");
        assert_eq!(identity.host, "x86_64-unknown-linux-gnu");
        assert_eq!(
            identity.commit_hash,
            "59807616e2031c7c44a76b1b0c1bbd0fed9a07cf"
        );
        assert_eq!(parse_version_verbose("rustc 1.95.0\nhost: x\n"), None);

        // Two paths to one compiler (a rustup proxy and its toolchain
        // binary) are the same compiler; another commit is not.
        let mut other = identity.clone();
        other.release_line = "rustc 1.95.0 (via a proxy)".into();
        assert!(identity.same_compiler(&other));
        other.commit_hash = "0000000000000000000000000000000000000000".into();
        assert!(!identity.same_compiler(&other));
    }

    /// Build a canonical [`Toolchain`] for the comparator tests. Each
    /// test below mutates one field on a clone to isolate the field's
    /// effect on `matches`.
    fn baseline_toolchain() -> Toolchain {
        Toolchain::for_tests()
    }

    #[test]
    fn programs_follow_cargo_precedence() {
        let os = |s: &str| OsString::from(s);
        let pick = |rustc: Option<&str>, build_rustc: Option<&str>, cargo: Option<&str>| {
            programs_from_values(
                rustc.map(OsStr::new),
                build_rustc.map(OsStr::new),
                cargo.map(OsStr::new),
            )
            .unwrap()
        };
        assert_eq!(pick(None, None, None), (os("rustc"), os("cargo")));
        assert_eq!(
            pick(Some("/r/rustc"), Some("/b/rustc"), Some("/c/cargo")),
            (os("/r/rustc"), os("/c/cargo")),
            "RUSTC wins over build.rustc, as in Cargo"
        );
        assert_eq!(
            pick(None, Some("/b/rustc"), None),
            (os("/b/rustc"), os("cargo"))
        );
        assert_eq!(
            pick(Some(""), Some(""), Some("")),
            (os("rustc"), os("cargo")),
            "empty values count as unset"
        );
    }

    #[test]
    fn cargo_and_rustc_run_with_the_toolchain_compiler_in_its_directory() {
        let mut toolchain = Toolchain::for_tests();
        toolchain.rustc = OsString::from("/opt/rust/bin/rustc");
        toolchain.cargo = OsString::from("/opt/rust/bin/cargo");
        toolchain.cwd = PathBuf::from("/work/consumer");
        let cmd = toolchain.cargo_command();
        assert_eq!(cmd.get_program(), "/opt/rust/bin/cargo");
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "RUSTC" && v == Some(OsStr::new("/opt/rust/bin/rustc"))),
            "{cmd:?}"
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/work/consumer")));
        let plain = toolchain.plain_cargo_command();
        assert_eq!(plain.get_current_dir(), Some(Path::new("/work/consumer")));
        assert!(
            plain.get_envs().next().is_none(),
            "plain Cargo resolves its own compiler: {plain:?}"
        );
        let rustc = rustc_command_in(&toolchain.rustc, &toolchain.cwd);
        assert_eq!(rustc.get_program(), "/opt/rust/bin/rustc");
        assert_eq!(rustc.get_current_dir(), Some(Path::new("/work/consumer")));
    }

    /// Cargo ignores a `RUSTC` that is not Unicode, so the build would run
    /// another compiler than the fixtures; lihaaf refuses the value
    /// instead of using it.
    #[cfg(unix)]
    #[test]
    fn compiler_variables_that_are_not_unicode_are_config_invalid() {
        use std::os::unix::ffi::OsStrExt;

        let bad = OsStr::from_bytes(b"/opt/r\xffst/bin/rustc");
        for (rustc, build_rustc, variable) in [
            (Some(bad), None, "RUSTC"),
            (None, Some(bad), "CARGO_BUILD_RUSTC"),
        ] {
            let error = programs_from_values(rustc, build_rustc, None).unwrap_err();
            let message = match error {
                Error::Session(crate::error::Outcome::ConfigInvalid { message }) => message,
                other => panic!("expected CONFIG_INVALID, got {other:?}"),
            };
            assert!(
                message.starts_with(&format!("{variable} is set to")),
                "{message}"
            );
            assert!(message.contains("\nWhy this matters: "), "{message}");
            assert!(message.contains("\nFix: "), "{message}");
        }
        // `CARGO` is a program lihaaf runs itself; any path works.
        let (_, cargo) = programs_from_values(None, None, Some(bad)).unwrap();
        assert_eq!(cargo, bad);
    }

    /// A sysroot is read exactly as printed: bytes that are not Unicode and
    /// a trailing space survive; only the line ending goes.
    #[test]
    fn printed_paths_keep_every_byte_but_the_line_ending() {
        assert_eq!(
            printed_path(b"/t/toolchains/stable \n"),
            Some(PathBuf::from("/t/toolchains/stable "))
        );
        assert_eq!(printed_path(b"/t/x\r\n"), Some(PathBuf::from("/t/x")));
        assert_eq!(printed_path(b"/t/x"), Some(PathBuf::from("/t/x")));
        assert_eq!(printed_path(b"\n"), None);
        assert_eq!(printed_path(b"/a\n/b\n"), None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                printed_path(b"/t/r\xffst\n")
                    .unwrap()
                    .as_os_str()
                    .as_bytes(),
                b"/t/r\xffst"
            );
        }
    }

    /// A fake compiler: reports `rustc 9.9.9 (<directory it ran in>)` and
    /// the sysroot `sysroot` (printed with `printf '%b'`, so `\NNN` octal
    /// escapes make any byte).
    #[cfg(unix)]
    fn fake_rustc(dir: &Path, sysroot: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("fake-rustc");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\n\
                 case \"$1\" in\n\
                   --version) printf 'rustc 9.9.9 (%s)\\nhost: fake-host\\nrelease: 9.9.9\\n' \"$PWD\" ;;\n\
                   --print) printf '%b\\n' '{sysroot}' ;;\n\
                 esac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    /// A compiler that cannot report its identity or sysroot is
    /// `CONFIG_INVALID` saying what it printed, why lihaaf needs it, and
    /// how to point lihaaf at a working one.
    #[cfg(unix)]
    #[test]
    fn a_compiler_that_cannot_identify_itself_is_explained() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let version = "printf 'rustc 9.9.9\\nhost: h\\nrelease: 9.9.9\\n'";
        for (version_arm, print_arm, expected) in [
            ("exit 3", "exit 0", "--version --verbose` exited"),
            ("echo junk", "exit 0", "did not include `release:`"),
            (version, "exit 3", "--print sysroot` exited"),
            (version, "true", "printed no path"),
        ] {
            let fake = dir.path().join("fake-rustc");
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\ncase \"$1\" in\n  --version) {version_arm} ;;\n  \
                     --print) {print_arm} ;;\nesac\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let message = match capture_with(
                fake.into_os_string(),
                OsString::from("cargo"),
                dir.path().to_path_buf(),
            ) {
                Err(Error::Session(crate::error::Outcome::ConfigInvalid { message })) => message,
                other => panic!("{expected}: expected CONFIG_INVALID, got {other:?}"),
            };
            assert!(message.contains(expected), "{expected}:\n{message}");
            crate::error::assert_config_diagnostic(&message);
        }
    }

    /// The compiler named by `RUSTC` is the one captured and re-captured,
    /// not `rustc` on `PATH`, and both run in the session's directory,
    /// where a rustup proxy would pick its toolchain — whichever directory
    /// the process is in when the drift check runs.
    #[cfg(unix)]
    #[test]
    fn capture_runs_the_named_compiler_in_the_session_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = fake_rustc(tmp.path(), "/fake/sysroot");
        let cwd = tmp.path().join("session dir");
        std::fs::create_dir(&cwd).unwrap();
        let captured = capture_with(
            fake.clone().into_os_string(),
            OsString::from("cargo"),
            cwd.clone(),
        )
        .unwrap();
        assert_eq!(
            captured.release_line,
            format!("rustc 9.9.9 ({})", cwd.display())
        );
        assert_eq!(captured.host, "fake-host");
        assert_eq!(captured.sysroot, PathBuf::from("/fake/sysroot"));
        assert_eq!(captured.rustc, fake.clone().into_os_string());
        assert_eq!(captured.cwd, cwd);
        let again = recapture(&captured).unwrap();
        assert!(matches(&captured, &again));
    }

    /// A sysroot that is not Unicode reaches the toolchain byte for byte
    /// (it used to be decoded lossily, naming another directory).
    #[cfg(unix)]
    #[test]
    fn a_sysroot_that_is_not_unicode_is_kept_exactly() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let fake = fake_rustc(tmp.path(), "/fake/r\\0377st");
        let captured = capture_with(
            fake.into_os_string(),
            OsString::from("cargo"),
            tmp.path().to_path_buf(),
        )
        .unwrap();
        assert_eq!(captured.sysroot.as_os_str().as_bytes(), b"/fake/r\xffst");
    }

    /// Shared body for the four comparator-test cases. Builds the baseline,
    /// clones into `b`, applies the caller's `mutate` to `b`, and asserts
    /// that the comparator detects the per-field difference. Mirrors the
    /// `assert_only_field_drifts` helper in `freshness.rs::tests` so the
    /// same parameterization pattern applies to both layers of the
    /// four-field comparator.
    fn assert_field_mutation_differs(mutate: impl FnOnce(&mut Toolchain)) {
        let a = baseline_toolchain();
        let mut b = a.clone();
        mutate(&mut b);
        assert!(!matches(&a, &b));
    }

    #[test]
    fn matches_identical_toolchains() {
        let a = baseline_toolchain();
        let b = a.clone();
        assert!(matches(&a, &b));
    }

    #[test]
    fn matches_compares_full_key_release_line_differs() {
        assert_field_mutation_differs(|b| {
            b.release_line = "rustc 1.96.0 (deadbeef 2026-07-01)".into();
        });
    }

    /// Same release line, different host (cross-compile or architecture
    /// migration). Two materially different toolchains with the same
    /// release_line must compare unequal.
    #[test]
    fn matches_compares_full_key_host_differs() {
        assert_field_mutation_differs(|b| {
            b.host = "aarch64-apple-darwin".into();
        });
    }

    #[test]
    fn matches_compares_full_key_commit_hash_differs() {
        assert_field_mutation_differs(|b| {
            b.commit_hash = "0000000000000000000000000000000000000000".into();
        });
    }

    /// Channel-switch case: same rustc identity strings but installed under
    /// a different rustup prefix.
    #[test]
    fn matches_compares_full_key_sysroot_differs() {
        assert_field_mutation_differs(|b| {
            b.sysroot = PathBuf::from("/home/user/.rustup/toolchains/nightly-x86_64");
        });
    }

    #[test]
    fn matches_custom_build_both_empty_commit_hash() {
        // Custom rustc builds omit `commit-hash:`; `capture()` stores
        // `String::new()`. Two such toolchains with the same other
        // fields compare equal under the documented caveat.
        let mut a = baseline_toolchain();
        a.commit_hash = String::new();
        let b = a.clone();
        assert!(matches(&a, &b));
    }
}
