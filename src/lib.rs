//! Fast compile-fail and compile-pass testing for Rust proc macros.
//!
//! `lihaaf` is a `trybuild`-style test harness optimized for quick iteration.
//! It is designed for proc-macro crates that need many compile-pass and
//! compile-fail fixtures without paying unnecessary rebuild overhead.
//!
//! `lihaaf` ("quilt"; Urdu and Punjabi, also written ਲਿਹਾਫ਼ in Gurmukhi)
//! compiles the consumer crate once as a dynamic
//! library, then runs each fixture as a standalone `rustc` invocation that
//! links the prebuilt dylib via `--extern`. In many real projects this is the
//! difference between waiting forever and getting quick feedback.
//!
//! ## Public surface
//!
//! The exposed surface is intentionally CLI-shaped:
//!
//! - The `cargo-lihaaf` binary (Cargo subcommand convention; invoked as
//!   `cargo lihaaf [OPTIONS]`).
//! - `[package.metadata.lihaaf]` schema in the consumer's `Cargo.toml`
//!   (see [`config::Config`]).
//! - Verdict catalog (see [`verdict::Verdict`]) and exit codes
//!   (see [`exit::ExitCode`]).
//! - A small set of crate-root re-exports for adopters who do want to
//!   drive lihaaf from Rust: [`Cli`] (built with [`cli::parse_from`]),
//!   [`Config`], [`Verdict`], [`ExitCode`], [`Error`], [`Outcome`],
//!   [`CrateLoadCause`], [`VersionSelection`], [`run`], [`Report`].
//! - **Compat mode** (`cargo lihaaf --compat`): a migration workflow for
//!   trybuild fixture corpora that generates a deterministic JSON comparison
//!   envelope. The compat mode Rust API surface is intentionally
//!   `#[doc(hidden)]`; the supported entry is always the CLI.
//!
//! All other modules are `pub(crate)` implementation detail.
//!
//! ## Stability
//!
//! lihaaf follows Cargo's semver rules. Before 1.0 the minor version is
//! the compatibility boundary: every `0.3.x` release is compatible with
//! `0.3.0`, and a release that breaks compatibility bumps the minor
//! version and lists the break in the changelog. The covered surface is
//! the command line (flags and their meanings), exit codes and verdict
//! names, the `[package.metadata.lihaaf]` schema, the bytes of `.stderr`
//! snapshots produced by the default normalization rules, and the public
//! Rust API above. `#[doc(hidden)]` items are not covered.
//!
//! Releases within a minor series may add flags, configuration keys,
//! verdicts, exit codes, enum variants, struct fields, and fields of enum
//! variants. The public enums, their struct-like variants, and the public
//! structs are `#[non_exhaustive]` so such additions do not break
//! callers: a `match` on a lihaaf enum needs a wildcard arm, a pattern
//! that names a variant's fields needs `..`, and lihaaf's structs and
//! variants come from [`cli::parse_from`], [`config::parse`] /
//! [`config::load`], deserialization, or [`run`] rather than from struct
//! literals. The one tuple variant, [`Error::Session`], is frozen as it
//! is — it holds exactly one [`Outcome`] — so `Error::Session(outcome)`
//! keeps matching; more about a session-level failure goes into the
//! `Outcome`.
//!
//! A program that exits with lihaaf's status exits with
//! [`Report::exit_code`] for a session that ran and
//! [`Error::process_exit_status`] for an error: the error's
//! [`Error::exit_code`], except a command line lihaaf cannot use, which
//! exits `2` as clap's usage errors do (`0` after `--help` or
//! `--version`).
//!
//! ## What lives where
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`cli`] | `clap` argument parsing, flag-to-action mapping. |
//! | [`config`] | Parse + validate `[package.metadata.lihaaf]`. |
//! | `declarations` | `cargo metadata --no-deps` dependency declarations: exact resolution of declared entries, and resolution diagnostics. (pub(crate)) |
//! | `toolchain` | Capture `rustc --version --verbose` for drift checks, and the one directory every Cargo and compiler run starts in. (pub(crate)) |
//! | `command_line` | Shell renderings of the Cargo and rustc commands lihaaf runs, for messages and `--verbose`. (pub(crate)) |
//! | `dylib` | `cargo rustc --crate-type=dylib` invocation, copy mechanic. (pub(crate)) |
//! | `suite_workspace` | Opted-in staged Cargo workspace that builds fixture `dev_deps` beside the dylib. (pub(crate)) |
//! | `manifest` | `target/lihaaf/manifest.json` schema + atomic write. (pub(crate)) |
//! | `freshness` | Per-dispatch freshness re-check (mtime / SHA-256 / rustc). (pub(crate)) |
//! | `lock` | Session-wide advisory file lock on `target/lihaaf/.session.lock`. (pub(crate)) |
//! | `lockfile` | The package each dependency resolved to, from the `Cargo.lock` a suite build wrote and the `[patch]` tables of its workspace root manifest. (pub(crate)) |
//! | `platform` | Whether a `[target.<platform>]` dependency declaration applies to the target a suite builds for. (pub(crate)) |
//! | `managed_fs` | Writes, reads, and removals in the directories lihaaf manages, without following links beneath an explicitly chosen root. (pub(crate)) |
//! | `discovery` | Walk `fixture_dirs`, classify pass/fail, sort. (pub(crate)) |
//! | `worker` | Per-fixture `rustc` spawn, RSS sampling, OOM, timeout. (pub(crate)) |
//! | `scheduler` | Admission of fixture runs: the parallelism cap, the out-of-memory retry that runs alone, and the stop that ends dispatch. (pub(crate)) |
//! | `rustc_output` | Parse a fixture's rustc output once and decide what the run means: a fixture outcome, an environment failure, or an incomplete run. (pub(crate)) |
//! | `normalize` | Stderr normalization (fixed-string, byte-level). (pub(crate)) |
//! | `diff` | Hand-rolled Myers diff with line granularity. (pub(crate)) |
//! | `snapshot` | `.stderr` file I/O + `--bless` semantics. (pub(crate)) |
//! | [`verdict`] | Per-fixture verdict + session reporter. |
//! | [`exit`] | Exit-code mapping (spec §10.3). |
//! | `session` | Lifecycle orchestration (the stages of spec §4.1). (pub(crate)) |
//! | `error` | Crate-wide error type. (pub(crate)) |
//! | `util` | Atomic file write + sha256 helpers. (pub(crate)) |

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
// A practical constraint: no regex engine in this crate. The dependency
// surface stays small via fixed-string handling and a tight normalization
// pass. Enforcement is convention + dependency checks in CI.

pub(crate) mod cargo_probe;
pub mod cli;
pub(crate) mod command_line;
pub(crate) mod compat;
pub mod config;
pub(crate) mod declarations;
pub(crate) mod diff;
pub(crate) mod discovery;
pub(crate) mod dylib;
pub(crate) mod error;
pub mod exit;
pub(crate) mod freshness;
pub(crate) mod lock;
pub(crate) mod lockfile;
pub(crate) mod managed_fs;
pub(crate) mod manifest;
pub(crate) mod normalize;
pub(crate) mod platform;
pub(crate) mod rustc_output;
pub(crate) mod scheduler;
pub(crate) mod session;
pub(crate) mod snapshot;
pub(crate) mod suite_workspace;
pub(crate) mod toolchain;
pub(crate) mod util;
pub mod verdict;
pub(crate) mod worker;

// Crate-root re-exports — the public Rust API (see "Stability" in the
// crate docs).
//
// `Outcome` is re-exported alongside `Error` because `Error::Session(Outcome)`
// is a public variant of `Error`; Rust requires every type appearing in a
// public enum's variants to be at least as visible as the enum itself
// (E0446). Re-exporting `Outcome` ratifies that surface explicitly.
pub use cli::Cli;
pub use config::Config;
pub use error::{CrateLoadCause, Error, Outcome, VersionSelection};
pub use exit::ExitCode;
pub use session::{Report, run};
pub use verdict::Verdict;

// Compat-mode entry point. Re-exported because the
// `cargo-lihaaf` binary lives in a separate crate (`src/bin/`) and
// cannot reach `pub(crate)` items directly. Adopters should NOT
// drive compat mode from Rust; the supported entry is `cargo lihaaf
// --compat`. The Rust surface here exists for the binary and for
// future integration tests; the path and signature are not part of
// the semver-covered surface.
#[doc(hidden)]
pub use compat::cli::CompatArgs;
#[doc(hidden)]
pub use compat::run as run_compat;

// Compat-mode overlay helper for integration tests. Hidden re-export;
// not part of the semver-covered Rust API.
//
// Only `materialize_overlay` is re-exported because that is what the
// integration tests exercise; the canonicalizer, key-order helper, and
// serializer are unit-tested inline within `src/compat/overlay.rs`.
// `compat::run` reaches them through `crate::compat::overlay::*`, not
// through a crate-root re-export.
#[doc(hidden)]
pub use compat::overlay::materialize_overlay as compat_overlay_materialize;

// Workspace-member compat helpers for integration tests. Hidden
// re-exports; the supported entry to compat mode is
// `cargo lihaaf --compat`.
#[doc(hidden)]
pub use compat::overlay::WorkspaceMemberContext as CompatWorkspaceMemberContext;
#[doc(hidden)]
pub use compat::overlay::materialize_overlay_with_metadata_and_workspace_member_context as compat_overlay_materialize_with_metadata_and_workspace_member_context;
#[doc(hidden)]
pub use compat::overlay::resolve_workspace_member_manifest as compat_resolve_workspace_member_manifest;

// Compat-mode baseline runner for integration tests. Hidden re-export;
// not part of the semver-covered Rust API.
#[doc(hidden)]
pub use compat::baseline::BaselineResult as CompatBaselineResult;
#[doc(hidden)]
pub use compat::baseline::run_baseline as compat_baseline_run;

// Compat-mode conservative trybuild baseline extraction for integration
// tests. Hidden re-exports; the supported entry to compat mode is
// `cargo lihaaf --compat`.
#[doc(hidden)]
pub use compat::baseline::BaselineEvidence as CompatBaselineEvidence;
#[doc(hidden)]
pub use compat::baseline::BaselineMismatch as CompatBaselineMismatch;
#[doc(hidden)]
pub use compat::baseline::BaselineVerdict as CompatBaselineVerdict;
#[doc(hidden)]
pub use compat::baseline::FixtureId as CompatFixtureId;
#[doc(hidden)]
pub use compat::baseline::ParsedBaseline as CompatParsedBaseline;
#[doc(hidden)]
pub use compat::baseline::parse_baseline_output as compat_parse_baseline_output;
#[doc(hidden)]
pub use compat::baseline::run_baseline_with_recognized_fixtures as compat_baseline_run_with_recognized_fixtures;

// Compat-mode fixture-invocation discovery (§3.2.1 of the
// compatibility plan). Re-exported for the same reason as the overlay
// above — `tests/compat/discovery_syn.rs` lives in a separate test
// crate and reaches the discovery types through these `#[doc(hidden)]`
// re-exports. The stability contract is the same: NOT part of the
// semver-covered surface; the supported entry to compat mode is `cargo lihaaf
// --compat`. `compat::run` consumes `discover` directly via the
// in-crate path; the re-exports exist for the integration test crate.
#[doc(hidden)]
pub use compat::discovery::CallSite as CompatDiscoveryCallSite;
#[doc(hidden)]
pub use compat::discovery::DiscoveredFixture as CompatDiscoveredFixture;
#[doc(hidden)]
pub use compat::discovery::DiscoveryOutput as CompatDiscoveryOutput;
#[doc(hidden)]
pub use compat::discovery::DiscoveryUnrecognized as CompatDiscoveryUnrecognized;
#[doc(hidden)]
pub use compat::discovery::FixtureKind as CompatFixtureKind;
#[doc(hidden)]
pub use compat::discovery::discover as compat_discover;
#[doc(hidden)]
pub use compat::discovery::discover_in as compat_discover_in;

// Compat-mode dirty-worktree cleanup. Re-exported for the same reason
// as the overlay above — `tests/compat/cleanup_dirty_worktree.rs` lives
// in a separate test crate and reaches the cleanup types through these
// `#[doc(hidden)]` re-exports. The stability contract is the same: NOT
// part of the semver-covered surface; the supported entry to compat mode is
// `cargo lihaaf --compat`.
//
// `install_panic_hook` is re-exported alongside the guard types
// because `compat::run` calls it and integration tests may need to
// drive it directly (in a child process so the process-wide hook does
// not perturb libtest's panic capture in the outer test runner).
#[doc(hidden)]
pub use compat::cleanup::CleanupGuard as CompatCleanupGuard;
#[doc(hidden)]
pub use compat::cleanup::GeneratedPath as CompatGeneratedPath;
#[doc(hidden)]
pub use compat::cleanup::GeneratedPathClass as CompatGeneratedPathClass;
#[doc(hidden)]
pub use compat::cleanup::install_panic_hook as compat_install_panic_hook;

// Compat-mode normalizer flag plumbing (§3.2.2 of the compatibility
// plan). Re-exported for the same reason as the other compat surfaces
// above — `tests/compat/normalizer_compat_cargo.rs` lives in a
// separate test crate and reaches the public `NormalizationContext` /
// `normalize` entry points through these `#[doc(hidden)]` re-exports.
// The stability contract is the same: NOT part of the semver-covered surface;
// the supported entry to compat mode is `cargo lihaaf --compat`.
#[doc(hidden)]
pub use normalize::{NormalizationContext, normalize};

// Compat-mode §3.3 deterministic envelope. Re-exported for the same
// reason as the other compat surfaces above —
// `tests/compat/report_determinism.rs` lives in a separate test crate
// and reaches the envelope struct + writer through these
// `#[doc(hidden)]` re-exports. The stability contract is the same:
// NOT part of the semver-covered surface; the supported entry to compat mode
// is `cargo lihaaf --compat`. `compat::run` consumes `write_envelope`
// directly via the in-crate path; the re-exports exist for the
// integration test crate and out-of-tree CI runners.
#[doc(hidden)]
pub use compat::report::BaselineCounts as CompatBaselineCounts;
#[doc(hidden)]
pub use compat::report::Commands as CompatCommands;
#[doc(hidden)]
pub use compat::report::CompatEnvelope;
#[doc(hidden)]
pub use compat::report::EnvelopeError as CompatEnvelopeError;
#[doc(hidden)]
pub use compat::report::ExcludedFixture as CompatExcludedFixture;
#[doc(hidden)]
pub use compat::report::FixtureEvidence as CompatFixtureEvidence;
#[doc(hidden)]
pub use compat::report::GeneratedPath as CompatEnvelopeGeneratedPath;
#[doc(hidden)]
pub use compat::report::LihaafCounts as CompatLihaafCounts;
#[doc(hidden)]
pub use compat::report::MismatchExample as CompatMismatchExample;
#[doc(hidden)]
pub use compat::report::OverlayMetadata as CompatOverlayMetadata;
#[doc(hidden)]
pub use compat::report::Results as CompatResults;
#[doc(hidden)]
pub use compat::report::canonicalize as compat_canonicalize_envelope;
#[doc(hidden)]
pub use compat::report::generated_path_from_cleanup as compat_envelope_generated_path_from_cleanup;
#[doc(hidden)]
pub use compat::report::normalize_error_detail_paths as compat_normalize_error_detail_paths;
#[doc(hidden)]
pub use compat::report::write_envelope as compat_write_envelope;

// Compat-mode §5 pilot gate. Re-exported for the gate_smoke integration
// test crate and for the (future) CI runner that invokes the gate
// against an envelope artifact. Not part of the semver-covered surface.
#[doc(hidden)]
pub use compat::gate::Ceiling as CompatGateCeiling;
#[doc(hidden)]
pub use compat::gate::GateOutcome as CompatGateOutcome;
#[doc(hidden)]
pub use compat::gate::check_gate as compat_check_gate;
#[doc(hidden)]
pub use compat::gate::load_baseline as compat_load_baseline;
#[doc(hidden)]
pub use compat::gate::parse_baseline as compat_parse_baseline;

// Compat-mode §3.4 active-toolchain capture. Re-exported for the same
// reason as the other compat surfaces above —
// `tests/compat/toolchain_resolution.rs` lives in a separate test crate
// and reaches the capture entry point + its internal "swap the program
// name" variant through these `#[doc(hidden)]` re-exports. The
// stability contract is the same: NOT part of the semver-covered surface; the
// supported entry to compat mode is `cargo lihaaf --compat`.
// `compat::run` calls `capture_active_toolchain` directly through
// `crate::compat::rustup::*`, not through this re-export.
#[doc(hidden)]
pub use compat::rustup::capture_active_toolchain as compat_capture_active_toolchain;
#[doc(hidden)]
pub use compat::rustup::capture_with_program as compat_capture_with_program;

/// The semver-stable lihaaf release the binary identifies as.
///
/// This is the value that lands in `manifest.json`'s `lihaaf_version`
/// field. It must track `Cargo.toml`'s `package.version` exactly. Tests
/// pin the value so a forgotten bump fails CI rather than shipping a
/// stale stamp.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Self-test marker for the multi-suite end-to-end corpus. Exposed
/// only when the `suite_demo` Cargo feature is enabled — the named
/// `[[package.metadata.lihaaf.suite]]` entry in this crate's own
/// `Cargo.toml` enables that feature for its dedicated fixture
/// directory, and the `tests/lihaaf/compile_pass_suite_demo/`
/// fixture references this const. If feature propagation regresses
/// (the dylib build skips the feature, or the per-fixture rustc
/// invocation drops `--cfg feature="suite_demo"`), the fixture
/// fails to link with `unresolved import lihaaf::SUITE_DEMO_MARKER`
/// and lihaaf's own CI run fails — the test case bites without
/// needing a downstream adopter.
///
/// Not part of any public API contract.
#[cfg(feature = "suite_demo")]
pub const SUITE_DEMO_MARKER: &str = "lihaaf::SUITE_DEMO_MARKER";
