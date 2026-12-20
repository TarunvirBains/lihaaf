//! Per-fixture verdict catalog.
//!
//! Every fixture produces exactly one [`Verdict`]. The verdict is the
//! authoritative result for that fixture in the run. Verdict names are
//! kept stable so adopters and CI can key on them.
//!
//! ## Why an enum, not a string
//!
//! The verdict catalog is closed. Exit-code ordering (`max`) is easier
//! and safer with a typed enum than a free-form string.

use std::path::PathBuf;

use crate::exit::ExitCode;

/// Per-fixture verdicts.
///
/// `#[non_exhaustive]`: a `match` needs a wildcard arm, and a pattern
/// naming the fields of a variant that has them needs `..`;
/// [`Verdict::exit_code`] and [`Verdict::label`] cover every variant.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Verdict {
    /// Fixture matched expectation. Compile_pass: rustc exited 0.
    /// Compile_fail: normalized stderr equals snapshot.
    Ok,
    /// compile_fail fixture, but rustc exited 0.
    ExpectedFailButPassed,
    /// compile_pass fixture, but rustc exited non-zero. Carries the
    /// captured stderr so the report can show what went wrong.
    #[non_exhaustive]
    ExpectedPassButFailed {
        /// Captured rustc stderr (rendered, normalized).
        stderr: String,
    },
    /// compile_fail fixture, rustc failed as expected, normalized stderr
    /// differs from snapshot. Carries the unified diff.
    #[non_exhaustive]
    SnapshotDiff {
        /// Unified diff (`--- expected\n+++ actual\n…`).
        diff: String,
    },
    /// compile_fail fixture, rustc failed as expected, no `.stderr`
    /// file on disk. Carries the actual normalized stderr so the user
    /// sees what would be blessed.
    #[non_exhaustive]
    SnapshotMissing {
        /// What rustc emitted (so user can paste into a `.stderr` if
        /// adopting manually).
        actual: String,
    },
    /// `--bless` was set and the snapshot was overwritten. Treated as
    /// `Ok` for exit-code purposes.
    #[non_exhaustive]
    Blessed {
        /// Path of the rewritten file, relative to crate root.
        snapshot_path: PathBuf,
    },
    /// Worker exceeded `fixture_timeout_secs`.
    Timeout,
    /// Worker exceeded `per_fixture_memory_mb` on both initial and serial
    /// retry.
    MemoryExhausted,
    /// The fixture's rustc run gave no verdict lihaaf can stand behind:
    /// the worker exited via signal or non-rustc exit code without a
    /// lihaaf-initiated kill; rustc did not finish the fixture (an
    /// internal compiler error, a fixture it could not read, a successful
    /// exit with errors or without the fixture binary); lihaaf could not
    /// read rustc's whole output; or lihaaf's own handling of the fixture
    /// panicked, which this verdict reports instead of aborting the
    /// session or losing the fixture's result. Nothing is compared or
    /// blessed.
    #[non_exhaustive]
    WorkerCrashed {
        /// Human-readable description: `signal: 11`, `exit code: 101`,
        /// `rustc reported an internal compiler error: ...`,
        /// `lihaaf worker panicked: <message>`, and the like.
        cause: String,
    },
    /// compile_fail fixture, normalized stderr or snapshot exceeds the
    /// 100,000-line hard ceiling.
    #[non_exhaustive]
    SnapshotDiffTooLarge {
        /// Line count of the actual side.
        actual_lines: usize,
        /// Line count of the expected side.
        expected_lines: usize,
        /// First 100 lines of actual (or fewer if shorter).
        actual_head: String,
        /// First 100 lines of expected (or fewer if shorter).
        expected_head: String,
    },
    /// rustc's `--error-format=json` output, or the snapshot file, could
    /// not be read as diagnostics: bytes that are not UTF-8, or (in rustc's
    /// output) a line that starts like a JSON diagnostic but is not a
    /// complete one. Nothing is compared or blessed.
    #[non_exhaustive]
    MalformedDiagnostic {
        /// Byte offset where validation failed: the first byte that is not
        /// UTF-8, or the start of the line that is not a diagnostic.
        byte_offset: usize,
        /// What was being validated.
        source: MalformedSource,
        /// The length, in bytes, of what was being validated.
        total_bytes: usize,
    },
}

/// Where the malformed diagnostic was detected. `#[non_exhaustive]`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MalformedSource {
    /// rustc's output holds bytes that are not UTF-8.
    RustcRendered,
    /// The on-disk `.stderr` snapshot holds bytes that are not UTF-8.
    Snapshot,
    /// A line of rustc's output starts with `{` but is not one complete
    /// rustc diagnostic: not valid JSON, a JSON value other than a rustc
    /// diagnostic, or a diagnostic without its message, level, or
    /// rendered text. Its text would have been lost from the snapshot.
    RustcJson,
}

impl Verdict {
    /// Map this verdict to its exit code severity bucket.
    ///
    /// `Ok` and `Blessed` both map to `ExitCode::Ok`.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Ok | Self::Blessed { .. } => ExitCode::Ok,
            Self::ExpectedFailButPassed
            | Self::ExpectedPassButFailed { .. }
            | Self::SnapshotDiff { .. } => ExitCode::SnapshotDiffOrUnexpected,
            Self::SnapshotMissing { .. } => ExitCode::SnapshotMissing,
            Self::Timeout => ExitCode::Timeout,
            Self::MemoryExhausted => ExitCode::MemoryExhausted,
            Self::WorkerCrashed { .. } => ExitCode::WorkerCrashed,
            Self::SnapshotDiffTooLarge { .. } => ExitCode::SnapshotDiffTooLarge,
            Self::MalformedDiagnostic { .. } => ExitCode::MalformedDiagnostic,
        }
    }

    /// Short label for the per-fixture progress line.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::ExpectedFailButPassed => "EXPECTED_FAIL_BUT_PASSED",
            Self::ExpectedPassButFailed { .. } => "EXPECTED_PASS_BUT_FAILED",
            Self::SnapshotDiff { .. } => "SNAPSHOT_DIFF",
            Self::SnapshotMissing { .. } => "SNAPSHOT_MISSING",
            Self::Blessed { .. } => "BLESSED",
            Self::Timeout => "TIMEOUT",
            Self::MemoryExhausted => "MEMORY_EXHAUSTED",
            Self::WorkerCrashed { .. } => "WORKER_CRASHED",
            Self::SnapshotDiffTooLarge { .. } => "SNAPSHOT_DIFF_TOO_LARGE",
            Self::MalformedDiagnostic { .. } => "MALFORMED_DIAGNOSTIC",
        }
    }

    /// True when this verdict counts as a passing outcome (`Ok` or
    /// `Blessed`).
    pub fn is_pass(&self) -> bool {
        matches!(self, Self::Ok | Self::Blessed { .. })
    }
}

/// The exit code of the verdict whose [`Verdict::label`] is `label`, or
/// `None` for a label no verdict has: what a report that records verdicts
/// by label (the compat envelope's per-fixture evidence) implies about the
/// session's exit code.
pub(crate) fn exit_code_of_label(label: &str) -> Option<ExitCode> {
    Some(match label {
        "OK" | "BLESSED" => ExitCode::Ok,
        "EXPECTED_FAIL_BUT_PASSED" | "EXPECTED_PASS_BUT_FAILED" | "SNAPSHOT_DIFF" => {
            ExitCode::SnapshotDiffOrUnexpected
        }
        "SNAPSHOT_MISSING" => ExitCode::SnapshotMissing,
        "TIMEOUT" => ExitCode::Timeout,
        "MEMORY_EXHAUSTED" => ExitCode::MemoryExhausted,
        "WORKER_CRASHED" => ExitCode::WorkerCrashed,
        "SNAPSHOT_DIFF_TOO_LARGE" => ExitCode::SnapshotDiffTooLarge,
        "MALFORMED_DIAGNOSTIC" => ExitCode::MalformedDiagnostic,
        _ => return None,
    })
}

/// One fixture's complete result, including any cleanup-failure
/// diagnostic appended after the fact.
///
/// Produced by [`crate::run`]; `#[non_exhaustive]` so fields can be added
/// in a compatible release.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FixtureResult {
    /// Path of the fixture relative to the crate root, in
    /// forward-slash form (deterministic across OS).
    pub relative_path: String,
    /// The fixture's verdict.
    pub verdict: Verdict,
    /// `Some(path)` if cleanup of this fixture's workdir failed. The
    /// outer report aggregates these into a `CLEANUP_RESIDUE` outcome.
    pub cleanup_failure: Option<CleanupFailure>,
    /// Wall-clock time the worker took, for the report.
    pub wall_ms: u64,
    /// Optional non-fatal warning attached to this fixture. The
    /// canonical case is `LARGE_SNAPSHOT` — the fixture's output or its
    /// snapshot exceeded the warning soft ceiling but stayed under the
    /// hard ceiling, so the verdict is unaffected (still `Ok` /
    /// `SnapshotDiff` / `SnapshotMissing` / `Blessed`) but the session
    /// reporter prints a warning line.
    pub warning: Option<FixtureWarning>,
    /// `Some` when `--bless` was set and the fixture's output could have
    /// been recorded, but its snapshot was not written: another run
    /// changed or created the snapshot after the comparison, the fixture
    /// or its directory changed, or the write failed. The verdict stays
    /// `SNAPSHOT_DIFF` / `SNAPSHOT_MISSING`, and the session prints why.
    pub bless_failure: Option<BlessFailure>,
    /// Whether the normalized output this fixture compared (and, for
    /// `BLESSED`, recorded) points into the standard library's sources —
    /// what the session's `rust-src` warning needs, without reading the
    /// snapshot again.
    pub(crate) output_points_into_std: bool,
    /// When rustc could not find the dylib crate under its package name in
    /// a run whose fixtures receive it under its library name: what the
    /// session's upgrade note names (see [`LibraryNameImport`]).
    pub(crate) library_name_import: Option<LibraryNameImport>,
}

/// A fixture that imports the dylib crate by its package name, which
/// fixtures do not receive: lihaaf passes the dylib under its library
/// name (`[lib] name`), as Cargo passes it to every crate that depends on
/// it. 0.2 passed it under the package name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LibraryNameImport {
    /// The dylib's package name, as `dylib_crate` spells it.
    pub(crate) package: String,
    /// The library name fixtures receive it under.
    pub(crate) library: String,
}

impl FixtureResult {
    /// A result with `verdict`, no warning, cleanup failure, or bless
    /// failure.
    pub(crate) fn new(relative_path: impl Into<String>, verdict: Verdict, wall_ms: u64) -> Self {
        Self {
            relative_path: relative_path.into(),
            verdict,
            cleanup_failure: None,
            wall_ms,
            warning: None,
            bless_failure: None,
            output_points_into_std: false,
            library_name_import: None,
        }
    }
}

/// Why `--bless` did not record a fixture's output (see
/// [`FixtureResult::bless_failure`]). Produced by [`crate::run`];
/// `#[non_exhaustive]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BlessFailure {
    /// The snapshot that was to be written.
    pub snapshot_path: PathBuf,
    /// Why it was not: the check that refused the write, or the write's
    /// error.
    pub message: String,
}

/// Non-fatal per-fixture warning. Distinct from [`Verdict`] because
/// warnings ride alongside a verdict rather than replacing one — a
/// `LARGE_SNAPSHOT` fixture can still pass, or be blessed; the warning
/// surfaces for user visibility without touching the exit-code
/// aggregation.
/// `#[non_exhaustive]`, like its variant: a `match` needs a wildcard arm,
/// and a pattern naming the variant's fields needs `..`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum FixtureWarning {
    /// The fixture's normalized output or its snapshot exceeded the
    /// warning soft ceiling (10K lines) but stayed under the hard ceiling
    /// (100K lines) — whether the snapshot matched, differed, or was
    /// missing. The session reporter renders this as
    /// `lihaaf: LARGE_SNAPSHOT <path> (<expected>/<actual> lines)`.
    #[non_exhaustive]
    LargeSnapshot {
        /// Line count on the expected (snapshot) side.
        expected_lines: usize,
        /// Line count on the actual (rustc-emitted) side.
        actual_lines: usize,
    },
}

/// A selected fixture without a verdict in the report of an interrupted
/// session ([`crate::Error::Interrupted`]; see
/// [`crate::Report::unfinished`]). Produced by [`crate::run`];
/// `#[non_exhaustive]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct UnfinishedFixture {
    /// The suite the fixture belongs to.
    pub suite: String,
    /// Path of the fixture relative to the crate root, in forward-slash
    /// form, as in [`FixtureResult::relative_path`].
    pub relative_path: String,
    /// Why it has no verdict.
    pub reason: Unfinished,
    /// `Some` when the work directory of a run that did start could not
    /// be removed; it counts toward `CLEANUP_RESIDUE` like a
    /// [`FixtureResult::cleanup_failure`].
    pub cleanup_failure: Option<CleanupFailure>,
}

/// Why a selected fixture has no verdict (see [`UnfinishedFixture`]).
///
/// `#[non_exhaustive]`, like its variant with fields: a `match` needs a
/// wildcard arm, and a pattern naming the variant's fields needs `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unfinished {
    /// The session stopped before the fixture started — while its suite
    /// ran, or before its suite was reached.
    NotStarted,
    /// The fixture's rustc run showed that the fixture environment is
    /// unusable (`CRATE_LOAD_FAILED`); such a run has no verdict by
    /// design. The session's outcome describes the first such fixture;
    /// every one is listed with its cause.
    #[non_exhaustive]
    EnvironmentFailure {
        /// What the fixture's rustc reported, classified.
        cause: crate::CrateLoadCause,
    },
    /// The fixture's first run was killed for exceeding its memory
    /// ceiling, and the session stopped before the retry could run.
    RetryNotRun,
}

/// One fixture's cleanup error detail. Produced by [`crate::run`];
/// `#[non_exhaustive]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CleanupFailure {
    /// The workdir path that could not be removed.
    pub path: PathBuf,
    /// The OS error.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One value of every verdict. The `match` below has no wildcard, so a
    /// verdict added later fails to compile here until it is listed.
    fn every_verdict() -> Vec<Verdict> {
        let all = vec![
            Verdict::Ok,
            Verdict::ExpectedFailButPassed,
            Verdict::ExpectedPassButFailed {
                stderr: String::new(),
            },
            Verdict::SnapshotDiff {
                diff: String::new(),
            },
            Verdict::SnapshotMissing {
                actual: String::new(),
            },
            Verdict::Blessed {
                snapshot_path: PathBuf::new(),
            },
            Verdict::Timeout,
            Verdict::MemoryExhausted,
            Verdict::WorkerCrashed {
                cause: String::new(),
            },
            Verdict::SnapshotDiffTooLarge {
                actual_lines: 0,
                expected_lines: 0,
                actual_head: String::new(),
                expected_head: String::new(),
            },
            Verdict::MalformedDiagnostic {
                byte_offset: 0,
                source: MalformedSource::RustcJson,
                total_bytes: 0,
            },
        ];
        for verdict in &all {
            match verdict {
                Verdict::Ok
                | Verdict::ExpectedFailButPassed
                | Verdict::ExpectedPassButFailed { .. }
                | Verdict::SnapshotDiff { .. }
                | Verdict::SnapshotMissing { .. }
                | Verdict::Blessed { .. }
                | Verdict::Timeout
                | Verdict::MemoryExhausted
                | Verdict::WorkerCrashed { .. }
                | Verdict::SnapshotDiffTooLarge { .. }
                | Verdict::MalformedDiagnostic { .. } => {}
            }
        }
        all
    }

    /// Every verdict's label maps back to its own exit code, so a report
    /// that records verdicts by label implies the exit code the session
    /// computed from them.
    #[test]
    fn every_label_maps_to_its_verdicts_exit_code() {
        for verdict in every_verdict() {
            assert_eq!(
                exit_code_of_label(verdict.label()),
                Some(verdict.exit_code()),
                "{verdict:?}"
            );
        }
        for not_a_verdict in ["", "ok", "not_run", "unfinished", "CLEANUP_RESIDUE"] {
            assert_eq!(exit_code_of_label(not_a_verdict), None, "{not_a_verdict}");
        }
    }
}
