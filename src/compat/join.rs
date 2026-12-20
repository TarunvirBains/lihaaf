//! The comparison at the heart of a compat report: the baseline's and the
//! inner session's result for each fixture of the conversion manifest,
//! joined by the fixture's report name.
//!
//! Every count, mismatch, exclusion, and per-fixture evidence entry of the
//! §3.3 envelope is derived here from that one join, so two fixtures that
//! swapped results never cancel out in a total, a fixture no side ran
//! never passes for one that matched, and an incomplete comparison says
//! which fixtures it is missing.
//!
//! ## Outcomes
//!
//! A fixture compat excludes (unsupported, or not selected by
//! `--compat-filter`) is `excluded`. For every other fixture, in order:
//!
//! 1. no lihaaf verdict (the session stopped before it, listed fixtures
//!    instead of running them, or did not start) — `incomplete`;
//! 2. an infrastructure verdict (`TIMEOUT`, `MEMORY_EXHAUSTED`,
//!    `WORKER_CRASHED`, `MALFORMED_DIAGNOSTIC`) — a `mismatch` of type
//!    `infra_error`: lihaaf could not run the fixture as trybuild did;
//! 3. no baseline result (see [`crate::compat::baseline`]) —
//!    `incomplete`;
//! 4. otherwise the two results are compared: lihaaf's `OK` against a
//!    baseline pass is a `match`, against a baseline failure a `mismatch`
//!    of type `baseline_only_fail`; a lihaaf failure against a baseline
//!    failure is a `match`, against a baseline pass a `mismatch` of type
//!    `snapshot_mismatch` (`SNAPSHOT_DIFF`, `SNAPSHOT_DIFF_TOO_LARGE`),
//!    `verdict_mismatch` (`EXPECTED_FAIL_BUT_PASSED`,
//!    `EXPECTED_PASS_BUT_FAILED`), or `lihaaf_only_fail`
//!    (`SNAPSHOT_MISSING`). `BLESSED` counts as a lihaaf pass, as its
//!    verdict passes, but compares as the differing output it recorded:
//!    against a baseline pass it is a `snapshot_mismatch`, so a run with
//!    `--bless` cannot turn a divergence into a match.
//!
//! An `incomplete` fixture is also an `errors[]` entry, so the report
//! cannot score clean.
//!
//! Every record the session reported — a verdict, or a record without one
//! for a fixture it could not finish — is accounted for once: a run
//! fixture takes the one record naming it, and a fixture named by
//! several (two verdicts, a verdict and a record without one, two records
//! without one) is `incomplete`. Those, and a record naming no run
//! fixture, are `lihaaf_result_unexpected` errors.

use std::path::Path;

use crate::compat::baseline::{BaselineEvidence, BaselineResult};
use crate::compat::fixture_convert::{ConversionManifest, ConvertedFixture};
use crate::compat::report::{EnvelopeError, ExcludedFixture, FixtureEvidence, MismatchExample};
use crate::error::Error;
use crate::session::Report;
use crate::verdict::{FixtureResult, Unfinished, UnfinishedFixture, Verdict};

/// What the inner session did, as the join reads it.
pub(crate) enum InnerRun<'a> {
    /// No session ran: the manifest left it nothing to run.
    NotStarted,
    /// The session listed its fixtures (`--list`) and ran none.
    Listed,
    /// The session's result: its report, or the error it ended with
    /// (an interrupted session's error carries the partial report).
    Ran(&'a Result<Report, Error>),
}

/// Everything the envelope derives from the join.
#[derive(Debug, Default)]
pub(crate) struct Joined {
    /// Recognized fixtures — excluded ones too — with one baseline pass.
    pub(crate) baseline_pass: u32,
    /// Recognized fixtures with one baseline failure.
    pub(crate) baseline_fail: u32,
    /// Run fixtures whose lihaaf verdict passes (`OK`, `BLESSED`).
    pub(crate) lihaaf_pass: u32,
    /// Run fixtures with any other lihaaf verdict.
    pub(crate) lihaaf_fail: u32,
    /// One entry per `mismatch` fixture.
    pub(crate) mismatch_examples: Vec<MismatchExample>,
    /// One entry per excluded fixture.
    pub(crate) excluded_fixtures: Vec<ExcludedFixture>,
    /// One entry per recognized fixture.
    pub(crate) fixtures: Vec<FixtureEvidence>,
    /// What leaves the comparison incomplete or unexpected.
    pub(crate) errors: Vec<EnvelopeError>,
}

/// The lihaaf side of one fixture.
enum LihaafSide<'a> {
    /// Its one verdict.
    Verdict(&'a Verdict),
    /// The session reported it without a verdict.
    Unfinished(&'a Unfinished),
    /// The session reported nothing for it; why.
    NotRun(&'static str),
    /// The session reported several records for it — results, records
    /// without a verdict, or both (already an error): what it reported.
    Several(String),
}

/// Join `manifest`'s fixtures with `baseline` and `inner`. `package_root`
/// is where trybuild ran (the paths it printed are relative to it) and
/// `compat_root` the root report paths are relative to.
pub(crate) fn join(
    manifest: &ConversionManifest,
    baseline: &BaselineResult,
    inner: &InnerRun<'_>,
    package_root: &Path,
    compat_root: &Path,
) -> Joined {
    let mut joined = Joined::default();
    let (results, unfinished): (&[FixtureResult], &[UnfinishedFixture]) = match inner {
        InnerRun::Ran(Ok(report)) => (&report.results, &report.unfinished),
        InnerRun::Ran(Err(Error::Interrupted { report, .. })) => {
            (&report.results, &report.unfinished)
        }
        _ => (&[], &[]),
    };
    let not_run_reason = match inner {
        InnerRun::NotStarted => "the comparison ran no fixture",
        InnerRun::Listed => "--list lists the fixtures and runs none",
        InnerRun::Ran(Ok(_)) | InnerRun::Ran(Err(Error::Interrupted { .. })) => {
            "the lihaaf session reported nothing for it"
        }
        InnerRun::Ran(Err(_)) => "the lihaaf session stopped before any fixture ran",
    };
    // Per-fixture errors for a fixture no session reported belong only to
    // a session that reported: otherwise the one session-level error (or
    // the list-mode error below) already says why nothing ran.
    let session_reported = matches!(
        inner,
        InnerRun::Ran(Ok(_)) | InnerRun::Ran(Err(Error::Interrupted { .. }))
    );
    if let InnerRun::Listed = inner {
        joined.errors.push(EnvelopeError {
            error_type: "lihaaf_list_mode".into(),
            fixture: None,
            file: String::new(),
            line: 0,
            detail: "--list lists the fixtures and runs none, so nothing was compared; run \
                     without --list for a report that can score"
                .into(),
        });
    }

    let baseline_evidence = |fixture: &str| {
        baseline
            .fixtures
            .iter()
            .find(|(name, _)| name == fixture)
            .map(|(_, evidence)| evidence)
    };

    // Every result and every unfinished record the session reported is
    // accounted for once: the run fixture it names takes it, and one no
    // run fixture takes is an error.
    let mut seen_results = vec![false; results.len()];
    let mut seen_unfinished = vec![false; unfinished.len()];
    for fixture in &manifest.fixtures {
        let baseline_side = baseline_evidence(&fixture.fixture);
        match baseline_side {
            Some(BaselineEvidence::Pass) => joined.baseline_pass += 1,
            Some(BaselineEvidence::Fail) => joined.baseline_fail += 1,
            _ => {}
        }
        if let Some(exclusion) = &fixture.excluded {
            let reason = exclusion.reason();
            joined.excluded_fixtures.push(ExcludedFixture {
                fixture: fixture.fixture.clone(),
                reason: reason.clone(),
            });
            joined.fixtures.push(evidence(
                fixture,
                baseline_side,
                "not_run",
                "excluded",
                reason,
            ));
            continue;
        }

        let matches: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, result)| result.relative_path == fixture.fixture)
            .map(|(index, _)| index)
            .collect();
        let unfinished_matches: Vec<usize> = unfinished
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.relative_path == fixture.fixture)
            .map(|(index, _)| index)
            .collect();
        for &index in &matches {
            seen_results[index] = true;
        }
        for &index in &unfinished_matches {
            seen_unfinished[index] = true;
        }
        let lihaaf_side = match (matches.as_slice(), unfinished_matches.as_slice()) {
            ([index], []) => LihaafSide::Verdict(&results[*index].verdict),
            ([], [index]) => LihaafSide::Unfinished(&unfinished[*index].reason),
            ([], []) => LihaafSide::NotRun(not_run_reason),
            (verdicts, records) => {
                // Several records for one fixture — two verdicts, a verdict
                // and an unfinished record, two unfinished records — are
                // contradictory evidence: none of them stands for it.
                let reported = records_reported(verdicts.len(), records.len());
                joined.errors.push(fixture_error(
                    fixture,
                    "lihaaf_result_unexpected",
                    format!("the lihaaf session reported {reported} for it"),
                ));
                LihaafSide::Several(reported)
            }
        };
        joined.join_fixture(fixture, baseline_side, &lihaaf_side, session_reported);
    }

    // A result for no run fixture: the session ran something the
    // manifest did not give it.
    for (result, seen) in results.iter().zip(seen_results) {
        if !seen {
            joined.errors.push(EnvelopeError {
                error_type: "lihaaf_result_unexpected".into(),
                fixture: Some(result.relative_path.clone()),
                file: result.relative_path.clone(),
                line: 0,
                detail: format!(
                    "the lihaaf session reported {} for a fixture the comparison did not run",
                    result.verdict.label()
                ),
            });
        }
    }
    // Likewise an unfinished record for no run fixture.
    for (entry, seen) in unfinished.iter().zip(seen_unfinished) {
        if !seen {
            joined.errors.push(EnvelopeError {
                error_type: "lihaaf_result_unexpected".into(),
                fixture: Some(entry.relative_path.clone()),
                file: entry.relative_path.clone(),
                line: 0,
                detail: format!(
                    "the lihaaf session reported a fixture the comparison did not run as \
                     unfinished ({})",
                    unfinished_reason(&entry.reason)
                ),
            });
        }
    }

    // trybuild ran these, and discovery never recognized them: the
    // comparison is missing fixtures.
    for printed in &baseline.unrecognized_results {
        let file = crate::util::relative_to(&package_root.join(printed), compat_root)
            .unwrap_or_else(|err| err.non_absolute_path());
        joined.errors.push(EnvelopeError {
            error_type: "baseline_fixture_unrecognized".into(),
            fixture: None,
            file,
            line: 0,
            detail: format!(
                "trybuild ran `{printed}`, which compat discovery did not recognize (registered \
                 where discovery cannot see it — a macro, a helper function — or by a shape it \
                 does not read), so the comparison does not include it"
            ),
        });
    }
    joined
}

impl Joined {
    /// Join one run fixture's two sides.
    fn join_fixture(
        &mut self,
        fixture: &ConvertedFixture,
        baseline_side: Option<&BaselineEvidence>,
        lihaaf_side: &LihaafSide<'_>,
        session_reported: bool,
    ) {
        let verdict = match lihaaf_side {
            LihaafSide::Verdict(verdict) => *verdict,
            LihaafSide::Unfinished(reason) => {
                let why = unfinished_reason(reason);
                self.errors.push(fixture_error(
                    fixture,
                    "lihaaf_fixture_unfinished",
                    format!("lihaaf has no verdict for it: {why}"),
                ));
                self.fixtures.push(evidence(
                    fixture,
                    baseline_side,
                    "unfinished",
                    "incomplete",
                    why,
                ));
                return;
            }
            LihaafSide::Several(reported) => {
                self.fixtures.push(evidence(
                    fixture,
                    baseline_side,
                    "not_run",
                    "incomplete",
                    format!("the lihaaf session reported {reported} for it"),
                ));
                return;
            }
            LihaafSide::NotRun(why) => {
                if session_reported {
                    self.errors.push(fixture_error(
                        fixture,
                        "lihaaf_fixture_missing",
                        format!("lihaaf has no verdict for it: {why}"),
                    ));
                }
                self.fixtures.push(evidence(
                    fixture,
                    baseline_side,
                    "not_run",
                    "incomplete",
                    (*why).to_string(),
                ));
                return;
            }
        };
        if verdict.is_pass() {
            self.lihaaf_pass += 1;
        } else {
            self.lihaaf_fail += 1;
        }
        let label = verdict.label();
        let comparison = compare(baseline_label(baseline_side), label);
        // A run fixture without a baseline result is an error, whatever
        // its lihaaf verdict: an infrastructure verdict is still a
        // mismatch, and any other leaves the comparison incomplete.
        let unknown_why = (!matches!(
            baseline_side,
            Some(BaselineEvidence::Pass | BaselineEvidence::Fail)
        ))
        .then(|| self.unknown_baseline(fixture, baseline_side));
        match comparison {
            Comparison::Match => self.fixtures.push(evidence(
                fixture,
                baseline_side,
                label,
                "match",
                String::new(),
            )),
            Comparison::Mismatch(mismatch_type) => {
                self.mismatch(fixture, baseline_side, label, mismatch_type);
            }
            Comparison::Incomplete => self.fixtures.push(evidence(
                fixture,
                baseline_side,
                label,
                "incomplete",
                unknown_why.unwrap_or_default(),
            )),
        }
    }

    /// Record `fixture` as a mismatch of `mismatch_type`.
    fn mismatch(
        &mut self,
        fixture: &ConvertedFixture,
        baseline_side: Option<&BaselineEvidence>,
        label: &str,
        mismatch_type: &str,
    ) {
        let notes = format!(
            "baseline: {}, lihaaf: {label}{}",
            baseline_label(baseline_side),
            if label == "BLESSED" {
                " (its output differed from the trybuild snapshot; --bless replaced the staged \
                 copy)"
            } else {
                ""
            }
        );
        self.mismatch_examples.push(MismatchExample {
            fixture: fixture.fixture.clone(),
            mismatch_type: mismatch_type.to_string(),
            notes: notes.clone(),
        });
        self.fixtures
            .push(evidence(fixture, baseline_side, label, "mismatch", notes));
    }

    /// Record `fixture`'s baseline result as unknown; the reason.
    fn unknown_baseline(
        &mut self,
        fixture: &ConvertedFixture,
        baseline_side: Option<&BaselineEvidence>,
    ) -> String {
        let why = match baseline_side {
            Some(BaselineEvidence::Unknown(why)) => why.clone(),
            _ => "the baseline did not search for it".to_string(),
        };
        self.errors.push(fixture_error(
            fixture,
            "baseline_fixture_unknown",
            format!("the baseline has no result for it: {why}"),
        ));
        why
    }
}

/// How a lihaaf verdict compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// `OK`.
    Pass,
    /// `BLESSED`: passing, but its output differed from the snapshot.
    Blessed,
    /// A comparison failure, with the mismatch type it is against a
    /// baseline pass.
    Failed(&'static str),
    /// lihaaf could not run the fixture as trybuild did.
    Infrastructure,
}

/// The class of the verdict labelled `label` (see
/// [`crate::verdict::Verdict::label`]). A label this function does not
/// name — an infrastructure verdict, or one a later release adds — is
/// infrastructure: it is never taken for a match.
fn classify_label(label: &str) -> Class {
    match label {
        "OK" => Class::Pass,
        "BLESSED" => Class::Blessed,
        "SNAPSHOT_DIFF" | "SNAPSHOT_DIFF_TOO_LARGE" => Class::Failed("snapshot_mismatch"),
        "EXPECTED_FAIL_BUT_PASSED" | "EXPECTED_PASS_BUT_FAILED" => {
            Class::Failed("verdict_mismatch")
        }
        "SNAPSHOT_MISSING" => Class::Failed("lihaaf_only_fail"),
        _ => Class::Infrastructure,
    }
}

/// What one run fixture's comparison is, from its two sides as the
/// envelope's evidence names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comparison {
    /// The two sides agree.
    Match,
    /// They disagree, as the mismatch type says.
    Mismatch(&'static str),
    /// A side has no result.
    Incomplete,
}

/// The comparison of a run fixture whose baseline result is `baseline`
/// (`pass`, `fail`, or `unknown`) and whose lihaaf side is `lihaaf` (a
/// verdict label, `unfinished`, or `not_run`): the truth table of the
/// module docs. The join derives every outcome and mismatch type from it,
/// and the §5 gate checks the evidence an envelope claims against it, so
/// the two read one table.
pub(crate) fn compare(baseline: &str, lihaaf: &str) -> Comparison {
    if matches!(lihaaf, "not_run" | "unfinished") {
        return Comparison::Incomplete;
    }
    let class = classify_label(lihaaf);
    if class == Class::Infrastructure {
        return Comparison::Mismatch("infra_error");
    }
    let baseline_passed = match baseline {
        "pass" => true,
        "fail" => false,
        _ => return Comparison::Incomplete,
    };
    match (class, baseline_passed) {
        (Class::Pass, true) | (Class::Blessed | Class::Failed(_), false) => Comparison::Match,
        (Class::Pass, false) => Comparison::Mismatch("baseline_only_fail"),
        (Class::Blessed, true) => Comparison::Mismatch("snapshot_mismatch"),
        (Class::Failed(kind), true) => Comparison::Mismatch(kind),
        (Class::Infrastructure, _) => Comparison::Mismatch("infra_error"),
    }
}

/// The evidence entry for `fixture`.
fn evidence(
    fixture: &ConvertedFixture,
    baseline_side: Option<&BaselineEvidence>,
    lihaaf: &str,
    outcome: &str,
    detail: String,
) -> FixtureEvidence {
    FixtureEvidence {
        fixture: fixture.fixture.clone(),
        kind: fixture.kind.method().to_string(),
        baseline: baseline_label(baseline_side).to_string(),
        lihaaf: lihaaf.to_string(),
        outcome: outcome.to_string(),
        detail,
    }
}

/// The baseline side as the evidence names it.
fn baseline_label(baseline_side: Option<&BaselineEvidence>) -> &'static str {
    match baseline_side {
        Some(BaselineEvidence::Pass) => "pass",
        Some(BaselineEvidence::Fail) => "fail",
        _ => "unknown",
    }
}

/// An `errors[]` entry about `fixture`, filed under its path.
fn fixture_error(fixture: &ConvertedFixture, error_type: &str, detail: String) -> EnvelopeError {
    EnvelopeError {
        error_type: error_type.to_string(),
        fixture: Some(fixture.fixture.clone()),
        file: fixture.fixture.clone(),
        line: 0,
        detail,
    }
}

/// `2 results`, `a result and an unfinished record`, ... — what a session
/// reported for one fixture, for an error.
fn records_reported(verdicts: usize, unfinished: usize) -> String {
    let counted = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("a {one}")),
        n => Some(format!("{n} {many}")),
    };
    [
        counted(verdicts, "result", "results"),
        counted(
            unfinished,
            "record without a verdict",
            "records without a verdict",
        ),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" and ")
}

/// Why a fixture the session reported has no verdict.
fn unfinished_reason(reason: &Unfinished) -> String {
    match reason {
        Unfinished::NotStarted => "the session stopped before it started".to_string(),
        Unfinished::EnvironmentFailure { cause } => {
            format!(
                "its rustc found the fixture environment unusable: {}",
                cause.summary()
            )
        }
        Unfinished::RetryNotRun => {
            "the session stopped before its out-of-memory retry ran".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::discovery::FixtureKind;
    use crate::compat::fixture_convert::Exclusion;

    fn fixture(name: &str, kind: FixtureKind) -> ConvertedFixture {
        ConvertedFixture {
            fixture: name.to_string(),
            kind,
            source: Path::new("/checkout").join(name),
            trybuild_paths: vec![name.to_string()],
            staged: None,
            excluded: None,
        }
    }

    fn manifest(fixtures: Vec<ConvertedFixture>) -> ConversionManifest {
        ConversionManifest { fixtures }
    }

    fn baseline(evidence: &[(&str, BaselineEvidence)], unrecognized: &[&str]) -> BaselineResult {
        BaselineResult {
            pass: None,
            fail: None,
            unknown_count: 0,
            exit_code: 0,
            termination: None,
            dur_ms: 0,
            sidecar_path: "/sidecar.json".into(),
            argv: vec!["cargo".into(), "test".into()],
            fixtures: evidence
                .iter()
                .map(|(name, e)| ((*name).to_string(), e.clone()))
                .collect(),
            unrecognized_results: unrecognized.iter().map(|s| (*s).to_string()).collect(),
            mismatch_entries: Vec::new(),
        }
    }

    fn report(results: Vec<FixtureResult>, unfinished: Vec<UnfinishedFixture>) -> Report {
        Report {
            results,
            cleanup_residue: false,
            wall_ms: 0,
            suites_run: vec!["default".into()],
            unfinished,
        }
    }

    fn result(name: &str, verdict: Verdict) -> FixtureResult {
        FixtureResult::new(name, verdict, 0)
    }

    fn snapshot_diff() -> Verdict {
        Verdict::SnapshotDiff {
            diff: "--- expected\n+++ actual\n".into(),
        }
    }

    fn outcomes(joined: &Joined) -> Vec<(&str, &str, &str, &str)> {
        joined
            .fixtures
            .iter()
            .map(|f| {
                (
                    f.fixture.as_str(),
                    f.baseline.as_str(),
                    f.lihaaf.as_str(),
                    f.outcome.as_str(),
                )
            })
            .collect()
    }

    fn error_types(joined: &Joined) -> Vec<&str> {
        joined
            .errors
            .iter()
            .map(|e| e.error_type.as_str())
            .collect()
    }

    fn run(
        manifest: &ConversionManifest,
        baseline: &BaselineResult,
        inner: &Result<Report, Error>,
    ) -> Joined {
        join(
            manifest,
            baseline,
            &InnerRun::Ran(inner),
            Path::new("/checkout"),
            Path::new("/checkout"),
        )
    }

    /// The truth table every outcome and mismatch type comes from, which
    /// the §5 gate also checks claimed evidence against: an
    /// infrastructure verdict (or one this release does not name) is a
    /// mismatch whatever the baseline says, a side without a result is
    /// incomplete, and every other pair compares.
    #[test]
    fn the_truth_table_compares_each_pair_of_sides() {
        use Comparison::{Incomplete, Match, Mismatch};
        let cases = [
            ("pass", "OK", Match),
            ("fail", "OK", Mismatch("baseline_only_fail")),
            ("pass", "BLESSED", Mismatch("snapshot_mismatch")),
            ("fail", "BLESSED", Match),
            ("pass", "SNAPSHOT_DIFF", Mismatch("snapshot_mismatch")),
            (
                "pass",
                "SNAPSHOT_DIFF_TOO_LARGE",
                Mismatch("snapshot_mismatch"),
            ),
            (
                "pass",
                "EXPECTED_FAIL_BUT_PASSED",
                Mismatch("verdict_mismatch"),
            ),
            (
                "pass",
                "EXPECTED_PASS_BUT_FAILED",
                Mismatch("verdict_mismatch"),
            ),
            ("pass", "SNAPSHOT_MISSING", Mismatch("lihaaf_only_fail")),
            ("fail", "SNAPSHOT_DIFF", Match),
            ("fail", "SNAPSHOT_MISSING", Match),
            ("pass", "TIMEOUT", Mismatch("infra_error")),
            ("fail", "MEMORY_EXHAUSTED", Mismatch("infra_error")),
            ("unknown", "WORKER_CRASHED", Mismatch("infra_error")),
            ("pass", "MALFORMED_DIAGNOSTIC", Mismatch("infra_error")),
            ("pass", "A_VERDICT_FROM_LATER", Mismatch("infra_error")),
            ("unknown", "OK", Incomplete),
            ("pass", "not_run", Incomplete),
            ("fail", "unfinished", Incomplete),
        ];
        for (baseline, lihaaf, expected) in cases {
            assert_eq!(compare(baseline, lihaaf), expected, "{baseline} / {lihaaf}");
        }
    }

    /// Two fixtures whose results swapped between the sides have equal
    /// totals on both sides, and are two mismatches: the old report took
    /// mismatches from the baseline alone and counted only `OK` verdicts.
    #[test]
    fn swapped_results_with_equal_totals_are_two_mismatches() {
        let manifest = manifest(vec![
            fixture("tests/ui/a.rs", FixtureKind::CompileFail),
            fixture("tests/ui/b.rs", FixtureKind::CompileFail),
        ]);
        let baseline = baseline(
            &[
                ("tests/ui/a.rs", BaselineEvidence::Fail),
                ("tests/ui/b.rs", BaselineEvidence::Pass),
            ],
            &[],
        );
        let inner = Ok(report(
            vec![
                result("tests/ui/a.rs", Verdict::Ok),
                result("tests/ui/b.rs", snapshot_diff()),
            ],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!((joined.baseline_pass, joined.baseline_fail), (1, 1));
        assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (1, 1));
        let mismatches: Vec<(&str, &str)> = joined
            .mismatch_examples
            .iter()
            .map(|m| (m.fixture.as_str(), m.mismatch_type.as_str()))
            .collect();
        assert_eq!(
            mismatches,
            [
                ("tests/ui/a.rs", "baseline_only_fail"),
                ("tests/ui/b.rs", "snapshot_mismatch"),
            ]
        );
        assert!(joined.errors.is_empty(), "{:?}", joined.errors);
    }

    /// Agreeing results are matches; a failure on both sides agrees.
    #[test]
    fn agreeing_results_are_matches() {
        let manifest = manifest(vec![
            fixture("tests/ui/fails.rs", FixtureKind::CompileFail),
            fixture("tests/ui/ok.rs", FixtureKind::CompileFail),
        ]);
        let baseline = baseline(
            &[
                ("tests/ui/fails.rs", BaselineEvidence::Fail),
                ("tests/ui/ok.rs", BaselineEvidence::Pass),
            ],
            &[],
        );
        let inner = Ok(report(
            vec![
                result("tests/ui/fails.rs", snapshot_diff()),
                result("tests/ui/ok.rs", Verdict::Ok),
            ],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!(
            outcomes(&joined),
            [
                ("tests/ui/fails.rs", "fail", "SNAPSHOT_DIFF", "match"),
                ("tests/ui/ok.rs", "pass", "OK", "match"),
            ]
        );
        assert!(joined.mismatch_examples.is_empty());
    }

    /// `BLESSED` counts as a lihaaf pass (its verdict passes) but compares
    /// as the differing output it recorded: against a baseline pass it is
    /// a snapshot mismatch, so `--bless` cannot launder a divergence.
    #[test]
    fn blessed_passes_but_is_a_snapshot_mismatch_against_a_baseline_pass() {
        let manifest = manifest(vec![fixture("tests/ui/a.rs", FixtureKind::CompileFail)]);
        let baseline = baseline(&[("tests/ui/a.rs", BaselineEvidence::Pass)], &[]);
        let inner = Ok(report(
            vec![result(
                "tests/ui/a.rs",
                Verdict::Blessed {
                    snapshot_path: "/staged/tests/ui/a.stderr".into(),
                },
            )],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (1, 0));
        assert_eq!(joined.mismatch_examples.len(), 1);
        assert_eq!(
            joined.mismatch_examples[0].mismatch_type,
            "snapshot_mismatch"
        );
        assert!(joined.mismatch_examples[0].notes.contains("--bless"));
    }

    /// An infrastructure verdict — a timeout here — is an `infra_error`
    /// mismatch whatever the baseline says.
    #[test]
    fn infrastructure_verdicts_are_infra_errors() {
        let manifest = manifest(vec![fixture("tests/ui/slow.rs", FixtureKind::CompileFail)]);
        let baseline = baseline(&[("tests/ui/slow.rs", BaselineEvidence::Fail)], &[]);
        let inner = Ok(report(
            vec![result("tests/ui/slow.rs", Verdict::Timeout)],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!(joined.mismatch_examples[0].mismatch_type, "infra_error");
        assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (0, 1));
    }

    /// A fixture without a baseline result is incomplete and an error,
    /// with the parser's reason: it cannot score.
    #[test]
    fn an_unknown_baseline_result_is_incomplete() {
        let manifest = manifest(vec![fixture("tests/ui/a.rs", FixtureKind::Pass)]);
        let baseline = baseline(
            &[(
                "tests/ui/a.rs",
                BaselineEvidence::Unknown("trybuild printed 2 results for it".into()),
            )],
            &[],
        );
        let inner = Ok(report(
            vec![result("tests/ui/a.rs", Verdict::Ok)],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!(
            outcomes(&joined),
            [("tests/ui/a.rs", "unknown", "OK", "incomplete")]
        );
        assert_eq!(error_types(&joined), ["baseline_fixture_unknown"]);
        assert!(joined.errors[0].detail.contains("2 results"));
    }

    /// An interrupted session's fixtures without a verdict, and run
    /// fixtures it never reported, are incomplete and errors; the verdicts
    /// it reached still count.
    #[test]
    fn an_interrupted_session_leaves_its_unfinished_fixtures_incomplete() {
        let manifest = manifest(vec![
            fixture("tests/ui/a.rs", FixtureKind::Pass),
            fixture("tests/ui/b.rs", FixtureKind::Pass),
            fixture("tests/ui/c.rs", FixtureKind::Pass),
        ]);
        let baseline = baseline(
            &[
                ("tests/ui/a.rs", BaselineEvidence::Pass),
                ("tests/ui/b.rs", BaselineEvidence::Pass),
                ("tests/ui/c.rs", BaselineEvidence::Pass),
            ],
            &[],
        );
        let partial = report(
            vec![result("tests/ui/a.rs", Verdict::Ok)],
            vec![UnfinishedFixture {
                suite: "default".into(),
                relative_path: "tests/ui/b.rs".into(),
                reason: Unfinished::NotStarted,
                cleanup_failure: None,
            }],
        );
        let inner = Err(Error::Interrupted {
            outcome: crate::error::Outcome::ToolchainDrift {
                original: "a".into(),
                current: "b".into(),
            },
            report: Box::new(partial),
            concurrent: None,
        });
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!(
            outcomes(&joined),
            [
                ("tests/ui/a.rs", "pass", "OK", "match"),
                ("tests/ui/b.rs", "pass", "unfinished", "incomplete"),
                ("tests/ui/c.rs", "pass", "not_run", "incomplete"),
            ]
        );
        assert_eq!(
            error_types(&joined),
            ["lihaaf_fixture_unfinished", "lihaaf_fixture_missing"]
        );
        assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (1, 0));
    }

    /// A session that stopped before any fixture ran, a session that
    /// only listed, and no session at all leave every run fixture
    /// incomplete; list mode is an error of its own.
    #[test]
    fn sessions_that_ran_nothing_leave_fixtures_incomplete() {
        let manifest = manifest(vec![fixture("tests/ui/a.rs", FixtureKind::Pass)]);
        let baseline = baseline(&[("tests/ui/a.rs", BaselineEvidence::Pass)], &[]);
        let failed: Result<Report, Error> =
            Err(Error::Session(crate::error::Outcome::ConfigInvalid {
                message: "bad".into(),
            }));
        for inner in [
            InnerRun::NotStarted,
            InnerRun::Listed,
            InnerRun::Ran(&failed),
        ] {
            let listed = matches!(inner, InnerRun::Listed);
            let joined = join(
                &manifest,
                &baseline,
                &inner,
                Path::new("/checkout"),
                Path::new("/checkout"),
            );
            assert_eq!(
                outcomes(&joined),
                [("tests/ui/a.rs", "pass", "not_run", "incomplete")]
            );
            let expected: &[&str] = if listed { &["lihaaf_list_mode"] } else { &[] };
            assert_eq!(error_types(&joined), expected);
            assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (0, 0));
        }
    }

    /// An excluded fixture counts on the baseline side, never on lihaaf's,
    /// and is listed with its reason.
    #[test]
    fn excluded_fixtures_count_only_on_the_baseline_side() {
        let mut filtered = fixture("tests/a/x.rs", FixtureKind::Pass);
        filtered.excluded = Some(Exclusion::NotSelected);
        let manifest = manifest(vec![filtered, fixture("tests/b/y.rs", FixtureKind::Pass)]);
        let baseline = baseline(
            &[
                ("tests/a/x.rs", BaselineEvidence::Pass),
                ("tests/b/y.rs", BaselineEvidence::Pass),
            ],
            &[],
        );
        let inner = Ok(report(
            vec![result("tests/b/y.rs", Verdict::Ok)],
            Vec::new(),
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!((joined.baseline_pass, joined.lihaaf_pass), (2, 1));
        assert_eq!(joined.excluded_fixtures.len(), 1);
        assert_eq!(
            joined.excluded_fixtures[0].reason,
            "not selected by --compat-filter"
        );
        assert_eq!(
            outcomes(&joined),
            [
                ("tests/a/x.rs", "pass", "not_run", "excluded"),
                ("tests/b/y.rs", "pass", "OK", "match"),
            ]
        );
        assert!(joined.errors.is_empty());
    }

    /// Every unfinished record is accounted for like a result: two for one
    /// fixture, one beside a verdict, one for a fixture compat excluded,
    /// and one for no recognized fixture are errors, and a fixture with
    /// contradictory records is incomplete. The join took the first
    /// unfinished record, preferred a verdict silently, and never reported
    /// a record no run fixture took.
    #[test]
    fn every_unfinished_record_is_accounted_for() {
        let mut skipped = fixture("tests/ui/skipped.rs", FixtureKind::Pass);
        skipped.excluded = Some(Exclusion::NotSelected);
        let manifest = manifest(vec![
            fixture("tests/ui/both.rs", FixtureKind::Pass),
            fixture("tests/ui/twice.rs", FixtureKind::Pass),
            skipped,
        ]);
        let baseline = baseline(
            &[
                ("tests/ui/both.rs", BaselineEvidence::Pass),
                ("tests/ui/skipped.rs", BaselineEvidence::Pass),
                ("tests/ui/twice.rs", BaselineEvidence::Pass),
            ],
            &[],
        );
        let record = |path: &str| UnfinishedFixture {
            suite: "default".into(),
            relative_path: path.into(),
            reason: Unfinished::NotStarted,
            cleanup_failure: None,
        };
        let inner = Ok(report(
            vec![result("tests/ui/both.rs", Verdict::Ok)],
            vec![
                record("tests/ui/both.rs"),
                record("tests/ui/twice.rs"),
                record("tests/ui/twice.rs"),
                record("tests/ui/skipped.rs"),
                record("tests/ui/stray.rs"),
            ],
        ));
        let joined = run(&manifest, &baseline, &inner);
        assert_eq!(
            outcomes(&joined),
            [
                ("tests/ui/both.rs", "pass", "not_run", "incomplete"),
                ("tests/ui/twice.rs", "pass", "not_run", "incomplete"),
                ("tests/ui/skipped.rs", "pass", "not_run", "excluded"),
            ]
        );
        let mut errors: Vec<(&str, &str)> = joined
            .errors
            .iter()
            .map(|e| (e.file.as_str(), e.error_type.as_str()))
            .collect();
        errors.sort_unstable();
        assert_eq!(
            errors,
            [
                ("tests/ui/both.rs", "lihaaf_result_unexpected"),
                ("tests/ui/skipped.rs", "lihaaf_result_unexpected"),
                ("tests/ui/stray.rs", "lihaaf_result_unexpected"),
                ("tests/ui/twice.rs", "lihaaf_result_unexpected"),
            ]
        );
        let detail = |file: &str| {
            joined
                .errors
                .iter()
                .find(|e| e.file == file)
                .map(|e| e.detail.as_str())
                .unwrap_or_default()
        };
        assert!(
            detail("tests/ui/both.rs").contains("a result and a record without a verdict"),
            "{}",
            detail("tests/ui/both.rs")
        );
        assert!(detail("tests/ui/twice.rs").contains("2 records without a verdict"));
        assert_eq!((joined.lihaaf_pass, joined.lihaaf_fail), (0, 0));
    }

    /// A result for no run fixture, two results for one, and a fixture
    /// trybuild ran that discovery missed are errors.
    #[test]
    fn unexpected_results_and_missed_fixtures_are_errors() {
        let manifest = manifest(vec![fixture("member/tests/ui/a.rs", FixtureKind::Pass)]);
        let baseline = baseline(
            &[("member/tests/ui/a.rs", BaselineEvidence::Pass)],
            &["tests/ui/macro_made.rs"],
        );
        let inner = Ok(report(
            vec![
                result("member/tests/ui/a.rs", Verdict::Ok),
                result("member/tests/ui/a.rs", Verdict::Ok),
                result("member/tests/ui/stray.rs", Verdict::Ok),
            ],
            Vec::new(),
        ));
        let joined = join(
            &manifest,
            &baseline,
            &InnerRun::Ran(&inner),
            Path::new("/checkout/member"),
            Path::new("/checkout"),
        );
        let mut types = error_types(&joined);
        types.sort_unstable();
        assert_eq!(
            types,
            [
                "baseline_fixture_unrecognized",
                "lihaaf_result_unexpected",
                "lihaaf_result_unexpected"
            ]
        );
        let missed = joined
            .errors
            .iter()
            .find(|e| e.error_type == "baseline_fixture_unrecognized")
            .unwrap();
        assert_eq!(missed.file, "member/tests/ui/macro_made.rs");
    }
}
