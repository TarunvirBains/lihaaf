//! Conservative trybuild baseline extraction integration tests.
//!
//! The single load-bearing invariant under test is the §1 conservatism
//! rule:
//!
//! > Baseline extraction is intentionally conservative. Compat mode
//! > records the original `cargo test` command result as the coarse
//! > baseline. Fixture-level baseline status may only be reported when
//! > it is derived from explicitly recognized trybuild invocations and
//! > stable path matches; otherwise the fixture baseline is `unknown`
//! > and the report must say why.
//!
//! trybuild prints one result line per fixture it runs, to stderr
//! (`test tests/ui/foo.rs ... ok`), naming the fixture by the path it was
//! registered (or a glob expanded it) as; libtest prints its own result
//! lines, for the `#[test]` wrapper, to stdout. Every test in this file
//! hands [`lihaaf::compat_parse_baseline_output`] (or the end-to-end
//! [`lihaaf::compat_baseline_run_with_recognized_fixtures`]) such output
//! with a precisely chosen recognized-fixture set, and asserts what each
//! fixture's evidence is.
//!
//! ## Reaching the parser
//!
//! Every entry point is reached through `#[doc(hidden)]` re-exports in
//! `src/lib.rs`. Those re-exports exist exclusively for this test crate
//! and the `cargo-lihaaf` binary; the supported entry to compat mode is
//! `cargo lihaaf --compat`, not the Rust API.

use lihaaf::{
    CompatBaselineEvidence as Evidence, CompatBaselineMismatch, CompatBaselineVerdict,
    CompatFixtureId, CompatFixtureKind,
    compat_baseline_run_with_recognized_fixtures as run_with_recognized,
    compat_parse_baseline_output as parse,
};

/// A recognized fixture named `path`, printed by trybuild as `path`.
fn fid(path: &str, kind: CompatFixtureKind) -> CompatFixtureId {
    CompatFixtureId {
        fixture: path.to_string(),
        trybuild_paths: vec![path.to_string()],
        kind,
    }
}

/// The evidence the parse reported for `fixture`.
fn evidence<'a>(parsed: &'a lihaaf::CompatParsedBaseline, fixture: &str) -> &'a Evidence {
    &parsed
        .fixtures
        .iter()
        .find(|(name, _)| name == fixture)
        .unwrap_or_else(|| panic!("{fixture} in {:?}", parsed.fixtures))
        .1
}

/// **Acid test for the conservatism rule.** With no recognized fixture,
/// pass/fail stay `None` and every result line is unknown — including
/// trybuild's, which name fixtures nobody recognized.
#[test]
fn recognized_fixtures_empty_yields_all_unknown() {
    let parsed = parse(
        "running 1 test\ntest ui ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed\n",
        "test tests/foo.rs ... ok\ntest tests/bar.rs ... mismatch\n",
        &[],
    );
    assert_eq!((parsed.pass, parsed.fail), (None, None));
    assert_eq!(parsed.unknown_count, 3);
    assert!(parsed.mismatch_entries.is_empty());
    assert!(parsed.fixtures.is_empty());
}

/// trybuild's result lines are on stderr: a fixture's result comes from
/// there. The parser read stdout alone, where trybuild prints nothing, so
/// every real fixture was unknown.
#[test]
fn trybuild_results_on_stderr_decide_fixtures() {
    let recognized = [
        fid("tests/ui/ok.rs", CompatFixtureKind::CompileFail),
        fid("tests/ui/differs.rs", CompatFixtureKind::CompileFail),
        fid("tests/ui/broken.rs", CompatFixtureKind::Pass),
        fid("tests/ui/new.rs", CompatFixtureKind::CompileFail),
    ];
    let parsed = parse(
        "running 1 test\ntest ui ... FAILED\n",
        "test tests/ui/ok.rs ... ok\n\
         test tests/ui/differs.rs ... mismatch\n\
         test tests/ui/broken.rs ... error\n\
         test tests/ui/new.rs ... wip\n",
        &recognized,
    );
    assert_eq!((parsed.pass, parsed.fail), (Some(1), Some(3)));
    assert_eq!(*evidence(&parsed, "tests/ui/ok.rs"), Evidence::Pass);
    for failing in [
        "tests/ui/differs.rs",
        "tests/ui/broken.rs",
        "tests/ui/new.rs",
    ] {
        assert_eq!(*evidence(&parsed, failing), Evidence::Fail, "{failing}");
    }
    assert_eq!(parsed.unknown_count, 1, "only the wrapper line");
}

/// The kind trybuild names on a line (when the run holds both kinds) is
/// stripped from the name and checked: a line running the fixture as the
/// other kind leaves its result unknown.
#[test]
fn the_kind_trybuild_names_is_checked() {
    let recognized = [
        fid("tests/ui/pass.rs", CompatFixtureKind::Pass),
        fid("tests/ui/fail.rs", CompatFixtureKind::CompileFail),
        fid("tests/ui/swapped.rs", CompatFixtureKind::Pass),
    ];
    let parsed = parse(
        "",
        "test tests/ui/pass.rs [should pass] ... ok\n\
         test tests/ui/fail.rs [should fail to compile] ... ok\n\
         test tests/ui/swapped.rs [should fail to compile] ... ok\n",
        &recognized,
    );
    assert_eq!(*evidence(&parsed, "tests/ui/pass.rs"), Evidence::Pass);
    assert_eq!(*evidence(&parsed, "tests/ui/fail.rs"), Evidence::Pass);
    assert!(
        matches!(evidence(&parsed, "tests/ui/swapped.rs"), Evidence::Unknown(why) if why.contains("compile_fail")),
        "{:?}",
        parsed.fixtures
    );
}

/// Names match exactly: no `.rs`, separator, or `::` folding. The parser
/// folded `tests/ui/a` and `tests::ui::a` onto `tests/ui/a.rs`, so two
/// recognized fixtures could take one line, or another test's line.
#[test]
fn names_match_exactly_without_folding() {
    let recognized = [
        fid("tests/ui/a.rs", CompatFixtureKind::Pass),
        fid("tests/ui/a", CompatFixtureKind::Pass),
    ];
    let parsed = parse(
        "test tests::ui::a ... ok\n",
        "test tests/ui/a ... mismatch\ntest tests/ui/a.rs ... ok\n",
        &recognized,
    );
    assert_eq!(*evidence(&parsed, "tests/ui/a.rs"), Evidence::Pass);
    assert_eq!(*evidence(&parsed, "tests/ui/a"), Evidence::Fail);
    assert_eq!(parsed.unknown_count, 1, "the `::` line names no fixture");
}

/// A recognized fixture's result is never a prefix match:
/// `tests/ui/foo_extra.rs` is another fixture.
#[test]
fn recognized_fixture_prefix_does_not_match_longer_name() {
    let recognized = [fid("tests/ui/foo.rs", CompatFixtureKind::Pass)];
    let parsed = parse("", "test tests/ui/foo_extra.rs ... ok\n", &recognized);
    assert!(matches!(
        evidence(&parsed, "tests/ui/foo.rs"),
        Evidence::Unknown(_)
    ));
    assert_eq!(parsed.unrecognized_results, ["tests/ui/foo_extra.rs"]);
}

/// Two result lines for one fixture are duplicate evidence: its result is
/// unknown, not counted twice. The parser counted each line.
#[test]
fn duplicate_results_are_unknown_not_counted_twice() {
    let recognized = [fid("tests/ui/twice.rs", CompatFixtureKind::Pass)];
    let parsed = parse(
        "",
        "test tests/ui/twice.rs ... ok\ntest tests/ui/twice.rs ... ok\n",
        &recognized,
    );
    assert_eq!((parsed.pass, parsed.fail), (Some(0), Some(0)));
    assert!(
        matches!(evidence(&parsed, "tests/ui/twice.rs"), Evidence::Unknown(why) if why.contains("2 results")),
        "{:?}",
        parsed.fixtures
    );
    assert!(parsed.mismatch_entries.is_empty());
}

/// A recognized fixture trybuild printed nothing for is unknown, saying
/// so: absence of evidence is not a pass.
#[test]
fn recognized_fixture_absent_from_output_is_unknown() {
    let recognized = [fid("tests/ui/missing.rs", CompatFixtureKind::Pass)];
    let parsed = parse("test ui ... ok\n", "", &recognized);
    assert_eq!((parsed.pass, parsed.fail), (Some(0), Some(0)));
    assert!(
        matches!(evidence(&parsed, "tests/ui/missing.rs"), Evidence::Unknown(why) if why.contains("no result")),
        "{:?}",
        parsed.fixtures
    );
    assert_eq!(parsed.unknown_count, 2, "the wrapper line and the fixture");
}

/// A trybuild result line naming a fixture discovery did not recognize is
/// listed: trybuild ran a fixture the comparison does not include. libtest
/// lines — a wrapper test, a doc test — are not.
#[test]
fn unrecognized_trybuild_results_are_listed() {
    let recognized = [fid("tests/ui/known.rs", CompatFixtureKind::Pass)];
    let parsed = parse(
        "test ui ... ok\ntest src/lib.rs - widget (line 3) ... ok\n",
        "test tests/ui/known.rs ... ok\n\
         test tests/ui/hidden_by_a_macro.rs ... ok\n\
         test ui_wrapper ... ok\n",
        &recognized,
    );
    assert_eq!(
        parsed.unrecognized_results,
        ["tests/ui/hidden_by_a_macro.rs"]
    );
    assert_eq!(parsed.unknown_count, 4);
}

/// Only libtest's summary (`test result: ok. ...`) is skipped as one: a
/// fixture whose path starts with `result` — `results/foo.rs` — is a
/// result line like any other. The parser skipped every name beginning
/// `result`, so such a fixture never had a baseline result and a fixture
/// trybuild ran there was never reported.
#[test]
fn fixtures_named_like_the_summary_are_result_lines() {
    let recognized = [
        fid("results/foo.rs", CompatFixtureKind::Pass),
        fid("result_x.rs", CompatFixtureKind::CompileFail),
    ];
    let parsed = parse(
        "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\
         test result: FAILED. 0 passed; 1 failed\n",
        "test results/foo.rs ... ok\n\
         test result_x.rs ... mismatch\n\
         test results/unregistered.rs ... ok\n",
        &recognized,
    );
    assert_eq!(*evidence(&parsed, "results/foo.rs"), Evidence::Pass);
    assert_eq!(*evidence(&parsed, "result_x.rs"), Evidence::Fail);
    assert_eq!(parsed.unrecognized_results, ["results/unregistered.rs"]);
    assert_eq!(
        parsed.unknown_count, 1,
        "the unregistered fixture; the summaries are not result lines"
    );
}

/// A fixture trybuild ran that discovery did not recognize is listed
/// whichever stream names it: an argv that merges the streams puts
/// trybuild's lines on stdout. The parser listed only stderr lines, so a
/// fixture printed to stdout was missing from the comparison silently.
#[test]
fn an_unrecognized_fixture_is_listed_from_either_stream() {
    let recognized = [fid("tests/ui/known.rs", CompatFixtureKind::Pass)];
    let parsed = parse(
        "test ui ... ok\ntest tests/ui/on_stdout.rs ... mismatch\n",
        "test tests/ui/known.rs ... ok\ntest tests/ui/on_stderr.rs ... ok\n",
        &recognized,
    );
    assert_eq!(
        parsed.unrecognized_results,
        ["tests/ui/on_stderr.rs", "tests/ui/on_stdout.rs"]
    );
    assert_eq!(*evidence(&parsed, "tests/ui/known.rs"), Evidence::Pass);
}

/// A printed path that names two recognized fixtures decides neither:
/// the parser kept the last owner and gave it the path's result, while
/// the other was reported as never run.
#[test]
fn a_path_printed_for_two_recognized_fixtures_decides_neither() {
    let shared = |fixture: &str| CompatFixtureId {
        fixture: fixture.to_string(),
        trybuild_paths: vec!["tests/ui/a.rs".to_string()],
        kind: CompatFixtureKind::Pass,
    };
    let recognized = [shared("tests/ui/a.rs"), shared("member/tests/ui/a.rs")];
    let parsed = parse("", "test tests/ui/a.rs ... ok\n", &recognized);
    for fixture in ["tests/ui/a.rs", "member/tests/ui/a.rs"] {
        assert!(
            matches!(evidence(&parsed, fixture), Evidence::Unknown(why) if why.contains("cannot be told apart")),
            "{fixture}: {:?}",
            parsed.fixtures
        );
    }
    assert_eq!((parsed.pass, parsed.fail), (Some(0), Some(0)));
    assert!(parsed.mismatch_entries.is_empty());
}

/// trybuild prints its verdict as the rest of the line, so only exactly
/// `ok`, `error`, `mismatch`, or `wip` decides a fixture: the parser took
/// the first word, so `ok, but` passed.
#[test]
fn only_the_exact_verdict_decides_a_fixture() {
    let recognized = [
        fid("tests/ui/a.rs", CompatFixtureKind::Pass),
        fid("tests/ui/b.rs", CompatFixtureKind::Pass),
        fid("tests/ui/c.rs", CompatFixtureKind::Pass),
    ];
    let parsed = parse(
        "",
        "test tests/ui/a.rs ... ok, but not really\n\
         test tests/ui/b.rs ... mismatch (forged)\n\
         test tests/ui/c.rs ... ok   \n",
        &recognized,
    );
    assert!(
        matches!(evidence(&parsed, "tests/ui/a.rs"), Evidence::Unknown(why) if why.contains("`ok, but not really`")),
        "{:?}",
        parsed.fixtures
    );
    assert!(matches!(
        evidence(&parsed, "tests/ui/b.rs"),
        Evidence::Unknown(_)
    ));
    assert_eq!(
        *evidence(&parsed, "tests/ui/c.rs"),
        Evidence::Pass,
        "trailing whitespace is not part of the verdict"
    );
}

/// The output is read as bytes: a result line that is not UTF-8 names no
/// recognized path, so it decides nothing — trybuild prints its fixture
/// paths lossily and never writes one. The parser decoded the streams
/// lossily first, so such a line could take the result of a fixture
/// whose name holds U+FFFD. Lines around it, CRLF endings included, are
/// read as usual.
#[test]
fn a_result_line_that_is_not_utf8_decides_nothing() {
    let recognized = [
        fid("tests/ui/a\u{fffd}.rs", CompatFixtureKind::Pass),
        fid("tests/ui/b.rs", CompatFixtureKind::Pass),
    ];
    let stderr: &[u8] = b"test tests/ui/a\xff.rs ... ok\ntest tests/ui/b.rs ... ok\r\n";
    let parsed = parse(&b""[..], stderr, &recognized);
    assert!(
        matches!(evidence(&parsed, "tests/ui/a\u{fffd}.rs"), Evidence::Unknown(why) if why.contains("no result")),
        "{:?}",
        parsed.fixtures
    );
    assert_eq!(*evidence(&parsed, "tests/ui/b.rs"), Evidence::Pass);
    assert_eq!(parsed.unknown_count, 2, "the line and the fixture");
    assert!(parsed.unrecognized_results.is_empty());
}

/// The names libtest prints for its own tests — Rust paths (Unicode
/// identifiers too), doc tests, and either with the mode libtest names —
/// are not fixtures trybuild ran, on either stream; anything else with a
/// trybuild verdict is.
#[test]
fn libtest_names_with_modes_are_not_unrecognized_fixtures() {
    let parsed = parse(
        "",
        "test tests::panics - should panic ... ok\n\
         test src/lib.rs - (line 1) ... ok\n\
         test src/lib.rs - widget::Widget (line 12) - compile fail ... ok\n\
         test src/lib.rs - widget (line 3) - compile ... ok\n\
         test caf\u{e9}::t ... ok\n\
         test tests/ui/run_by_a_macro.rs ... ok\n\
         test 1::2 ... ok\n",
        &[],
    );
    assert_eq!(
        parsed.unrecognized_results,
        ["1::2", "tests/ui/run_by_a_macro.rs"]
    );
}

/// A fixture registered under another spelling is matched by it.
#[test]
fn every_printed_path_of_a_fixture_matches() {
    let recognized = [CompatFixtureId {
        fixture: "tests/ui/a.rs".to_string(),
        trybuild_paths: vec!["./tests/ui/a.rs".to_string()],
        kind: CompatFixtureKind::Pass,
    }];
    let parsed = parse("", "test ./tests/ui/a.rs ... ok\n", &recognized);
    assert_eq!(*evidence(&parsed, "tests/ui/a.rs"), Evidence::Pass);
}

/// ANSI color around the name and verdict (trybuild colors when the
/// terminal allows) is stripped before matching.
#[test]
fn ansi_escapes_around_name_and_verdict_are_stripped() {
    let recognized = [fid("tests/ui/colored.rs", CompatFixtureKind::Pass)];
    let parsed = parse(
        "",
        "test \x1b[1mtests/ui/colored.rs\x1b[0m ... \x1b[32mok\x1b[0m\n",
        &recognized,
    );
    assert_eq!(*evidence(&parsed, "tests/ui/colored.rs"), Evidence::Pass);
}

/// Garbled output never panics and never decides a fixture.
#[test]
fn garbled_output_does_not_panic_and_counts_unknown() {
    let recognized = [fid("tests/ui/a.rs", CompatFixtureKind::Pass)];
    let parsed = parse(
        "test \ntest ... \n\u{0}\u{ffff}",
        "test tests/ui/a.rs ...ok\ntest tests/ui/a.rs ... maybe\n",
        &recognized,
    );
    assert!(matches!(
        evidence(&parsed, "tests/ui/a.rs"),
        Evidence::Unknown(_)
    ));
    assert!(parsed.unknown_count >= 1);
}

/// `mismatch_entries` (the sidecar's decided results) are sorted by
/// fixture whatever order trybuild printed them in.
#[test]
fn mismatch_entries_sorted_for_determinism() {
    let recognized = [
        fid("tests/ui/z.rs", CompatFixtureKind::Pass),
        fid("tests/ui/a.rs", CompatFixtureKind::Pass),
    ];
    let parsed = parse(
        "",
        "test tests/ui/z.rs ... ok\ntest tests/ui/a.rs ... error\n",
        &recognized,
    );
    let fixtures: Vec<&str> = parsed
        .mismatch_entries
        .iter()
        .map(|m| m.fixture.as_str())
        .collect();
    assert_eq!(fixtures, ["tests/ui/a.rs", "tests/ui/z.rs"]);
}

/// **End-to-end: the v2 sidecar carries the parsed counts.** An empty
/// recognized set ⇒ `pass`/`fail` null, `unknown_count` zero (no result
/// lines from `true`).
#[test]
fn sidecar_records_v2_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let sidecar = tmp.path().join("baseline_capture.json");
    let argv = vec!["true".to_string()];
    let result = run_with_recognized(&argv, tmp.path(), &sidecar, &[])
        .expect("`true` must spawn from a tempdir");
    assert_eq!(result.exit_code, 0);
    assert!(result.pass.is_none());
    assert!(result.fail.is_none());
    assert_eq!(result.unknown_count, 0);

    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).expect("sidecar must exist")).unwrap();
    assert_eq!(
        v.get("schema_version").and_then(serde_json::Value::as_u64),
        Some(2)
    );
    assert!(v.get("pass").is_some_and(serde_json::Value::is_null));
    assert!(v.get("fail").is_some_and(serde_json::Value::is_null));
    assert_eq!(
        v.get("unknown_count").and_then(serde_json::Value::as_u64),
        Some(0)
    );
    assert!(
        v.get("mismatch_entries")
            .and_then(serde_json::Value::as_array)
            .unwrap()
            .is_empty()
    );
}

/// **End-to-end with parser bite.** A child that prints a trybuild result
/// line to stderr decides the recognized fixture, in memory and in the
/// sidecar. (`sh` is the program the test chooses; the runner itself never
/// builds a shell command line.)
#[cfg(unix)]
#[test]
fn sidecar_v2_records_results_trybuild_printed_to_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let sidecar = tmp.path().join("baseline_capture.json");
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'test ui ... ok\\n'; printf 'test tests/recognized.rs ... ok\\n' >&2".to_string(),
    ];
    let recognized = [fid("tests/recognized.rs", CompatFixtureKind::Pass)];
    let result =
        run_with_recognized(&argv, tmp.path(), &sidecar, &recognized).expect("`sh` must spawn");
    assert_eq!(result.exit_code, 0);
    assert_eq!((result.pass, result.fail), (Some(1), Some(0)));
    assert_eq!(result.unknown_count, 1);
    assert_eq!(
        result.mismatch_entries,
        [CompatBaselineMismatch {
            fixture: "tests/recognized.rs".to_string(),
            baseline_verdict: CompatBaselineVerdict::Pass,
        }]
    );
    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).expect("sidecar must exist")).unwrap();
    let entries = v
        .get("mismatch_entries")
        .and_then(serde_json::Value::as_array)
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["fixture"], "tests/recognized.rs");
    assert_eq!(entries[0]["baseline_verdict"], "pass");
}

/// A baseline killed by a signal has no exit status of its own: its exit
/// code is the `-1` sentinel and the result says how it ended, so the
/// compat driver can report it (`baseline_terminated`) rather than let a
/// failing fixture it printed first stand for a finished run. An ordinary
/// failing exit is no termination.
#[cfg(unix)]
#[test]
fn a_baseline_killed_by_a_signal_says_how_it_ended() {
    let tmp = tempfile::tempdir().unwrap();
    let sidecar = tmp.path().join("baseline_capture.json");
    let recognized = [fid("tests/ui/a.rs", CompatFixtureKind::CompileFail)];
    let killed = vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'test tests/ui/a.rs ... mismatch\\n' >&2; kill -9 $$".to_string(),
    ];
    let result =
        run_with_recognized(&killed, tmp.path(), &sidecar, &recognized).expect("`sh` must spawn");
    assert_eq!(result.exit_code, -1);
    let termination = result.termination.expect("a signal is a termination");
    assert!(termination.contains("signal 9"), "{termination}");
    assert_eq!(
        result.fixtures,
        [("tests/ui/a.rs".to_string(), Evidence::Fail)],
        "what it printed is still read"
    );

    let failed = vec!["sh".to_string(), "-c".to_string(), "exit 101".to_string()];
    let result =
        run_with_recognized(&failed, tmp.path(), &sidecar, &recognized).expect("`sh` must spawn");
    assert_eq!(result.exit_code, 101);
    assert_eq!(result.termination, None);
}
