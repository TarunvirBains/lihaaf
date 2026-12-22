//! Integration smoke test for the §5 pilot-gate logic.
//!
//! Exercises [`lihaaf::compat_check_gate`] / [`lihaaf::compat_parse_baseline`] /
//! [`lihaaf::compat_load_baseline`] through the `#[doc(hidden)]`
//! re-exports at the crate root. The integration boundary matters: the
//! supported entry to compat mode is `cargo lihaaf --compat`, but the
//! §5 gate is also reachable from out-of-tree CI runners that depend on
//! the re-exports staying linkable. This binary asserts the re-export
//! surface compiles and the typed primitives behave per spec.
//!
//! Each test synthesizes a [`lihaaf::CompatEnvelope`] in memory and
//! calls [`lihaaf::compat_check_gate`] against a constructed ceiling
//! map; no filesystem state is involved unless the test explicitly
//! exercises [`lihaaf::compat_load_baseline`].
//!
//! Spec references:
//! - `docs/compatibility-plan.md` §3.3 ("Fields the §5 gate reads") and
//!   §5 — the field groups the gate reads.
//! - `compat/baseline.toml` and `.github/workflows/lihaaf-compat-gate.yml`
//!   — where the baseline lives, where the gate runs, and its dry-run
//!   shape.

use std::collections::BTreeMap;
use std::path::Path;

use lihaaf::{
    CompatBaselineCounts, CompatCommands, CompatEnvelope, CompatEnvelopeError,
    CompatExcludedFixture, CompatFixtureEvidence, CompatGateCeiling, CompatGateOutcome,
    CompatLihaafCounts, CompatMismatchExample, CompatOverlayMetadata, CompatResults,
    compat_check_gate, compat_load_baseline, compat_parse_baseline,
};

/// Build a §3.3 envelope with the named `crate_name` and otherwise
/// neutral defaults: one fixture that matched, with the counts its
/// evidence implies, no errors, no excluded fixtures. Tests add fixtures
/// with [`add_fixture`] or mutate fields after construction.
fn neutral_envelope(crate_name: &str) -> CompatEnvelope {
    let mut env = CompatEnvelope {
        schema_version: 1,
        mode: "compat".into(),
        crate_name: crate_name.into(),
        commit: String::new(),
        commands: CompatCommands {
            baseline: "cargo test".into(),
            lihaaf: "cargo lihaaf --compat --compat-root .".into(),
        },
        results: CompatResults {
            baseline: CompatBaselineCounts {
                pass: 0,
                fail: 0,
                unknown_count: 0,
                exit_code: 0,
                dur_ms: 0,
            },
            lihaaf: CompatLihaafCounts {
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
        overlay: CompatOverlayMetadata {
            generated: true,
            dropped_comments: Vec::new(),
            upstream_already_has_dylib: false,
        },
        toolchain: "rustc 1.95.0".into(),
        fixtures: Vec::new(),
    };
    add_fixture(&mut env, "tests/ui/match.rs", "pass", "OK", "match");
    env
}

/// The exit code lihaaf gives a verdict label, as `lihaaf::ExitCode`
/// numbers it.
fn verdict_exit_code(label: &str) -> i32 {
    match label {
        "OK" | "BLESSED" => 0,
        "EXPECTED_FAIL_BUT_PASSED" | "EXPECTED_PASS_BUT_FAILED" | "SNAPSHOT_DIFF" => 1,
        "SNAPSHOT_MISSING" => 2,
        "TIMEOUT" => 3,
        "MEMORY_EXHAUSTED" => 4,
        "WORKER_CRASHED" => 5,
        "SNAPSHOT_DIFF_TOO_LARGE" => 6,
        "MALFORMED_DIAGNOSTIC" => 7,
        other => panic!("not a verdict label: {other}"),
    }
}

/// The mismatch type a fixture whose baseline result is `baseline` and
/// whose lihaaf verdict is `lihaaf` has, as `docs/compatibility-plan.md`
/// §3.3 tabulates it.
fn mismatch_type(baseline: &str, lihaaf: &str) -> &'static str {
    match (baseline, lihaaf) {
        (_, "TIMEOUT" | "MEMORY_EXHAUSTED" | "WORKER_CRASHED" | "MALFORMED_DIAGNOSTIC") => {
            "infra_error"
        }
        ("fail", "OK") => "baseline_only_fail",
        ("pass", "BLESSED" | "SNAPSHOT_DIFF" | "SNAPSHOT_DIFF_TOO_LARGE") => "snapshot_mismatch",
        ("pass", "EXPECTED_FAIL_BUT_PASSED" | "EXPECTED_PASS_BUT_FAILED") => "verdict_mismatch",
        ("pass", "SNAPSHOT_MISSING") => "lihaaf_only_fail",
        other => panic!("not a mismatch: {other:?}"),
    }
}

/// The reason every excluded fixture of these envelopes has.
const NOT_SELECTED: &str = "not selected by --compat-filter";

/// Add one fixture's evidence to `env`, with the counts, lists, and exit
/// codes it implies: a trybuild failure fails `cargo test` (101),
/// lihaaf's exit code is its most severe run verdict's, a mismatch is
/// listed with its type, and an excluded fixture with its reason.
fn add_fixture(env: &mut CompatEnvelope, name: &str, baseline: &str, lihaaf: &str, outcome: &str) {
    match baseline {
        "pass" => env.results.baseline.pass += 1,
        "fail" => {
            env.results.baseline.fail += 1;
            env.results.baseline.exit_code = 101;
        }
        _ => {}
    }
    match (outcome, lihaaf) {
        ("excluded", _) => env.excluded_fixtures.push(CompatExcludedFixture {
            fixture: name.into(),
            reason: NOT_SELECTED.into(),
        }),
        (_, "OK" | "BLESSED") => env.results.lihaaf.pass += 1,
        (_, "not_run" | "unfinished") => {}
        _ => env.results.lihaaf.fail += 1,
    }
    if outcome != "excluded" && !matches!(lihaaf, "not_run" | "unfinished") {
        env.results.lihaaf.exit_code = env.results.lihaaf.exit_code.max(verdict_exit_code(lihaaf));
    }
    if outcome == "mismatch" {
        env.results.mismatch_count += 1;
        env.mismatch_examples.push(CompatMismatchExample {
            fixture: name.into(),
            mismatch_type: mismatch_type(baseline, lihaaf).into(),
            notes: String::new(),
        });
    }
    env.fixtures.push(CompatFixtureEvidence {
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

/// `count` mismatching fixtures added to `env`.
fn add_mismatches(env: &mut CompatEnvelope, count: u32) {
    for n in 0..count {
        add_fixture(
            env,
            &format!("tests/ui/m{n}.rs"),
            "pass",
            "SNAPSHOT_DIFF",
            "mismatch",
        );
    }
}

fn one_crate_baseline(name: &str, n_max: u32) -> BTreeMap<String, CompatGateCeiling> {
    BTreeMap::from([(name.to_string(), CompatGateCeiling { n_max })])
}

#[test]
fn parses_empty_baseline_toml() {
    let map = compat_parse_baseline(b"", Path::new("baseline.toml"))
        .expect("empty baseline.toml must parse");
    assert!(
        map.is_empty(),
        "an empty baseline.toml must produce zero ceilings; got {} entries",
        map.len(),
    );
}

#[test]
fn parses_baseline_toml_with_one_crate() {
    let toml = b"[example-crate]\nn_max = 7\n";
    let map =
        compat_parse_baseline(toml, Path::new("baseline.toml")).expect("baseline.toml must parse");
    assert_eq!(map.len(), 1);
    // The crate name is the BTreeMap key; the entry only carries `n_max`.
    let ceiling = &map["example-crate"];
    assert_eq!(ceiling.n_max, 7);
}

#[test]
fn load_baseline_reads_from_disk() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("baseline.toml");
    std::fs::write(&path, b"[some-crate]\nn_max = 3\n").expect("write baseline.toml");
    let map = compat_load_baseline(&path).expect("load_baseline must succeed");
    assert_eq!(map.len(), 1);
    assert_eq!(map["some-crate"].n_max, 3);
}

#[test]
fn unenrolled_crate_is_noop() {
    let baseline = BTreeMap::new();
    let env = neutral_envelope("not-enrolled");
    assert_eq!(
        compat_check_gate(&baseline, &env),
        CompatGateOutcome::NotEnrolled,
    );
}

/// Fixtures only lihaaf fails count against `n_max`: lihaaf's exit code,
/// `1` because its verdicts include `SNAPSHOT_DIFF`, does not make the run
/// unscorable.
#[test]
fn under_ceiling_allows() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_mismatches(&mut env, 3);
    assert_eq!(env.results.lihaaf.exit_code, 1);
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow,);
}

#[test]
fn at_ceiling_allows() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_mismatches(&mut env, 5);
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow,);
}

#[test]
fn over_ceiling_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_mismatches(&mut env, 6);
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("mismatch_count"), "diagnostic: {msg}");
            assert!(msg.contains("n_max"), "diagnostic: {msg}");
            assert!(msg.contains("6"), "diagnostic: {msg}");
            assert!(msg.contains("5"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn envelope_errors_block() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.errors.push(CompatEnvelopeError {
        error_type: "discovery_unrecognized".into(),
        fixture: None,
        file: "tests/trybuild.rs".into(),
        line: 7,
        detail: "non-literal arg".into(),
    });
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("envelope.errors"), "diagnostic: {msg}");
            assert!(
                msg.contains("discovery_unrecognized"),
                "diagnostic should name the first error_type: {msg}",
            );
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

/// A baseline `cargo test` that failed while trybuild passed every
/// recognized fixture failed for a reason its results do not show, and one
/// that passed beside a failing fixture contradicts them: neither scores.
#[test]
fn a_baseline_exit_code_its_results_do_not_explain_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut other_failure = neutral_envelope("demo");
    other_failure.results.baseline.exit_code = 101;
    match compat_check_gate(&baseline, &other_failure) {
        CompatGateOutcome::Block(msg) => {
            assert!(
                msg.contains("baseline.exit_code = 101"),
                "diagnostic: {msg}"
            );
            assert!(
                msg.contains("failed no recognized fixture"),
                "diagnostic: {msg}"
            );
        }
        other => panic!("expected Block, got {other:?}"),
    }

    let mut hidden_failure = neutral_envelope("demo");
    add_fixture(
        &mut hidden_failure,
        "tests/ui/f.rs",
        "fail",
        "SNAPSHOT_DIFF",
        "match",
    );
    hidden_failure.results.baseline.exit_code = 0;
    match compat_check_gate(&baseline, &hidden_failure) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("baseline.exit_code = 0"), "diagnostic: {msg}");
            assert!(msg.contains("tests/ui/f.rs"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

/// lihaaf's exit code must be the one its verdicts imply.
#[test]
fn a_lihaaf_exit_code_its_verdicts_do_not_imply_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.results.lihaaf.exit_code = 1;
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("lihaaf.exit_code = 1"), "diagnostic: {msg}");
            assert!(msg.contains("imply 0"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

/// An excluded fixture without a baseline result leaves the per-side
/// totals apart.
#[test]
fn totals_divergence_without_excluded_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_fixture(
        &mut env,
        "tests/ui/skip.rs",
        "unknown",
        "not_run",
        "excluded",
    );
    // baseline 1 != lihaaf 1 + excluded 1.
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("per-side totals"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn totals_divergence_with_matching_excluded_allows() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_fixture(&mut env, "tests/ui/a.rs", "pass", "not_run", "excluded");
    add_fixture(&mut env, "tests/ui/b.rs", "pass", "not_run", "excluded");
    // 3 == 1 + 2 — delta accounted for.
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow,);
}

/// Equal totals cannot hide two fixtures whose results swapped: the
/// evidence names both as mismatches, and an envelope claiming none is
/// refused.
#[test]
fn equal_totals_with_swapped_results_are_mismatches() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_fixture(&mut env, "tests/ui/a.rs", "fail", "OK", "mismatch");
    add_fixture(
        &mut env,
        "tests/ui/b.rs",
        "pass",
        "SNAPSHOT_DIFF",
        "mismatch",
    );
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow);
    assert_eq!(env.results.mismatch_count, 2);

    env.results.mismatch_count = 0;
    env.mismatch_examples.clear();
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => assert!(msg.contains("mismatch_count"), "{msg}"),
        other => panic!("expected Block, got {other:?}"),
    }
}

/// An envelope that shows no comparison — no per-fixture evidence, as an
/// older lihaaf wrote — cannot score.
#[test]
fn an_envelope_without_evidence_is_refused() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.fixtures.clear();
    env.results.baseline.pass = 0;
    env.results.lihaaf.pass = 0;
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => assert!(msg.contains("no per-fixture evidence"), "{msg}"),
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn parse_baseline_rejects_negative_n_max() {
    let toml = b"[foo]\nn_max = -1\n";
    let err = compat_parse_baseline(toml, Path::new("baseline.toml"))
        .expect_err("negative n_max must reject");
    let msg = format!("{err:?}");
    assert!(msg.contains("non-negative"), "diagnostic: {msg}");
}

#[test]
fn parse_baseline_rejects_missing_n_max() {
    let toml = b"[foo]\nother = 1\n";
    let err = compat_parse_baseline(toml, Path::new("baseline.toml"))
        .expect_err("missing n_max must reject");
    let msg = format!("{err:?}");
    assert!(msg.contains("n_max"), "diagnostic: {msg}");
}

#[test]
fn parse_baseline_rejects_non_table_entry() {
    let toml = b"foo = 1\n";
    let err = compat_parse_baseline(toml, Path::new("baseline.toml"))
        .expect_err("non-table entry must reject");
    let msg = format!("{err:?}");
    assert!(msg.contains("must be a table"), "diagnostic: {msg}");
}

/// A row that still documents an exit code is refused through the
/// re-exported parser, naming the key, rather than silently ignored.
#[test]
fn parse_baseline_refuses_expected_exit_code_through_reexport() {
    let toml = b"[fixture-crate]\nn_max = 0\nexpected_exit_code = 101\n";
    let err = compat_parse_baseline(toml, Path::new("baseline.toml"))
        .expect_err("expected_exit_code must be refused");
    let msg = format!("{err:?}");
    assert!(msg.contains("expected_exit_code"), "diagnostic: {msg}");
    assert!(msg.contains("no longer read"), "diagnostic: {msg}");
}

/// A fixture both sides fail is a match: a pilot whose baseline `cargo
/// test` exits 101 and whose lihaaf session exits 1 for the same failing
/// fixture scores through the re-exported gate, though the two exit
/// codes differ.
#[test]
fn a_pilot_whose_fixtures_fail_on_both_sides_scores_through_reexport() {
    let baseline = one_crate_baseline("demo", 0);
    let mut env = neutral_envelope("demo");
    add_fixture(
        &mut env,
        "tests/ui/both.rs",
        "fail",
        "SNAPSHOT_DIFF",
        "match",
    );
    assert_eq!(env.results.baseline.exit_code, 101);
    assert_eq!(env.results.lihaaf.exit_code, 1);
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow);
}

/// The evidence corpus the pilot workflow's parse step is checked against
/// too (`scripts/run-pilot-gate-tests.sh`): the gate scores or refuses
/// each envelope as the corpus says, so the two validators judge every
/// case alike — a baseline killed after printing a failure, forged
/// outcomes and mismatch types, excluded fixtures claiming verdicts,
/// labels and schemas the gate does not know, exit codes their side's
/// results do not imply. An envelope that does not deserialize is
/// refused.
#[test]
fn the_shared_evidence_corpus_is_judged_as_it_says() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/compat-gate/corpus.json"
    );
    let corpus: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let n_max = u32::try_from(corpus["n_max"].as_u64().unwrap()).unwrap();
    let cases = corpus["cases"].as_array().unwrap();
    assert!(cases.len() >= 20, "the corpus holds {} cases", cases.len());
    let mut verdicts = std::collections::BTreeSet::new();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let wanted = case["verdict"].as_str().unwrap();
        verdicts.insert(wanted);
        let judged = match serde_json::from_value::<CompatEnvelope>(case["envelope"].clone()) {
            Err(_) => "refused".to_string(),
            Ok(envelope) => {
                let baseline = one_crate_baseline("corpus-pilot", n_max);
                match compat_check_gate(&baseline, &envelope) {
                    CompatGateOutcome::Allow => "scores".to_string(),
                    CompatGateOutcome::Block(_) => "refused".to_string(),
                    other => format!("{other:?}"),
                }
            }
        };
        assert_eq!(judged, wanted, "{name}");
    }
    assert_eq!(
        verdicts.into_iter().collect::<Vec<_>>(),
        ["refused", "scores"],
        "the corpus has cases of both kinds"
    );
}
