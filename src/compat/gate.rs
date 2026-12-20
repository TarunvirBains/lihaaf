//! §5 pilot gate logic for compat mode.
//!
//! Reads a `compat/baseline.toml` ceiling table and validates a §3.3
//! [`crate::compat::report::CompatEnvelope`] against the
//! per-crate `N_<crate>` ceiling. See
//! `docs/compatibility-plan.md` §5 for the contract this implements.
//!
//! ## What this module owns
//!
//! - [`Ceiling`] — one per-crate ceiling row parsed from
//!   `compat/baseline.toml`.
//! - [`parse_baseline`] — parse a TOML byte slice into the ceiling map.
//! - [`check_gate`] — evaluate a [`CompatEnvelope`] against the loaded
//!   ceiling and return [`GateOutcome`].
//!
//! ## What this module does NOT own
//!
//! - The CI workflow YAML. The shell-level "fail the PR" mapping lives
//!   in `.github/workflows/lihaaf-compat-gate.yml`. This module is the
//!   typed primitive the workflow invokes (directly via a CLI flag or
//!   indirectly via `jq` in the dry-run period); the workflow is the
//!   policy.
//! - Envelope construction. The envelope is produced by the compat
//!   driver ([`crate::compat::run`]); this module only consumes it.
//!
//! ## Pilot gate (§5) rules
//!
//! The gate accepts an envelope when EVERY rule below is satisfied,
//! mirroring the gate field list in `docs/compatibility-plan.md` §3.3
//! and §5. The pilot workflow's parse step
//! (`compat/templates/pilot-stage2.yml`) checks the same rules; both read
//! the evidence corpus `tests/fixtures/compat-gate/corpus.json` in their
//! tests, so they judge every case alike.
//!
//! 0. The envelope is a schema-1 envelope of `mode` `compat`, for a
//!    `crate_name` that is a Cargo package name.
//! 1. `crate_name` exists in `baseline.toml` (otherwise the pilot is not
//!    enrolled and the gate is a NO-OP — the workflow shows a "no
//!    ceiling configured" message and lets the PR proceed).
//! 2. `errors` is empty (§5: `errors == []` — any envelope-recorded
//!    error invalidates the run).
//! 3. The per-fixture evidence (`fixtures`) shows a complete comparison
//!    the counts stand for: at least one fixture compared, none
//!    incomplete, no fixture listed twice, every kind, baseline result,
//!    and lihaaf verdict one the gate knows, every outcome and mismatch
//!    type the one the fixture's two sides give it (the truth table of
//!    [`crate::compat::join::compare`], which the report's join derives
//!    them from too), every excluded fixture without a verdict and listed
//!    with the reason its evidence gives, and every count,
//!    `mismatch_count`, `mismatch_examples`, and `excluded_fixtures`
//!    exactly what the evidence says. Totals alone can hide two fixtures
//!    whose results swapped, or a fixture no side ran; an envelope
//!    without evidence (from a lihaaf that did not record it), or whose
//!    fields disagree with it or with each other, cannot score.
//! 4. Each side's exit code agrees with its own per-fixture results:
//!    - `results.lihaaf.exit_code` is the one the run fixtures' lihaaf
//!      verdicts imply — the most severe verdict's exit code, `0` exactly
//!      when every run fixture is `OK` or `BLESSED`. A session whose exit
//!      code says more than its verdicts (a cleanup residue, say) cannot
//!      score.
//!    - `results.baseline.exit_code` is a status of the baseline's own
//!      (not negative: `-1` stands for a signal, and a negative Windows
//!      status for an abnormal end, after which trybuild may not have
//!      printed every result), and `0` exactly when trybuild passed
//!      every recognized fixture it has a result for: a failing fixture
//!      fails the baseline `cargo test`, and a baseline that failed with
//!      every fixture passing failed for a reason its per-fixture results
//!      do not show (another test, its build).
//!
//!    The two exit codes need not be equal: a fixture both sides fail is
//!    a match, and one only lihaaf fails is a mismatch that counts
//!    against the ceiling (rule 5) instead of making the run unscorable.
//! 5. `results.mismatch_count <= N_<crate>` (the shrinking-only rule).
//! 6. `baseline.pass + baseline.fail == lihaaf.pass + lihaaf.fail +
//!    excluded_fixtures.len()` (§5: the per-side totals must match
//!    unless the `excluded_fixtures` set accounts for the delta).
//!
//! Any rule violation produces [`GateOutcome::Block`] with a directed
//! diagnostic naming the offending field and threshold; otherwise
//! [`GateOutcome::Allow`].
//!
//! `results.baseline.unknown_count` is **not** a gate input — the spec
//! lists only the field groups above, and trybuild's wrapper pattern
//! (one libtest test for N fixtures) makes `unknown_count >= 1` the
//! common case for trybuild adopters. A recognized fixture without a
//! baseline result is caught by rules 2 and 3 instead. The field is
//! still serialized in the envelope as a diagnostic signal so adopters
//! can inspect parser-correlation issues; the gate just does not enforce
//! it.
//!
//! ## Empty baseline behavior
//!
//! An empty `compat/baseline.toml` enrolls no crates. The gate returns
//! [`GateOutcome::NotEnrolled`] until rows are added; the workflow can
//! then keep the same shape while individual pilot crates opt in.

use std::collections::BTreeMap;
use std::path::Path;

use crate::compat::report::CompatEnvelope;
use crate::error::Error;

/// One per-crate ceiling row.
///
/// `n_max` is the §5 "shrinking-only" cap: the number of mismatch
/// entries the pilot crate is currently allowed to ship. The number
/// MAY DECREASE in subsequent PRs (a pilot recording a stable run
/// reduces its ceiling); the gate REJECTS any PR that increases the
/// ceiling without explicit review (enforced in PR review, not by this
/// module — the gate only reads the current ceiling).
///
/// A row needs nothing about exit codes: the gate checks each side's exit
/// code against that side's own per-fixture results (rule 4 of the module
/// docs), so a pilot whose fixtures fail on both sides scores like any
/// other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    /// Maximum number of `results.mismatch_count` entries the gate
    /// allows. Per §5 the value shrinks over time as the pilot stabilizes.
    ///
    /// The crate name is the BTreeMap key — not duplicated here.
    pub n_max: u32,
}

/// Outcome of a single [`check_gate`] invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// The envelope satisfies every rule. Workflow exit code 0.
    Allow,
    /// The crate is not enrolled in `baseline.toml` — the gate is a
    /// NO-OP. Workflow exit code 0 with a "no ceiling configured"
    /// message; the PR proceeds.
    NotEnrolled,
    /// The envelope violates at least one rule. Workflow exit code 1
    /// (or the specific exit code the workflow maps to a "block").
    /// `reason` is human-readable and names the offending field +
    /// threshold.
    Block(String),
}

/// Parse a `compat/baseline.toml` byte slice into a ceiling map keyed by
/// crate name.
///
/// The schema is a flat top-level table where each key is a crate name
/// and the value is a table with a required `n_max` integer. Example:
///
/// ```toml
/// [serde-json]
/// n_max = 12
///
/// [anyhow]
/// n_max = 3
/// ```
///
/// Empty input produces an empty map. Other keys are ignored, except
/// `expected_exit_code`: rows used it to let both exit codes equal one
/// documented non-zero value, which the gate no longer reads (it checks
/// each side's exit code against its own per-fixture results), so a row
/// that still sets it is rejected rather than silently ignored.
///
/// **Errors.** Returns [`Error::TomlParse`] on malformed TOML, a missing,
/// negative, or out-of-range `n_max`, or an `expected_exit_code` key.
pub fn parse_baseline(
    toml_bytes: &[u8],
    source: &Path,
) -> Result<BTreeMap<String, Ceiling>, Error> {
    let text = std::str::from_utf8(toml_bytes).map_err(|e| Error::TomlParse {
        path: source.to_path_buf(),
        message: format!("baseline.toml is not valid UTF-8: {e}"),
    })?;
    let value: toml::Value =
        toml::from_str(text).map_err(|e: toml::de::Error| Error::TomlParse {
            path: source.to_path_buf(),
            message: format!("baseline.toml: {e}"),
        })?;
    let Some(top) = value.as_table() else {
        return Err(Error::TomlParse {
            path: source.to_path_buf(),
            message: "baseline.toml top level must be a table".into(),
        });
    };

    let mut out: BTreeMap<String, Ceiling> = BTreeMap::new();
    for (crate_name, entry) in top {
        let Some(sub) = entry.as_table() else {
            return Err(Error::TomlParse {
                path: source.to_path_buf(),
                message: format!("baseline.toml entry for crate `{crate_name}` must be a table"),
            });
        };
        let n_max_value = sub.get("n_max").ok_or_else(|| Error::TomlParse {
            path: source.to_path_buf(),
            message: format!(
                "baseline.toml entry for crate `{crate_name}` is missing required key `n_max`"
            ),
        })?;
        let n_max_i64 = n_max_value.as_integer().ok_or_else(|| Error::TomlParse {
            path: source.to_path_buf(),
            message: format!("baseline.toml `{crate_name}.n_max` must be a non-negative integer"),
        })?;
        if n_max_i64 < 0 {
            return Err(Error::TomlParse {
                path: source.to_path_buf(),
                message: format!(
                    "baseline.toml `{crate_name}.n_max = {n_max_i64}` must be non-negative"
                ),
            });
        }
        let n_max = u32::try_from(n_max_i64).map_err(|_| Error::TomlParse {
            path: source.to_path_buf(),
            message: format!(
                "baseline.toml `{crate_name}.n_max = {n_max_i64}` exceeds the u32 range"
            ),
        })?;
        if sub.contains_key("expected_exit_code") {
            return Err(Error::TomlParse {
                path: source.to_path_buf(),
                message: format!(
                    "baseline.toml `{crate_name}.expected_exit_code` is no longer read: the gate \
                     now checks each side's exit code against that side's own per-fixture \
                     results, so both may differ and neither needs documenting. Remove the key."
                ),
            });
        }
        out.insert(crate_name.clone(), Ceiling { n_max });
    }
    Ok(out)
}

/// Evaluate `envelope` against the loaded ceiling map.
///
/// See the module-level docs for the §5 rules this enforces.
///
/// **No side effects.** This function does not touch the filesystem
/// and does not write to stdout/stderr; the caller renders the
/// [`GateOutcome`] for the workflow log.
pub fn check_gate(baseline: &BTreeMap<String, Ceiling>, envelope: &CompatEnvelope) -> GateOutcome {
    if let Some(problem) = schema_problem(envelope) {
        return GateOutcome::Block(problem);
    }
    let Some((crate_name, ceiling)) = baseline.get_key_value(&envelope.crate_name) else {
        return GateOutcome::NotEnrolled;
    };

    if !envelope.errors.is_empty() {
        return GateOutcome::Block(format!(
            "envelope.errors carries {} entry/entries (must be empty; the §5 gate refuses to \
             score a run that recorded an error). First error: type=`{}` detail=`{}`",
            envelope.errors.len(),
            envelope.errors[0].error_type,
            envelope.errors[0].detail,
        ));
    }

    if let Some(problem) = evidence_problem(envelope) {
        return GateOutcome::Block(problem);
    }

    // Each side's exit code must be the one its own per-fixture results
    // imply. The two need not agree: a fixture both sides fail is a
    // match, and one only lihaaf fails counts against `n_max` below.
    if let Some(problem) = exit_code_problem(envelope) {
        return GateOutcome::Block(problem);
    }

    if envelope.results.mismatch_count > ceiling.n_max {
        return GateOutcome::Block(format!(
            "mismatch_count = {} exceeds ceiling `{}.n_max = {}` (the §5 shrinking-only rule: \
             a PR may decrease but not increase the per-crate ceiling)",
            envelope.results.mismatch_count, crate_name, ceiling.n_max,
        ));
    }

    let baseline_total =
        u64::from(envelope.results.baseline.pass) + u64::from(envelope.results.baseline.fail);
    let lihaaf_total =
        u64::from(envelope.results.lihaaf.pass) + u64::from(envelope.results.lihaaf.fail);
    let excluded_count = envelope.excluded_fixtures.len() as u64;
    if baseline_total != lihaaf_total + excluded_count {
        return GateOutcome::Block(format!(
            "per-side totals diverge: baseline.pass+fail = {} but lihaaf.pass+fail = {} and \
             excluded_fixtures.len() = {} (§5 rule: baseline total must equal lihaaf total \
             plus excluded count)",
            baseline_total, lihaaf_total, excluded_count,
        ));
    }

    GateOutcome::Allow
}

/// What, if anything, keeps `envelope` from being a schema-1 compat
/// envelope the gate can read (rule 0 of the module docs): its
/// `schema_version`, its `mode`, and a `crate_name` that is a Cargo
/// package name — what the pilot workflow checks before anything else.
fn schema_problem(envelope: &CompatEnvelope) -> Option<String> {
    if envelope.schema_version != 1 {
        return Some(format!(
            "schema_version = {}, but the gate reads schema 1 only",
            envelope.schema_version
        ));
    }
    if envelope.mode != "compat" {
        return Some(format!(
            "mode = `{}`, but the gate scores only `compat` envelopes",
            envelope.mode
        ));
    }
    let package_name = !envelope.crate_name.is_empty()
        && envelope
            .crate_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !package_name {
        return Some(format!(
            "crate_name = `{}` is not a Cargo package name (ASCII letters, digits, `-`, `_`)",
            envelope.crate_name
        ));
    }
    None
}

/// What, if anything, makes a side's exit code disagree with its own
/// per-fixture results (rule 4 of the module docs). Called once the
/// evidence is known to be complete (rule 3).
fn exit_code_problem(envelope: &CompatEnvelope) -> Option<String> {
    let fixtures = &envelope.fixtures;

    // lihaaf: the exit code its verdicts imply, the most severe one's.
    // Every run fixture has a verdict the gate knows (rule 3).
    let mut implied = crate::exit::ExitCode::Ok;
    for fixture in fixtures.iter().filter(|f| f.outcome != "excluded") {
        if let Some(code) = crate::verdict::exit_code_of_label(&fixture.lihaaf) {
            implied = implied.merge(code);
        }
    }
    let lihaaf_exit = envelope.results.lihaaf.exit_code;
    if lihaaf_exit != i32::from(implied as u8) {
        return Some(format!(
            "lihaaf.exit_code = {lihaaf_exit}, but the run fixtures' lihaaf verdicts imply {} \
             ({}): the session ended for a reason its verdicts do not show (a cleanup residue, \
             say), so the comparison cannot score",
            implied as u8,
            implied.name(),
        ));
    }

    // trybuild: `cargo test` exits with a status of its own, and passes
    // exactly when no fixture failed.
    let baseline_exit = envelope.results.baseline.exit_code;
    if baseline_exit < 0 {
        return Some(format!(
            "baseline.exit_code = {baseline_exit}: the baseline did not exit with a status of its \
             own (`-1` stands for a signal; on Windows a negative status is an abnormal end), so \
             it may have stopped before trybuild printed every result and the comparison cannot \
             score"
        ));
    }
    let failed: Vec<&str> = fixtures
        .iter()
        .filter(|f| f.baseline == "fail")
        .map(|f| f.fixture.as_str())
        .collect();
    if baseline_exit == 0 && !failed.is_empty() {
        return Some(format!(
            "baseline.exit_code = 0, but trybuild failed {} recognized fixture(s) (first: `{}`), \
             which fails `cargo test`: the baseline's exit code and its per-fixture results \
             disagree",
            failed.len(),
            failed[0],
        ));
    }
    if baseline_exit != 0 && failed.is_empty() {
        return Some(format!(
            "baseline.exit_code = {baseline_exit}, but trybuild failed no recognized fixture: the \
             baseline `cargo test` failed for a reason its per-fixture results do not show \
             (another test, its build). Run only the trybuild test \
             (`--compat-cargo-test-argv`), or fix that failure"
        ));
    }
    None
}

/// What, if anything, keeps `envelope`'s per-fixture evidence from
/// standing for a complete comparison its counts describe (rule 3 of the
/// module docs).
fn evidence_problem(envelope: &CompatEnvelope) -> Option<String> {
    let fixtures = &envelope.fixtures;
    if fixtures.is_empty() {
        return Some(
            "the envelope lists no per-fixture evidence (`fixtures`), so it shows no \
             comparison: it compared no fixture, or was written by a lihaaf that does not record \
             the comparison"
                .to_string(),
        );
    }
    let mut names = std::collections::BTreeSet::new();
    // The mismatch type each `mismatch` fixture's comparison has.
    let mut mismatch_types: BTreeMap<&str, &str> = BTreeMap::new();
    for fixture in fixtures {
        if !names.insert(fixture.fixture.as_str()) {
            return Some(format!(
                "fixture `{}` is listed twice in `fixtures`",
                fixture.fixture
            ));
        }
        if let Some(problem) = fixture_problem(fixture, &mut mismatch_types) {
            return Some(problem);
        }
    }
    if fixtures.iter().all(|f| f.outcome == "excluded") {
        return Some(
            "every recognized fixture is excluded, so the envelope compares no fixture".to_string(),
        );
    }

    let count = |keep: &dyn Fn(&crate::compat::report::FixtureEvidence) -> bool| {
        u32::try_from(fixtures.iter().filter(|f| keep(f)).count()).unwrap_or(u32::MAX)
    };
    let run = |f: &crate::compat::report::FixtureEvidence| f.outcome != "excluded";
    let lihaaf_passed =
        |f: &crate::compat::report::FixtureEvidence| matches!(f.lihaaf.as_str(), "OK" | "BLESSED");
    // `not_run` and `unfinished` are not verdicts: neither total counts
    // them.
    let lihaaf_failed = |f: &crate::compat::report::FixtureEvidence| {
        !lihaaf_passed(f) && !matches!(f.lihaaf.as_str(), "not_run" | "unfinished")
    };
    let expected = [
        (
            "results.baseline.pass",
            envelope.results.baseline.pass,
            count(&|f| f.baseline == "pass"),
        ),
        (
            "results.baseline.fail",
            envelope.results.baseline.fail,
            count(&|f| f.baseline == "fail"),
        ),
        (
            "results.lihaaf.pass",
            envelope.results.lihaaf.pass,
            count(&|f| run(f) && lihaaf_passed(f)),
        ),
        (
            "results.lihaaf.fail",
            envelope.results.lihaaf.fail,
            count(&|f| run(f) && lihaaf_failed(f)),
        ),
        (
            "results.mismatch_count",
            envelope.results.mismatch_count,
            count(&|f| f.outcome == "mismatch"),
        ),
    ];
    for (field, claimed, evidenced) in expected {
        if claimed != evidenced {
            return Some(format!(
                "{field} = {claimed}, but the per-fixture evidence shows {evidenced}"
            ));
        }
    }

    // `mismatch_examples` names each mismatch once, with the type its
    // comparison has.
    if envelope.mismatch_examples.len() != mismatch_types.len() {
        return Some(
            "mismatch_examples does not name exactly the fixtures the evidence shows as \
             mismatches"
                .to_string(),
        );
    }
    let mut examples: BTreeMap<&str, &str> = BTreeMap::new();
    for example in &envelope.mismatch_examples {
        examples.insert(example.fixture.as_str(), example.mismatch_type.as_str());
    }
    if examples.keys().ne(mismatch_types.keys()) {
        return Some(
            "mismatch_examples does not name exactly the fixtures the evidence shows as \
             mismatches"
                .to_string(),
        );
    }
    for (fixture, expected_type) in &mismatch_types {
        let claimed = examples.get(fixture).copied().unwrap_or_default();
        if claimed != *expected_type {
            return Some(format!(
                "mismatch_examples gives fixture `{fixture}` the type `{claimed}`, but its \
                 evidence makes it `{expected_type}`"
            ));
        }
    }

    // `excluded_fixtures` names each excluded fixture once, with the
    // reason its evidence gives.
    let excluded: BTreeMap<&str, &str> = fixtures
        .iter()
        .filter(|f| f.outcome == "excluded")
        .map(|f| (f.fixture.as_str(), f.detail.as_str()))
        .collect();
    let mut excluded_listed: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in &envelope.excluded_fixtures {
        excluded_listed.insert(entry.fixture.as_str(), entry.reason.as_str());
    }
    if excluded_listed.keys().ne(excluded.keys())
        || envelope.excluded_fixtures.len() != excluded.len()
    {
        return Some(
            "excluded_fixtures does not name exactly the fixtures the evidence shows as excluded"
                .to_string(),
        );
    }
    for (fixture, reason) in &excluded {
        if excluded_listed.get(fixture) != Some(reason) {
            return Some(format!(
                "excluded_fixtures gives fixture `{fixture}` another reason than its evidence \
                 does"
            ));
        }
    }
    None
}

/// What, if anything, is wrong with one fixture's evidence on its own:
/// a kind, baseline result, or lihaaf side the gate does not know, an
/// excluded fixture with a verdict, an incomplete fixture, or an outcome
/// its two sides do not give (see [`crate::compat::join::compare`]). A
/// mismatch's type is recorded in `mismatch_types` for the check against
/// `mismatch_examples`.
fn fixture_problem<'a>(
    fixture: &'a crate::compat::report::FixtureEvidence,
    mismatch_types: &mut BTreeMap<&'a str, &'static str>,
) -> Option<String> {
    use crate::compat::join::Comparison;

    let name = fixture.fixture.as_str();
    if !matches!(fixture.kind.as_str(), "pass" | "compile_fail") {
        return Some(format!(
            "fixture `{name}` has a kind the gate does not know (`{}`)",
            fixture.kind
        ));
    }
    if !matches!(fixture.baseline.as_str(), "pass" | "fail" | "unknown") {
        return Some(format!(
            "fixture `{name}` has a baseline result the gate does not know (`{}`)",
            fixture.baseline
        ));
    }
    let lihaaf = fixture.lihaaf.as_str();
    if !matches!(lihaaf, "not_run" | "unfinished")
        && crate::verdict::exit_code_of_label(lihaaf).is_none()
    {
        return Some(format!(
            "fixture `{name}` has a lihaaf verdict the gate does not know (`{lihaaf}`), so the \
             exit code its verdicts imply is unknown"
        ));
    }
    let derived = match fixture.outcome.as_str() {
        "excluded" => {
            if lihaaf != "not_run" {
                return Some(format!(
                    "fixture `{name}` is excluded, but its evidence gives it the lihaaf verdict \
                     `{lihaaf}`: compat runs no excluded fixture"
                ));
            }
            return None;
        }
        "incomplete" => {
            return Some(format!(
                "fixture `{name}` was not compared ({}): an incomplete comparison cannot score",
                fixture.detail
            ));
        }
        "match" | "mismatch" => crate::compat::join::compare(&fixture.baseline, lihaaf),
        other => {
            return Some(format!(
                "fixture `{name}` has an outcome the gate does not know (`{other}`)"
            ));
        }
    };
    let derived_outcome = match derived {
        Comparison::Match => "match",
        Comparison::Mismatch(kind) => {
            mismatch_types.insert(name, kind);
            "mismatch"
        }
        Comparison::Incomplete => "incomplete",
    };
    if derived_outcome != fixture.outcome {
        return Some(format!(
            "fixture `{name}` claims the outcome `{}`, but baseline `{}` and lihaaf `{lihaaf}` \
             make it `{derived_outcome}`",
            fixture.outcome, fixture.baseline
        ));
    }
    None
}

/// Read a `baseline.toml` file from disk and call [`parse_baseline`].
/// Convenience entry for tests and the (future) CI runner; the gate
/// itself ([`check_gate`]) accepts the already-parsed map so the test
/// suite can synthesize ceilings without writing to disk.
pub fn load_baseline(path: &Path) -> Result<BTreeMap<String, Ceiling>, Error> {
    let bytes = std::fs::read(path)
        .map_err(|e| Error::io(e, "reading compat baseline.toml", Some(path.to_path_buf())))?;
    parse_baseline(&bytes, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::report::{
        BaselineCounts, Commands, CompatEnvelope, ExcludedFixture, FixtureEvidence, LihaafCounts,
        MismatchExample, OverlayMetadata, Results,
    };

    /// A ceiling map enrolling `demo` with `n_max`.
    fn demo(n_max: u32) -> BTreeMap<String, Ceiling> {
        BTreeMap::from([("demo".to_string(), Ceiling { n_max })])
    }

    /// A consistent envelope for `crate_name`: one fixture that matches,
    /// and `mismatch_count` that do not (baseline pass, lihaaf
    /// `SNAPSHOT_DIFF`), with the counts, lists, and exit codes their
    /// evidence implies.
    fn envelope_with(crate_name: &str, mismatch_count: u32) -> CompatEnvelope {
        let mut env = CompatEnvelope {
            schema_version: 1,
            mode: "compat".into(),
            crate_name: crate_name.into(),
            commit: String::new(),
            commands: Commands {
                baseline: "cargo test".into(),
                lihaaf: "cargo lihaaf --compat".into(),
            },
            results: Results {
                baseline: BaselineCounts {
                    pass: 0,
                    fail: 0,
                    unknown_count: 0,
                    exit_code: 0,
                    dur_ms: 0,
                },
                lihaaf: LihaafCounts {
                    pass: 0,
                    fail: 0,
                    exit_code: 0,
                    dur_ms: 0,
                    toolchain: "rustc 1.95.0".into(),
                },
                mismatch_count: 0,
            },
            mismatch_examples: Vec::new(),
            errors: Vec::new(),
            excluded_fixtures: Vec::new(),
            generated_paths: Vec::new(),
            overlay: OverlayMetadata {
                generated: true,
                dropped_comments: Vec::new(),
                upstream_already_has_dylib: false,
            },
            toolchain: "rustc 1.95.0".into(),
            fixtures: Vec::new(),
        };
        add_fixture(&mut env, "tests/ui/match.rs", "pass", "OK", "match");
        for n in 0..mismatch_count {
            add_fixture(
                &mut env,
                &format!("tests/ui/m{n}.rs"),
                "pass",
                "SNAPSHOT_DIFF",
                "mismatch",
            );
        }
        env
    }

    /// The reason every excluded fixture of these envelopes has.
    const NOT_SELECTED: &str = "not selected by --compat-filter";

    /// Add one fixture's evidence to `env`, with the counts, lists, and
    /// exit codes it implies: a trybuild failure fails `cargo test` (101),
    /// lihaaf's exit code is its most severe run verdict's, a mismatch is
    /// listed with the type its two sides give it, and an excluded
    /// fixture with its reason.
    fn add_fixture(
        env: &mut CompatEnvelope,
        name: &str,
        baseline: &str,
        lihaaf: &str,
        outcome: &str,
    ) {
        match baseline {
            "pass" => env.results.baseline.pass += 1,
            "fail" => {
                env.results.baseline.fail += 1;
                env.results.baseline.exit_code = 101;
            }
            _ => {}
        }
        match outcome {
            "excluded" => env.excluded_fixtures.push(ExcludedFixture {
                fixture: name.into(),
                reason: NOT_SELECTED.into(),
            }),
            _ if matches!(lihaaf, "OK" | "BLESSED") => env.results.lihaaf.pass += 1,
            _ if matches!(lihaaf, "not_run" | "unfinished") => {}
            _ => env.results.lihaaf.fail += 1,
        }
        if outcome != "excluded"
            && let Some(code) = crate::verdict::exit_code_of_label(lihaaf)
        {
            let code = i32::from(code as u8);
            env.results.lihaaf.exit_code = env.results.lihaaf.exit_code.max(code);
        }
        if outcome == "mismatch" {
            let mismatch_type = match crate::compat::join::compare(baseline, lihaaf) {
                crate::compat::join::Comparison::Mismatch(kind) => kind,
                other => panic!("{baseline} / {lihaaf} is no mismatch: {other:?}"),
            };
            env.results.mismatch_count += 1;
            env.mismatch_examples.push(MismatchExample {
                fixture: name.into(),
                mismatch_type: mismatch_type.into(),
                notes: String::new(),
            });
        }
        env.fixtures.push(FixtureEvidence {
            fixture: name.into(),
            kind: "compile_fail".into(),
            baseline: baseline.into(),
            lihaaf: lihaaf.into(),
            outcome: outcome.into(),
            detail: if outcome == "excluded" {
                NOT_SELECTED.into()
            } else {
                String::new()
            },
        });
    }

    /// The gate's verdict on `env` must be a block whose reason contains
    /// every one of `needles`.
    #[track_caller]
    fn assert_blocks(baseline: &BTreeMap<String, Ceiling>, env: &CompatEnvelope, needles: &[&str]) {
        match check_gate(baseline, env) {
            GateOutcome::Block(msg) => {
                for needle in needles {
                    assert!(msg.contains(needle), "{needle:?} not in: {msg}");
                }
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn parse_baseline_accepts_empty_input() {
        let map = parse_baseline(b"", Path::new("baseline.toml")).expect("empty must parse");
        assert!(map.is_empty());
    }

    #[test]
    fn parse_baseline_reads_one_crate() {
        let toml = b"[serde-json]\nn_max = 12\n";
        let map = parse_baseline(toml, Path::new("baseline.toml")).expect("must parse");
        assert_eq!(map.len(), 1);
        assert_eq!(map["serde-json"].n_max, 12);
    }

    /// A row that still documents an exit code is refused, naming the
    /// key and why it is gone, rather than parsed and silently ignored.
    #[test]
    fn parse_baseline_rejects_the_retired_expected_exit_code() {
        for value in ["101", "0", "\"oops\""] {
            let toml = format!("[fixture-crate]\nn_max = 0\nexpected_exit_code = {value}\n");
            let err = parse_baseline(toml.as_bytes(), Path::new("baseline.toml"))
                .expect_err("expected_exit_code must be refused");
            let msg = format!("{err:?}");
            assert!(msg.contains("expected_exit_code"), "{value}: {msg}");
            assert!(msg.contains("no longer read"), "{value}: {msg}");
        }
    }

    #[test]
    fn parse_baseline_rejects_negative_n_max() {
        let toml = b"[foo]\nn_max = -1\n";
        let err = parse_baseline(toml, Path::new("baseline.toml")).expect_err("must reject");
        let msg = format!("{err:?}");
        assert!(msg.contains("non-negative"), "got: {msg}");
    }

    #[test]
    fn parse_baseline_rejects_missing_n_max() {
        let toml = b"[foo]\nother = 1\n";
        let err = parse_baseline(toml, Path::new("baseline.toml")).expect_err("must reject");
        let msg = format!("{err:?}");
        assert!(msg.contains("n_max"), "got: {msg}");
    }

    /// The boundaries the gate workflow's schema check mirrors: `n_max`
    /// is an integer in the u32 range, a boolean or float is not one, the
    /// input is UTF-8, other keys are ignored, and `expected_exit_code` is
    /// refused whatever its value.
    #[test]
    fn parse_baseline_holds_the_value_ranges_the_workflow_mirrors() {
        let parse = |toml: &[u8]| parse_baseline(toml, Path::new("baseline.toml"));
        let accepted = parse(b"[a]\nn_max = 4294967295\nnote = \"x\"\n[b]\nn_max = 0\n")
            .expect("boundary values parse");
        assert_eq!(accepted["a"].n_max, u32::MAX);
        assert_eq!(accepted["b"].n_max, 0);
        for rejected in [
            &b"[a]\nn_max = 4294967296\n"[..],
            b"[a]\nn_max = true\n",
            b"[a]\nn_max = 1.0\n",
            b"[a]\nn_max = 0\nexpected_exit_code = 0\n",
            b"[a]\nn_max = 0\nexpected_exit_code = 2147483648\n",
            b"[a]\nn_max = 0\nexpected_exit_code = false\n",
            b"[a]\nn_max = 1 # \xff\n",
        ] {
            assert!(
                parse(rejected).is_err(),
                "{}",
                String::from_utf8_lossy(rejected)
            );
        }
    }

    #[test]
    fn check_gate_unenrolled_crate_is_noop() {
        let env = envelope_with("not-listed", 99);
        assert_eq!(check_gate(&BTreeMap::new(), &env), GateOutcome::NotEnrolled);
    }

    /// Fixtures only lihaaf fails count against `n_max`: lihaaf's
    /// non-zero exit code, which its own verdicts imply, does not make the
    /// run unscorable.
    #[test]
    fn check_gate_under_and_at_ceiling_passes() {
        for mismatches in [3, 5] {
            let env = envelope_with("demo", mismatches);
            assert_eq!(env.results.lihaaf.exit_code, 1);
            assert_eq!(
                check_gate(&demo(5), &env),
                GateOutcome::Allow,
                "{mismatches}"
            );
        }
    }

    #[test]
    fn check_gate_over_ceiling_blocks() {
        let env = envelope_with("demo", 6);
        assert_blocks(&demo(5), &env, &["mismatch_count", "n_max"]);
    }

    /// A fixture both sides fail is a match, so a pilot whose baseline
    /// `cargo test` fails (101) and whose lihaaf session reports the same
    /// fixtures failing (1) scores, though the two exit codes differ.
    #[test]
    fn check_gate_scores_a_pilot_whose_fixtures_fail_on_both_sides() {
        let mut env = envelope_with("demo", 1);
        add_fixture(
            &mut env,
            "tests/ui/both.rs",
            "fail",
            "SNAPSHOT_DIFF",
            "match",
        );
        assert_eq!(env.results.baseline.exit_code, 101);
        assert_eq!(env.results.lihaaf.exit_code, 1);
        assert_eq!(check_gate(&demo(1), &env), GateOutcome::Allow);
    }

    /// lihaaf's exit code must be the one its verdicts imply: one that
    /// says more (a cleanup residue's 8) or less (0 beside a failing
    /// verdict) than the verdicts cannot score, and neither can a verdict
    /// the gate does not know.
    #[test]
    fn check_gate_blocks_a_lihaaf_exit_code_its_verdicts_do_not_imply() {
        let mut residue = envelope_with("demo", 0);
        residue.results.lihaaf.exit_code = 8;
        assert_blocks(
            &demo(5),
            &residue,
            &["lihaaf.exit_code = 8", "imply 0", "cleanup residue"],
        );

        let mut understated = envelope_with("demo", 1);
        understated.results.lihaaf.exit_code = 0;
        assert_blocks(&demo(5), &understated, &["lihaaf.exit_code = 0", "imply 1"]);

        let mut severity = envelope_with("demo", 1);
        add_fixture(
            &mut severity,
            "tests/ui/missing.rs",
            "pass",
            "SNAPSHOT_MISSING",
            "mismatch",
        );
        assert_eq!(check_gate(&demo(5), &severity), GateOutcome::Allow);
        severity.results.lihaaf.exit_code = 1;
        assert_blocks(&demo(5), &severity, &["imply 2", "SNAPSHOT_MISSING"]);

        // A label the gate does not know counts as a lihaaf failure in the
        // totals, which this envelope's counts then agree with.
        let mut unknown = envelope_with("demo", 0);
        unknown.fixtures[0].lihaaf = "PASSED".into();
        unknown.results.lihaaf.pass -= 1;
        unknown.results.lihaaf.fail += 1;
        assert_blocks(&demo(5), &unknown, &["`PASSED`"]);
    }

    /// trybuild's exit code must agree with its results: `cargo test`
    /// fails exactly when a fixture fails.
    #[test]
    fn check_gate_blocks_a_baseline_exit_code_its_results_do_not_explain() {
        let mut hidden_failure = envelope_with("demo", 0);
        add_fixture(
            &mut hidden_failure,
            "tests/ui/f.rs",
            "fail",
            "SNAPSHOT_DIFF",
            "match",
        );
        hidden_failure.results.baseline.exit_code = 0;
        assert_blocks(
            &demo(5),
            &hidden_failure,
            &["baseline.exit_code = 0", "tests/ui/f.rs"],
        );

        let mut other_failure = envelope_with("demo", 0);
        other_failure.results.baseline.exit_code = 101;
        assert_blocks(
            &demo(5),
            &other_failure,
            &["baseline.exit_code = 101", "failed no recognized fixture"],
        );
    }

    #[test]
    fn check_gate_blocks_when_errors_nonempty() {
        let mut env = envelope_with("demo", 0);
        env.errors.push(crate::compat::report::EnvelopeError {
            error_type: "discovery_unrecognized".into(),
            fixture: None,
            file: "tests/trybuild.rs".into(),
            line: 42,
            detail: "unrecognized test pattern".into(),
        });
        assert_blocks(
            &demo(5),
            &env,
            &["envelope.errors", "discovery_unrecognized"],
        );
    }

    /// An excluded fixture without a baseline result leaves the totals
    /// apart, which the excluded count cannot account for.
    #[test]
    fn check_gate_blocks_when_totals_diverge() {
        let mut env = envelope_with("demo", 0);
        add_fixture(
            &mut env,
            "tests/ui/skip.rs",
            "unknown",
            "not_run",
            "excluded",
        );
        assert_blocks(
            &demo(5),
            &env,
            &["per-side totals", "excluded_fixtures.len() = 1"],
        );
    }

    #[test]
    fn check_gate_allows_when_excluded_accounts_for_delta() {
        let mut env = envelope_with("demo", 0);
        add_fixture(
            &mut env,
            "tests/ui/skip_a.rs",
            "pass",
            "not_run",
            "excluded",
        );
        add_fixture(
            &mut env,
            "tests/ui/skip_b.rs",
            "pass",
            "not_run",
            "excluded",
        );
        // baseline 3 == lihaaf 1 + excluded 2 — divergence accounted for.
        assert_eq!(check_gate(&demo(5), &env), GateOutcome::Allow);
    }

    /// Totals alone can hide two fixtures that swapped results: the
    /// evidence shows two mismatches, so an envelope claiming none is
    /// refused even though every total agrees.
    #[test]
    fn check_gate_blocks_counts_the_evidence_contradicts() {
        let mut env = envelope_with("demo", 0);
        add_fixture(&mut env, "tests/ui/a.rs", "fail", "OK", "mismatch");
        add_fixture(
            &mut env,
            "tests/ui/b.rs",
            "pass",
            "SNAPSHOT_DIFF",
            "mismatch",
        );
        assert_eq!(check_gate(&demo(5), &env), GateOutcome::Allow);

        let mut hidden = env.clone();
        hidden.results.mismatch_count = 0;
        hidden.mismatch_examples.clear();
        assert_blocks(&demo(5), &hidden, &["mismatch_count"]);

        let mut swapped = env.clone();
        swapped.mismatch_examples[0].fixture = "tests/ui/other.rs".into();
        assert_blocks(&demo(5), &swapped, &["mismatch_examples"]);

        let mut miscounted = env.clone();
        miscounted.results.lihaaf.pass += 1;
        miscounted.results.lihaaf.fail -= 1;
        assert_blocks(&demo(5), &miscounted, &["results.lihaaf.pass"]);
    }

    /// A baseline killed by a signal (exit code `-1`) after it printed a
    /// failing fixture matched lihaaf's failure, and any non-zero exit
    /// satisfied a recognized failure: such a run scored with no mismatch.
    /// A negative exit code is no status of the baseline's own.
    #[test]
    fn check_gate_blocks_a_baseline_without_an_exit_status_of_its_own() {
        let mut env = envelope_with("demo", 0);
        add_fixture(&mut env, "tests/ui/f.rs", "fail", "SNAPSHOT_DIFF", "match");
        assert_eq!(check_gate(&demo(0), &env), GateOutcome::Allow);
        for exit_code in [-1, -1_073_741_819] {
            env.results.baseline.exit_code = exit_code;
            assert_blocks(
                &demo(0),
                &env,
                &[
                    &format!("baseline.exit_code = {exit_code}"),
                    "status of its own",
                ],
            );
        }
    }

    /// Every claimed outcome and mismatch type is checked against the one
    /// the fixture's two sides give it, and an excluded fixture must be
    /// excluded as its evidence says: an otherwise consistent envelope
    /// forging any of them scored.
    #[test]
    fn check_gate_blocks_evidence_its_two_sides_contradict() {
        let baseline = demo(0);

        // baseline pass, lihaaf WORKER_CRASHED, claimed a match: the
        // counts, the exit codes (5), and the lists all agree with that.
        let mut forged_match = envelope_with("demo", 0);
        forged_match.fixtures[0].lihaaf = "WORKER_CRASHED".into();
        forged_match.results.lihaaf.pass = 0;
        forged_match.results.lihaaf.fail = 1;
        forged_match.results.lihaaf.exit_code = 5;
        assert_blocks(
            &baseline,
            &forged_match,
            &[
                "`tests/ui/match.rs`",
                "claims the outcome `match`",
                "`mismatch`",
            ],
        );

        let mut forged_type = envelope_with("demo", 1);
        forged_type.mismatch_examples[0].mismatch_type = "infra_error".into();
        assert_blocks(
            &demo(1),
            &forged_type,
            &["`infra_error`", "`snapshot_mismatch`"],
        );

        let mut forged_mismatch = envelope_with("demo", 0);
        forged_mismatch.fixtures[0].outcome = "mismatch".into();
        forged_mismatch.results.mismatch_count = 1;
        forged_mismatch
            .mismatch_examples
            .push(crate::compat::report::MismatchExample {
                fixture: "tests/ui/match.rs".into(),
                mismatch_type: "snapshot_mismatch".into(),
                notes: String::new(),
            });
        assert_blocks(&demo(1), &forged_mismatch, &["make it `match`"]);

        let mut ran_excluded = envelope_with("demo", 0);
        add_fixture(
            &mut ran_excluded,
            "tests/ui/skip.rs",
            "pass",
            "not_run",
            "excluded",
        );
        ran_excluded.fixtures[1].lihaaf = "OK".into();
        assert_blocks(&baseline, &ran_excluded, &["is excluded", "`OK`"]);

        let mut other_reason = envelope_with("demo", 0);
        add_fixture(
            &mut other_reason,
            "tests/ui/skip.rs",
            "pass",
            "not_run",
            "excluded",
        );
        other_reason.excluded_fixtures[0].reason = "unsupported: elsewhere".into();
        assert_blocks(&baseline, &other_reason, &["another reason"]);

        let mut unknown_kind = envelope_with("demo", 0);
        unknown_kind.fixtures[0].kind = "should_panic".into();
        assert_blocks(&baseline, &unknown_kind, &["kind", "`should_panic`"]);

        let mut unknown_baseline = envelope_with("demo", 0);
        unknown_baseline.fixtures[0].baseline = "skipped".into();
        assert_blocks(
            &baseline,
            &unknown_baseline,
            &["baseline result", "`skipped`"],
        );
    }

    /// The gate reads schema-1 `compat` envelopes of a Cargo package, as
    /// the pilot workflow does, before it looks the crate up: it read any
    /// schema version, mode, and crate name.
    #[test]
    fn check_gate_blocks_what_is_not_a_schema_one_compat_envelope() {
        let mut schema = envelope_with("demo", 0);
        schema.schema_version = 2;
        assert_blocks(&demo(0), &schema, &["schema_version = 2"]);

        let mut mode = envelope_with("demo", 0);
        mode.mode = "strict".into();
        assert_blocks(&demo(0), &mode, &["mode = `strict`"]);

        for name in ["", "not a name", "demo\n"] {
            let env = envelope_with(name, 0);
            let enrolled = BTreeMap::from([(name.to_string(), Ceiling { n_max: 0 })]);
            assert_blocks(&enrolled, &env, &["not a Cargo package name"]);
        }
        // Not enrolled still means not enrolled for a well-formed one.
        assert_eq!(
            check_gate(&BTreeMap::new(), &envelope_with("other-crate_2", 0)),
            GateOutcome::NotEnrolled
        );
    }

    /// An envelope without evidence, one whose every fixture is excluded,
    /// one with an incomplete or twice-listed fixture, and one whose
    /// exclusions disagree with the evidence cannot score.
    #[test]
    fn check_gate_blocks_missing_or_incomplete_evidence() {
        let baseline = demo(5);

        let mut empty = envelope_with("demo", 0);
        empty.fixtures.clear();
        empty.results.baseline.pass = 0;
        empty.results.lihaaf.pass = 0;
        assert_blocks(&baseline, &empty, &["no per-fixture evidence"]);

        let mut all_excluded = envelope_with("demo", 0);
        all_excluded.fixtures.clear();
        all_excluded.results.baseline.pass = 0;
        all_excluded.results.lihaaf.pass = 0;
        add_fixture(
            &mut all_excluded,
            "tests/ui/x.rs",
            "pass",
            "not_run",
            "excluded",
        );
        all_excluded.results.baseline.pass = 0;
        all_excluded.fixtures[0].baseline = "unknown".into();
        all_excluded.excluded_fixtures.clear();
        assert_blocks(
            &baseline,
            &all_excluded,
            &["every recognized fixture is excluded"],
        );

        let mut incomplete = envelope_with("demo", 0);
        add_fixture(
            &mut incomplete,
            "tests/ui/late.rs",
            "unknown",
            "not_run",
            "incomplete",
        );
        assert_blocks(&baseline, &incomplete, &["tests/ui/late.rs"]);

        let mut twice = envelope_with("demo", 0);
        twice.fixtures.push(twice.fixtures[0].clone());
        assert_blocks(&baseline, &twice, &["listed twice"]);

        let mut excluded = envelope_with("demo", 0);
        add_fixture(
            &mut excluded,
            "tests/ui/skip.rs",
            "pass",
            "not_run",
            "excluded",
        );
        excluded.excluded_fixtures[0].fixture = "tests/ui/elsewhere.rs".into();
        assert_blocks(&baseline, &excluded, &["excluded_fixtures"]);
    }
}
