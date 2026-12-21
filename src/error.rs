//! Crate-wide error type.
//!
//! Two categories are represented:
//!
//! - **Internal errors** — I/O failures, parse failures, and malformed
//!   invocations that are not fixture-level outcomes. These keep enough
//!   context for a developer to debug quickly.
//! - **Session outcomes** — the `Outcome::*` values surfaced to users
//!   (`CONFIG_INVALID`, `DYLIB_BUILD_FAILED`, `DYLIB_NOT_FOUND`,
//!   `TOOLCHAIN_DRIFT`, `CRATE_LOAD_FAILED`, `MANIFEST_CORRUPT`,
//!   `CLEANUP_RESIDUE`).
//!   These map to an [`crate::exit::ExitCode`] and a stable diagnostic message
//!   that `main` prints before exiting.
//!
//! ## Why one type
//!
//! `cargo-lihaaf` is one process per invocation with one `main` that has to
//! convert failures into exit codes. Splitting into per-module types adds plumbing
//! without simplifying control flow. A single `enum Error` keeps the conversion
//! straightforward and explicit.

use std::fmt;
use std::io;
use std::path::PathBuf;

/// Crate-wide error type.
///
/// `Session(_)` is the session-level path. Everything else is an internal
/// failure that bubbles up through `?` and is rendered to stderr by
/// `main` before exiting.
///
/// `#[non_exhaustive]`: a `match` needs a wildcard arm. Its struct-like
/// variants are `#[non_exhaustive]` too, so a pattern naming their fields
/// needs `..`; [`Error::Session`] is a tuple variant whose one field is
/// frozen. [`Error::exit_code`] classifies every variant, including ones
/// added later, and [`Error::process_exit_status`] gives the status the
/// `cargo lihaaf` process exits with.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A session-level outcome reached before any fixture ran. The
    /// binary's exit code is derived from the wrapped
    /// `Outcome::exit_code()`; the diagnostic is printed to stderr
    /// verbatim.
    ///
    /// The shape of this variant is frozen: it holds exactly one
    /// [`Outcome`], so `Error::Session(outcome)` patterns keep compiling
    /// across releases. More about a session-level failure goes into the
    /// `Outcome`, whose variants are `#[non_exhaustive]`.
    Session(Outcome),

    /// A session-level outcome reached while fixtures were running
    /// (`TOOLCHAIN_DRIFT`, a freshness drift, or `CRATE_LOAD_FAILED`).
    ///
    /// `report` holds every verdict reached before the failure — the
    /// suites that finished (listed in `report.suites_run`) and the
    /// fixtures of the interrupted suite that completed — including
    /// snapshots already blessed, and lists every other selected fixture
    /// in `report.unfinished` with the reason it has no verdict. The
    /// session prints that partial summary before returning; the exit code
    /// is the outcome's. When an environment failure and a freshness drift
    /// stop one dispatch together, `outcome` is the more severe
    /// `CRATE_LOAD_FAILED` and `concurrent` the drift; the error's message
    /// renders both.
    #[non_exhaustive]
    Interrupted {
        /// What stopped the session: the most severe outcome dispatch
        /// reached.
        outcome: Outcome,
        /// The verdicts reached before the failure, and the fixtures
        /// without one.
        report: Box<crate::session::Report>,
        /// A less severe outcome the same dispatch reached at the same
        /// time (a freshness drift beside an environment failure), often
        /// the reason for `outcome`; `None` when there was none.
        concurrent: Option<Box<Outcome>>,
    },

    /// Filesystem / I/O failure. The path that was being touched is
    /// preserved so error messages name what failed.
    #[non_exhaustive]
    Io {
        /// The OS error.
        source: io::Error,
        /// What was being attempted ("read manifest", "spawn rustc", …).
        context: String,
        /// Optional path, when one is in scope.
        path: Option<PathBuf>,
    },

    /// `Cargo.toml` could not be parsed as TOML. This is distinct from
    /// `Outcome::ConfigInvalid` because the latter assumes TOML parsing
    /// succeeded and points to a specific key-level issue.
    #[non_exhaustive]
    TomlParse {
        /// The path that failed to parse.
        path: PathBuf,
        /// Human-readable parse error.
        message: String,
    },

    /// JSON decode failure (manifest reads, `cargo --message-format=json`
    /// stream, etc.). Treated as internal — the user typically did not
    /// produce the JSON.
    #[non_exhaustive]
    JsonParse {
        /// What was being parsed.
        context: String,
        /// Decoder's message.
        message: String,
    },

    /// Subprocess (`cargo`, `rustc`) could not be spawned at all
    /// (binary not found, permission denied). Distinct from a non-zero
    /// exit, which is a normal session outcome.
    #[non_exhaustive]
    SubprocessSpawn {
        /// The program name.
        program: String,
        /// The OS error.
        source: io::Error,
    },

    /// The command line cannot be used: clap rejected it, or lihaaf found
    /// a combination of flags or values it cannot run (a compat-mode flag
    /// without `--compat`, `--package` naming no workspace member, `jobs`
    /// of 0). Also returned, with status `0`, for `--help` and
    /// `--version`, which print and stop. The process exits with
    /// `clap_exit_code` (see [`Error::process_exit_status`]).
    #[non_exhaustive]
    Cli {
        /// The process status, as clap assigns it: `0` after `--help` or
        /// `--version`, `2` for a usage error.
        clap_exit_code: i32,
        /// The diagnostic. [`crate::cli::parse_from`] prints it before
        /// returning; the binary prints it for errors returned later.
        message: String,
    },

    /// The upstream `Cargo.toml` declared a `[patch.crates-io.<self>]`
    /// entry that compat-mode's Option H self-patch policy cannot
    /// safely overwrite — the entry targets a vendored fork (`path`
    /// resolves to a non-root directory), a git source, or both.
    ///
    /// Surfaced by the compat overlay materializer's Rule 4 (REJECT)
    /// branch. The §3.3 envelope renders this as an overlay-stage
    /// error; the operator sees the structured message verbatim so
    /// they can resolve by reshaping their upstream's
    /// `[patch.crates-io]` table or filing an issue with the manifest
    /// shape they need.
    ///
    /// See `src/compat/overlay.rs::apply_self_patch_policy` for the
    /// 4-rule decision tree.
    #[non_exhaustive]
    CompatPatchOverrideConflict {
        /// The crate name (the upstream's `[package].name`) keying the
        /// rejected `[patch.crates-io.<crate_name>]` entry.
        crate_name: String,
        /// A `Debug` rendering of the upstream's existing entry, so the
        /// operator can see exactly what compat-mode refused to
        /// overwrite.
        upstream_entry: String,
        /// Human-readable explanation of what compat-mode would have
        /// done (Rule 1 INJECT / Rule 2 REMAP) and why the upstream's
        /// existing entry blocks it.
        expected_resolution: String,
    },

    /// Staged package-root mirror step failed.
    ///
    /// After the overlay manifest is written to
    /// `<upstream>/target/lihaaf-overlay/Cargo.toml`, the materializer
    /// creates symlinks (or copies on platforms where symlinks are
    /// unavailable) for each top-level entry in the upstream package
    /// directory so build scripts can read package-root files via
    /// `CARGO_MANIFEST_DIR` / cwd. This variant surfaces when an
    /// individual symlink, copy, or stale-state reconcile step fails
    /// during that pass.
    ///
    /// See `src/compat/overlay.rs::mirror_upstream_into_overlay` and
    /// issues #40 / #47 for the build-script file-access failure shapes
    /// the mirror resolves.
    #[non_exhaustive]
    OverlayMirrorFailed {
        /// The upstream entry path that was being mirrored (e.g.
        /// `/work/cxx/src` for `<upstream>/src`).
        upstream_entry: PathBuf,
        /// The destination path inside the staged overlay (e.g.
        /// `/work/cxx/target/lihaaf-overlay/src`).
        staged_target: PathBuf,
        /// Human-readable description of which stage failed (symlink
        /// creation, copy fallback, stale-state removal, post-condition
        /// assertion).
        stage: String,
        /// The OS-level I/O error, when one is in scope. `None` for
        /// post-condition assertion failures that report a structural
        /// mismatch rather than an `io::Error`.
        source: Option<io::Error>,
    },
}

/// Session-level outcomes: failures that end a session instead of
/// producing a per-fixture verdict.
///
/// Most stop the session before any fixture runs (configuration, build,
/// dylib discovery). `ToolchainDrift`, `FreshnessDrift`, and
/// `CrateLoadFailed` are detected while fixtures run.
///
/// `#[non_exhaustive]`, like each variant: a `match` needs a wildcard
/// arm, and a pattern naming a variant's fields needs `..`;
/// [`Outcome::exit_code`] covers every variant.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Outcome {
    /// `[package.metadata.lihaaf]` missing or invalid.
    #[non_exhaustive]
    ConfigInvalid {
        /// Human-readable diagnostic naming the offending key + the
        /// allowed shape.
        message: String,
    },

    /// The dylib build returned non-zero.
    #[non_exhaustive]
    DylibBuildFailed {
        /// The cargo invocation as a single line for the user to copy.
        invocation: String,
        /// Captured stderr verbatim.
        stderr: String,
    },

    /// `cargo metadata --no-deps` failed. lihaaf runs it before the first
    /// build, to find the package's workspace and the target directory
    /// Cargo uses, and the packages outside the workspace its path
    /// dependencies name (and theirs, in turn), and after a suite build, to
    /// read the dependency declarations it resolves `extern_crates` /
    /// `dev_deps` entries against. Shares `DYLIB_BUILD_FAILED` with
    /// [`Outcome::DylibBuildFailed`]: Cargo could not describe the build,
    /// and no fixture ran.
    #[non_exhaustive]
    CargoMetadataFailed {
        /// The `cargo metadata` invocation as a single line, for repro.
        invocation: String,
        /// Captured stderr verbatim.
        stderr: String,
        /// What lihaaf ran it to read, and so cannot read now, as the
        /// message names it: the package's workspace and dependency
        /// declarations, or the path dependencies of a package that a path
        /// dependency names.
        reading: String,
    },

    /// cargo succeeded but no `compiler-artifact` message named the
    /// dylib package matching `dylib_crate`.
    #[non_exhaustive]
    DylibNotFound {
        /// The cargo invocation, for repro.
        invocation: String,
        /// The crate name that was searched for.
        crate_name: String,
    },

    /// cargo reported more than one `dylib` artifact compiled for the
    /// target for the package `dylib_crate`, so lihaaf cannot tell which
    /// one fixtures should link. Shares `DYLIB_NOT_FOUND` with
    /// [`Outcome::DylibNotFound`]: no single dylib was identified.
    #[non_exhaustive]
    DylibAmbiguous {
        /// The cargo invocation, for repro.
        invocation: String,
        /// The package that was searched for.
        crate_name: String,
        /// Every matching artifact Cargo reported.
        artifacts: Vec<PathBuf>,
    },

    /// Captured rustc identity at fixture-dispatch time differs from the
    /// identity captured at dylib build time, on any field of the
    /// four-field drift key (release_line, host, commit_hash, sysroot).
    /// The `original` and `current` strings are pre-rendered multi-line
    /// keys (see `toolchain::format_drift_key`), so a host /
    /// commit_hash / sysroot drift produces a diagnostic that names
    /// the differing dimension rather than echoing identical release
    /// lines.
    #[non_exhaustive]
    ToolchainDrift {
        /// Rendered four-field key captured at startup.
        original: String,
        /// Rendered four-field key observed at dispatch.
        current: String,
    },

    /// One of the tracked freshness invariants drifted between the
    /// per-session snapshot and a dispatch. It maps onto `TOOLCHAIN_DRIFT`
    /// because both indicate stale-cache or stale-toolchain state.
    /// All invariants point to "the dylib or the
    /// toolchain built against is no longer the one about to
    /// be linked"). The `invariant` label names which of the four drifted
    /// in stable form (`managed_dylib_path` / `dylib_mtime` /
    /// `dylib_sha256` / `rustc_release`); the `detail` is a
    /// pre-rendered diagnostic body.
    #[non_exhaustive]
    FreshnessDrift {
        /// Stable identifier for the invariant that drifted.
        invariant: String,
        /// Pre-rendered diagnostic body — see
        /// `freshness::FreshnessFailure::detail` for the upstream renderer.
        detail: String,
    },

    /// The fixture environment lihaaf built is unusable: a fixture's
    /// rustc could not load a crate lihaaf supplies to every fixture (the
    /// dylib crate, an `extern_crates` / `dev_deps` entry, one of their
    /// dependencies, or a standard-library crate), saw two different builds
    /// of one crate, could not link the fixture, write its output, or link
    /// one copy of a crate, or failed before reporting any compiler
    /// diagnostic. [`CrateLoadCause`] says which.
    ///
    /// lihaaf supplies every crate a fixture can see, so the fixture's
    /// output — and every later fixture's — would describe that breakage
    /// rather than the code under test. Dispatch stops at the first
    /// occurrence; the output is never compared against a snapshot and
    /// never blessed, so an environment failure cannot pass as `OK` or
    /// be recorded by `--bless`.
    #[non_exhaustive]
    CrateLoadFailed {
        /// Name of the suite whose fixture failed.
        suite: String,
        /// Fixture path relative to the crate root.
        fixture: String,
        /// What rustc reported, classified.
        cause: CrateLoadCause,
        /// The rendered rustc diagnostics that identified the failure (or
        /// rustc's raw stderr, for [`CrateLoadCause::NoDiagnostic`]).
        diagnostics: String,
    },
}

/// Why a fixture's rustc run was classified as [`Outcome::CrateLoadFailed`].
///
/// Each cause maps to specific advice in the outcome's rendered message.
/// `#[non_exhaustive]`: a `match` needs a wildcard arm, and a pattern
/// naming the fields of [`CrateLoadCause::DuplicateCrate`] needs `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CrateLoadCause {
    /// rustc could not find a crate lihaaf supplies (E0463 naming the
    /// dylib crate, an `extern_crates` / `dev_deps` entry, or one of their
    /// dependencies), or an `--extern` file lihaaf passed does not exist.
    MissingCrate,
    /// rustc could not find a standard-library crate (`std`, `core`,
    /// `alloc`, `proc_macro`, or `test`) for the host: the toolchain
    /// installation is incomplete.
    MissingStandardLibrary,
    /// A supplied library was compiled by a different rustc, or against a
    /// different build of one of its own dependencies (E0514, E0460).
    CompilerMismatch,
    /// A supplied library was compiled for a different target (E0461).
    TargetMismatch,
    /// A supplied library is unreadable, the wrong kind of library, or
    /// indistinguishable from another one (E0462, E0464, E0519, E0523,
    /// E0786).
    InvalidLibrary,
    /// rustc reported that two different builds of one crate met in the
    /// fixture's dependency graph (its "multiple different versions of
    /// crate" note).
    #[non_exhaustive]
    DuplicateCrate {
        /// The crate rustc named.
        crate_name: String,
        /// The choice an `extern_crates` / `dev_deps` entry's
        /// `@<version>` made, when that entry supplied the crate and the
        /// suite's build holds other builds of it; `None` otherwise.
        /// Boxed to keep [`Outcome`] (and so every `Result<_, Error>`)
        /// small.
        selection: Option<Box<VersionSelection>>,
    },
    /// rustc exited with an error status without reporting any error
    /// diagnostic other than its closing "aborting due to" summary: it
    /// failed before it could compile the fixture, for example because an
    /// argument lihaaf passed was unusable.
    NoDiagnostic,
    /// rustc compiled the fixture but could not link it: the linker it
    /// runs failed, is missing, or could not be started.
    LinkerFailed,
    /// rustc could not write the fixture's output into the work directory
    /// lihaaf gave it (a full disk, missing permissions).
    OutputUnwritable,
    /// A crate the fixture links is available only in a form rustc cannot
    /// combine with the others — its "cannot satisfy dependencies so `std`
    /// only shows up once" — typically a library that carries its own copy
    /// of the standard library.
    #[non_exhaustive]
    LinkageConflict {
        /// The crate rustc named.
        crate_name: String,
    },
}

/// The build an `extern_crates` / `dev_deps` entry's `@<version>` chose
/// among several builds of one crate in a suite's build graph.
///
/// [`CrateLoadCause::DuplicateCrate`] carries it when the duplicated crate
/// is the one such an entry supplied: the fixture then mixed the selected
/// build with another build that a crate it uses (typically the dylib
/// crate) was compiled against, and the fix is to select that build.
/// `#[non_exhaustive]`: values come from lihaaf.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct VersionSelection {
    /// The entry as written (`leaf@0.1`).
    pub entry: String,
    /// The version of the build the entry selected (`0.1.0`).
    pub version: String,
    /// The versions of the crate's other builds in the suite's graph, in
    /// ascending order.
    pub other_versions: Vec<String>,
    /// Entries that select one of those other builds instead, each checked
    /// to resolve to it (`leaf@0.2`); empty when no version tells the
    /// builds apart.
    pub suggestions: Vec<String>,
}

impl VersionSelection {
    /// A selection made by `entry`, which picked `version` while the
    /// graph also held `other_versions`, which `suggestions` select.
    pub(crate) fn new(
        entry: String,
        version: String,
        other_versions: Vec<String>,
        suggestions: Vec<String>,
    ) -> Self {
        Self {
            entry,
            version,
            other_versions,
            suggestions,
        }
    }
}

impl CrateLoadCause {
    /// One-line description used as the outcome's headline.
    pub(crate) fn summary(&self) -> String {
        match self {
            Self::MissingCrate => "rustc could not find a crate lihaaf supplies to fixtures".into(),
            Self::MissingStandardLibrary => {
                "rustc could not find the standard library for the host".into()
            }
            Self::CompilerMismatch => "rustc found a supplied library built by a different \
                 compiler, or against a different build of one of its dependencies"
                .into(),
            Self::TargetMismatch => {
                "rustc found a supplied library built for a different target".into()
            }
            Self::InvalidLibrary => "rustc could not use a library lihaaf supplies (unreadable, \
                 the wrong kind, or indistinguishable from another)"
                .into(),
            Self::DuplicateCrate { crate_name, .. } => format!(
                "rustc saw two different builds of crate `{crate_name}` in the fixture's \
                 dependency graph"
            ),
            Self::NoDiagnostic => "rustc failed without reporting a compiler diagnostic".into(),
            Self::LinkerFailed => "rustc compiled the fixture but could not link it".into(),
            Self::OutputUnwritable => {
                "rustc could not write the fixture's output into lihaaf's work directory".into()
            }
            Self::LinkageConflict { crate_name } => {
                format!("rustc could not link one copy of crate `{crate_name}` into the fixture")
            }
        }
    }

    /// The cause-specific "what to do" line.
    fn advice(&self) -> String {
        match self {
            Self::MissingCrate => "a library lihaaf supplies is missing — another process may \
                 have removed a build artifact, or lihaaf could not use one Cargo built (an \
                 earlier `ignoring Cargo artifact` warning names it and why). Re-run with \
                 `--no-cache` to rebuild the suite from scratch."
                .into(),
            Self::MissingStandardLibrary => "the active toolchain has no standard library for \
                 the host target. Reinstall the toolchain, or run `rustup component add \
                 rust-std`."
                .into(),
            Self::CompilerMismatch => "a library was compiled by a different rustc or is stale. \
                 lihaaf builds the dylib and compiles fixtures with one compiler (`RUSTC`, else \
                 `CARGO_BUILD_RUSTC`, else `rustc` on `PATH`), so check that a `RUSTC_WRAPPER` does not run another \
                 compiler and that `cargo` and `rustc` resolve to the same toolchain \
                 (`RUSTUP_TOOLCHAIN`, `rust-toolchain.toml`), then re-run with `--no-cache`."
                .into(),
            Self::TargetMismatch => "lihaaf builds for the host target that `rustc -vV` reports; \
                 a library built for another target means Cargo used a different toolchain. \
                 Make sure `cargo` and `rustc` resolve to the same toolchain, then re-run with \
                 `--no-cache`."
                .into(),
            Self::InvalidLibrary => "a library is corrupt or two libraries cannot be told apart. \
                 Re-run with `--no-cache` to rebuild the suite from scratch."
                .into(),
            Self::DuplicateCrate {
                crate_name,
                selection: Some(selection),
            } => {
                let change = if selection.suggestions.is_empty() {
                    "No version tells those builds apart, so a selector cannot choose one: \
                     declare the build that crate links as a dependency of the dylib crate, or \
                     collect it with build_targets = [\"tests\"], and list its key."
                        .to_string()
                } else {
                    format!(
                        "Change the entry to the build that crate links, for example {}.",
                        selection
                            .suggestions
                            .iter()
                            .map(|suggestion| format!("\"{suggestion}\""))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    )
                };
                format!(
                    "fixtures received `{crate_name}` {version}, the build the entry \"{entry}\" \
                     selects, but the fixture also uses a crate compiled against another build of \
                     `{crate_name}` in the suite's graph ({others}) — typically the dylib crate. \
                     {change}",
                    version = selection.version,
                    entry = selection.entry,
                    others = selection.other_versions.join(", "),
                )
            }
            Self::DuplicateCrate { crate_name, .. } => format!(
                "fixtures received one build of `{crate_name}` while a crate they use was \
                 compiled against another. Re-run with `--no-cache`; if it persists, report \
                 it with the `--verbose` output."
            ),
            Self::NoDiagnostic => "rustc could not start compiling the fixture. The invocation \
                 and rustc's output above show which argument or file it rejected."
                .into(),
            Self::LinkerFailed => "the linker rustc runs (`cc` unless a configuration names \
                 another) failed or is missing, and its output is quoted above. A native library \
                 that a crate the dylib links needs at link time may be missing from the search \
                 path, or the linker is not installed. If the fixture's own code calls a function \
                 nothing defines, fix the fixture."
                .into(),
            Self::OutputUnwritable => "rustc writes each fixture's binary under the target \
                 directory's `lihaaf-session-*` directory. Make sure the target directory's \
                 filesystem has free space and is writable, then run again."
                .into(),
            Self::LinkageConflict { crate_name } => format!(
                "a library lihaaf supplies carries its own copy of `{crate_name}`, or exists only \
                 in a form the fixture cannot link with the others. The dylib must link the \
                 standard library dynamically: lihaaf adds `-C prefer-dynamic` to the compiler \
                 flags Cargo resolves for its build, so check that none of your flags overrides \
                 it, then re-run with `--no-cache`."
            ),
        }
    }
}

impl Outcome {
    /// Map the outcome to its exit code.
    pub fn exit_code(&self) -> crate::exit::ExitCode {
        match self {
            Self::ConfigInvalid { .. } => crate::exit::ExitCode::ConfigInvalid,
            Self::DylibBuildFailed { .. } | Self::CargoMetadataFailed { .. } => {
                crate::exit::ExitCode::DylibBuildFailed
            }
            Self::DylibNotFound { .. } | Self::DylibAmbiguous { .. } => {
                crate::exit::ExitCode::DylibNotFound
            }
            Self::ToolchainDrift { .. } => crate::exit::ExitCode::ToolchainDrift,
            // Freshness drift maps to the same exit code as TOOLCHAIN_DRIFT:
            // both indicate the dylib/toolchain state changed mid-session and
            // CI scripts usually treat this as "rebuild cache and re-run."
            Self::FreshnessDrift { .. } => crate::exit::ExitCode::ToolchainDrift,
            Self::CrateLoadFailed { .. } => crate::exit::ExitCode::CrateLoadFailed,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigInvalid { message } => {
                write!(f, "lihaaf: configuration invalid:\n{message}")
            }
            Self::DylibBuildFailed { invocation, stderr } => {
                write!(
                    f,
                    "lihaaf: dylib build failed.\n  invocation: {invocation}\n  cargo stderr:\n{stderr}"
                )
            }
            Self::CargoMetadataFailed {
                invocation,
                stderr,
                reading,
            } => {
                write!(
                    f,
                    "lihaaf: `cargo metadata` failed, so lihaaf cannot read {reading}.\n  \
                     invocation: {invocation}\n  cargo stderr:\n{stderr}"
                )
            }
            Self::DylibNotFound {
                invocation,
                crate_name,
            } => {
                write!(
                    f,
                    "lihaaf: cargo succeeded but emitted no `compiler-artifact` message naming the `dylib` artifact for `{crate_name}`.\n  invocation: {invocation}\n  Re-check `dylib_crate` in `[package.metadata.lihaaf]` matches a workspace member."
                )
            }
            Self::DylibAmbiguous {
                invocation,
                crate_name,
                artifacts,
            } => {
                write!(
                    f,
                    "lihaaf: cargo reported {} `dylib` artifacts for package `{crate_name}`, so lihaaf cannot tell which one fixtures should link:",
                    artifacts.len()
                )?;
                for artifact in artifacts {
                    write!(f, "\n    {}", artifact.display())?;
                }
                write!(
                    f,
                    "\n  invocation: {invocation}\n  Make sure only one package in the build graph is named `{crate_name}`."
                )
            }
            Self::ToolchainDrift { original, current } => {
                // The `original` / `current` strings are multi-line
                // four-field keys. Indent every line by four spaces so
                // the rendered output keeps a clear visual hierarchy
                // and CI grep patterns can anchor on the labels rather
                // than the line shape.
                let indent = |s: &str| {
                    s.lines()
                        .map(|l| format!("    {l}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                write!(
                    f,
                    "lihaaf: rustc toolchain drifted mid-session.\n  original (at dylib build):\n{}\n  current (at dispatch):\n{}\nRe-run `cargo lihaaf` to rebuild against the current toolchain.",
                    indent(original),
                    indent(current),
                )
            }
            Self::FreshnessDrift { invariant, detail } => {
                write!(
                    f,
                    "lihaaf: freshness invariant `{invariant}` drifted mid-session.\n  {detail}\nRe-run `cargo lihaaf` to rebuild against the current dylib + toolchain."
                )
            }
            Self::CrateLoadFailed {
                suite,
                fixture,
                cause,
                diagnostics,
            } => {
                let indented = if diagnostics.trim().is_empty() {
                    "    (rustc wrote nothing to stderr)".to_string()
                } else {
                    diagnostics
                        .lines()
                        .map(|l| format!("    {l}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                write!(
                    f,
                    "lihaaf: CRATE_LOAD_FAILED: {summary} (suite \"{suite}\", fixture {fixture}).\n  rustc reported:\n{indented}\nThis is a harness environment failure, not a fixture diagnostic: lihaaf stopped dispatching fixtures, and no snapshot was compared or written for this fixture.\nFix: {advice}\nRe-run with `--verbose` to print the rustc invocation.",
                    summary = cause.summary(),
                    advice = cause.advice(),
                )
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(o)
            | Self::Interrupted {
                outcome: o,
                concurrent: None,
                ..
            } => write!(f, "{o}"),
            Self::Interrupted {
                outcome,
                concurrent: Some(concurrent),
                ..
            } => write!(
                f,
                "{outcome}\nlihaaf: at the same time, dispatch found this as well (the exit code \
                 follows the failure above):\n{concurrent}"
            ),
            Self::Io {
                source,
                context,
                path,
            } => match path {
                Some(p) => write!(f, "{context}: {} ({source})", p.display()),
                None => write!(f, "{context} ({source})"),
            },
            Self::TomlParse { path, message } => {
                write!(f, "failed to parse {}: {message}", path.display())
            }
            Self::JsonParse { context, message } => {
                write!(f, "failed to parse JSON ({context}): {message}")
            }
            Self::SubprocessSpawn { program, source } => {
                write!(f, "failed to spawn `{program}`: {source}")
            }
            Self::Cli { message, .. } => write!(f, "{message}"),
            Self::CompatPatchOverrideConflict {
                crate_name,
                upstream_entry,
                expected_resolution,
            } => {
                write!(
                    f,
                    "compat overlay: upstream [patch.crates-io.{crate_name}] entry {upstream_entry} cannot be safely overwritten.\n  {expected_resolution}"
                )
            }
            Self::OverlayMirrorFailed {
                upstream_entry,
                staged_target,
                stage,
                source,
            } => match source {
                Some(e) => write!(
                    f,
                    "compat overlay mirror failed in stage `{stage}` mirroring `{}` → `{}` ({e})",
                    upstream_entry.display(),
                    staged_target.display()
                ),
                None => write!(
                    f,
                    "compat overlay mirror failed in stage `{stage}` mirroring `{}` → `{}`",
                    upstream_entry.display(),
                    staged_target.display()
                ),
            },
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::SubprocessSpawn { source, .. } => Some(source),
            Self::OverlayMirrorFailed {
                source: Some(s), ..
            } => Some(s),
            _ => None,
        }
    }
}

impl Error {
    /// Convenience: wrap an `io::Error` with context + optional path.
    pub fn io(source: io::Error, context: impl Into<String>, path: Option<PathBuf>) -> Self {
        Self::Io {
            source,
            context: context.into(),
            path,
        }
    }

    /// The error for `error`, a failure to open, create, or remove one of
    /// lihaaf's own directories at `path`: `CONFIG_INVALID` naming an
    /// entry there that is not a directory holding lihaaf's marker (see
    /// [`not_owned`]), an [`Error::Io`] with `context` otherwise.
    pub(crate) fn owned_dir(
        error: crate::managed_fs::OwnedDirError,
        context: impl Into<String>,
        path: PathBuf,
    ) -> Self {
        match error {
            crate::managed_fs::OwnedDirError::NotOwned(entry) => not_owned(&[entry]),
            crate::managed_fs::OwnedDirError::Io(source) => Self::io(source, context, Some(path)),
        }
    }

    /// Convenience constructor for [`Error::OverlayMirrorFailed`].
    ///
    /// `stage` is a short human-readable label naming which step failed
    /// (e.g. `"symlink"`, `"copy-fallback"`, `"stale-removal"`,
    /// `"post-condition-assertion"`); see
    /// `src/compat/overlay.rs::mirror_upstream_into_overlay` for the
    /// enumerated stages.
    pub fn overlay_mirror_failed(
        upstream_entry: PathBuf,
        staged_target: PathBuf,
        stage: impl Into<String>,
        source: Option<io::Error>,
    ) -> Self {
        Self::OverlayMirrorFailed {
            upstream_entry,
            staged_target,
            stage: stage.into(),
            source,
        }
    }
}

/// The process status of a command line lihaaf cannot use: clap's, which
/// lihaaf keeps for its own usage errors too.
const USAGE_STATUS: u8 = 2;

impl Error {
    /// The error's place in the exit-code catalog ([`crate::ExitCode`]).
    ///
    /// A session outcome ([`Error::Session`], [`Error::Interrupted`]) maps
    /// to its outcome's code. [`Error::Cli`] is not a session outcome: it
    /// is [`crate::ExitCode::Ok`] after `--help` or `--version`, and
    /// [`crate::ExitCode::ConfigInvalid`] for a usage error (nothing ran),
    /// but the process exits with clap's status instead — `2` for a usage
    /// error, which is outside the catalog — so a caller that exits with a
    /// status uses [`Error::process_exit_status`]. Every other error is
    /// `CONFIG_INVALID` (64): it happened before fixtures could run, and
    /// there are no fixture verdicts to interpret.
    pub fn exit_code(&self) -> crate::exit::ExitCode {
        match self {
            Self::Session(o) | Self::Interrupted { outcome: o, .. } => o.exit_code(),
            Self::Cli {
                clap_exit_code: 0, ..
            } => crate::exit::ExitCode::Ok,
            _ => crate::exit::ExitCode::ConfigInvalid,
        }
    }

    /// The status the `cargo lihaaf` process exits with for this error.
    ///
    /// [`Error::Cli`] exits with the status it carries — clap's: `0` after
    /// `--help` or `--version`, `2` for a command line lihaaf cannot use,
    /// whether clap or lihaaf rejected it. (`2` is also `SNAPSHOT_MISSING`
    /// for a session that ran; a usage error prints its diagnostic and
    /// runs nothing.) Every other error exits with [`Error::exit_code`].
    /// The binary maps every error it reports through this one function,
    /// whether it came from [`crate::cli::parse_from`], [`crate::run`], or
    /// compat mode.
    pub fn process_exit_status(&self) -> u8 {
        match self {
            Self::Cli { clap_exit_code, .. } => {
                u8::try_from(*clap_exit_code).unwrap_or(USAGE_STATUS)
            }
            other => other.exit_code() as u8,
        }
    }
}

/// A `CONFIG_INVALID` message in the one shape every configuration error
/// takes: what is wrong, a `Why this matters:` line, and a `Fix:` line,
/// then any further lines (notes, the spelling rule).
///
/// The constructor takes all three parts, so no message built through it
/// can lack the reason or the fix. A fix that names a selector, a key, or a
/// feature is computed from the same model that rejected the entry, and is
/// checked to resolve before it is offered (see
/// `crate::dylib::DependencyArtifacts::fixture_dependencies`).
#[derive(Debug, Clone)]
pub(crate) struct ConfigDiagnostic {
    problem: String,
    why: String,
    fix: String,
    tail: Vec<String>,
}

impl ConfigDiagnostic {
    /// A message saying `problem`, why it matters (`why`), and what to do
    /// (`fix`). `fix` is rendered after `Fix: `, so it starts in lowercase
    /// unless it starts with a name.
    pub(crate) fn new(
        problem: impl Into<String>,
        why: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            problem: problem.into(),
            why: why.into(),
            fix: fix.into(),
            tail: Vec::new(),
        }
    }

    /// Add a `Note: <note>` line after the fix.
    pub(crate) fn note(mut self, note: impl Into<String>) -> Self {
        self.tail.push(format!("Note: {}", note.into()));
        self
    }

    /// Add `text` as a line of its own after the fix and the lines added
    /// before it.
    pub(crate) fn detail(mut self, text: impl Into<String>) -> Self {
        self.tail.push(text.into());
        self
    }

    /// The rendered message.
    pub(crate) fn message(&self) -> String {
        let mut message = format!(
            "{}\nWhy this matters: {}\nFix: {}",
            self.problem, self.why, self.fix
        );
        for line in &self.tail {
            message.push('\n');
            message.push_str(line);
        }
        message
    }

    /// The message as an [`Outcome::ConfigInvalid`] error.
    pub(crate) fn into_error(self) -> Error {
        Error::Session(Outcome::ConfigInvalid {
            message: self.message(),
        })
    }
}

/// The `CONFIG_INVALID` error for `entries`, each something other than a
/// directory holding lihaaf's marker at the name of one of its directories
/// (see [`crate::managed_fs::OwnedDir`]): the run stops before anything in
/// or behind them is written or removed, and the message says how to clear
/// them, also for the directories a release that wrote no marker left.
pub(crate) fn not_owned(entries: &[crate::managed_fs::NotOwned]) -> Error {
    let (heading, names, verb) = if entries.len() == 1 {
        (
            "This entry",
            "the name of one of lihaaf's directories",
            "is",
        )
    } else {
        ("These entries", "the names of lihaaf's directories", "are")
    };
    ConfigDiagnostic::new(
        format!(
            "{heading}, at {names}, {verb} not marked as lihaaf's own:\n{}",
            entries
                .iter()
                .map(|entry| format!("  - {entry}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        format!(
            "lihaaf writes into a directory at one of its names, or removes one with everything \
             in it, only while the directory holds the `{marker}` file lihaaf writes into the \
             directories it creates; without it, the entry may be one of yours, holding your \
             files, which `--no-cache` or the next run would delete or overwrite, so lihaaf \
             leaves it as it is.",
            marker = crate::managed_fs::OWNERSHIP_MARKER
        ),
        "remove or rename each entry (keeping what you need from it), and lihaaf creates its own \
         directory there. lihaaf releases before 0.3.0 wrote no marker: delete the directories \
         one of them left — `target/lihaaf/` and `target/lihaaf-build*/`, and compat mode's \
         `target/lihaaf-overlay/` — once by hand.",
    )
    .note(
        "a CI cache that restores the target directory from a run of an earlier lihaaf brings \
         such directories back; change the cache key, and any restore-key prefix that still \
         matches the old caches, once.",
    )
    .into_error()
}

/// Assert that `message` keeps the configuration diagnostic contract
/// [`ConfigDiagnostic`] renders: a `Why this matters:` line, then a
/// `Fix:` line that says something.
#[cfg(test)]
#[track_caller]
pub(crate) fn assert_config_diagnostic(message: &str) {
    let why = message
        .find("\nWhy this matters: ")
        .unwrap_or_else(|| panic!("no `Why this matters:` line in:\n{message}"));
    let fix = message
        .find("\nFix: ")
        .unwrap_or_else(|| panic!("no `Fix:` line in:\n{message}"));
    assert!(
        why < fix,
        "`Fix:` comes before `Why this matters:` in:\n{message}"
    );
    let advice = message[fix + "\nFix: ".len()..]
        .lines()
        .next()
        .unwrap_or("");
    assert!(
        !advice.trim().is_empty(),
        "an empty `Fix:` line in:\n{message}"
    );
}

/// `Result` alias used throughout the crate.
#[allow(dead_code)] // exported convenience alias; callers spell `Result<_, Error>` directly.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_load_failure_names_the_fixture_and_quotes_rustc() {
        let outcome = Outcome::CrateLoadFailed {
            suite: "spatial".into(),
            fixture: "tests/compile_fail/uses_consumer.rs".into(),
            cause: CrateLoadCause::MissingCrate,
            diagnostics: "error[E0463]: can't find crate for `consumer`\n  --> $DIR/x.rs:1:5\n"
                .into(),
        };
        assert_eq!(outcome.exit_code(), crate::exit::ExitCode::CrateLoadFailed);
        let rendered = outcome.to_string();
        assert!(
            rendered.starts_with("lihaaf: CRATE_LOAD_FAILED: "),
            "{rendered}"
        );
        assert!(
            rendered.contains("(suite \"spatial\", fixture tests/compile_fail/uses_consumer.rs)"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "\n    error[E0463]: can't find crate for `consumer`\n      --> $DIR/x.rs:1:5\n"
            ),
            "diagnostics are quoted line by line: {rendered}"
        );
        assert!(
            rendered.contains("no snapshot was compared or written"),
            "{rendered}"
        );
        assert!(
            rendered.contains("rustc could not find a crate lihaaf supplies"),
            "{rendered}"
        );
        assert!(rendered.contains("\nFix: "), "{rendered}");
    }

    fn rendered_for(cause: CrateLoadCause) -> String {
        Outcome::CrateLoadFailed {
            suite: "default".into(),
            fixture: "tests/compile_fail/x.rs".into(),
            cause,
            diagnostics: "error: something\n".into(),
        }
        .to_string()
    }

    /// Each cause renders its own headline and advice, so the operator is
    /// pointed at the actual problem instead of a generic rebuild hint.
    #[test]
    fn crate_load_advice_is_specific_to_the_cause() {
        let cases = [
            (
                CrateLoadCause::MissingStandardLibrary,
                "standard library for the host",
                "rustup component add rust-std",
            ),
            (
                CrateLoadCause::CompilerMismatch,
                "built by a different compiler",
                "resolve to the same toolchain",
            ),
            (
                CrateLoadCause::TargetMismatch,
                "built for a different target",
                "host target that `rustc -vV` reports",
            ),
            (
                CrateLoadCause::InvalidLibrary,
                "could not use a library",
                "cannot be told apart",
            ),
            (
                CrateLoadCause::DuplicateCrate {
                    crate_name: "leaf".into(),
                    selection: None,
                },
                "two different builds of crate `leaf`",
                "one build of `leaf`",
            ),
            (
                CrateLoadCause::NoDiagnostic,
                "without reporting a compiler diagnostic",
                "could not start compiling the fixture",
            ),
            (
                CrateLoadCause::LinkerFailed,
                "compiled the fixture but could not link it",
                "the linker rustc runs",
            ),
            (
                CrateLoadCause::OutputUnwritable,
                "could not write the fixture's output",
                "free space and is writable",
            ),
            (
                CrateLoadCause::LinkageConflict {
                    crate_name: "std".into(),
                },
                "could not link one copy of crate `std`",
                "-C prefer-dynamic",
            ),
        ];
        for (cause, headline, advice) in cases {
            let rendered = rendered_for(cause.clone());
            assert!(
                rendered.starts_with("lihaaf: CRATE_LOAD_FAILED: rustc "),
                "{rendered}"
            );
            assert!(rendered.contains(headline), "{cause:?}: {rendered}");
            assert!(rendered.contains(advice), "{cause:?}: {rendered}");
        }
    }

    /// When an entry's version selector supplied the duplicated crate,
    /// the advice names the entry, its build, and the other builds to
    /// select instead — not a rebuild that cannot help.
    #[test]
    fn duplicate_crate_advice_names_the_selecting_entry() {
        let rendered = rendered_for(CrateLoadCause::DuplicateCrate {
            crate_name: "leaf".into(),
            selection: Some(Box::new(VersionSelection::new(
                "leaf@0.1".into(),
                "0.1.0".into(),
                vec!["0.2.0".into()],
                vec!["leaf@0.2".into()],
            ))),
        });
        assert!(
            rendered.contains("`leaf` 0.1.0, the build the entry \"leaf@0.1\" selects"),
            "{rendered}"
        );
        assert!(rendered.contains("(0.2.0)"), "{rendered}");
        assert!(rendered.contains("for example \"leaf@0.2\""), "{rendered}");
        assert!(!rendered.contains("--no-cache"), "{rendered}");
    }

    /// The process exits with a command-line error's own status (`0` for
    /// `--help`, `2` for a usage error), and with the catalog code for
    /// every other error; the catalog keeps classifying a usage error as
    /// `CONFIG_INVALID`.
    #[test]
    fn the_process_status_is_the_usage_status_or_the_catalog_code() {
        let cli = |code: i32| Error::Cli {
            clap_exit_code: code,
            message: "error: usage".into(),
        };
        assert_eq!(cli(0).process_exit_status(), 0);
        assert_eq!(cli(0).exit_code(), crate::exit::ExitCode::Ok);
        assert_eq!(cli(2).process_exit_status(), 2);
        assert_eq!(cli(2).exit_code(), crate::exit::ExitCode::ConfigInvalid);
        assert_eq!(cli(-1).process_exit_status(), 2);
        assert_eq!(cli(300).process_exit_status(), 2);

        let config = Error::Session(Outcome::ConfigInvalid {
            message: "m".into(),
        });
        assert_eq!(config.process_exit_status(), 64);
        let io = Error::io(io::Error::other("e"), "context", None);
        assert_eq!(io.process_exit_status(), 64);
        let interrupted = Error::Interrupted {
            outcome: Outcome::CrateLoadFailed {
                suite: "default".into(),
                fixture: "tests/compile_fail/x.rs".into(),
                cause: CrateLoadCause::MissingCrate,
                diagnostics: String::new(),
            },
            report: Box::new(crate::session::Report {
                results: Vec::new(),
                cleanup_residue: false,
                wall_ms: 0,
                suites_run: Vec::new(),
                unfinished: Vec::new(),
            }),
            concurrent: None,
        };
        assert_eq!(interrupted.process_exit_status(), 68);
    }

    #[test]
    fn crate_load_failure_with_empty_stderr_says_so() {
        let rendered = Outcome::CrateLoadFailed {
            suite: "default".into(),
            fixture: "tests/compile_fail/x.rs".into(),
            cause: CrateLoadCause::NoDiagnostic,
            diagnostics: String::new(),
        }
        .to_string();
        assert!(
            rendered.contains("(rustc wrote nothing to stderr)"),
            "{rendered}"
        );
    }

    /// An interrupted session's message is its outcome; a less severe
    /// outcome reached at the same time follows it, and the exit code
    /// stays the outcome's.
    #[test]
    fn an_interrupted_session_renders_a_concurrent_outcome_after_its_own() {
        let interrupted = |concurrent: Option<Box<Outcome>>| Error::Interrupted {
            outcome: Outcome::CrateLoadFailed {
                suite: "default".into(),
                fixture: "tests/compile_fail/x.rs".into(),
                cause: CrateLoadCause::MissingCrate,
                diagnostics: "error[E0463]: can't find crate for `consumer`".into(),
            },
            report: Box::new(crate::session::Report {
                results: Vec::new(),
                cleanup_residue: false,
                wall_ms: 0,
                suites_run: Vec::new(),
                unfinished: Vec::new(),
            }),
            concurrent,
        };
        let alone = interrupted(None);
        assert!(
            alone.to_string().starts_with("lihaaf: CRATE_LOAD_FAILED:"),
            "{alone}"
        );
        assert!(!alone.to_string().contains("at the same time"), "{alone}");

        let both = interrupted(Some(Box::new(Outcome::FreshnessDrift {
            invariant: "dylib_mtime".into(),
            detail: "the managed dylib's mtime moved backward".into(),
        })));
        let rendered = both.to_string();
        let own = rendered.find("lihaaf: CRATE_LOAD_FAILED:").unwrap();
        let joint = rendered
            .find("lihaaf: at the same time, dispatch found this as well")
            .expect(&rendered);
        let drift = rendered
            .find("lihaaf: freshness invariant `dylib_mtime` drifted mid-session.")
            .expect(&rendered);
        assert!(own < joint && joint < drift, "{rendered}");
        assert_eq!(both.exit_code(), crate::exit::ExitCode::CrateLoadFailed);
    }
}
