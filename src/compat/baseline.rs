//! Compat mode's baseline (issues #8 + #9): an argv-only runner for the
//! baseline command, with conservative parsing of the results trybuild
//! prints.
//!
//! Spawns the baseline `cargo test` invocation that fork CI compares
//! against. The exact argv vector is supplied by the caller (the
//! `--compat-cargo-test-argv` flag, parsed with the command line and bundled into
//! [`crate::compat::cli::CompatArgs::compat_cargo_test_argv`]); this
//! module never tokenizes a string and never invokes a shell.
//!
//! ## Security invariant — no shell, ever
//!
//! The argv vector is handed directly to
//! [`std::process::Command::new`] + [`std::process::Command::args`], so
//! shell metacharacters (`$HOME`, `;`, `&&`, single quotes, backticks,
//! …) are passed through as literal bytes to the spawned program.
//! There is no path that constructs a single command-line string and
//! hands it to `sh -c`, `bash -c`, or `cmd /c`. The same guarantee
//! holds on Windows: [`std::process::Command`] dispatches via
//! `CreateProcess` directly rather than going through `cmd.exe`, and
//! `std`'s argv-joining round-trip uses the documented Microsoft C
//! runtime quoting so the child sees argv entries verbatim.
//!
//! See `docs/compatibility-plan.md` §3.1 — "no shell command line" is a
//! locked invariant.
//!
//! ## Environment — inherited, without `TRYBUILD`
//!
//! The child inherits lihaaf's environment except `TRYBUILD`, which
//! trybuild reads to write snapshots (`overwrite`, `wip`) instead of
//! comparing against them: the baseline is one side of a comparison and
//! must leave the checkout's snapshots as it found them.
//!
//! ## Coarse and per-fixture baselines
//!
//! - **Coarse** ([`run_baseline`]): captures the **coarse baseline**
//!   — argv, exit code, wall-clock, raw stdout / stderr bytes. The
//!   [`BaselineResult::pass`] and [`BaselineResult::fail`] fields stay
//!   [`None`]; [`BaselineResult::unknown_count`] stays `0`. Emits the
//!   sidecar at `schema_version == 1`.
//! - **Per-fixture** ([`run_baseline_with_recognized_fixtures`]): runs the
//!   same capture, then funnels both output streams through
//!   [`parse_baseline_output`] against a caller-supplied recognized-
//!   fixture set (the compat driver passes its conversion manifest).
//!   Populates `pass` / `fail` / `unknown_count` / `mismatch_entries`
//!   and each fixture's evidence per the `docs/compatibility-plan.md` §1
//!   conservatism rule: a fixture's result is reported only when exactly
//!   one trybuild result line names one of its registered paths;
//!   otherwise it is unknown, with the reason. Emits the sidecar at
//!   `schema_version == 2`.
//!
//! ### Sidecar JSON shape
//!
//! v1 (coarse baseline):
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "argv": ["cargo", "test", "..."],
//!   "exit_code": 0,
//!   "stdout": "<raw stdout text>",
//!   "stderr": "<raw stderr text>"
//! }
//! ```
//!
//! v2 (per-fixture baseline, additive over v1):
//!
//! ```json
//! {
//!   "schema_version": 2,
//!   "argv": ["cargo", "test", "..."],
//!   "exit_code": 0,
//!   "stdout": "<raw stdout text>",
//!   "stderr": "<raw stderr text>",
//!   "pass": 120,
//!   "fail": 5,
//!   "unknown_count": 0,
//!   "mismatch_entries": [
//!     {"fixture": "tests/foo.rs", "baseline_verdict": "pass"},
//!     {"fixture": "tests/bar.rs", "baseline_verdict": "fail"}
//!   ]
//! }
//! ```
//!
//! `pass` and `fail` are `null` rather than absent when the parser ran
//! against an empty recognized-fixture set — `null` documents "the
//! parser ran but produced no recognized verdict", which is distinct
//! from "the parser was never invoked".
//!
//! ## Conservatism rule (§1)
//!
//! > Baseline extraction is intentionally conservative. Compat mode
//! > records the original `cargo test` command result as the coarse
//! > baseline. Fixture-level baseline status may only be reported when
//! > it is derived from explicitly recognized trybuild invocations and
//! > stable path matches; otherwise the fixture baseline is `unknown`
//! > and the report must say why. The §5 pilot gate enforces the
//! > §3.3 envelope's mismatch ceiling and per-side exit-code rule; it
//! > does NOT enforce `unknown_count == 0` (the libtest wrapper line
//! > alone produces `unknown_count >= 1` on every adopter run).
//! > `results.baseline.unknown_count` remains a diagnostic field;
//! > the implementation must not infer fixture-level truth from
//! > arbitrary libtest output.
//!
//! Practically: [`parse_baseline_output`] emits `Some(pass)` /
//! `Some(fail)` counts whenever the caller supplied at least one
//! recognized fixture (both `0` when none has a single result, rather
//! than `None`). Every result line it cannot assign — libtest's own
//! (the `#[test]` wrapper's included), one naming no recognized fixture,
//! a garbled one — and every recognized fixture without a single result
//! is `unknown_count++`. Empty recognized-fixture set ⇒
//! `pass.is_none() && fail.is_none()`, and every result line counts as
//! unknown. The `unknown_count` itself is kept for diagnostic visibility
//! in the §3.3 envelope's `results.baseline.unknown_count`; the §5 pilot
//! gate does not key off it (the wrapper line alone makes it at least
//! 1). A recognized fixture whose result is unknown is what leaves a
//! comparison incomplete: the compat driver reports each one.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::compat::discovery::FixtureKind;
use crate::error::Error;
use crate::util;

/// One captured baseline run.
///
/// `pub` (with the parent module pinned at `pub(crate)`) so the crate
/// root can [`#[doc(hidden)]`] re-export this for the integration test
/// crate. Not part of any stability contract — the supported entry
/// to compat mode is `cargo lihaaf --compat`, not the Rust API.
///
/// Fields are documented in `docs/compatibility-plan.md` §3.3 (the
/// `results.baseline` subset) plus the §3.3 envelope's
/// `commands.baseline` field for `argv`.
#[derive(Debug)]
// The §3.3 envelope writer reads these when wiring `results.baseline`
// and `commands.baseline`. The fields are carried as part of the
// envelope schema and the integration tests in
// `tests/compat/argv_baseline_no_shell.rs` assert the captured shape.
#[allow(dead_code)]
pub struct BaselineResult {
    /// Number of recognized fixtures trybuild reported as passing. The
    /// basic [`run_baseline`] entry point always returns `None`;
    /// [`run_baseline_with_recognized_fixtures`] returns `Some(n)`
    /// whenever it was given recognized fixtures.
    pub pass: Option<u32>,
    /// Number of recognized fixtures trybuild reported as failing. Same
    /// nullable rule as [`Self::pass`].
    pub fail: Option<u32>,
    /// Result lines not assigned to a recognized fixture, plus recognized
    /// fixtures without a single result (see [`parse_baseline_output`]).
    /// Always populated; the basic [`run_baseline`] entry point always
    /// returns `0`.
    pub unknown_count: u32,
    /// Every recognized fixture and what the baseline's output says about
    /// it, sorted by fixture. Empty for the coarse baseline.
    pub fixtures: Vec<(String, BaselineEvidence)>,
    /// The paths of trybuild result lines naming a fixture discovery did
    /// not recognize, sorted. Empty for the coarse baseline.
    pub unrecognized_results: Vec<String>,
    /// Exit code from the child process. On a signal-terminated child
    /// (no real exit code; `ExitStatus::code()` returns [`None`]) this
    /// is `-1`, and [`Self::termination`] says how it ended — the §3.3
    /// envelope renders that in `errors[]` rather than overloading the
    /// exit code field.
    pub exit_code: i32,
    /// How the child ended when it did not exit with a status of its own
    /// — terminated by a signal, or (on Windows) ended with an abnormal,
    /// negative status — or `None` for an ordinary exit. Such a baseline
    /// may have stopped before trybuild printed every result, so the
    /// compat driver reports it as an `errors[]` entry of type
    /// `baseline_terminated` and the comparison cannot score.
    pub termination: Option<String>,
    /// Wall-clock for the baseline run, milliseconds. EXCLUDED from
    /// determinism checks per §3.3 (timing is not byte-stable across
    /// machines).
    pub dur_ms: u64,
    /// Path to the libtest output sidecar JSON the runner wrote.
    /// Always populated even on a non-zero exit so the §3.3 envelope
    /// writer can point adopters at the raw bytes for diagnosis.
    pub sidecar_path: PathBuf,
    /// Resolved argv that was actually executed. Recorded so the §3.3
    /// envelope's `commands.baseline` field can render the exact
    /// invocation. This is a byte-for-byte copy of the input slice —
    /// no quoting, no shell-escape normalization.
    pub argv: Vec<String>,
    /// The decided per-fixture results [`parse_baseline_output`]
    /// produced, sorted by `fixture`. Empty for the coarse baseline
    /// ([`run_baseline`]) and for any per-fixture run where no recognized
    /// fixture has a single result.
    pub mismatch_entries: Vec<BaselineMismatch>,
}

/// Sidecar JSON schema version emitted by the coarse entry point
/// [`run_baseline`]. Adopters parsing the v1 sidecar should gate on
/// this exact integer; the v2 schema is additive over v1 (no field is
/// renamed or retyped) but the bump is the explicit hook adopters
/// switch on.
const SIDECAR_SCHEMA_VERSION_V1: u32 = 1;

/// Sidecar JSON schema version emitted by the per-fixture entry point
/// [`run_baseline_with_recognized_fixtures`]. Layers `pass`, `fail`,
/// `unknown_count`, and `mismatch_entries` over the v1 shape. Bumping
/// here keeps the coarse sidecar's v1 stamp untouched and lets the
/// §3.3 envelope writer key off the version without inspecting
/// fields.
const SIDECAR_SCHEMA_VERSION_V2: u32 = 2;

/// Sentinel exit code used when the child terminated via a signal and
/// no real OS-level exit code is available. `-1` is chosen because
/// every real POSIX exit code is in `0..=255`, and Windows
/// [`std::process::ExitStatus::code`] only returns `None` on a
/// signal-style termination (rare on that platform).
const SIGNAL_TERMINATED_EXIT_SENTINEL: i32 = -1;

/// One trybuild fixture that compat discovery recognized, as the
/// baseline's output is searched for it.
///
/// Callers of the per-fixture baseline (the compat driver, from its
/// conversion manifest, and the conservative-baseline integration tests)
/// construct this directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureId {
    /// The fixture's report name: its path relative to the compat root,
    /// forward-slash.
    pub fixture: String,
    /// The paths trybuild prints for the fixture's tests — a registered
    /// literal, or a path a glob expanded to. Its result lines are matched
    /// by these exactly: no separator, `::`, or extension folding.
    pub trybuild_paths: Vec<String>,
    /// What compat expects trybuild to run the fixture as. trybuild names
    /// the kind on each result line when a run holds both kinds; a line
    /// naming the other kind leaves the fixture's result unknown.
    pub kind: FixtureKind,
}

/// The §3.3 envelope's `MismatchExample` raw input for one recognized
/// fixture: what the baseline said about it. One `BaselineMismatch` is
/// emitted per recognized fixture whose result the baseline's output
/// decided; the compat driver joins it with the lihaaf-side outcome to
/// decide whether, and how, the two disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineMismatch {
    /// The fixture's report name. Sorted on this field.
    pub fixture: String,
    /// What trybuild reported for this fixture, classified into the
    /// conservative `Pass` / `Fail` bucket. Unrecognized result shapes
    /// never reach this struct — the fixture's result is unknown instead.
    pub baseline_verdict: BaselineVerdict,
}

/// Conservative classification of a single fixture result.
/// Only two variants are possible because the parser is
/// fail-closed: anything that does not match a documented result
/// shape leaves the fixture's result unknown rather than coerced into
/// one of these buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineVerdict {
    /// trybuild printed `ok`.
    Pass,
    /// trybuild printed `error`, `mismatch`, or `wip` (a snapshot it had
    /// to write: the run fails).
    Fail,
}

impl BaselineVerdict {
    /// Stable string form for the v2 sidecar JSON. Stays lowercase
    /// so the on-disk shape is `jq`-friendly and matches the §3.3
    /// envelope's lowercase enum convention.
    pub fn as_str(self) -> &'static str {
        match self {
            BaselineVerdict::Pass => "pass",
            BaselineVerdict::Fail => "fail",
        }
    }
}

/// What the baseline's output says about one recognized fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineEvidence {
    /// One result, `ok`.
    Pass,
    /// One result, a failure.
    Fail,
    /// No single result the parser can stand behind; the reason.
    Unknown(String),
}

/// Output of [`parse_baseline_output`].
///
/// Determinism: `fixtures` and `mismatch_entries` are sorted by fixture
/// (ASCII byte order), `unrecognized_results` by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBaseline {
    /// Number of recognized fixtures with one `ok` result. `None` when
    /// no fixture was recognized — distinct from `Some(0)` (fixtures were
    /// recognized, none passed).
    pub pass: Option<u32>,
    /// Number of recognized fixtures with one failing result. Same
    /// nullable rule as [`Self::pass`].
    pub fail: Option<u32>,
    /// Results the parser could not assign to a recognized fixture, plus
    /// recognized fixtures without a single result: every libtest result
    /// line (a `#[test] fn ui()` wrapper's included), every trybuild
    /// result line naming no recognized fixture, every malformed result
    /// line, and every recognized fixture whose result is unknown.
    pub unknown_count: u32,
    /// Every recognized fixture and what the output says about it,
    /// sorted by fixture.
    pub fixtures: Vec<(String, BaselineEvidence)>,
    /// The paths of trybuild result lines naming a fixture discovery did
    /// not recognize, sorted: trybuild ran a fixture the comparison does
    /// not include.
    pub unrecognized_results: Vec<String>,
    /// The decided results — one per fixture with [`BaselineEvidence::Pass`]
    /// or [`BaselineEvidence::Fail`] — sorted by fixture.
    pub mismatch_entries: Vec<BaselineMismatch>,
}

/// `line` without its ANSI CSI escape sequences. Used by
/// [`parse_baseline_output`] so a libtest build that emits
/// `\x1b[31mFAILED\x1b[0m` (color-on terminal) is indistinguishable from
/// the CI/cargo-test-with-`--color=never` form.
///
/// Implementation is byte-level (per §6.1 — no regex). Walks the
/// input forward, skipping any run that starts with `\x1b[` and
/// continues until the first byte in `0x40..=0x7e` (the SGR final
/// byte range per ECMA-48 §5.4), inclusive of that byte. Lone
/// `\x1b` not followed by `[` are passed through verbatim — they are
/// not CSI escapes and may be legitimate output content. A sequence the
/// input ends inside is dropped. Only ASCII bytes are removed, so valid
/// UTF-8 stays valid.
pub(crate) fn strip_ansi_bytes(line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        // CSI: ESC '[' ... <final byte 0x40..=0x7e>.
        if line[i] == 0x1b && line.get(i + 1) == Some(&b'[') {
            // Skip past ESC '['.
            i += 2;
            // Eat parameter and intermediate bytes, then the final
            // byte. ECMA-48 final-byte range is 0x40..=0x7e.
            while i < line.len() {
                let b = line[i];
                i += 1;
                if (0x40..=0x7e).contains(&b) {
                    break;
                }
            }
            continue;
        }
        out.push(line[i]);
        i += 1;
    }
    out
}

/// What a result line's verdict says, for a fixture: the whole verdict,
/// one of the words trybuild prints, or nothing it stands behind
/// (`ok garbage` is not `ok`).
fn verdict_of(verdict: &str) -> Option<BaselineVerdict> {
    match verdict {
        "ok" => Some(BaselineVerdict::Pass),
        "error" | "mismatch" | "wip" => Some(BaselineVerdict::Fail),
        _ => None,
    }
}

/// Whether `name` (a result line's test name) is one libtest prints for
/// a test of its own, rather than a path trybuild printed: a Rust path
/// (`ui`, `tests::ui`, every segment an identifier) or a doc test
/// (`src/lib.rs - item (line 3)`), either followed by the mode libtest
/// names (` - should panic`, and for doc tests ` - compile fail` or
/// ` - compile`).
fn libtest_name(name: &str) -> bool {
    let name = [" - should panic", " - compile fail", " - compile"]
        .iter()
        .find_map(|mode| name.strip_suffix(mode))
        .unwrap_or(name);
    rust_path(name) || doc_test_name(name)
}

/// Whether `name` is a Rust path: identifiers joined by `::`.
fn rust_path(name: &str) -> bool {
    let identifier = |segment: &str| {
        let mut chars = segment.chars();
        chars
            .next()
            .is_some_and(|first| first.is_alphabetic() || first == '_')
            && chars.all(|c| c.is_alphanumeric() || c == '_')
    };
    name.split("::").all(identifier)
}

/// Whether `name` is a doc test's name: `<file> - <item> (line <n>)`,
/// the item path empty for crate-level docs.
fn doc_test_name(name: &str) -> bool {
    let Some((head, line)) = name
        .strip_suffix(')')
        .and_then(|inner| inner.rsplit_once("(line "))
    else {
        return false;
    };
    !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) && head.contains(" - ")
}

/// One result line: the test name, the kind trybuild named (when it did),
/// and the verdict (everything after ` ... `, trailing whitespace
/// removed).
struct ResultLine<'a> {
    name: &'a str,
    kind: Option<FixtureKind>,
    verdict: &'a str,
}

/// Read `line` as a result line: `test <name>[ [should pass]| [should
/// fail to compile]] ... <verdict>`. `None` for a line that is not one —
/// libtest's summary (`test result: ok. 3 passed; ...`, exactly that
/// shape: a fixture path such as `results/foo.rs` is a result line);
/// `Some(Err(()))` for a line starting `test ` that is malformed.
fn result_line(line: &str) -> Option<Result<ResultLine<'_>, ()>> {
    let rest = line.trim_start().strip_prefix("test ")?;
    if is_libtest_summary(rest) {
        return None;
    }
    let Some((mut name, verdict)) = rest.rsplit_once(" ... ") else {
        return Some(Err(()));
    };
    let mut kind = None;
    if let Some(stripped) = name.strip_suffix(" [should pass]") {
        name = stripped;
        kind = Some(FixtureKind::Pass);
    } else if let Some(stripped) = name.strip_suffix(" [should fail to compile]") {
        name = stripped;
        kind = Some(FixtureKind::CompileFail);
    }
    Some(Ok(ResultLine {
        name,
        kind,
        verdict: verdict.trim_end(),
    }))
}

/// Whether `rest` (a line after `test `) is libtest's summary:
/// `result: ok. ...` or `result: FAILED. ...`, with no ` ... ` separator
/// a result line has.
fn is_libtest_summary(rest: &str) -> bool {
    rest.strip_prefix("result: ").is_some_and(|summary| {
        (summary.starts_with("ok.") || summary.starts_with("FAILED.")) && !summary.contains(" ... ")
    })
}

/// What one line said about a recognized fixture.
#[derive(Debug, Clone)]
struct Observation {
    kind: Option<FixtureKind>,
    verdict: String,
}

/// Conservative parser for the baseline's output. See module-level docs
/// for the conservatism rule (§1).
///
/// trybuild prints one result line per fixture it runs, to stderr:
///
/// ```text
/// test tests/ui/missing.rs [should fail to compile] ... ok
/// test tests/ui/extra.rs ... mismatch
/// ```
///
/// naming the fixture by the path it was registered (or a glob expanded
/// it) as, with ` [should pass]` / ` [should fail to compile]` when the
/// run holds both kinds, and the verdict `ok`, `error`, `mismatch`, or
/// `wip` (a snapshot it wrote: the run fails) as the rest of the line.
/// libtest prints its own result lines (`test ui ... ok`, the `#[test]`
/// wrapper) to stdout. Both streams are read alike, so an argv that
/// merges them still works. Each line is read as bytes; ANSI escapes are
/// stripped first, and a line that is not then UTF-8 (trybuild prints
/// fixture paths lossily, so it never prints one) is never matched to a
/// fixture.
///
/// A recognized fixture's result comes from lines naming one of its
/// [`FixtureId::trybuild_paths`] exactly. It is decided only by exactly
/// one such line whose verdict is exactly a known word and whose kind,
/// when named, is the fixture's; otherwise it is unknown, with the
/// reason — no result (the baseline did not run it), several (duplicate
/// evidence, which would otherwise be counted twice), the other kind, an
/// unknown verdict, or a printed path that names several recognized
/// fixtures (their results cannot be told apart). Every other result
/// line counts toward `unknown_count`; one naming a path with a trybuild
/// verdict, on either stream, is also listed in
/// [`ParsedBaseline::unrecognized_results`] (unless libtest prints that
/// name for a test of its own): trybuild ran a fixture discovery did not
/// recognize.
pub fn parse_baseline_output(
    stdout: impl AsRef<[u8]>,
    stderr: impl AsRef<[u8]>,
    recognized: &[FixtureId],
) -> ParsedBaseline {
    // The recognized fixtures each printed path names. Two fixtures are
    // two files, so one path naming several is contradictory evidence:
    // none of them gets the path's results.
    let mut by_path: std::collections::BTreeMap<&str, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (index, fixture) in recognized.iter().enumerate() {
        for path in &fixture.trybuild_paths {
            let owners = by_path.entry(path.as_str()).or_default();
            if !owners.contains(&index) {
                owners.push(index);
            }
        }
    }

    let mut observed: Vec<Vec<Observation>> = vec![Vec::new(); recognized.len()];
    let mut unknown_count: u32 = 0;
    let mut unrecognized_results: Vec<String> = Vec::new();
    for stream in [stdout.as_ref(), stderr.as_ref()] {
        for raw in stream.split(|&b| b == b'\n') {
            let bytes = strip_ansi_bytes(raw);
            let Ok(line) = std::str::from_utf8(&bytes) else {
                // Not UTF-8, so it names no recognized path exactly: a
                // result line is unknown, never coerced into a verdict.
                if bytes.trim_ascii_start().starts_with(b"test ") {
                    unknown_count = unknown_count.saturating_add(1);
                }
                continue;
            };
            let line = line.strip_suffix('\r').unwrap_or(line);
            let Some(parsed) = result_line(line) else {
                continue;
            };
            let Ok(result) = parsed else {
                // Malformed: unknown, never coerced into a verdict.
                unknown_count = unknown_count.saturating_add(1);
                continue;
            };
            if let Some(owners) = by_path.get(result.name) {
                for &index in owners {
                    observed[index].push(Observation {
                        kind: result.kind,
                        verdict: result.verdict.to_string(),
                    });
                }
                continue;
            }
            unknown_count = unknown_count.saturating_add(1);
            if verdict_of(result.verdict).is_some() && !libtest_name(result.name) {
                unrecognized_results.push(result.name.to_string());
            }
        }
    }

    let mut fixtures: Vec<(String, BaselineEvidence)> = Vec::with_capacity(recognized.len());
    let mut mismatch_entries: Vec<BaselineMismatch> = Vec::new();
    let (mut pass_count, mut fail_count) = (0u32, 0u32);
    for (index, (fixture, results)) in recognized.iter().zip(observed).enumerate() {
        let shared = fixture.trybuild_paths.iter().find(|path| {
            by_path
                .get(path.as_str())
                .is_some_and(|owners| owners.iter().any(|&owner| owner != index))
        });
        let evidence = match (shared, results.as_slice()) {
            (Some(path), _) => BaselineEvidence::Unknown(format!(
                "trybuild prints `{path}` for {} recognized fixtures, so its results cannot be \
                 told apart",
                by_path.get(path.as_str()).map_or(0, Vec::len)
            )),
            (None, []) => BaselineEvidence::Unknown(
                "trybuild printed no result for it (the baseline did not run it)".to_string(),
            ),
            (
                None,
                [
                    Observation {
                        kind: Some(kind), ..
                    },
                ],
            ) if *kind != fixture.kind => BaselineEvidence::Unknown(format!(
                "trybuild ran it as {}, not {}",
                kind.method(),
                fixture.kind.method()
            )),
            (None, [Observation { verdict, .. }]) => match verdict_of(verdict) {
                Some(BaselineVerdict::Pass) => BaselineEvidence::Pass,
                Some(BaselineVerdict::Fail) => BaselineEvidence::Fail,
                None => BaselineEvidence::Unknown(format!("trybuild printed `{verdict}` for it")),
            },
            (None, several) => BaselineEvidence::Unknown(format!(
                "trybuild printed {} results for it",
                several.len()
            )),
        };
        match &evidence {
            BaselineEvidence::Pass => {
                pass_count = pass_count.saturating_add(1);
                mismatch_entries.push(BaselineMismatch {
                    fixture: fixture.fixture.clone(),
                    baseline_verdict: BaselineVerdict::Pass,
                });
            }
            BaselineEvidence::Fail => {
                fail_count = fail_count.saturating_add(1);
                mismatch_entries.push(BaselineMismatch {
                    fixture: fixture.fixture.clone(),
                    baseline_verdict: BaselineVerdict::Fail,
                });
            }
            BaselineEvidence::Unknown(_) => unknown_count = unknown_count.saturating_add(1),
        }
        fixtures.push((fixture.fixture.clone(), evidence));
    }

    fixtures.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    mismatch_entries.sort_by(|a, b| a.fixture.as_bytes().cmp(b.fixture.as_bytes()));
    unrecognized_results.sort();
    unrecognized_results.dedup();
    let (pass, fail) = if recognized.is_empty() {
        (None, None)
    } else {
        (Some(pass_count), Some(fail_count))
    };
    ParsedBaseline {
        pass,
        fail,
        unknown_count,
        fixtures,
        unrecognized_results,
        mismatch_entries,
    }
}

/// Capture from one argv-only child process spawn. Shared by the
/// coarse and per-fixture entry points; the only behavioral divergence
/// between them is the post-capture parse + sidecar shape.
struct SpawnCapture {
    exit_code: i32,
    /// See [`BaselineResult::termination`].
    termination: Option<String>,
    dur_ms: u64,
    /// The child's stdout, as written: the parser reads these bytes.
    stdout: Vec<u8>,
    /// The child's stderr, as written.
    stderr: Vec<u8>,
}

impl SpawnCapture {
    /// The two streams as text for the sidecar. Libtest output is
    /// well-formed UTF-8 in practice; a lossy decode tolerates a fixture
    /// that emits non-UTF-8 noise (those bytes are replaced in the
    /// sidecar, which the parser never reads). The alternative (base64)
    /// would add a dependency the compat surface does not need.
    fn text(&self) -> (String, String) {
        (
            String::from_utf8_lossy(&self.stdout).into_owned(),
            String::from_utf8_lossy(&self.stderr).into_owned(),
        )
    }
}

/// The environment variable trybuild reads to write snapshots instead of
/// comparing against them (`overwrite` rewrites each `.stderr`, `wip`
/// writes new ones into the checkout). The baseline never receives it.
const TRYBUILD_MODE_VARIABLE: &str = "TRYBUILD";

/// The baseline child for `argv` (program, then its arguments) in `cwd`,
/// with both output streams captured, configured but not yet spawned.
/// Shared by both baseline entry points, so they run exactly the same
/// command.
///
/// The environment is inherited — the child needs `PATH` so `cargo` and
/// `rustc` resolve, `RUSTUP_TOOLCHAIN` so the toolchain selector keeps
/// working, and `CARGO_HOME` so it sees the Cargo state the adopter's
/// own `cargo test` sees — except `TRYBUILD`: with `TRYBUILD=overwrite`
/// (or `wip`) in the environment trybuild rewrites the checkout's
/// snapshots instead of comparing against them, so a comparison would
/// modify the files it compares and score whatever trybuild just wrote.
///
/// `argv` must not be empty (the caller checks).
fn baseline_command(argv: &[String], cwd: &Path) -> Command {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .env_remove(TRYBUILD_MODE_VARIABLE)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Argv-only child spawn + capture. Centralizes the empty-argv guard,
/// the command build ([`baseline_command`]), the wall-clock measurement,
/// and the signal-terminated-exit-code sentinel handling.
///
/// No shell, no `sh -c`, no `cmd /c` — the first argv element is the
/// program; the remaining elements are direct argv entries the OS
/// hands to the child without interpretation.
fn spawn_and_capture(argv: &[String], cwd: &Path) -> Result<SpawnCapture, Error> {
    if argv.is_empty() {
        return Err(Error::Cli {
            clap_exit_code: 2,
            message: "error: `--compat-cargo-test-argv` must contain at least one argument \
                      (the program to spawn, e.g. `\"cargo\"`)"
                .to_string(),
        });
    }

    let started = Instant::now();
    let output = baseline_command(argv, cwd)
        .output()
        .map_err(|e| Error::SubprocessSpawn {
            program: argv[0].clone(),
            source: e,
        })?;

    let dur_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    // `ExitStatus::code()` is `None` on Unix signal-terminated children
    // (`SIGKILL`, `SIGTERM`, …). The §3.3 envelope's `errors[]` field
    // is where signal detail belongs; the integer exit-code slot uses
    // a sentinel so adopters consuming only the bare integer still see
    // a non-zero value rather than a misleading 0.
    let exit_code = output
        .status
        .code()
        .unwrap_or(SIGNAL_TERMINATED_EXIT_SENTINEL);

    Ok(SpawnCapture {
        exit_code,
        termination: abnormal_termination(&output.status),
        dur_ms,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// How a child that ended with `status` ended, when it did not exit with
/// a status of its own (see [`BaselineResult::termination`]).
fn abnormal_termination(status: &std::process::ExitStatus) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Some(format!(
                "it was terminated by signal {signal}{}",
                if status.core_dumped() {
                    " (core dumped)"
                } else {
                    ""
                }
            ));
        }
    }
    match status.code() {
        None => Some("it ended without an exit status".to_string()),
        // A Windows process that crashes or is ended by another one
        // reports an NTSTATUS such as 0xC0000005, negative as an `i32`.
        Some(code) if code < 0 => Some(format!(
            "it ended with the abnormal status {:#010x}",
            u32::from_ne_bytes(code.to_ne_bytes())
        )),
        Some(_) => None,
    }
}

/// Run the baseline `cargo test` invocation.
///
/// **Argv-only.** No shell, no `sh -c`, no `cmd /c`. The first element
/// of `argv` is the program; the remaining elements are direct argv
/// entries the OS hands to the child without interpretation.
///
/// **Errors.** Returns:
///
/// - [`Error::Cli`] when `argv` is empty. The diagnostic names the
///   `--compat-cargo-test-argv` flag so the adopter knows which input
///   was malformed even when this function is called through the
///   default argv (the session's Cargo program followed by `test`).
/// - [`Error::SubprocessSpawn`] when the OS refuses to spawn the
///   program (binary not found, permission denied, …). Distinct from
///   a non-zero exit, which is a normal session outcome captured in
///   [`BaselineResult::exit_code`].
/// - [`Error::Io`] on failure to wait on the child or to write the
///   sidecar JSON.
/// - [`Error::JsonParse`] when the sidecar JSON cannot be serialized.
///   In practice this is unreachable — the input is `String`s,
///   integers, and a vector of `String`s, all of which `serde_json`
///   serializes infallibly — but the error path is wired in defensively
///   so a future schema bump can fail loudly rather than panicking.
///
/// **Side effects.** Writes the sidecar JSON to `sidecar_path` via
/// `crate::util::write_file_atomic`. Creates the sidecar's parent
/// directory if it doesn't exist (matching the atomic-write helper's
/// own semantics).
pub fn run_baseline(
    argv: &[String],
    cwd: &Path,
    sidecar_path: &Path,
) -> Result<BaselineResult, Error> {
    let capture = spawn_and_capture(argv, cwd)?;
    let (exit_code, dur_ms) = (capture.exit_code, capture.dur_ms);
    let (stdout, stderr) = capture.text();

    write_sidecar(sidecar_path, argv, exit_code, &stdout, &stderr)?;

    Ok(BaselineResult {
        pass: None,
        fail: None,
        unknown_count: 0,
        exit_code,
        termination: capture.termination,
        dur_ms,
        sidecar_path: sidecar_path.to_path_buf(),
        argv: argv.to_vec(),
        fixtures: Vec::new(),
        unrecognized_results: Vec::new(),
        mismatch_entries: Vec::new(),
    })
}

/// Run the baseline `cargo test` invocation with conservative
/// fixture-level result parsing layered on top.
///
/// Same argv-only / no-shell guarantees as [`run_baseline`]. After
/// the capture completes, [`parse_baseline_output`] reads both of its
/// streams for `recognized_fixtures`; the parsed counts, each fixture's
/// evidence, and the decided results are written into the returned
/// [`BaselineResult`].
///
/// Side effects: writes the v2 sidecar JSON (see module-level docs)
/// to `sidecar_path`.
///
/// **Conservatism.** When `recognized_fixtures.is_empty()`,
/// [`BaselineResult::pass`] and [`BaselineResult::fail`] stay [`None`]
/// and every result line increments [`BaselineResult::unknown_count`].
/// This is the §1 rule — the envelope's `results.baseline.{pass,fail}`
/// are honest about fixture-level absence rather than inferring counts
/// from arbitrary test output.
///
/// Errors: same shape as [`run_baseline`] — `Cli` on empty argv,
/// `SubprocessSpawn` on OS spawn refusal, `Io` on wait/write, and
/// `JsonParse` on sidecar serialization failure.
pub fn run_baseline_with_recognized_fixtures(
    argv: &[String],
    cwd: &Path,
    sidecar_path: &Path,
    recognized_fixtures: &[FixtureId],
) -> Result<BaselineResult, Error> {
    let capture = spawn_and_capture(argv, cwd)?;
    let (exit_code, dur_ms) = (capture.exit_code, capture.dur_ms);

    // trybuild prints its results to stderr, libtest to stdout; the
    // parser reads the bytes as written.
    let parsed = parse_baseline_output(&capture.stdout, &capture.stderr, recognized_fixtures);

    let (stdout, stderr) = capture.text();
    write_sidecar_v2(sidecar_path, argv, exit_code, &stdout, &stderr, &parsed)?;

    Ok(BaselineResult {
        pass: parsed.pass,
        fail: parsed.fail,
        unknown_count: parsed.unknown_count,
        exit_code,
        termination: capture.termination,
        dur_ms,
        sidecar_path: sidecar_path.to_path_buf(),
        argv: argv.to_vec(),
        fixtures: parsed.fixtures.clone(),
        unrecognized_results: parsed.unrecognized_results.clone(),
        mismatch_entries: parsed.mismatch_entries.clone(),
    })
}

/// Build the v1-shaped envelope keys: `schema_version`, `argv`,
/// `exit_code`, `stdout`, `stderr`, in that insertion order. The v2
/// writer appends additional keys on top of this base.
///
/// Insertion order is preserved by the `preserve_order` feature on
/// `serde_json` (enabled at the crate level), so adopters reading the
/// file with `jq` see a stable shape across runs.
fn build_v1_envelope(
    schema_version: u32,
    argv: &[String],
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut envelope = serde_json::Map::new();
    envelope.insert(
        "schema_version".to_string(),
        serde_json::Value::from(schema_version),
    );
    envelope.insert(
        "argv".to_string(),
        serde_json::Value::Array(
            argv.iter()
                .map(|s| serde_json::Value::String(s.clone()))
                .collect(),
        ),
    );
    envelope.insert("exit_code".to_string(), serde_json::Value::from(exit_code));
    envelope.insert(
        "stdout".to_string(),
        serde_json::Value::String(stdout.to_string()),
    );
    envelope.insert(
        "stderr".to_string(),
        serde_json::Value::String(stderr.to_string()),
    );
    envelope
}

/// Serialize the v1 sidecar JSON and write it atomically. Used by
/// the coarse entry point [`run_baseline`]; the per-fixture entry point
/// calls [`write_sidecar_v2`] instead.
///
/// Split out from [`run_baseline`] for testability — the inline unit
/// test in this module exercises the serializer shape without
/// spawning a child.
fn write_sidecar(
    sidecar_path: &Path,
    argv: &[String],
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> Result<(), Error> {
    let envelope = build_v1_envelope(SIDECAR_SCHEMA_VERSION_V1, argv, exit_code, stdout, stderr);

    let mut bytes =
        serde_json::to_vec_pretty(&serde_json::Value::Object(envelope)).map_err(|e| {
            Error::JsonParse {
                context: "serializing compat baseline sidecar".into(),
                message: e.to_string(),
            }
        })?;
    // Trailing newline so `cat` output reads cleanly.
    bytes.push(b'\n');

    util::write_file_atomic(sidecar_path, &bytes)
}

/// Serialize the v2 sidecar JSON and write it atomically. Used by
/// the per-fixture entry point [`run_baseline_with_recognized_fixtures`].
/// Layers `pass`, `fail`, `unknown_count`, and `mismatch_entries`
/// over the v1 shape; the canonical key order is
/// `schema_version`, `argv`, `exit_code`, `stdout`, `stderr`,
/// `pass`, `fail`, `unknown_count`, `mismatch_entries`. v1 readers
/// that ignore unknown fields keep working against v2 sidecars; v2
/// readers gate on `schema_version == 2` and read the additional
/// fields.
fn write_sidecar_v2(
    sidecar_path: &Path,
    argv: &[String],
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    parsed: &ParsedBaseline,
) -> Result<(), Error> {
    let mut envelope =
        build_v1_envelope(SIDECAR_SCHEMA_VERSION_V2, argv, exit_code, stdout, stderr);
    envelope.insert(
        "pass".to_string(),
        match parsed.pass {
            Some(n) => serde_json::Value::from(n),
            None => serde_json::Value::Null,
        },
    );
    envelope.insert(
        "fail".to_string(),
        match parsed.fail {
            Some(n) => serde_json::Value::from(n),
            None => serde_json::Value::Null,
        },
    );
    envelope.insert(
        "unknown_count".to_string(),
        serde_json::Value::from(parsed.unknown_count),
    );
    let mismatch_array: Vec<serde_json::Value> = parsed
        .mismatch_entries
        .iter()
        .map(|m| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "fixture".to_string(),
                serde_json::Value::String(m.fixture.clone()),
            );
            obj.insert(
                "baseline_verdict".to_string(),
                serde_json::Value::String(m.baseline_verdict.as_str().to_string()),
            );
            serde_json::Value::Object(obj)
        })
        .collect();
    envelope.insert(
        "mismatch_entries".to_string(),
        serde_json::Value::Array(mismatch_array),
    );

    let mut bytes =
        serde_json::to_vec_pretty(&serde_json::Value::Object(envelope)).map_err(|e| {
            Error::JsonParse {
                context: "serializing compat baseline sidecar (v2)".into(),
                message: e.to_string(),
            }
        })?;
    bytes.push(b'\n');

    util::write_file_atomic(sidecar_path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// The empty-argv guard fires before any process is spawned. The
    /// diagnostic must name `--compat-cargo-test-argv` so the adopter
    /// can find the flag in `cargo lihaaf --help`.
    #[test]
    fn empty_argv_is_rejected_with_directed_message() {
        let tmp = tempdir().unwrap();
        let sidecar = tmp.path().join("baseline_capture.json");
        let err = run_baseline(&[], tmp.path(), &sidecar).expect_err("empty argv must be rejected");
        match err {
            Error::Cli { message, .. } => {
                assert!(
                    message.contains("--compat-cargo-test-argv"),
                    "diagnostic must name the flag; got: {message}"
                );
                assert!(
                    message.contains("at least one argument"),
                    "diagnostic must spell out the requirement; got: {message}"
                );
            }
            other => panic!("expected Error::Cli, got {other:?}"),
        }
    }

    /// Both baseline entry points spawn through [`baseline_command`], which
    /// removes `TRYBUILD` from the child's environment and inherits the
    /// rest: with `TRYBUILD=overwrite` (or `wip`) set for the run,
    /// trybuild would rewrite the checkout's snapshots during the
    /// comparison.
    #[test]
    fn the_baseline_command_never_passes_trybuilds_write_mode() {
        let tmp = tempdir().unwrap();
        let argv = ["cargo".to_string(), "test".to_string()];
        let cmd = baseline_command(&argv, tmp.path());
        let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = cmd.get_envs().collect();
        assert_eq!(
            envs,
            [(std::ffi::OsStr::new("TRYBUILD"), None)],
            "TRYBUILD removed, nothing else changed"
        );
        assert_eq!(cmd.get_program(), "cargo");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["test"]);
        assert_eq!(cmd.get_current_dir(), Some(tmp.path()));
    }

    /// Sidecar JSON keys land in the documented order:
    /// `schema_version`, `argv`, `exit_code`, `stdout`, `stderr`. A
    /// reorder would silently break adopter `jq` pipelines that pull
    /// fields by position; the `preserve_order` feature on `serde_json`
    /// is the underlying guarantee.
    #[test]
    fn sidecar_shape_is_canonical() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("capture.json");
        let argv = vec!["foo".to_string(), "bar".to_string()];
        write_sidecar(&path, &argv, 0, "out", "err").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();

        let i_schema = text
            .find("\"schema_version\"")
            .expect("schema_version key must be present");
        let i_argv = text.find("\"argv\"").expect("argv key must be present");
        let i_exit = text
            .find("\"exit_code\"")
            .expect("exit_code key must be present");
        let i_stdout = text.find("\"stdout\"").expect("stdout key must be present");
        let i_stderr = text.find("\"stderr\"").expect("stderr key must be present");

        assert!(
            i_schema < i_argv && i_argv < i_exit && i_exit < i_stdout && i_stdout < i_stderr,
            "sidecar JSON keys must appear in canonical order: schema_version, argv, \
             exit_code, stdout, stderr; got:\n{text}"
        );
    }

    /// Sidecar schema_version is the documented integer (`1`). A bump
    /// requires a deliberate code change; the test bites if a refactor
    /// accidentally drops the version constant or flips its type.
    #[test]
    fn sidecar_schema_version_is_one() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("capture.json");
        write_sidecar(&path, &["x".to_string()], 0, "", "").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v.get("schema_version").and_then(serde_json::Value::as_u64),
            Some(1)
        );
    }

    /// `strip_ansi` removes a single CSI escape sequence and leaves
    /// surrounding bytes alone. Acid test for the byte-level walker;
    /// a regression that off-by-one's the final-byte detection would
    /// either leak the trailing letter (`m`, `K`, etc.) into output
    /// or consume part of the legitimate following text.
    #[test]
    fn strip_ansi_removes_single_csi_sequence() {
        assert_eq!(strip_ansi("\x1b[31mFAILED\x1b[0m"), "FAILED");
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(strip_ansi(""), "");
    }

    /// `strip_ansi` handles a CSI in the middle of a longer string
    /// without dropping bytes around it. Also confirms a `[`-only
    /// (without leading `\x1b`) is treated as literal text.
    #[test]
    fn strip_ansi_handles_mixed_content() {
        assert_eq!(
            strip_ansi("test foo ... \x1b[32mok\x1b[0m"),
            "test foo ... ok"
        );
        // A standalone `[` is not a CSI start.
        assert_eq!(strip_ansi("[bracketed]"), "[bracketed]");
    }

    /// `strip_ansi` does not panic on a truncated CSI (no final
    /// byte). The conservative answer is to consume to the end and
    /// emit nothing for the partial sequence — same effect as if the
    /// sequence had completed.
    #[test]
    fn strip_ansi_tolerates_truncated_csi() {
        // `\x1b[31` with no terminator — walker should consume to
        // the end of input and emit only the leading prefix.
        let s = "prefix\x1b[31";
        let out = strip_ansi(s);
        assert_eq!(out, "prefix");
    }

    /// [`strip_ansi_bytes`] on text.
    fn strip_ansi(s: &str) -> String {
        String::from_utf8(strip_ansi_bytes(s.as_bytes())).unwrap()
    }

    fn fixture(name: &str, kind: FixtureKind) -> FixtureId {
        FixtureId {
            fixture: name.to_string(),
            trybuild_paths: vec![name.to_string()],
            kind,
        }
    }

    /// With no recognized fixture, every result line is unknown and
    /// pass/fail stay `None`: the conservatism rule in its strongest form.
    #[test]
    fn parse_empty_recognized_set_yields_all_unknown() {
        let result = parse_baseline_output(
            "test ui ... ok\n",
            "test tests/ui/a.rs ... ok\ntest tests/ui/b.rs ... mismatch\n",
            &[],
        );
        assert_eq!(result.pass, None);
        assert_eq!(result.fail, None);
        assert_eq!(result.unknown_count, 3);
        assert!(result.mismatch_entries.is_empty());
        assert_eq!(
            result.unrecognized_results,
            ["tests/ui/a.rs", "tests/ui/b.rs"]
        );
    }

    /// trybuild's per-fixture lines (on stderr) decide a recognized
    /// fixture's result; libtest's wrapper line (on stdout) is unknown.
    #[test]
    fn trybuild_result_lines_decide_recognized_fixtures() {
        let recognized = [
            fixture("tests/ui/a.rs", FixtureKind::CompileFail),
            fixture("tests/ui/b.rs", FixtureKind::CompileFail),
        ];
        let result = parse_baseline_output(
            "running 1 test\ntest ui ... FAILED\n\ntest result: FAILED. 0 passed\n",
            "test tests/ui/a.rs ... ok\ntest tests/ui/b.rs ... mismatch\n",
            &recognized,
        );
        assert_eq!((result.pass, result.fail), (Some(1), Some(1)));
        assert_eq!(result.unknown_count, 1, "the wrapper line");
        assert_eq!(
            result.fixtures,
            [
                ("tests/ui/a.rs".to_string(), BaselineEvidence::Pass),
                ("tests/ui/b.rs".to_string(), BaselineEvidence::Fail),
            ]
        );
        assert!(result.unrecognized_results.is_empty());
    }

    /// Summary lines and stack traces are not result lines.
    #[test]
    fn parse_ignores_summary_and_non_verdict_lines() {
        let recognized = [fixture("tests/foo.rs", FixtureKind::Pass)];
        let result = parse_baseline_output(
            "\nrunning 5 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored\n\nfailures:\n",
            "test tests/foo.rs ... ok\nthread 'ui' panicked at src/run.rs:1:1:\n",
            &recognized,
        );
        assert_eq!((result.pass, result.fail), (Some(1), Some(0)));
        assert_eq!(result.unknown_count, 0);
    }

    /// The v2 sidecar carries the documented field order and
    /// schema version. v1 readers can still parse it (they would
    /// ignore the additional fields); v2 readers gate on
    /// `schema_version == 2`.
    #[test]
    fn sidecar_v2_shape_is_canonical() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("capture.json");
        let parsed = ParsedBaseline {
            pass: Some(3),
            fail: Some(1),
            unknown_count: 0,
            fixtures: Vec::new(),
            unrecognized_results: Vec::new(),
            mismatch_entries: vec![BaselineMismatch {
                fixture: "tests/a.rs".to_string(),
                baseline_verdict: BaselineVerdict::Pass,
            }],
        };
        write_sidecar_v2(
            &path,
            &["cargo".to_string(), "test".to_string()],
            0,
            "stdout",
            "stderr",
            &parsed,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            v.get("schema_version").and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert_eq!(v.get("pass").and_then(serde_json::Value::as_u64), Some(3));
        assert_eq!(v.get("fail").and_then(serde_json::Value::as_u64), Some(1));
        assert_eq!(
            v.get("unknown_count").and_then(serde_json::Value::as_u64),
            Some(0)
        );
        let entries = v
            .get("mismatch_entries")
            .and_then(serde_json::Value::as_array)
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]
                .get("fixture")
                .and_then(serde_json::Value::as_str),
            Some("tests/a.rs")
        );
        assert_eq!(
            entries[0]
                .get("baseline_verdict")
                .and_then(serde_json::Value::as_str),
            Some("pass")
        );

        // Key order: schema_version, argv, exit_code, stdout,
        // stderr, pass, fail, unknown_count, mismatch_entries.
        let i_schema = text.find("\"schema_version\"").unwrap();
        let i_argv = text.find("\"argv\"").unwrap();
        let i_exit = text.find("\"exit_code\"").unwrap();
        let i_stdout = text.find("\"stdout\"").unwrap();
        let i_stderr = text.find("\"stderr\"").unwrap();
        let i_pass = text.find("\"pass\"").unwrap();
        let i_fail = text.find("\"fail\"").unwrap();
        let i_unknown = text.find("\"unknown_count\"").unwrap();
        let i_mismatch = text.find("\"mismatch_entries\"").unwrap();
        assert!(
            i_schema < i_argv
                && i_argv < i_exit
                && i_exit < i_stdout
                && i_stdout < i_stderr
                && i_stderr < i_pass
                && i_pass < i_fail
                && i_fail < i_unknown
                && i_unknown < i_mismatch,
            "v2 sidecar JSON keys must appear in canonical order; got:\n{text}"
        );
    }

    /// v2 sidecar emits JSON `null` for `pass` and `fail` when the
    /// parser ran with an empty recognized set. This is the
    /// machine-readable signal the §3.3 envelope writer keys off
    /// to decide whether to emit fixture-level counts.
    #[test]
    fn sidecar_v2_pass_fail_null_when_recognition_empty() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("capture.json");
        let parsed = ParsedBaseline {
            pass: None,
            fail: None,
            unknown_count: 5,
            fixtures: Vec::new(),
            unrecognized_results: Vec::new(),
            mismatch_entries: Vec::new(),
        };
        write_sidecar_v2(&path, &["x".to_string()], 0, "", "", &parsed).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(v.get("pass").is_some_and(serde_json::Value::is_null));
        assert!(v.get("fail").is_some_and(serde_json::Value::is_null));
        assert_eq!(
            v.get("unknown_count").and_then(serde_json::Value::as_u64),
            Some(5)
        );
    }
}
