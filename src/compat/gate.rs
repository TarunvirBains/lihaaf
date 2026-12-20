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
//! and §5:
//!
//! 1. `crate_name` exists in `baseline.toml` (otherwise the pilot is not
//!    enrolled and the gate is a NO-OP — the workflow shows a "no
//!    ceiling configured" message and lets the PR proceed).
//! 2. `errors` is empty (§5: `errors == []` — any envelope-recorded
//!    error invalidates the run).
//! 3. `results.mismatch_count <= N_<crate>` (the shrinking-only rule).
//! 4. Exit-code rule (§5: both `0`, OR both equal and documented as
//!    expected-fail in the crate's matrix entry):
//!    - If the crate's [`Ceiling`] declares `expected_exit_code =
//!      Some(N)`, BOTH `results.baseline.exit_code` and
//!      `results.lihaaf.exit_code` must equal `N`.
//!    - If `expected_exit_code` is `None` (the default), BOTH must
//!      equal `0`.
//! 5. `baseline.pass + baseline.fail == lihaaf.pass + lihaaf.fail +
//!    excluded_fixtures.len()` (§5: the per-side totals must match
//!    unless the `excluded_fixtures` set accounts for the delta).
//! 6. The per-fixture evidence (`fixtures`) shows a complete comparison
//!    the totals above stand for: at least one fixture compared, none
//!    incomplete, no fixture listed twice, and every count,
//!    `mismatch_count`, `mismatch_examples`, and `excluded_fixtures`
//!    exactly what the evidence says. Totals alone can hide two fixtures
//!    whose results swapped, or a fixture no side ran; an envelope
//!    without evidence (from a lihaaf that did not record it), or whose
//!    fields disagree with it, cannot score.
//!
//! Any rule violation produces [`GateOutcome::Block`] with a directed
//! diagnostic naming the offending field and threshold; otherwise
//! [`GateOutcome::Allow`].
//!
//! `results.baseline.unknown_count` is **not** a gate input — the spec
//! lists only the field groups above, and trybuild's wrapper pattern
//! (one libtest test for N fixtures) makes `unknown_count >= 1` the
//! common case for trybuild adopters. A recognized fixture without a
//! baseline result is caught by rules 2 and 6 instead. The field is still serialized in the envelope as a
//! diagnostic signal so adopters can inspect parser-correlation issues;
//! the gate just does not enforce it.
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
/// `expected_exit_code` is the §5 expected-fail surface: when set, the
/// gate allows BOTH baseline and lihaaf exit codes to be `N` (not `0`)
/// without flagging the run as broken. Used by pilot crates whose
/// baseline `cargo test` legitimately exits non-zero (e.g. the
/// baseline tests are expected to fail — the pilot is enrolled
/// specifically to measure compat-mode behavior under that condition).
/// Default `None` — the gate requires both exit codes to be `0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling {
    /// Maximum number of `results.mismatch_count` entries the gate
    /// allows. Per §5 the value shrinks over time as the pilot stabilizes.
    ///
    /// The crate name is the BTreeMap key — not duplicated here.
    pub n_max: u32,
    /// Optional documented expected exit code. When `Some(N)`, the
    /// gate requires `baseline.exit_code == N` AND `lihaaf.exit_code
    /// == N` — both equal AND matching the declared expectation. When
    /// `None`, the gate requires both `== 0`.
    ///
    /// Source: the TOML key `expected_exit_code = <integer>` on the
    /// crate's row in `compat/baseline.toml`. Omitting the key leaves
    /// this field `None`.
    pub expected_exit_code: Option<i32>,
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
/// and the value is a table with a required `n_max` integer and an
/// optional `expected_exit_code` integer. Example:
///
/// ```toml
/// [serde-json]
/// n_max = 12
///
/// [anyhow]
/// n_max = 3
///
/// [some-pilot-with-expected-fail]
/// n_max = 0
/// expected_exit_code = 101
/// ```
///
/// `expected_exit_code` enables the §5 expected-fail surface — both
/// baseline and lihaaf exit codes must equal the documented value for
/// the gate to pass. Omitting the key leaves the rule at "both exit
/// codes must be `0`".
///
/// Empty input produces an empty map.
///
/// **Errors.** Returns [`Error::TomlParse`] on malformed TOML, missing
/// or negative `n_max`, or a non-integer `expected_exit_code` value.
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
        // `expected_exit_code` is optional. When present it must be an
        // integer; the range is i32 because process exit codes on
        // every platform fit (TOML integers are i64, the gate field
        // is i32 to match the envelope). A non-integer value is
        // rejected; absence is a documented no-op.
        let expected_exit_code = match sub.get("expected_exit_code") {
            None => None,
            Some(v) => {
                let raw = v.as_integer().ok_or_else(|| Error::TomlParse {
                    path: source.to_path_buf(),
                    message: format!(
                        "baseline.toml `{crate_name}.expected_exit_code` must be an integer"
                    ),
                })?;
                let n = i32::try_from(raw).map_err(|_| Error::TomlParse {
                    path: source.to_path_buf(),
                    message: format!(
                        "baseline.toml `{crate_name}.expected_exit_code = {raw}` does not fit i32"
                    ),
                })?;
                Some(n)
            }
        };
        out.insert(
            crate_name.clone(),
            Ceiling {
                n_max,
                expected_exit_code,
            },
        );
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

    // §5 exit-code rule. The spec allows non-zero exits IF both sides
    // match AND the crate's baseline.toml row documents the
    // expectation. `expected_exit_code` (when set) is the documented
    // target value; otherwise both must be 0.
    let required_exit = ceiling.expected_exit_code.unwrap_or(0);
    if envelope.results.baseline.exit_code != required_exit {
        return GateOutcome::Block(format!(
            "baseline.exit_code = {} (must be {required_exit}; {})",
            envelope.results.baseline.exit_code,
            if ceiling.expected_exit_code.is_some() {
                "the crate's baseline.toml documents expected_exit_code"
            } else {
                "the baseline `cargo test` invocation must succeed before deltas are meaningful"
            },
        ));
    }
    if envelope.results.lihaaf.exit_code != required_exit {
        return GateOutcome::Block(format!(
            "lihaaf.exit_code = {} (must be {required_exit}; {})",
            envelope.results.lihaaf.exit_code,
            if ceiling.expected_exit_code.is_some() {
                "the crate's baseline.toml documents expected_exit_code"
            } else {
                "the inner lihaaf compat run must produce a clean session"
            },
        ));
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

    if let Some(problem) = evidence_problem(envelope) {
        return GateOutcome::Block(problem);
    }

    GateOutcome::Allow
}

/// What, if anything, keeps `envelope`'s per-fixture evidence from
/// standing for a complete comparison its counts describe (rule 6 of the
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
    for fixture in fixtures {
        if !names.insert(fixture.fixture.as_str()) {
            return Some(format!(
                "fixture `{}` is listed twice in `fixtures`",
                fixture.fixture
            ));
        }
        match fixture.outcome.as_str() {
            "match" | "mismatch" | "excluded" => {}
            "incomplete" => {
                return Some(format!(
                    "fixture `{}` was not compared ({}): an incomplete comparison cannot score",
                    fixture.fixture, fixture.detail
                ));
            }
            other => {
                return Some(format!(
                    "fixture `{}` has an outcome the gate does not know (`{other}`)",
                    fixture.fixture
                ));
            }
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

    fn listed(names: Vec<&str>) -> std::collections::BTreeSet<&str> {
        names.into_iter().collect()
    }
    let mismatched = listed(
        fixtures
            .iter()
            .filter(|f| f.outcome == "mismatch")
            .map(|f| f.fixture.as_str())
            .collect(),
    );
    let examples = listed(
        envelope
            .mismatch_examples
            .iter()
            .map(|m| m.fixture.as_str())
            .collect(),
    );
    if examples != mismatched || envelope.mismatch_examples.len() != mismatched.len() {
        return Some(
            "mismatch_examples does not name exactly the fixtures the evidence shows as \
             mismatches"
                .to_string(),
        );
    }
    let excluded = listed(
        fixtures
            .iter()
            .filter(|f| f.outcome == "excluded")
            .map(|f| f.fixture.as_str())
            .collect(),
    );
    let excluded_listed = listed(
        envelope
            .excluded_fixtures
            .iter()
            .map(|e| e.fixture.as_str())
            .collect(),
    );
    if excluded_listed != excluded || envelope.excluded_fixtures.len() != excluded.len() {
        return Some(
            "excluded_fixtures does not name exactly the fixtures the evidence shows as excluded"
                .to_string(),
        );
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

    /// A consistent envelope for `crate_name`: one fixture that matches,
    /// `mismatch_count` that do not (baseline pass, lihaaf
    /// `SNAPSHOT_DIFF`), with the counts and lists their evidence implies.
    fn envelope_with(
        crate_name: &str,
        mismatch_count: u32,
        baseline_unknown: u32,
        baseline_exit: i32,
        lihaaf_exit: i32,
    ) -> CompatEnvelope {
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
                    unknown_count: baseline_unknown,
                    exit_code: baseline_exit,
                    dur_ms: 0,
                },
                lihaaf: LihaafCounts {
                    pass: 0,
                    fail: 0,
                    exit_code: lihaaf_exit,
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

    /// Add one fixture's evidence to `env`, with the counts and lists it
    /// implies.
    fn add_fixture(
        env: &mut CompatEnvelope,
        name: &str,
        baseline: &str,
        lihaaf: &str,
        outcome: &str,
    ) {
        match baseline {
            "pass" => env.results.baseline.pass += 1,
            "fail" => env.results.baseline.fail += 1,
            _ => {}
        }
        match outcome {
            "excluded" => env.excluded_fixtures.push(ExcludedFixture {
                fixture: name.into(),
                reason: "not selected by --compat-filter".into(),
            }),
            _ if matches!(lihaaf, "OK" | "BLESSED") => env.results.lihaaf.pass += 1,
            _ if matches!(lihaaf, "not_run" | "unfinished") => {}
            _ => env.results.lihaaf.fail += 1,
        }
        if outcome == "mismatch" {
            env.results.mismatch_count += 1;
            env.mismatch_examples.push(MismatchExample {
                fixture: name.into(),
                mismatch_type: "snapshot_mismatch".into(),
                notes: String::new(),
            });
        }
        env.fixtures.push(FixtureEvidence {
            fixture: name.into(),
            kind: "compile_fail".into(),
            baseline: baseline.into(),
            lihaaf: lihaaf.into(),
            outcome: outcome.into(),
            detail: String::new(),
        });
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
        // expected_exit_code defaults to None when the key is omitted.
        assert_eq!(map["serde-json"].expected_exit_code, None);
    }

    #[test]
    fn parse_baseline_reads_expected_exit_code() {
        let toml = b"[fixture-crate]\nn_max = 0\nexpected_exit_code = 101\n";
        let map = parse_baseline(toml, Path::new("baseline.toml"))
            .expect("expected_exit_code row must parse");
        assert_eq!(map["fixture-crate"].n_max, 0);
        assert_eq!(map["fixture-crate"].expected_exit_code, Some(101));
    }

    #[test]
    fn parse_baseline_rejects_non_integer_expected_exit_code() {
        let toml = b"[foo]\nn_max = 0\nexpected_exit_code = \"oops\"\n";
        let err = parse_baseline(toml, Path::new("baseline.toml"))
            .expect_err("non-integer expected_exit_code must reject");
        let msg = format!("{err:?}");
        assert!(msg.contains("expected_exit_code"), "got: {msg}");
        assert!(msg.contains("must be an integer"), "got: {msg}");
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
    /// is an integer in the u32 range, `expected_exit_code` one in the
    /// i32 range, a boolean or float is neither, the input is UTF-8, and
    /// other keys are ignored.
    #[test]
    fn parse_baseline_holds_the_value_ranges_the_workflow_mirrors() {
        let parse = |toml: &[u8]| parse_baseline(toml, Path::new("baseline.toml"));
        let accepted = parse(
            b"[a]\nn_max = 4294967295\nexpected_exit_code = -2147483648\nnote = \"x\"\n\
              [b]\nn_max = 0\nexpected_exit_code = 2147483647\n",
        )
        .expect("boundary values parse");
        assert_eq!(accepted["a"].n_max, u32::MAX);
        assert_eq!(accepted["a"].expected_exit_code, Some(i32::MIN));
        assert_eq!(accepted["b"].expected_exit_code, Some(i32::MAX));
        for rejected in [
            &b"[a]\nn_max = 4294967296\n"[..],
            b"[a]\nn_max = true\n",
            b"[a]\nn_max = 1.0\n",
            b"[a]\nn_max = 0\nexpected_exit_code = 2147483648\n",
            b"[a]\nn_max = 0\nexpected_exit_code = -2147483649\n",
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
        let baseline = BTreeMap::new();
        let env = envelope_with("not-listed", 99, 0, 0, 0);
        assert_eq!(check_gate(&baseline, &env), GateOutcome::NotEnrolled);
    }

    #[test]
    fn check_gate_under_ceiling_passes() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let env = envelope_with("demo", 3, 0, 0, 0);
        assert_eq!(check_gate(&baseline, &env), GateOutcome::Allow);
    }

    #[test]
    fn check_gate_at_ceiling_passes() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let env = envelope_with("demo", 5, 0, 0, 0);
        assert_eq!(check_gate(&baseline, &env), GateOutcome::Allow);
    }

    #[test]
    fn check_gate_over_ceiling_blocks() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let env = envelope_with("demo", 6, 0, 0, 0);
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => {
                assert!(msg.contains("mismatch_count"), "got: {msg}");
                assert!(msg.contains("n_max"), "got: {msg}");
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn check_gate_blocks_on_baseline_exit_code_nonzero() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let env = envelope_with("demo", 0, 0, 1, 0);
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => assert!(msg.contains("baseline.exit_code"), "got: {msg}"),
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn check_gate_blocks_on_lihaaf_exit_code_nonzero() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let env = envelope_with("demo", 0, 0, 0, 1);
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => assert!(msg.contains("lihaaf.exit_code"), "got: {msg}"),
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn check_gate_blocks_when_errors_nonempty() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let mut env = envelope_with("demo", 0, 0, 0, 0);
        env.errors.push(crate::compat::report::EnvelopeError {
            error_type: "discovery_unrecognized".into(),
            fixture: None,
            file: "tests/trybuild.rs".into(),
            line: 42,
            detail: "unrecognized test pattern".into(),
        });
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => {
                assert!(msg.contains("envelope.errors"), "got: {msg}");
                assert!(msg.contains("discovery_unrecognized"), "got: {msg}");
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn check_gate_blocks_when_totals_diverge_without_excluded() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let mut env = envelope_with("demo", 0, 0, 0, 0);
        env.results.baseline.pass = 10;
        env.results.baseline.fail = 0;
        env.results.lihaaf.pass = 8;
        env.results.lihaaf.fail = 0;
        // 10 != 8 + 0 — divergence not accounted for.
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => {
                assert!(msg.contains("per-side totals"), "got: {msg}");
                assert!(msg.contains("10"), "got: {msg}");
                assert!(msg.contains("8"), "got: {msg}");
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn check_gate_allows_when_excluded_accounts_for_delta() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let mut env = envelope_with("demo", 0, 0, 0, 0);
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
        assert_eq!(check_gate(&baseline, &env), GateOutcome::Allow);
    }

    /// Totals alone can hide two fixtures that swapped results: the
    /// evidence shows two mismatches, so an envelope claiming none is
    /// refused even though every total agrees.
    #[test]
    fn check_gate_blocks_counts_the_evidence_contradicts() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let mut env = envelope_with("demo", 0, 0, 0, 0);
        add_fixture(&mut env, "tests/ui/a.rs", "fail", "OK", "mismatch");
        add_fixture(
            &mut env,
            "tests/ui/b.rs",
            "pass",
            "SNAPSHOT_DIFF",
            "mismatch",
        );
        assert_eq!(check_gate(&baseline, &env), GateOutcome::Allow);

        let mut hidden = env.clone();
        hidden.results.mismatch_count = 0;
        hidden.mismatch_examples.clear();
        match check_gate(&baseline, &hidden) {
            GateOutcome::Block(msg) => assert!(msg.contains("mismatch_count"), "{msg}"),
            other => panic!("expected Block, got {other:?}"),
        }

        let mut swapped = env.clone();
        swapped.mismatch_examples[0].fixture = "tests/ui/other.rs".into();
        match check_gate(&baseline, &swapped) {
            GateOutcome::Block(msg) => assert!(msg.contains("mismatch_examples"), "{msg}"),
            other => panic!("expected Block, got {other:?}"),
        }

        let mut miscounted = env.clone();
        miscounted.results.lihaaf.pass += 1;
        miscounted.results.lihaaf.fail -= 1;
        match check_gate(&baseline, &miscounted) {
            GateOutcome::Block(msg) => assert!(msg.contains("results.lihaaf.pass"), "{msg}"),
            other => panic!("expected Block, got {other:?}"),
        }
    }

    /// An envelope without evidence, one whose every fixture is excluded,
    /// one with an incomplete or twice-listed fixture, and one whose
    /// exclusions disagree with the evidence cannot score.
    #[test]
    fn check_gate_blocks_missing_or_incomplete_evidence() {
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: None,
            },
        );
        let block = |env: &CompatEnvelope, needle: &str| match check_gate(&baseline, env) {
            GateOutcome::Block(msg) => assert!(msg.contains(needle), "{needle}: {msg}"),
            other => panic!("{needle}: expected Block, got {other:?}"),
        };

        let mut empty = envelope_with("demo", 0, 0, 0, 0);
        empty.fixtures.clear();
        empty.results.baseline.pass = 0;
        empty.results.lihaaf.pass = 0;
        block(&empty, "no per-fixture evidence");

        let mut all_excluded = envelope_with("demo", 0, 0, 0, 0);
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
        block(&all_excluded, "every recognized fixture is excluded");

        let mut incomplete = envelope_with("demo", 0, 0, 0, 0);
        add_fixture(
            &mut incomplete,
            "tests/ui/late.rs",
            "unknown",
            "not_run",
            "incomplete",
        );
        block(&incomplete, "tests/ui/late.rs");

        let mut twice = envelope_with("demo", 0, 0, 0, 0);
        twice.fixtures.push(twice.fixtures[0].clone());
        block(&twice, "listed twice");

        let mut excluded = envelope_with("demo", 0, 0, 0, 0);
        add_fixture(
            &mut excluded,
            "tests/ui/skip.rs",
            "pass",
            "not_run",
            "excluded",
        );
        excluded.excluded_fixtures[0].fixture = "tests/ui/elsewhere.rs".into();
        block(&excluded, "excluded_fixtures");
    }

    #[test]
    fn check_gate_allows_matching_expected_nonzero_exit() {
        // §5 expected-fail surface: when the crate's baseline.toml row
        // declares `expected_exit_code = N`, both baseline and lihaaf
        // exit codes matching N satisfy the gate (otherwise the gate
        // would block any pilot whose baseline legitimately exits
        // non-zero).
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: Some(101),
            },
        );
        // Both sides exit 101 — matches the documented expectation.
        let env = envelope_with("demo", 0, 0, 101, 101);
        assert_eq!(check_gate(&baseline, &env), GateOutcome::Allow);
    }

    #[test]
    fn check_gate_blocks_mismatched_expected_nonzero_exit() {
        // Baseline matches the documented expected_exit_code but
        // lihaaf exits 0 — the two sides do not agree, so the gate
        // blocks. (Symmetric mirror: lihaaf=101, baseline=0 would also
        // block; this test exercises the more common "lihaaf claims
        // clean when baseline didn't" direction.)
        let mut baseline = BTreeMap::new();
        baseline.insert(
            "demo".into(),
            Ceiling {
                n_max: 5,
                expected_exit_code: Some(101),
            },
        );
        let env = envelope_with("demo", 0, 0, 101, 0);
        match check_gate(&baseline, &env) {
            GateOutcome::Block(msg) => {
                assert!(msg.contains("lihaaf.exit_code"), "got: {msg}");
                assert!(msg.contains("must be 101"), "got: {msg}");
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }
}
