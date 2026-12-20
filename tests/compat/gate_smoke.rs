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

/// Add one fixture's evidence to `env`, with the counts and lists it
/// implies.
fn add_fixture(env: &mut CompatEnvelope, name: &str, baseline: &str, lihaaf: &str, outcome: &str) {
    match baseline {
        "pass" => env.results.baseline.pass += 1,
        "fail" => env.results.baseline.fail += 1,
        _ => {}
    }
    match (outcome, lihaaf) {
        ("excluded", _) => env.excluded_fixtures.push(CompatExcludedFixture {
            fixture: name.into(),
            reason: "not selected by --compat-filter".into(),
        }),
        (_, "OK" | "BLESSED") => env.results.lihaaf.pass += 1,
        (_, "not_run" | "unfinished") => {}
        _ => env.results.lihaaf.fail += 1,
    }
    if outcome == "mismatch" {
        env.results.mismatch_count += 1;
        env.mismatch_examples.push(CompatMismatchExample {
            fixture: name.into(),
            mismatch_type: "snapshot_mismatch".into(),
            notes: String::new(),
        });
    }
    env.fixtures.push(CompatFixtureEvidence {
        fixture: name.into(),
        kind: "compile_fail".into(),
        baseline: baseline.into(),
        lihaaf: lihaaf.into(),
        outcome: outcome.into(),
        detail: String::new(),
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
    let mut m = BTreeMap::new();
    m.insert(
        name.to_string(),
        CompatGateCeiling {
            n_max,
            expected_exit_code: None,
        },
    );
    m
}

/// Variant with an explicit `expected_exit_code` — used by the §5
/// expected-fail tests below to exercise the documented-non-zero exit
/// path through the re-exported gate surface.
fn one_crate_baseline_with_expected_exit(
    name: &str,
    n_max: u32,
    expected_exit_code: i32,
) -> BTreeMap<String, CompatGateCeiling> {
    let mut m = BTreeMap::new();
    m.insert(
        name.to_string(),
        CompatGateCeiling {
            n_max,
            expected_exit_code: Some(expected_exit_code),
        },
    );
    m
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

#[test]
fn under_ceiling_allows() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    add_mismatches(&mut env, 3);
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

#[test]
fn baseline_exit_code_nonzero_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.results.baseline.exit_code = 101;
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("baseline.exit_code"), "diagnostic: {msg}");
            assert!(msg.contains("101"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn lihaaf_exit_code_nonzero_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.results.lihaaf.exit_code = 1;
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("lihaaf.exit_code"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn totals_divergence_without_excluded_blocks() {
    let baseline = one_crate_baseline("demo", 5);
    let mut env = neutral_envelope("demo");
    env.results.baseline.pass = 10;
    env.results.lihaaf.pass = 8;
    // 10 != 8 + 0 — no excluded_fixtures to account for the delta.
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

#[test]
fn parse_baseline_reads_expected_exit_code_through_reexport() {
    // The integration boundary asserts the new field flows through the
    // re-exported parser. A missing field on the CompatGateCeiling
    // re-export or a serialization break in `parse_baseline` would
    // bite here without needing to dig into the in-crate unit suite.
    let toml = b"[fixture-crate]\nn_max = 0\nexpected_exit_code = 101\n";
    let map = compat_parse_baseline(toml, Path::new("baseline.toml"))
        .expect("expected_exit_code must parse via re-export");
    assert_eq!(map["fixture-crate"].n_max, 0);
    assert_eq!(map["fixture-crate"].expected_exit_code, Some(101));
}

#[test]
fn check_gate_allows_matching_expected_nonzero_exit_through_reexport() {
    // §5 expected-fail surface: both sides exit at the documented
    // value, the gate allows. Mirrors the unit test in `src/compat/gate.rs`
    // but exercises the re-exported `compat_check_gate` and
    // `CompatGateCeiling` so out-of-tree CI runners depending on the
    // re-export surface get the same regression bite.
    let baseline = one_crate_baseline_with_expected_exit("demo", 5, 101);
    let mut env = neutral_envelope("demo");
    env.results.baseline.exit_code = 101;
    env.results.lihaaf.exit_code = 101;
    assert_eq!(compat_check_gate(&baseline, &env), CompatGateOutcome::Allow);
}

#[test]
fn check_gate_blocks_mismatched_expected_nonzero_exit_through_reexport() {
    // Baseline matches the documented expected_exit_code but lihaaf
    // exits 0 — the two sides disagree, gate blocks. The diagnostic
    // must surface the required value so the operator understands why.
    let baseline = one_crate_baseline_with_expected_exit("demo", 5, 101);
    let mut env = neutral_envelope("demo");
    env.results.baseline.exit_code = 101;
    env.results.lihaaf.exit_code = 0;
    match compat_check_gate(&baseline, &env) {
        CompatGateOutcome::Block(msg) => {
            assert!(msg.contains("lihaaf.exit_code"), "diagnostic: {msg}");
            assert!(msg.contains("must be 101"), "diagnostic: {msg}");
        }
        other => panic!("expected Block, got {other:?}"),
    }
}
