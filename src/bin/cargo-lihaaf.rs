//! `cargo-lihaaf` — Cargo subcommand entry point.
//!
//! Cargo discovers binaries on `PATH` named `cargo-<subcommand>` and
//! invokes them with the subcommand string as the first positional
//! argument. That argument is stripped, then the remainder is handed to
//! [`lihaaf::cli`] for parsing.
//!
//! ## Why a binary, not a library entry point
//!
//! This crate ships as a Cargo subcommand binary because users interact through
//! CLI anyway; keeping that as the primary entry keeps compatibility and semver
//! expectations straightforward.
//!
//! ## Exit codes
//!
//! A session that runs exits with [`lihaaf::Report::exit_code`], the most
//! severe code of its verdicts and outcomes (see [`lihaaf::exit::ExitCode`]).
//! Every error exits with [`lihaaf::Error::process_exit_status`]: clap's
//! status for a command line lihaaf cannot use (`0` after `--help` or
//! `--version`, `2` for a usage error), the error's exit code otherwise. A
//! compat run exits 0 exactly when it wrote its report.

use std::process::ExitCode as ProcessExitCode;

use lihaaf::cli;
use lihaaf::{CompatArgs, Error, ExitCode, run, run_compat};

fn main() -> ProcessExitCode {
    // Cargo passes `lihaaf` as the first positional. Strip it if present.
    // Direct invocation (`cargo-lihaaf --help`) without the prefix also
    // works — the heuristic is "if argv[1] equals `lihaaf` literally,
    // strip it; otherwise leave the argv alone."
    let mut argv: Vec<String> = std::env::args().collect();
    if argv.len() >= 2 && argv[1] == "lihaaf" {
        argv.remove(1);
    }

    let parsed = match cli::parse_from(argv) {
        Ok(p) => p,
        // `parse_from` prints its own diagnostic (clap's, or the
        // mode-error message) before returning it.
        Err(error @ Error::Cli { .. }) => {
            return ProcessExitCode::from(error.process_exit_status());
        }
        Err(error) => return report_error(&error),
    };

    // `CompatArgs::from_cli` checks the compat flags itself, so a value it
    // cannot use is a usage error here like any other.
    if parsed.compat {
        return match CompatArgs::from_cli(parsed).and_then(run_compat) {
            Ok(()) => ProcessExitCode::from(ExitCode::Ok as u8),
            Err(error) => report_error(&error),
        };
    }

    match run(parsed) {
        Ok(report) => ProcessExitCode::from(report.exit_code() as u8),
        Err(error) => report_error(&error),
    }
}

/// Print an error and map it to the process exit status
/// ([`Error::process_exit_status`]).
///
/// A session outcome — whether it stopped the session before any fixture
/// ran (`Error::Session`) or while fixtures were running
/// (`Error::Interrupted`, whose partial summary the session already
/// printed) — renders as a fully formed, byte-deterministic message (see
/// `src/error.rs`), and a command-line error is clap-style (`error: ...`),
/// so both are printed verbatim. Other errors get the `lihaaf:` prefix.
fn report_error(error: &Error) -> ProcessExitCode {
    match error {
        Error::Session(_) | Error::Interrupted { .. } | Error::Cli { .. } => eprintln!("{error}"),
        other => eprintln!("lihaaf: {other}"),
    }
    ProcessExitCode::from(error.process_exit_status())
}
