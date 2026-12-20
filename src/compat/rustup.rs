//! Active toolchain capture for the §3.3 envelope's
//! `results.lihaaf.toolchain` field (§3.4 of
//! `docs/compatibility-plan.md`).
//!
//! ## What this module owns
//!
//! - [`capture_active_toolchain`] — the public entry that the compat
//!   driver calls with the `--compat-root` path. Invokes `rustup show
//!   active-toolchain` with cwd set to the pilot fork so resolution
//!   honors the fork's `rust-toolchain.toml`, returns the trimmed first
//!   line, or falls back to the release line of the compiler the inner
//!   session runs (identified in the same directory) on rustup absence /
//!   subprocess error.
//! - [`parse_active_toolchain`] — `pub(crate)` byte-level parser that
//!   isolates the "first line, trim at first ASCII space" rule from the
//!   subprocess plumbing so the rule is unit-testable without spawning.
//! - [`capture_with_program`] — `pub(crate)` variant of the public entry
//!   that takes the program name as a parameter. The public entry calls
//!   it with `"rustup"`; the integration tests call it with a path that
//!   does not exist to exercise the fallback path without mutating
//!   `PATH`.
//!
//! ## Why subprocess `rustup`, not `cargo --version` or manifest parsing
//!
//! §3.4 of the compatibility plan names `rustup show active-toolchain`
//! specifically. Parsing
//! `rust-toolchain.toml` directly would re-implement rustup's resolution
//! rules (the `channel` / `path` / `components` keys, the upward search,
//! the `RUSTUP_TOOLCHAIN` override) and drift from rustup's behavior.
//! `cargo --version` reports the lihaaf-build toolchain, not the active
//! one. The subprocess is cheap (rustup reads one manifest file and
//! prints two short lines) and stays correct as rustup evolves.
//!
//! ## Why the rustc release-line fallback
//!
//! The §3.3 envelope schema requires a non-empty `toolchain` field.
//! Adopters who run lihaaf
//! without rustup installed (e.g. distro rustc, custom CI images) must
//! still produce a parseable envelope. The rustc release line is what
//! the freshness machinery already captures (see
//! `crate::toolchain::Toolchain::release_line`), so the fallback adds
//! zero new subprocess shape.

use std::path::Path;
use std::process::Command;

use crate::error::Error;

/// Capture the active toolchain via `rustup show active-toolchain`.
///
/// Returns the trimmed first line of rustup's stdout with any trailing
/// ` (default)` suffix dropped — e.g. `"stable-x86_64-unknown-linux-gnu
/// (default)"` becomes `"stable-x86_64-unknown-linux-gnu"`. On rustup
/// absence (spawn error) or a non-zero exit, falls back to the release
/// line of the compiler the inner session runs, identified in
/// `compat_root` as the session identifies it, so the §3.3 envelope's
/// `results.lihaaf.toolchain` field is always non-empty.
///
/// ## cwd contract
///
/// `compat_root` is the pilot fork's checkout root (the
/// `--compat-root` value). The subprocess inherits this as its cwd so
/// `rustup show` resolves against the fork's `rust-toolchain.toml`
/// rather than the caller's cwd. Without this, running `cargo lihaaf
/// --compat --compat-root /other/crate` from an unrelated directory
/// would record the CALLER's pinned toolchain, not the fork's.
///
/// ## Errors
///
/// Returns the propagated [`Error`] of the compiler's identification
/// only when BOTH rustup subprocess and rustc subprocess fail — the
/// caller's environment has neither toolchain manager available, which
/// is fatal at the freshness layer regardless of compat mode.
pub fn capture_active_toolchain(compat_root: &Path) -> Result<String, Error> {
    capture_with_program("rustup", compat_root)
}

/// Internal variant of [`capture_active_toolchain`] that takes the
/// program name as a parameter. The public entry calls this with
/// `"rustup"`; integration tests call it with a path that does not
/// exist to exercise the fallback path without mutating `PATH`.
///
/// `compat_root` is forwarded to the subprocess as its working
/// directory — the same cwd contract as the public entry — and the
/// fallback identifies the compiler there too: the inner session runs
/// every Cargo and compiler command in `compat_root`, and a rustup proxy
/// picks its toolchain from the directory it starts in.
pub fn capture_with_program(program: &str, compat_root: &Path) -> Result<String, Error> {
    let output = Command::new(program)
        .args(["show", "active-toolchain"])
        .current_dir(compat_root)
        .output();
    match output {
        Ok(out) if out.status.success() => {
            if let Some(parsed) = parse_active_toolchain(&out.stdout) {
                return Ok(parsed);
            }
            fallback_release_line(compat_root)
        }
        _ => fallback_release_line(compat_root),
    }
}

/// Extract the active-toolchain identifier from rustup's stdout.
///
/// Returns the first non-empty line trimmed of leading/trailing ASCII
/// whitespace and truncated at the first ASCII space — the trim
/// drops the `(default)` annotation rustup appends when the active
/// toolchain is the user's `rustup default`. Returns `None` if every
/// line is empty after trimming (a defensive guard against future
/// rustup output formats).
pub fn parse_active_toolchain(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let head = match trimmed.find(' ') {
            Some(idx) => &trimmed[..idx],
            None => trimmed,
        };
        if head.is_empty() {
            continue;
        }
        return Some(head.to_string());
    }
    None
}

/// The release line of the compiler the inner session runs: the one the
/// environment selects (see `crate::toolchain::programs_from_env`),
/// identified in `compat_root`.
fn fallback_release_line(compat_root: &Path) -> Result<String, Error> {
    let (rustc, cargo) = crate::toolchain::programs_from_env()?;
    release_line_of(rustc, cargo, compat_root)
}

/// The release line of the compiler `rustc`, identified as the inner
/// session identifies it: run in `compat_root`, the directory every Cargo
/// and compiler run of the inner session starts in, where a rustup proxy
/// picks its toolchain.
fn release_line_of(
    rustc: std::ffi::OsString,
    cargo: std::ffi::OsString,
    compat_root: &Path,
) -> Result<String, Error> {
    Ok(crate::toolchain::capture_with(rustc, cargo, compat_root.to_path_buf())?.release_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without rustup, the recorded toolchain is the release line of the
    /// compiler the inner session runs — identified in the compat root,
    /// where the session's Cargo and compiler runs start (a rustup proxy
    /// picks its toolchain there), not in the directory lihaaf was started
    /// in.
    #[cfg(unix)]
    #[test]
    fn the_fallback_identifies_the_compiler_in_the_compat_root() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let fake = tmp.path().join("fake-rustc");
        std::fs::write(
            &fake,
            "#!/bin/sh\ncase \"$1\" in\n  --version) printf 'rustc 9.9.9 (%s)\\nhost: h\\n\
             release: 9.9.9\\n' \"$PWD\" ;;\n  --print) echo /fake/sysroot ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let compat_root = tmp.path().join("checkout");
        std::fs::create_dir(&compat_root).unwrap();

        let line = release_line_of(fake.into_os_string(), "cargo".into(), &compat_root).unwrap();
        assert_eq!(line, format!("rustc 9.9.9 ({})", compat_root.display()));
    }

    #[test]
    fn parse_strips_default_suffix() {
        let out = b"stable-x86_64-unknown-linux-gnu (default)\n";
        assert_eq!(
            parse_active_toolchain(out).as_deref(),
            Some("stable-x86_64-unknown-linux-gnu"),
        );
    }

    #[test]
    fn parse_handles_bare_identifier_without_default_suffix() {
        let out = b"1.95.0-x86_64-unknown-linux-gnu\n";
        assert_eq!(
            parse_active_toolchain(out).as_deref(),
            Some("1.95.0-x86_64-unknown-linux-gnu"),
        );
    }

    #[test]
    fn parse_returns_none_on_empty_output() {
        assert_eq!(parse_active_toolchain(b""), None);
        assert_eq!(parse_active_toolchain(b"\n\n  \n"), None);
    }

    #[test]
    fn parse_returns_none_on_non_utf8() {
        let bad: &[u8] = &[0xff, 0xfe, b'\n'];
        assert_eq!(parse_active_toolchain(bad), None);
    }

    #[test]
    fn parse_takes_first_non_empty_line() {
        let out = b"\n  \nnightly-2026-04-01-x86_64-unknown-linux-gnu\n";
        assert_eq!(
            parse_active_toolchain(out).as_deref(),
            Some("nightly-2026-04-01-x86_64-unknown-linux-gnu"),
        );
    }
}
