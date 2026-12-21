//! Process exit codes.
//!
//! The codes and their meanings are part of the semver-covered surface
//! (see "Stability" in the crate docs): a new failure mode gets a new
//! code, and an existing code never changes meaning within a minor
//! series. Multiple verdicts in one run map to the maximum severity exit
//! code — see [`ExitCode::merge`].
//!
//! ## Numbering
//!
//! - `0` — all OK or BLESSED.
//! - `1–8` — fixture-level failures (least to most severe).
//! - `64+` — `<sysexits.h>`-styled session-level failures. `64`–`66` stop
//!   the session before any fixture runs; `67` and `68` can also stop it
//!   while fixtures run, after some verdicts — and, with `--bless`, some
//!   snapshots — already exist.
//!
//! `CleanupResidue` (8) sits between fixture failures and session-level
//! outcomes — disk hygiene is worse than a normal fixture failure but
//! does not invalidate the verdict signal.

/// Exit codes exposed by the process. `repr(u8)` is the public wire shape:
/// `code as u8` is the process exit status.
///
/// `#[non_exhaustive]`: a later release may add a code for a new failure
/// mode, so a `match` needs a wildcard arm. The numeric casts keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum ExitCode {
    /// All fixtures `OK` or `BLESSED`.
    Ok = 0,
    /// One or more `EXPECTED_FAIL_BUT_PASSED`, `EXPECTED_PASS_BUT_FAILED`,
    /// or `SNAPSHOT_DIFF`.
    SnapshotDiffOrUnexpected = 1,
    /// One or more `SNAPSHOT_MISSING` (without `--bless`).
    SnapshotMissing = 2,
    /// One or more `TIMEOUT`.
    Timeout = 3,
    /// One or more `MEMORY_EXHAUSTED`.
    MemoryExhausted = 4,
    /// One or more `WORKER_CRASHED`: a compiler that crashed or did not
    /// finish its fixture, output lihaaf could not read completely, or a
    /// panic in lihaaf's handling of a fixture.
    WorkerCrashed = 5,
    /// One or more `SNAPSHOT_DIFF_TOO_LARGE`.
    SnapshotDiffTooLarge = 6,
    /// One or more `MALFORMED_DIAGNOSTIC`: rustc's output or a snapshot
    /// that could not be read as diagnostics.
    MalformedDiagnostic = 7,
    /// One or more `CLEANUP_FAILED` diagnostics.
    CleanupResidue = 8,
    /// `[package.metadata.lihaaf]` missing or invalid.
    ConfigInvalid = 64,
    /// The dylib build returned non-zero, or `cargo metadata` failed while
    /// lihaaf read the package's workspace, a package outside it that a
    /// path dependency names, or the suite's dependency declarations.
    DylibBuildFailed = 65,
    /// cargo succeeded but no `compiler-artifact` named the dylib, or
    /// several did, so lihaaf cannot tell which one fixtures should link
    /// ([`crate::Outcome::DylibAmbiguous`]).
    DylibNotFound = 66,
    /// The rustc toolchain, or the managed dylib copy, changed between the
    /// suite build and fixture dispatch. Checked before each suite's
    /// fixtures and before each fixture, so it can stop a session midway.
    ToolchainDrift = 67,
    /// A fixture's rustc showed that the fixture environment is unusable:
    /// it could not load a crate lihaaf supplies (the dylib crate, a crate
    /// an `extern_crates` / `dev_deps` entry resolved to, one of their
    /// dependencies, or a sysroot crate), it saw two different builds of
    /// one crate, it could not link the fixture, write its output, or link
    /// one copy of a crate, or it failed without reporting any diagnostic
    /// (see [`crate::CrateLoadCause`]). Detected while fixtures run:
    /// dispatch stops, and that fixture's output is neither compared nor
    /// blessed (earlier fixtures keep their verdicts).
    CrateLoadFailed = 68,
}

impl ExitCode {
    /// Take the maximum (most severe) of two exit codes.
    ///
    /// The ordering is the explicit numeric ordering: `1 < 2 < 3 < 4 <
    /// 5 < 6 < 7 < 8 < 64 < 65 < 66 < 67 < 68`. `Ok` (`0`) is the
    /// identity.
    pub fn merge(self, other: ExitCode) -> ExitCode {
        if (self as u8) >= (other as u8) {
            self
        } else {
            other
        }
    }

    /// The textual name for diagnostic rendering. Distinct from
    /// [`std::fmt::Debug`] only because CI tooling expects
    /// `SCREAMING_SNAKE_CASE`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::SnapshotDiffOrUnexpected => "SNAPSHOT_DIFF_OR_UNEXPECTED",
            Self::SnapshotMissing => "SNAPSHOT_MISSING",
            Self::Timeout => "TIMEOUT",
            Self::MemoryExhausted => "MEMORY_EXHAUSTED",
            Self::WorkerCrashed => "WORKER_CRASHED",
            Self::SnapshotDiffTooLarge => "SNAPSHOT_DIFF_TOO_LARGE",
            Self::MalformedDiagnostic => "MALFORMED_DIAGNOSTIC",
            Self::CleanupResidue => "CLEANUP_RESIDUE",
            Self::ConfigInvalid => "CONFIG_INVALID",
            Self::DylibBuildFailed => "DYLIB_BUILD_FAILED",
            Self::DylibNotFound => "DYLIB_NOT_FOUND",
            Self::ToolchainDrift => "TOOLCHAIN_DRIFT",
            Self::CrateLoadFailed => "CRATE_LOAD_FAILED",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbering is pinned so accidental reordering of variants fails
    /// tests rather than silently changing the CLI contract.
    #[test]
    fn spec_numbering_is_stable() {
        assert_eq!(ExitCode::Ok as u8, 0);
        assert_eq!(ExitCode::SnapshotDiffOrUnexpected as u8, 1);
        assert_eq!(ExitCode::SnapshotMissing as u8, 2);
        assert_eq!(ExitCode::Timeout as u8, 3);
        assert_eq!(ExitCode::MemoryExhausted as u8, 4);
        assert_eq!(ExitCode::WorkerCrashed as u8, 5);
        assert_eq!(ExitCode::SnapshotDiffTooLarge as u8, 6);
        assert_eq!(ExitCode::MalformedDiagnostic as u8, 7);
        assert_eq!(ExitCode::CleanupResidue as u8, 8);
        assert_eq!(ExitCode::ConfigInvalid as u8, 64);
        assert_eq!(ExitCode::DylibBuildFailed as u8, 65);
        assert_eq!(ExitCode::DylibNotFound as u8, 66);
        assert_eq!(ExitCode::ToolchainDrift as u8, 67);
        assert_eq!(ExitCode::CrateLoadFailed as u8, 68);
        assert_eq!(ExitCode::CrateLoadFailed.name(), "CRATE_LOAD_FAILED");
    }

    #[test]
    fn merge_takes_maximum() {
        assert_eq!(
            ExitCode::Timeout.merge(ExitCode::SnapshotDiffOrUnexpected),
            ExitCode::Timeout
        );
        assert_eq!(
            ExitCode::CleanupResidue.merge(ExitCode::WorkerCrashed),
            ExitCode::CleanupResidue
        );
        assert_eq!(
            ExitCode::ConfigInvalid.merge(ExitCode::CleanupResidue),
            ExitCode::ConfigInvalid
        );
        assert_eq!(ExitCode::Ok.merge(ExitCode::Ok), ExitCode::Ok);
    }
}
