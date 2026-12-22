//! Compat mode's §3.2.1 fixture-invocation discovery — integration
//! tests.
//!
//! Every test in this file calls into [`lihaaf::compat_discover`]
//! (declared as a `#[doc(hidden)]` re-export in `src/lib.rs`). The
//! re-exports exist exclusively for this test crate. The supported
//! entry into the discovery walk is `cargo lihaaf --compat`, not the
//! Rust API.
//!
//! The suite covers the §3.2.1 pattern matrix:
//!
//! 1. **Pattern 1 (direct).** `trybuild::TestCases::new().compile_fail("path")` —
//!    literal argument, no glob. The visitor must surface exactly one
//!    fixture pointing at the literal path.
//! 2. **Pattern 2 (glob).** A literal containing `*` is expanded from
//!    the package root with trybuild's `glob` rules (`?`, `*`, and
//!    `[...]` sets with ranges and negation); a literal without `*`
//!    names one file. The `**` metacharacter is NOT supported and must
//!    surface as a `discovery_unrecognized` entry.
//! 3. **Pattern 3 (`#[test]`-wrapped).** The visitor descends into
//!    `#[test]` function bodies, tracks `let t = TestCases::new();`
//!    bindings with Rust's scoping, and applies pattern 1 to
//!    `t.compile_fail(...)` calls. Cross-function tracking is
//!    impossible by construction (a function starts without the
//!    bindings around it).
//! 4. **Custom-macro aliases** via `--compat-trybuild-macro`. Multiple
//!    aliases are OR'd. `use ... as ...` aliases are NOT syntactically
//!    recognized (Q6 locked); adopters must register via the flag.
//! 5. **Macro-expanded invocations** (e.g. `make_tests!()`) are NOT
//!    recognized — discovery operates on source-AST, not on the
//!    post-expansion token tree.
//! 6. **Determinism.** Two runs from clean state produce byte-equal
//!    `Debug` output.
//! 7. **Flat walk.** Subdirectories of `tests/` are NOT walked.
//! 8. **Empty case.** A target crate with no `tests/` directory yields
//!    an empty output, not an error.
//! 9. **Parse failures.** A malformed `tests/<file>.rs` produces a
//!    single `discovery_unrecognized` of `parse_failed`; discovery
//!    continues with the remaining files.
//!
//! ## Why hermetic
//!
//! Most tests point at the pre-committed corpus under
//! `tests/compat/discovery_corpus/<scenario>/`. The corpus is shape-
//! stable and human-inspectable; the integration test asserts against
//! exact paths and call-site lines. The few tests that need a
//! constructed-on-the-fly tree (custom-macro alias matrix, parse
//! errors paired with a recognized file) own a `tempfile::TempDir`
//! and operate exclusively within it.

use std::path::{Path, PathBuf};

use lihaaf::{CompatDiscoveredFixture, CompatFixtureKind, compat_discover as discover};

/// Path to a corpus scenario under
/// `tests/compat/discovery_corpus/<name>/`. Resolved relative to
/// `CARGO_MANIFEST_DIR` so the test passes from any cwd.
fn corpus(scenario: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/compat/discovery_corpus")
        .join(scenario)
}

/// Helper: find a fixture entry whose `relative_path` ends with `tail`
/// (forward-slash form). Returns the entry by clone — the assertion
/// asserts both kind and call-site fields off the clone.
fn find_fixture_by_tail<'a>(
    output: &'a [CompatDiscoveredFixture],
    tail: &str,
) -> &'a CompatDiscoveredFixture {
    output
        .iter()
        .find(|f| f.relative_path.ends_with(tail))
        .unwrap_or_else(|| {
            panic!(
                "expected fixture whose relative_path ends with `{tail}`; got {:?}",
                output
                    .iter()
                    .map(|f| f.relative_path.as_str())
                    .collect::<Vec<_>>()
            )
        })
}

/// **Pattern 1 (direct, literal argument).** A single
/// `trybuild::TestCases::new().compile_fail("tests/ui/foo.rs")` call
/// must surface exactly one fixture with kind `CompileFail`.
#[test]
fn pattern_1_direct_literal_compile_fail() {
    let crate_root = corpus("direct_literal");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture expected; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.unrecognized.is_empty(),
        "no unrecognized entries; got {:?}",
        out.unrecognized
    );
    let f = &out.fixtures[0];
    assert_eq!(f.kind, CompatFixtureKind::CompileFail);
    assert!(
        f.relative_path.ends_with("tests/ui/foo.rs"),
        "relative_path must end at the literal target; got {}",
        f.relative_path
    );
    assert_eq!(
        f.call_site.enclosing_test_fn.as_deref(),
        Some("ui"),
        "the call lived inside `#[test] fn ui()`"
    );
}

/// **Pattern 2 (glob).** `tests/ui/*.rs` over a corpus of two files
/// (`bar.rs`, `foo.rs`) must expand to two fixtures in ASCII byte
/// order.
#[test]
fn pattern_2_glob_star_expands_sorted() {
    let crate_root = corpus("direct_glob");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        2,
        "exactly two fixtures expected; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);

    // ASCII byte order: `bar.rs` < `foo.rs`.
    assert!(
        out.fixtures[0].relative_path.ends_with("bar.rs"),
        "first fixture must be bar.rs (ASCII order); got {}",
        out.fixtures[0].relative_path
    );
    assert!(
        out.fixtures[1].relative_path.ends_with("foo.rs"),
        "second fixture must be foo.rs; got {}",
        out.fixtures[1].relative_path
    );
    for f in &out.fixtures {
        assert_eq!(f.kind, CompatFixtureKind::CompileFail);
    }
}

/// **Pattern 3 (`#[test]`-wrapped with local binding).** `let t =
/// trybuild::TestCases::new(); t.compile_fail("...")` inside a
/// `#[test]` function body must be recognized via the per-function
/// binding tracker.
#[test]
fn pattern_3_test_wrapped_let_binding() {
    let crate_root = corpus("test_wrapped");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture expected; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);
    let f = &out.fixtures[0];
    assert!(f.relative_path.ends_with("tests/ui/x.rs"));
    assert_eq!(f.kind, CompatFixtureKind::CompileFail);
    assert_eq!(
        f.call_site.enclosing_test_fn.as_deref(),
        Some("ui"),
        "the call lived inside `#[test] fn ui()`"
    );
}

/// **`#[std::test]` attribute recognized.**
/// `is_test_attribute` must accept `std::test` / `::std::test` in
/// addition to the bare `test`, `core::test`, and `::core::test`
/// variants — a `#[std::test]` function body must have
/// `enclosing_test_fn` set on call sites discovered inside it. Custom
/// test framework setups occasionally use the qualified form.
#[test]
fn pattern_3_std_test_attribute_recognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();
    std::fs::write(tests_dir.join("ui").join("x.rs"), "fn main() {}\n").unwrap();

    // `#[std::test]` (the qualified form) annotates the function;
    // discovery must still set `enclosing_test_fn` on the inner call.
    let source = "\
#[std::test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/x.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture expected inside the `#[std::test]` body; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);
    let f = &out.fixtures[0];
    assert!(f.relative_path.ends_with("tests/ui/x.rs"));
    assert_eq!(f.kind, CompatFixtureKind::CompileFail);
    assert_eq!(
        f.call_site.enclosing_test_fn.as_deref(),
        Some("ui"),
        "the call lived inside `#[std::test] fn ui()` — \
         `is_test_attribute` must accept the `std::test` path shape"
    );
}

/// **Multiple top-level test files.** A crate with `tests/a.rs` and
/// `tests/b.rs`, each carrying one invocation, must surface both
/// fixtures in deterministic order. The sort key is the fixture
/// relative path, not the originating test file — so the order
/// reflects the fixture paths.
#[test]
fn multiple_test_files_each_with_one_fixture() {
    let crate_root = corpus("multi_file");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        2,
        "exactly two fixtures expected; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);

    let a = find_fixture_by_tail(&out.fixtures, "fixtures/a.rs");
    let b = find_fixture_by_tail(&out.fixtures, "fixtures/b.rs");
    assert_eq!(a.kind, CompatFixtureKind::Pass);
    assert_eq!(b.kind, CompatFixtureKind::CompileFail);

    // ASCII order: `a.rs` < `b.rs`.
    assert!(
        out.fixtures[0].relative_path < out.fixtures[1].relative_path,
        "fixtures must be sorted by relative_path ASCII; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
}

/// **Empty case.** A target crate with no `tests/` directory at all
/// (`empty_tests/`) yields an empty output — no fixtures, no
/// unrecognized entries, no error.
#[test]
fn empty_tests_directory_yields_empty_output() {
    let crate_root = corpus("empty_tests");
    let out = discover(&crate_root, &[]).expect("discover must succeed without tests/");
    assert!(
        out.fixtures.is_empty(),
        "expected zero fixtures; got {:?}",
        out.fixtures
    );
    assert!(
        out.unrecognized.is_empty(),
        "expected zero unrecognized entries; got {:?}",
        out.unrecognized
    );
}

/// **`use trybuild::TestCases as Foo;` without `--compat-trybuild-macro`
/// emits `discovery_unrecognized`.** `Foo::new().compile_fail(...)`
/// must produce no fixtures and exactly one `discovery_unrecognized`
/// entry naming the file/line. The visitor records the rename and
/// flags the terminal call on the aliased receiver. Adopters silence
/// the warning by registering the local name via
/// `--compat-trybuild-macro Foo` (see
/// `use_alias_registered_via_flag_does_not_emit_unrecognized`).
#[test]
fn use_alias_not_recognized_without_flag() {
    let crate_root = corpus("alias_use_not_recognized");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "use ... as ... is NOT recognized; expected zero fixtures, got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    // The `Foo::new(); t.compile_fail(...)` chain emits exactly one
    // unrecognized entry. The `visit_item_use` walker populates
    // `aliased_testcases` from `use trybuild::TestCases as Foo;`, and
    // the terminal-call dispatcher (`try_record_terminal_call`)
    // surfaces the misconfigured alias on the `t.compile_fail(...)`
    // line. The entry must point at the `tests/trybuild.rs` corpus file
    // and the detail must mention the alias scenario so the operator
    // can map back to a `--compat-trybuild-macro` flag.
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry expected for the aliased terminal call; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("alias"),
        "detail must reference the alias issue; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the corpus tests/trybuild.rs; got {}",
        entry.file.display()
    );
}

/// **`use trybuild::TestCases as Foo;` must emit
/// `discovery_unrecognized`.** The visitor must not silently drop the
/// `Foo::new(); t.compile_fail(...)` call chain when
/// `Foo` didn't match the canonical `trybuild::TestCases` path and
/// didn't match any registered `--compat-trybuild-macro` alias.
/// Adopters then lost visibility into the misconfigured-alias case.
///
/// The visitor walks `ItemUse` trees to populate a per-file
/// `aliased_testcases` set whenever the rename source is `TestCases`.
/// A subsequent `Foo::new()` (and any `let t = Foo::new(); t.<...>`)
/// terminal call surfaces as exactly one `discovery_unrecognized`
/// entry pointing at the `compile_fail` line and naming the alias issue
/// in `detail`. Zero fixtures are emitted because the call was never
/// resolvable.
#[test]
fn use_alias_emits_discovery_unrecognized_for_terminal_call() {
    let crate_root = corpus("use_alias_unrecognized");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "unregistered `use ... as` alias must produce zero fixtures; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry expected for the aliased terminal call; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    // The detail must name the alias scenario so operators can map
    // the entry back to a `--compat-trybuild-macro` registration.
    assert!(
        entry.detail.contains("alias"),
        "detail must reference the alias issue; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the corpus tests/trybuild.rs; got {}",
        entry.file.display()
    );
    // The terminal call (`compile_fail`) is on line 15 of the corpus
    // file. Line numbering is 1-indexed and the line points at the
    // method ident, not the receiver.
    assert!(
        entry.line > 0,
        "line must be 1-indexed and non-zero; got {}",
        entry.line
    );
}

/// **An unregistered `use trybuild::TestCases
/// as Foo;` called as `Foo()` (NO `::new`) also surfaces as
/// `discovery_unrecognized`.** The diagnostic must cover both the
/// two-segment `Foo::new` shape and the `Foo()` constructor shape.
/// Otherwise `Foo().compile_fail(...)` (or a `let t = Foo();` binding)
/// would silently drop instead of emitting an entry. The registered-
/// alias matcher already accepts both `<alias>::new` AND `<alias>`
/// forms; the unregistered-alias diagnostic surface should mirror it
/// so adopters using either constructor idiom see the same warning.
///
/// Two sub-shapes: the direct chain (`Foo().compile_fail(...)`) and
/// the bound chain (`let t = Foo(); t.compile_fail(...)`). Each must
/// produce exactly one unrecognized entry and zero fixtures.
#[test]
fn use_alias_called_without_new_emits_discovery_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    // Direct chain: `Foo().compile_fail(...)` (no `::new`, no binding).
    let source = "\
use trybuild::TestCases as Foo;\n\
#[test]\n\
fn ui() {\n\
    Foo().compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "unregistered `Foo()` alias must produce zero fixtures; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry expected for the `Foo()` form; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("alias"),
        "detail must mention the alias scenario; got `{}`",
        entry.detail
    );
}

/// **`use ... as Foo;` bound via `let t = Foo();` (no `::new`) is also
/// flagged.** Companion to the direct-call shape above — exercises the
/// `is_aliased_testcases_constructor_expr` path that populates
/// `aliased_bindings`. The terminal call on the binding must emit
/// exactly one `discovery_unrecognized`.
#[test]
fn use_alias_let_bound_without_new_emits_discovery_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("bar.rs"), "fn main() {}\n").unwrap();

    let source = "\
use trybuild::TestCases as Foo;\n\
#[test]\n\
fn ui() {\n\
    let t = Foo();\n\
    t.compile_fail(\"tests/ui/bar.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "unregistered `Foo()` alias + binding must produce zero fixtures; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry expected for the bound `Foo()` form; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("alias"),
        "detail must mention the alias scenario; got `{}`",
        entry.detail
    );
}

/// **Registered aliases via `--compat-trybuild-macro` are NOT flagged
/// as unrecognized even when paired with `use ... as Foo;`.** When the
/// adopter has registered the originating path, the `use` rename
/// silently re-exports a recognized name; we must not double-emit.
///
/// This test locks the "register to silence the warning" workflow: the
/// unrecognized emission is gated on the alias NOT being registered,
/// not on the `use` rename's presence.
#[test]
fn use_alias_registered_via_flag_does_not_emit_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();
    std::fs::write(tests_dir.join("ui").join("x.rs"), "fn main() {}\n").unwrap();

    // `use mycrate::ui_tests as Foo;` paired with a `--compat-trybuild-macro`
    // registration of `Foo` keeps the call site recognized — the
    // registered alias is `Foo`, which is exactly the local name the
    // `let t = Foo::new();` binding observes.
    let source = "\
use mycrate::ui_tests as Foo;\n\
#[test]\n\
fn ui() {\n\
    let t = Foo::new();\n\
    t.compile_fail(\"tests/ui/x.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("trybuild.rs"), source).unwrap();

    let aliases = vec!["Foo".to_string()];
    let out = discover(&crate_root, &aliases).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "registered alias must resolve the call; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.unrecognized.is_empty(),
        "registered alias must not produce an unrecognized entry; got {:?}",
        out.unrecognized
    );
}

/// **Leading-`::` form is NOT recognized, even with a flag registration.**
/// The spec's canonical form omits the leading separator. The matcher
/// (`path_matches_string_segments` in src/compat/discovery.rs) rejects
/// any `syn::Path` whose `leading_colon` is set, AND the alias parser
/// strips empty segments — so a `--compat-trybuild-macro ::trybuild::TestCases`
/// is stored as `["trybuild", "TestCases"]` and even when the caller
/// types `::trybuild::TestCases::new()` at the call site, the matcher
/// declines because `leading_colon.is_some()`.
///
/// This test documents the limitation rather than working around
/// it; the doc-comment fix removes the "register via flag" advice that
/// implied a workaround existed.
#[test]
fn leading_colon_call_site_not_recognized_even_with_alias_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();
    std::fs::write(tests_dir.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
#[test]\n\
fn ui() {\n\
    let t = ::trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("trybuild.rs"), source).unwrap();

    // Registering the absolute form via the flag does NOT make the
    // call site recognizable. The matcher's `leading_colon.is_some()`
    // check is the locked behavior; the doc comment used to
    // suggest this flag invocation as an escape hatch, but it does
    // not work.
    let aliases = vec!["::trybuild::TestCases".to_string()];
    let out = discover(&crate_root, &aliases).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "leading-`::` call sites are NOT recognized, even with --compat-trybuild-macro; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
}

/// **Macro-expanded invocations are NOT recognized AND surface as
/// `discovery_unrecognized`.** A `make_tests!()` macro call that would
/// expand to a `TestCases::new()` chain at compile time produces zero
/// fixtures plus exactly one `discovery_unrecognized` entry naming the
/// macro invocation's file + line. The visitor cannot expand macros
/// at AST time, so the operator-visible signal is the unrecognized
/// entry (spec §3.2.1).
#[test]
fn macro_wrapper_invocation_not_recognized() {
    let crate_root = corpus("macro_wrapper_unrecognized");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "macro-expanded invocations are NOT recognized; expected zero fixtures, got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "the macro invocation must surface exactly one unrecognized entry; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("make_tests"),
        "detail must name the macro path; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the corpus tests/trybuild.rs; got {}",
        entry.file.display()
    );
    assert!(
        entry.line > 0,
        "line must be 1-indexed and non-zero; got {}",
        entry.line
    );
}

/// **`macro_rules!` definitions are NOT unrecognized.** syn 2.0 models
/// both `macro_rules! name { ... }` definitions AND module-level
/// macro invocations as `syn::ItemMacro`; the discriminator is
/// `node.ident` (Some for definitions, None for invocations). The
/// visitor must skip definitions silently — they are local helpers,
/// not unrecognized trybuild shapes — and the expression-position
/// invocation `helper_macro!()` inside a `#[test]` body never reaches
/// `visit_item_macro` because it is an `ExprMacro`, not an
/// `ItemMacro`. The visitor must not flag every `ItemMacro`
/// indiscriminately, because `macro_rules!` definitions are normal
/// local helpers.
#[test]
fn macro_rules_definition_not_flagged_as_unrecognized() {
    let crate_root = corpus("macro_rules_definition");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "no trybuild calls in this corpus; expected zero fixtures, got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.unrecognized.is_empty(),
        "`macro_rules!` definitions and expression-position invocations \
         must NOT surface as unrecognized; got {:?}",
        out.unrecognized
    );
}

/// **Parse failure produces a single `discovery_unrecognized` entry.**
/// `parse_error/tests/bad.rs` contains a syntax error; the visitor
/// must surface one entry of `detail = "parse_failed: ..."` and not
/// abort discovery.
#[test]
fn parse_error_surfaces_unrecognized_and_continues() {
    let crate_root = corpus("parse_error");
    let out = discover(&crate_root, &[]).expect("discover succeeds even with parse errors");
    assert!(out.fixtures.is_empty(), "{:?}", out.fixtures);
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry from the parse failure; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.starts_with("parse_failed:"),
        "detail must start with `parse_failed:`; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/bad.rs"),
        "file must point at tests/bad.rs; got {}",
        entry.file.display()
    );
}

/// **Flat walk only.** A target crate with `tests/top.rs` AND a
/// `tests/nested/inner.rs` (subdirectory) must only see the
/// top-level file. The §3.2.1 wording is literal: "every `tests/*.rs`
/// file" is flat.
#[test]
fn subdirectory_not_walked() {
    let crate_root = corpus("subdir_ignored");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture (from tests/top.rs); subdir must be skipped. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    let f = &out.fixtures[0];
    assert!(f.relative_path.ends_with("tests/ui/top.rs"));
    // Verify the sub-directory file was not seen — its target was
    // `tests/ui/should_not_be_seen.rs`. If that path appears, the
    // walk is incorrectly recursive.
    for fix in &out.fixtures {
        assert!(
            !fix.relative_path.contains("should_not_be_seen"),
            "subdirectory file leaked into discovery: {}",
            fix.relative_path
        );
    }
}

/// **Determinism.** Two runs from clean state produce byte-equal
/// `Debug` output. The sort orders (fixture `relative_path` ASCII,
/// unrecognized `(file, line)` ASCII) are the load-bearing contract.
#[test]
fn determinism_two_runs_byte_equal_debug() {
    let crate_root = corpus("direct_glob");
    let first = discover(&crate_root, &[]).expect("first run");
    let second = discover(&crate_root, &[]).expect("second run");
    assert_eq!(
        format!("{first:?}"),
        format!("{second:?}"),
        "two clean-state runs must produce identical Debug output"
    );
}

/// **`--compat-trybuild-macro` alias matrix.** A target crate using a
/// custom-macro alias is invisible without the flag and visible with
/// the flag. The flag accepts multiple paths; they are OR'd.
#[test]
fn custom_macro_alias_via_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();
    std::fs::write(tests_dir.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
#[test]\n\
fn ui() {\n\
    let t = mycrate::ui_tests::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("trybuild.rs"), source).unwrap();

    // Without the flag — invisible.
    let without = discover(&crate_root, &[]).expect("discover without flag");
    assert!(
        without.fixtures.is_empty(),
        "without `--compat-trybuild-macro`, the alias is invisible; got {:?}",
        without
            .fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );

    // With the flag — exactly one fixture.
    let aliases = vec!["mycrate::ui_tests".to_string()];
    let with = discover(&crate_root, &aliases).expect("discover with flag");
    assert_eq!(
        with.fixtures.len(),
        1,
        "with `--compat-trybuild-macro mycrate::ui_tests`, expected one fixture; got {:?}",
        with.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(with.fixtures[0].relative_path.ends_with("tests/ui/foo.rs"));
}

/// **`--compat-trybuild-macro` allows multiple flags OR'd.** Both
/// aliases must be active simultaneously; a fixture using either alias
/// is discovered.
#[test]
fn custom_macro_aliases_or_d() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();
    std::fs::write(tests_dir.join("ui").join("a.rs"), "fn main() {}\n").unwrap();
    std::fs::write(tests_dir.join("ui").join("b.rs"), "fn main() {}\n").unwrap();

    let source_a = "\
#[test]\n\
fn a() {\n\
    let t = a_crate::ui_tests::new();\n\
    t.pass(\"tests/ui/a.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("a.rs"), source_a).unwrap();
    let source_b = "\
#[test]\n\
fn b() {\n\
    let t = b_crate::other_tests::new();\n\
    t.compile_fail(\"tests/ui/b.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("b.rs"), source_b).unwrap();

    let aliases = vec![
        "a_crate::ui_tests".to_string(),
        "b_crate::other_tests".to_string(),
    ];
    let out = discover(&crate_root, &aliases).expect("discover with two aliases");
    assert_eq!(
        out.fixtures.len(),
        2,
        "both aliases must be active; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    let a = find_fixture_by_tail(&out.fixtures, "tests/ui/a.rs");
    let b = find_fixture_by_tail(&out.fixtures, "tests/ui/b.rs");
    assert_eq!(a.kind, CompatFixtureKind::Pass);
    assert_eq!(b.kind, CompatFixtureKind::CompileFail);
}

/// **`**` glob is NOT supported.** A pattern containing `**`
/// produces a `discovery_unrecognized` entry; the rest of the file's
/// discovery continues.
#[test]
fn double_star_glob_not_supported() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests_dir = crate_root.join("tests");
    std::fs::create_dir_all(tests_dir.join("ui")).unwrap();

    let source = "\
#[test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/**/*.rs\");\n\
}\n";
    std::fs::write(tests_dir.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "`**` patterns must not produce fixtures; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry from `**`; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("**"),
        "detail must mention the `**` metacharacter; got `{}`",
        entry.detail
    );
}

/// **`?` glob metacharacter** — inside a glob (a literal with `*`),
/// matches exactly one character.
#[test]
fn glob_question_mark_matches_one_character() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let ui = crate_root.join("tests").join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("fix_a.rs"), "fn main() {}\n").unwrap();
    std::fs::write(ui.join("fix_b.rs"), "fn main() {}\n").unwrap();
    std::fs::write(ui.join("fix_ab.rs"), "fn main() {}\n").unwrap(); // must NOT match `fix_?.rs`

    let source = "\
#[test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/*fix_?.rs\");\n\
}\n";
    std::fs::write(crate_root.join("tests").join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/fix_a.rs", "tests/ui/fix_b.rs"]
    );
}

/// **`[...]` glob sets** — inside a glob, a set matches one character
/// from it: listed characters, ranges, or (with `!`) anything else, as
/// the `glob` crate trybuild uses reads them.
#[test]
fn glob_character_sets_match_as_trybuild_matches() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let ui = crate_root.join("tests").join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    for name in ["fixa.rs", "fixb.rs", "fixc.rs", "fixd.rs", "fix-.rs"] {
        std::fs::write(ui.join(name), "fn main() {}\n").unwrap();
    }
    let source = "\
#[test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/*fix[abc].rs\");\n\
    let u = trybuild::TestCases::new();\n\
    u.pass(\"tests/ui/*fix[!a-c].rs\");\n\
}\n";
    std::fs::write(crate_root.join("tests").join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    let kinds: Vec<(&str, CompatFixtureKind)> = out
        .fixtures
        .iter()
        .map(|f| (f.relative_path.as_str(), f.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("tests/ui/fix-.rs", CompatFixtureKind::Pass),
            ("tests/ui/fixa.rs", CompatFixtureKind::CompileFail),
            ("tests/ui/fixb.rs", CompatFixtureKind::CompileFail),
            ("tests/ui/fixc.rs", CompatFixtureKind::CompileFail),
            ("tests/ui/fixd.rs", CompatFixtureKind::Pass),
        ]
    );
    assert!(out.fixtures.iter().all(|f| f.unsupported.is_none()));
}

/// **Non-literal argument produces a `discovery_unrecognized` entry.**
/// `t.compile_fail(some_var)` — the argument is not a string literal,
/// so the visitor surfaces an unrecognized entry naming the file/line.
#[test]
fn non_literal_argument_surfaces_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    std::fs::create_dir_all(crate_root.join("tests")).unwrap();
    let source = "\
#[test]\n\
fn ui() {\n\
    let p = format!(\"tests/ui/{}.rs\", \"foo\");\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(&p);\n\
}\n";
    std::fs::write(crate_root.join("tests").join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(out.fixtures.is_empty(), "{:?}", out.fixtures);
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry for the non-literal arg; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("non-literal"),
        "detail must mention non-literal; got `{}`",
        entry.detail
    );
}

/// **Verbatim debug-equality on the corpus.** Two runs against the
/// pre-committed corpus produce byte-identical `Debug` output. A
/// regression that changes any sort order or non-essential field
/// rendering would surface here.
#[test]
fn determinism_across_corpus_scenarios() {
    for scenario in [
        "direct_literal",
        "direct_glob",
        "test_wrapped",
        "multi_file",
        "subdir_ignored",
    ] {
        let crate_root = corpus(scenario);
        let first = discover(&crate_root, &[]).expect("first run");
        let second = discover(&crate_root, &[]).expect("second run");
        assert_eq!(
            format!("{first:?}"),
            format!("{second:?}"),
            "scenario `{scenario}`: two clean-state runs must produce identical Debug output"
        );
    }
}

/// **Pattern 1 (`.pass(...)`) — kind classification.** The pattern
/// must distinguish `pass` from `compile_fail` correctly.
#[test]
fn pattern_1_pass_kind_correctly_classified() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("ok.rs"), "fn main() {}\n").unwrap();
    let source = "\
#[test]\n\
fn ui() {\n\
    trybuild::TestCases::new().pass(\"tests/ui/ok.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(out.fixtures.len(), 1, "{:?}", out.fixtures);
    assert_eq!(out.fixtures[0].kind, CompatFixtureKind::Pass);
}

/// **Local bindings inside `impl` methods are recognized AND scoped.**
/// The visitor must descend into `impl Foo { fn t() { ... } }` bodies
/// (otherwise pattern 3 inside an impl method would be invisible) AND
/// must save/restore `local_bindings` across the impl method boundary
/// so a `let t = TestCases::new()` inside the method does not leak
/// into the enclosing scope or vice-versa.
///
/// The corpus exercises a `Foo` struct with a `#[test]` impl method
/// containing the pattern-3 shape; the fixture must be recognized.
#[test]
fn impl_method_local_bindings_are_scoped_and_recognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
struct Harness;\n\
\n\
impl Harness {\n\
    #[test]\n\
    fn ui() {\n\
        let t = trybuild::TestCases::new();\n\
        t.pass(\"tests/ui/foo.rs\");\n\
    }\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from the impl-method pattern-3 shape; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    let f = &out.fixtures[0];
    assert_eq!(f.kind, CompatFixtureKind::Pass);
    assert!(f.relative_path.ends_with("tests/ui/foo.rs"));
    assert_eq!(
        f.call_site.enclosing_test_fn.as_deref(),
        Some("ui"),
        "the call lived inside the impl method `#[test] fn ui()`"
    );
}

/// **`impl` method bindings do not leak into sibling impl methods.**
/// A `let t = TestCases::new()` in one impl method must not be in
/// scope for `t.compile_fail(...)` in a sibling method (the second
/// method binds `t` to a different value — a plain integer here —
/// and the visitor must not attribute the call to a trybuild
/// fixture). Mirrors `cross_function_binding_does_not_leak` for the
/// impl-method scope.
#[test]
fn impl_method_bindings_do_not_leak_across_methods() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("first.rs"), "fn main() {}\n").unwrap();

    let source = "\
struct Harness;\n\
\n\
impl Harness {\n\
    #[test]\n\
    fn first() {\n\
        let t = trybuild::TestCases::new();\n\
        t.compile_fail(\"tests/ui/first.rs\");\n\
    }\n\
\n\
    #[test]\n\
    fn second() {\n\
        // Different `t` — must NOT inherit the trybuild binding\n\
        // from `first()`.\n\
        let t = 42;\n\
        let _ = t;\n\
    }\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from `first`; the `second`'s `let t = 42` must not match. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(out.fixtures[0].relative_path.ends_with("tests/ui/first.rs"));
}

/// **Cross-function bindings do NOT leak.** A `let t = TestCases::new();`
/// in one `#[test]` function must NOT be in scope for a subsequent
/// `t.compile_fail(...)` in a different function body.
#[test]
fn cross_function_binding_does_not_leak() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
#[test]\n\
fn first() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n\
\n\
#[test]\n\
fn second() {\n\
    // `t` here is NOT the trybuild binding from `first`; it is a\n\
    // separate (non-TestCases) value. The visitor must NOT match it.\n\
    let t = 42;\n\
    let _ = t;\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from `first`; the `second`'s `let t = 42` must not match. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
}

/// **`use trybuild::TestCases;` (no rename)
/// IS recognized at the call site.** The most common trybuild import
/// idiom — a plain `use trybuild::TestCases;` followed by
/// `TestCases::new()` — must be recognized. The walker handles
/// `UseTree::Name` when the prefix is exactly `["trybuild"]`; the local name (always
/// `TestCases` in the canonical form) is then recorded into a per-file
/// `imported_testcases` set and `is_testcases_constructor_path`
/// accepts the 2-segment `TestCases::new` form.
///
/// Strict prefix match: a `use somelib::TestCases;` (different
/// upstream crate) is NOT recognized — the visitor cannot prove the
/// re-export points at trybuild's `TestCases`.
#[test]
fn use_testcases_without_rename_is_recognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
use trybuild::TestCases;\n\
#[test]\n\
fn ui() {\n\
    let t = TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert_eq!(
        out.fixtures.len(),
        1,
        "the canonical `use trybuild::TestCases;` import must produce exactly one fixture; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(out.fixtures[0].kind, CompatFixtureKind::CompileFail);
    assert!(
        out.fixtures[0].relative_path.ends_with("tests/ui/foo.rs"),
        "relative_path must point at the literal arg; got {}",
        out.fixtures[0].relative_path
    );
    assert!(
        out.unrecognized.is_empty(),
        "a recognized no-rename import must not produce any unrecognized entries; got {:?}",
        out.unrecognized
    );
}

/// **Strict prefix: `use somelib::TestCases;` is NOT recognized as
/// trybuild.** The no-rename auto-recognition demands a prefix of
/// exactly `["trybuild"]`; a third-party `TestCases` re-export must
/// not silently impersonate the canonical type. The call site
/// `TestCases::new()` resolves to neither a registered alias nor a
/// canonical import, so the visitor produces no fixtures and emits
/// nothing (the path doesn't match any of the recognized shapes; it's
/// silently dropped, which is the correct behavior for code that
/// targets a non-trybuild library).
#[test]
fn use_testcases_from_non_trybuild_prefix_is_not_recognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
use somelib::TestCases;\n\
#[test]\n\
fn ui() {\n\
    let t = TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "a non-trybuild `use ::TestCases;` must NOT be recognized; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
}

/// **A `let` shadow of a trybuild binding
/// invalidates the binding.** Inside one `#[test]` body, an early
/// `let t = TestCases::new();` records `t` as a trybuild receiver; a
/// subsequent `let t = some_other_function();` REBINDS `t` to a
/// non-receiver. After the shadow, `t.compile_fail(...)` must NOT be
/// treated as a trybuild call — the binding tracker must remove the
/// stale entry on every non-TestCases `let` against the same ident.
///
/// If the visitor only inserts into `local_bindings` and never removes
/// stale entries, the shadow above leaves the original `t` entry in
/// place. `t.compile_fail("path")` after the shadow would be silently
/// surfaced as a fixture even though it points at a different runtime
/// value.
#[test]
fn let_shadow_invalidates_trybuild_binding() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    // Inside one `#[test]` body: the first `t` is a real trybuild
    // receiver; the second `let t = ...;` rebinds `t` to a String,
    // after which `t.compile_fail("path")` is NOT a trybuild call.
    // Note: we deliberately do not call `.compile_fail` on the FIRST
    // binding either — the test isolates the SHADOW semantics by
    // asserting zero fixtures, not "exactly one for the first
    // binding and zero for the shadow". The shadow's terminal call
    // is the only `.compile_fail(...)` in the body.
    let source = "\
fn make_string() -> String { String::from(\"unused\") }\n\
\n\
#[test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    let _ = &t;\n\
    let t = make_string();\n\
    let _ = t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "the shadowed `t` is NOT a trybuild receiver; expected zero fixtures, got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
}

/// **`type Foo = trybuild::TestCases;` emits
/// `discovery_unrecognized`.** Type aliases of `trybuild::TestCases`
/// must not go silent: an adopter writing the alias plus `Foo::new()`
/// should get a diagnostic instead of zero fixtures with no context.
/// The visitor flags any `type <ident> = <Path>;` where the trailing
/// path segment is `TestCases`. The visitor does NOT auto-recognize
/// the alias (the spec scope is conservative); the emission directs the
/// operator at `--compat-trybuild-macro` or the canonical-form rewrite.
#[test]
fn type_alias_of_testcases_emits_discovery_unrecognized() {
    let crate_root = corpus("type_alias_unrecognized");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "type alias is NOT auto-recognized; expected zero fixtures, got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry expected for the type alias; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("type alias"),
        "detail must mention the type alias scenario; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("Foo"),
        "detail must name the alias ident; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the corpus tests/trybuild.rs; got {}",
        entry.file.display()
    );
}

/// **`use trybuild::TestCases;` inside an
/// inline `mod a { ... }` does NOT leak into sibling `mod b { ... }`.**
/// `imported_testcases` and `aliased_testcases` must be scoped around
/// inline modules. A `use trybuild::TestCases;` inside one module must
/// not populate the set for the rest of the file, because a
/// `TestCases::new()` inside a sibling module is not in scope there.
/// Leaking it would surface a phantom fixture from the sibling module's
/// call.
///
/// The visitor mirrors the save/restore pattern used by `visit_item_fn`
/// for `local_bindings`: `imported_testcases` and `aliased_testcases`
/// are taken into local variables on entry, the inline module is walked
/// with cleared sets, and the saved sets are restored on exit. File-
/// level `use` statements (those outside any `mod` block) continue to
/// work because they execute on the file's outer scope before any
/// `visit_item_mod` runs.
#[test]
fn imported_testcases_does_not_leak_across_modules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();
    std::fs::write(tests.join("ui").join("bar.rs"), "fn main() {}\n").unwrap();

    // `mod a` uses `trybuild::TestCases`; its `ui_inside_a` should be
    // recognized. `mod b` does NOT import `TestCases`; its
    // `ui_inside_b` call (which also writes `TestCases::new()`) must
    // NOT be recognized. Previously the file-scope set leaked from
    // `mod a` into `mod b`, falsely recognizing the sibling call.
    let source = "\
mod a {\n\
    use trybuild::TestCases;\n\
    #[test]\n\
    fn ui_inside_a() {\n\
        let t = TestCases::new();\n\
        t.compile_fail(\"tests/ui/foo.rs\");\n\
    }\n\
}\n\
mod b {\n\
    // `TestCases` is NOT in scope here — the leak fix must keep the\n\
    // call below unrecognized.\n\
    #[test]\n\
    fn ui_inside_b() {\n\
        let t = TestCases::new();\n\
        t.compile_fail(\"tests/ui/bar.rs\");\n\
    }\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    // Only `mod a`'s recognized call must surface as a fixture.
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from `mod a`'s `ui_inside_a`; the sibling \
         `mod b` import-leak case must NOT surface a phantom fixture. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.fixtures[0].relative_path.ends_with("tests/ui/foo.rs"),
        "the recognized fixture must be `mod a`'s foo.rs; got {}",
        out.fixtures[0].relative_path
    );
    assert_eq!(
        out.fixtures[0].call_site.enclosing_test_fn.as_deref(),
        Some("ui_inside_a"),
    );
}

/// **`use trybuild::TestCases as Foo;` inside a `mod a` does NOT leak
/// the alias into `mod b`.** The companion to
/// `imported_testcases_does_not_leak_across_modules` — `aliased_testcases`
/// is also scoped to the inline module. A
/// `use trybuild::TestCases as Foo;` in `mod a` must not populate the
/// file-scope `aliased_testcases`, because a
/// `Foo::new(); t.compile_fail(...)` chain in `mod b` would emit a
/// spurious `discovery_unrecognized` entry (since `Foo` is not actually
/// in scope in `mod b`).
///
/// The test asserts: zero fixtures (no rename is registered via flag),
/// and zero unrecognized entries for the sibling module's
/// `Foo::new()` chain — `mod b`'s `Foo` is just an unknown identifier
/// from the visitor's POV, not an aliased TestCases receiver.
#[test]
fn aliased_testcases_does_not_leak_across_modules() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
mod a {\n\
    use trybuild::TestCases as Foo;\n\
    #[test]\n\
    fn ui_inside_a() {\n\
        let t = Foo::new();\n\
        t.compile_fail(\"tests/ui/foo.rs\");\n\
    }\n\
}\n\
mod b {\n\
    // `Foo` is NOT in scope here; a Foo::new() chain must NOT be\n\
    // classified as an aliased-TestCases receiver. The visitor\n\
    // would have falsely emitted an unrecognized entry for this\n\
    // sibling call before the per-module scoping fix.\n\
    #[test]\n\
    fn ui_inside_b() {\n\
        let t = Foo::new();\n\
        t.compile_fail(\"tests/ui/bar.rs\");\n\
    }\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    // `mod a` produces exactly one unrecognized entry because the alias
    // is not registered via flag. `mod b`'s sibling call must NOT add a
    // second one — if the alias set leaked, the sibling would also emit
    // `unrecognized`.
    assert!(
        out.fixtures.is_empty(),
        "no aliases are registered; expected zero fixtures. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry from `mod a`'s aliased call. \
         A second entry from `mod b` would indicate the alias set leaked. got {:?}",
        out.unrecognized
    );
    // The surviving entry must reside inside `mod a` (the call site is
    // in tests/trybuild.rs; line resides in the `mod a` body). The
    // crucial assertion is the COUNT — a leak would double the count.
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("alias"),
        "the entry should reference the alias scenario; got `{}`",
        entry.detail
    );
}

/// **`#[cfg(...)]`-gated `#[test]` functions
/// emit `discovery_unrecognized` and do NOT contribute fixtures.** A
/// `#[cfg(feature = "foo")] #[test] fn ui() { ... trybuild call ... }`
/// is unevaluable at AST time — the cfg's truth value depends on
/// `--features` at `cargo build` time. The visitor previously descended
/// into the body and surfaced the trybuild call as an active fixture,
/// producing a phantom entry whenever the feature was disabled.
///
/// Any function carrying `#[cfg]` or `#[cfg_attr]` is recorded as
/// `discovery_unrecognized` (detail names the function and mentions
/// `cfg`) and its body is NOT descended. Adjacent un-gated functions
/// remain unaffected — the corpus fixture below has both
/// `#[cfg(feature = "foo")] fn ui` (gated) and `#[test] fn ui_always`
/// (un-gated); the test asserts exactly one fixture (from `ui_always`)
/// and exactly one unrecognized entry (from `ui`).
#[test]
fn cfg_gated_function_emits_discovery_unrecognized() {
    let crate_root = corpus("cfg_gated_fn_unrecognized");
    let out = discover(&crate_root, &[]).expect("discover succeeds");

    // Only `ui_always`'s `bar.rs` fixture must surface — the cfg-gated
    // `ui` function's body must NOT contribute.
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from the un-gated `ui_always`; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.fixtures[0].relative_path.ends_with("tests/ui/bar.rs"),
        "the surviving fixture must be `ui_always`'s `bar.rs`; got {}",
        out.fixtures[0].relative_path
    );
    assert_eq!(
        out.fixtures[0].call_site.enclosing_test_fn.as_deref(),
        Some("ui_always"),
        "the un-gated call must report its enclosing `#[test] fn ui_always`",
    );

    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry from the cfg-gated `ui`; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("cfg"),
        "detail must mention `cfg`; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("ui"),
        "detail must name the cfg-gated function `ui`; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the corpus tests/trybuild.rs; got {}",
        entry.file.display()
    );
    assert!(
        entry.line > 0,
        "line must be 1-indexed and non-zero; got {}",
        entry.line
    );
}

/// **`#[cfg_attr(...)]` on a function also emits `discovery_unrecognized`.**
/// The cfg-gating check is on both `#[cfg(...)]` and `#[cfg_attr(...)]` —
/// the latter can conditionally apply a `#[test]` attribute, so a
/// trybuild call inside the body is just as unevaluable. The detail
/// must distinguish `cfg_attr` from `cfg` so the operator can map back
/// to the source.
#[test]
fn cfg_attr_gated_function_emits_discovery_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    // `#[cfg_attr(feature = "X", test)]` conditionally applies `#[test]`.
    // The cfg's truth value is unevaluable, so the whole function must
    // be unrecognized.
    let source = "\
#[cfg_attr(feature = \"foo\", test)]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(
        out.fixtures.is_empty(),
        "the cfg_attr-gated body must NOT contribute fixtures; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry for the cfg_attr-gated function; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("cfg_attr"),
        "detail must mention `cfg_attr` specifically; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("ui"),
        "detail must name the gated function `ui`; got `{}`",
        entry.detail
    );
}

/// **File-level `#![cfg(...)]` inner
/// attribute gates the entire file.** A `tests/trybuild.rs` whose
/// first non-comment line is `#![cfg(unix)]` is excluded from the build
/// on non-Unix platforms — every item inside is invisible to the
/// compiler. The visitor must NOT descend into a file gated this way;
/// doing so would surface phantom fixtures on the disabled cfg arm.
///
/// In `discover()`, after parsing the `syn::File`, check `ast.attrs`
/// for `#[cfg]` / `#[cfg_attr]` (inner attributes parse into
/// `File.attrs` via `Attribute::parse_inner`). If gated, emit one
/// `discovery_unrecognized` entry for the file and skip the visitor
/// walk entirely.
///
/// The test asserts: zero fixtures (the entire file is skipped) and
/// exactly one unrecognized entry whose detail mentions "file" and
/// "cfg".
#[test]
fn file_level_inner_cfg_attribute_emits_discovery_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    // `#![cfg(unix)]` is an INNER attribute — it gates the entire
    // file. The `#[test] fn ui() { ... }` inside would normally
    // contribute a fixture, but the inner-attr cfg makes the whole
    // file unevaluable at AST time.
    let source = "\
#![cfg(unix)]\n\
#[test]\n\
fn ui() {\n\
    let t = trybuild::TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    assert!(
        out.fixtures.is_empty(),
        "no fixtures — the file-level cfg gate skips the visitor walk; \
         got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry for the cfg-gated file; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("file"),
        "detail must mention `file`; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("cfg"),
        "detail must mention `cfg`; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at the gated tests/trybuild.rs; got {}",
        entry.file.display()
    );
    assert!(
        entry.line > 0,
        "line must be 1-indexed and non-zero; got {}",
        entry.line
    );
}

/// **`#[cfg(...)]`-gated `use` declarations are
/// skipped.** A `#[cfg(feature = "x")] use trybuild::TestCases;` is
/// NOT in scope at adopter build time when the feature is disabled.
/// Populating `imported_testcases` from a cfg-gated use would falsely
/// recognize a downstream `TestCases::new()` call as a fixture even
/// when the corresponding `use` is gated out.
///
/// Skip processing cfg-gated `use` items entirely. The downstream
/// `TestCases::new()` call, lacking the no-cfg path entry, matches no
/// known shape (not in `imported_testcases`, not canonical 3-segment,
/// not in `aliased_testcases`) and is silently dropped — the safe
/// under-discovery outcome.
///
/// The test exercises exactly that shape: a cfg-gated
/// `use trybuild::TestCases;` followed by a `#[test]` function that
/// calls `TestCases::new().compile_fail(...)`. Asserts zero fixtures
/// (the call must not match) and zero unrecognized (the cfg-gated `use`
/// is silently skipped, not flagged).
#[test]
fn cfg_gated_use_is_skipped() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    let source = "\
#[cfg(feature = \"x\")]\n\
use trybuild::TestCases;\n\
#[test]\n\
fn ui() {\n\
    let t = TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    assert!(
        out.fixtures.is_empty(),
        "no fixtures — the cfg-gated `use` must NOT populate \
         `imported_testcases`, so `TestCases::new()` is an unknown \
         shape that drops silently. got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.unrecognized.is_empty(),
        "no unrecognized entries — the cfg-gated `use` is silently \
         skipped (not flagged), and the downstream call is an unknown \
         shape that drops silently. got {:?}",
        out.unrecognized
    );
}

/// **`#[cfg(...)]`-gated `type Foo = TestCases;`
/// aliases are skipped.** A cfg-gated type alias is NOT materially
/// present when the cfg is disabled at adopter build time. Emitting
/// `discovery_unrecognized` for an item that does not exist in the
/// compiled crate is noise — the operator cannot act on it.
///
/// Skip processing cfg-gated `type` items entirely. The existing
/// un-gated `type Foo = TestCases;` warning continues to fire; this is
/// a cfg-conditional skip, not a behavior change for un-gated aliases.
#[test]
fn cfg_gated_type_alias_is_skipped() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(&tests).unwrap();

    let source = "\
#[cfg(feature = \"x\")]\n\
type Foo = trybuild::TestCases;\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    assert!(
        out.fixtures.is_empty(),
        "no fixtures expected; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.unrecognized.is_empty(),
        "no unrecognized entries — the cfg-gated type alias is silently \
         skipped because the item does not exist at adopter build time. \
         got {:?}",
        out.unrecognized
    );
}

/// **`use trybuild::TestCases;` inside a
/// function body does NOT leak to sibling functions.** In Rust, `use`
/// declarations inside a function body are LOCAL to that function — they
/// do NOT leak to sibling functions. The visitor must therefore scope
/// `imported_testcases` per-function, mirroring what `visit_item_mod`
/// already does for inline modules.
///
/// `visit_item_fn` must save/restore `imported_testcases` and
/// `aliased_testcases` as well as local receiver bindings. Otherwise
/// `fn a() { use trybuild::TestCases; ... }` would populate the
/// file-scope set, and a sibling
/// `fn b() { let t = TestCases::new(); ... }` (where `TestCases` is
/// NOT actually in scope) would silently surface as a phantom fixture.
///
/// The test exercises exactly that shape: `fn a` imports `TestCases`
/// inside its body; `fn b` (the `#[test]` function) constructs a
/// `TestCases::new()` chain with NO import in scope. The fix requires
/// `b`'s call to NOT be recognized as a fixture. `a` is intentionally
/// NOT a `#[test]` (it just exercises the body-scope `use`); the
/// visitor still enters its body, so the leak case is fully reachable.
#[test]
fn imported_testcases_does_not_leak_across_function_bodies() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();

    // `fn a` has a body-scoped `use trybuild::TestCases;`. The visitor
    // enters its body and must NOT leak the import into the file-scope
    // `imported_testcases` set. `fn b` (the `#[test]`) constructs a
    // `TestCases::new()` chain with NO import in scope at the file or
    // function level — the `TestCases::new()` call must therefore NOT
    // be recognized as a fixture (the call is a 2-segment `TestCases::new`
    // path that does not match the canonical 3-segment shape and is
    // not in `imported_testcases`).
    let source = "\
fn a() {\n\
    use trybuild::TestCases;\n\
    let _t = TestCases::new();\n\
}\n\
#[test]\n\
fn b() {\n\
    let t = TestCases::new();\n\
    t.compile_fail(\"tests/ui/foo.rs\");\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    // `fn b`'s `TestCases::new()` chain must NOT be recognized —
    // `TestCases` is not imported at the file level
    // and `fn a`'s body-scoped `use` must not leak. The chain is a
    // 2-segment local-name path that is not in `imported_testcases`,
    // not in `aliased_testcases`, and not the canonical 3-segment
    // form, so it is silently dropped (consistent with the visitor's
    // false-negative-over-false-positive policy on unknown shapes).
    assert!(
        out.fixtures.is_empty(),
        "no fixtures — `fn b`'s call must NOT match because `TestCases` \
         is not actually in scope there (the `use` inside `fn a` does not \
         leak). got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    // No unrecognized entries either — the call is an unknown shape
    // that gets silently dropped, not flagged. This matches the
    // existing alias-flag and 2-segment-path policies.
    assert!(
        out.unrecognized.is_empty(),
        "no unrecognized entries expected for unknown call shapes; got {:?}",
        out.unrecognized
    );
}

/// **`#[cfg(...)]`-gated inline modules emit
/// `discovery_unrecognized` and do NOT contribute fixtures.** A
/// `#[cfg(feature = "x")] mod gated { ... trybuild call ... }` is
/// unevaluable at AST time — the cfg's truth value depends on
/// `--features` at `cargo build` time. The visitor previously descended
/// into the body and surfaced the trybuild call as an active fixture,
/// producing a phantom entry whenever the feature was disabled.
///
/// Any inline module carrying `#[cfg]` or `#[cfg_attr]` is recorded as
/// `discovery_unrecognized` (detail names the module and mentions
/// `cfg`) and its body is NOT descended, mirroring the function and
/// impl-method handling.
///
/// The test pairs a `#[cfg(feature = "x")] mod gated { ... }` with a
/// sibling un-gated module so the assertion validates both halves of
/// the contract: zero fixtures from `gated`, one fixture from the
/// sibling. Adjacent un-gated modules remain unaffected — the fix is
/// per-module.
#[test]
fn cfg_gated_module_emits_discovery_unrecognized() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let crate_root = tmp.path().to_path_buf();
    let tests = crate_root.join("tests");
    std::fs::create_dir_all(tests.join("ui")).unwrap();
    std::fs::write(tests.join("ui").join("foo.rs"), "fn main() {}\n").unwrap();
    std::fs::write(tests.join("ui").join("bar.rs"), "fn main() {}\n").unwrap();

    // `gated` is `#[cfg(feature = "x")]`; its `ui` test must NOT
    // contribute a fixture (the feature may be disabled at build time).
    // `always` is un-gated; its `ui_always` test must contribute one
    // fixture as usual.
    let source = "\
#[cfg(feature = \"x\")]\n\
mod gated {\n\
    #[test]\n\
    fn ui() {\n\
        let t = trybuild::TestCases::new();\n\
        t.compile_fail(\"tests/ui/foo.rs\");\n\
    }\n\
}\n\
mod always {\n\
    #[test]\n\
    fn ui_always() {\n\
        let t = trybuild::TestCases::new();\n\
        t.compile_fail(\"tests/ui/bar.rs\");\n\
    }\n\
}\n";
    std::fs::write(tests.join("trybuild.rs"), source).unwrap();

    let out = discover(&crate_root, &[]).expect("discover succeeds");

    // Only the un-gated `always::ui_always` fixture must surface.
    assert_eq!(
        out.fixtures.len(),
        1,
        "exactly one fixture from the un-gated `always` module; got {:?}",
        out.fixtures
            .iter()
            .map(|f| f.relative_path.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        out.fixtures[0].relative_path.ends_with("tests/ui/bar.rs"),
        "the surviving fixture must be `always::ui_always`'s `bar.rs`; got {}",
        out.fixtures[0].relative_path
    );
    assert_eq!(
        out.fixtures[0].call_site.enclosing_test_fn.as_deref(),
        Some("ui_always"),
        "the un-gated call must report its enclosing `#[test] fn ui_always`",
    );

    assert_eq!(
        out.unrecognized.len(),
        1,
        "exactly one unrecognized entry from the cfg-gated `gated` module; got {:?}",
        out.unrecognized
    );
    let entry = &out.unrecognized[0];
    assert!(
        entry.detail.contains("module"),
        "detail must mention `module`; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("gated"),
        "detail must name the cfg-gated module `gated`; got `{}`",
        entry.detail
    );
    assert!(
        entry.detail.contains("cfg"),
        "detail must mention `cfg`; got `{}`",
        entry.detail
    );
    assert!(
        entry.file.ends_with("tests/trybuild.rs"),
        "file must point at tests/trybuild.rs; got {}",
        entry.file.display()
    );
    assert!(
        entry.line > 0,
        "line must be 1-indexed and non-zero; got {}",
        entry.line
    );
}

/// **Smoke check on the corpus root.** All scenarios point at
/// `tests/compat/discovery_corpus/<name>/`; verify each exists so a
/// missing checked-in fixture fails fast with a clear message.
#[test]
fn corpus_scenarios_exist_on_disk() {
    for scenario in [
        "direct_literal",
        "direct_glob",
        "test_wrapped",
        "multi_file",
        "empty_tests",
        "alias_use_not_recognized",
        "macro_wrapper_unrecognized",
        "macro_rules_definition",
        "parse_error",
        "subdir_ignored",
        "type_alias_unrecognized",
        "cfg_gated_fn_unrecognized",
        "registrations_in_order",
    ] {
        let path: &Path = &corpus(scenario);
        assert!(
            path.is_dir(),
            "missing corpus scenario `{scenario}` at {}",
            path.display()
        );
    }
}

// ---------------------------------------------------------------------
// trybuild's own resolution: paths, globs, registrations, and identity
// ---------------------------------------------------------------------

/// The report names of `fixtures`, in order.
fn relative_paths(fixtures: &[CompatDiscoveredFixture]) -> Vec<&str> {
    fixtures.iter().map(|f| f.relative_path.as_str()).collect()
}

/// A crate in a fresh temporary directory holding `files` (path, contents)
/// and `tests/trybuild.rs` with `body` inside `#[test] fn ui() { ... }`.
fn crate_with(files: &[(&str, &str)], body: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (path, contents) in files {
        let path = tmp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    std::fs::create_dir_all(tmp.path().join("tests")).unwrap();
    std::fs::write(
        tmp.path().join("tests/trybuild.rs"),
        format!("#[test]\nfn ui() {{\n{body}\n}}\n"),
    )
    .unwrap();
    tmp
}

/// The fixture named `name`, which must be listed once.
fn fixture<'a>(out: &'a lihaaf::CompatDiscoveryOutput, name: &str) -> &'a CompatDiscoveredFixture {
    let found: Vec<_> = out
        .fixtures
        .iter()
        .filter(|f| f.relative_path == name)
        .collect();
    assert_eq!(found.len(), 1, "{name} once in {:?}", out.fixtures);
    found[0]
}

/// A literal without `*` names one file, as trybuild treats it, even
/// when it contains `?` or `[`: discovery used to expand it as a glob and
/// substitute other files.
#[test]
fn a_literal_without_a_star_names_one_file() {
    let tmp = crate_with(
        &[
            ("tests/ui/fix_?.rs", "fn main() {}\n"),
            ("tests/ui/fix_a.rs", "fn main() {}\n"),
            ("tests/ui/fix[1].rs", "fn main() {}\n"),
            ("tests/ui/fix1.rs", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/fix_?.rs\");\n\
         t.pass(\"tests/ui/fix[1].rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/fix[1].rs", "tests/ui/fix_?.rs"]
    );
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);
}

/// trybuild resolves a registered path against the package root alone:
/// discovery used to fall back to the test file's directory, naming a
/// file trybuild never runs (trybuild reports the registration as
/// failing).
#[test]
fn registered_paths_resolve_against_the_package_root_only() {
    let tmp = crate_with(
        &[("tests/ui/foo.rs", "fn main() {}\n")],
        "let t = trybuild::TestCases::new();\n\
         t.compile_fail(\"ui/foo.rs\");\n\
         t.compile_fail(\"ui/*.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert!(out.fixtures.is_empty(), "{:?}", out.fixtures);
    let details: Vec<&str> = out.unrecognized.iter().map(|u| u.detail.as_str()).collect();
    assert_eq!(details.len(), 2, "{details:?}");
    assert!(
        details
            .iter()
            .any(|d| d.contains("`ui/foo.rs` names no file"))
    );
    assert!(
        details
            .iter()
            .any(|d| d.contains("glob `ui/*.rs` matches no file"))
    );
}

/// trybuild's glob matches a leading `.`; discovery used to skip such
/// files, silently dropping a fixture trybuild runs.
#[test]
fn globs_match_hidden_files_as_trybuild_does() {
    let tmp = crate_with(
        &[
            ("tests/ui/.hidden.rs", "fn main() {}\n"),
            ("tests/ui/plain.rs", "fn main() {}\n"),
        ],
        "trybuild::TestCases::new().pass(\"tests/ui/*.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/.hidden.rs", "tests/ui/plain.rs"]
    );
}

/// Two fixtures with one file name in different directories are two
/// fixtures, each named by its own path.
#[test]
fn fixtures_with_one_name_in_two_directories_stay_apart() {
    let tmp = crate_with(
        &[
            ("tests/a/check.rs", "// first\n"),
            ("tests/b/check.rs", "// second\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/a/check.rs\");\n\
         t.pass(\"tests/b/check.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/a/check.rs", "tests/b/check.rs"]
    );
    for fixture in &out.fixtures {
        assert_eq!(fixture.unsupported, None);
        assert_eq!(
            std::fs::read_to_string(&fixture.fixture_path).unwrap(),
            if fixture.relative_path.contains("/a/") {
                "// first\n"
            } else {
                "// second\n"
            }
        );
    }
}

/// Overlapping globs on one `TestCases` value run each file once, as
/// trybuild runs it: discovery used to list the file once per glob.
#[test]
fn overlapping_globs_on_one_value_name_each_file_once() {
    let tmp = crate_with(
        &[
            ("tests/ui/a.rs", "fn main() {}\n"),
            ("tests/ui/b.rs", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.compile_fail(\"tests/ui/*.rs\");\n\
         t.compile_fail(\"tests/ui/a*.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/a.rs", "tests/ui/b.rs"]
    );
    let a = fixture(&out, "tests/ui/a.rs");
    assert_eq!(a.unsupported, None);
    assert_eq!(a.registrations.len(), 2, "both globs named it");
    assert_eq!(a.trybuild_paths, ["tests/ui/a.rs"]);
}

/// **Registrations in order, over the checked-in corpus.** Two files
/// named `check.rs` are two fixtures, named by their directories; a
/// literal after the glob that matched one changes its kind; a binding
/// shadowed in an inner scope leaves the runner usable after it;
/// overlapping globs name a file once; and the relative `mod` input of a
/// fixture is no fixture. Discovery used to resolve each registration on
/// its own: `tests/ui/a/check.rs` ran under both kinds.
#[test]
fn registrations_apply_in_order_over_the_corpus() {
    let crate_root = corpus("registrations_in_order");
    let out = discover(&crate_root, &[]).expect("discover succeeds");
    assert!(out.unrecognized.is_empty(), "{:?}", out.unrecognized);
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/a/check.rs", "tests/ui/b/check.rs"]
    );
    let a = &out.fixtures[0];
    assert_eq!(a.kind, CompatFixtureKind::Pass);
    assert_eq!(a.unsupported, None);
    assert_eq!(a.registrations.len(), 2, "the glob and the literal");
    assert_eq!(a.trybuild_paths, ["tests/ui/a/check.rs"]);
    let b = &out.fixtures[1];
    assert_eq!(b.kind, CompatFixtureKind::CompileFail);
    assert_eq!(b.unsupported, None);
    assert_eq!(b.registrations.len(), 2, "both globs");
    assert_eq!(b.trybuild_paths, ["tests/ui/b/check.rs"]);
    assert_eq!(
        a.fixture_path,
        crate_root
            .join("tests/ui/a/check.rs")
            .canonicalize()
            .unwrap()
    );
}

/// A path a glob produced takes the kind of a later registration on the
/// same value — trybuild's idiom for one compile_fail file among passes.
/// Discovery used to list the file twice, once per kind.
#[test]
fn a_later_registration_changes_the_kind_of_a_glob_match() {
    let tmp = crate_with(
        &[
            ("tests/ui/good.rs", "fn main() {}\n"),
            ("tests/ui/bad.rs", "fn main() { x }\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/*.rs\");\n\
         t.compile_fail(\"tests/ui/bad.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/bad.rs", "tests/ui/good.rs"]
    );
    assert_eq!(
        fixture(&out, "tests/ui/bad.rs").kind,
        CompatFixtureKind::CompileFail
    );
    assert_eq!(
        fixture(&out, "tests/ui/good.rs").kind,
        CompatFixtureKind::Pass
    );
    assert!(out.fixtures.iter().all(|f| f.unsupported.is_none()));
}

/// A file trybuild runs twice — a literal registered again, a literal
/// before a glob that also matches it, the same file under two
/// spellings, or one file in two `TestCases` values — is listed once and
/// unsupported, naming every registration: the report has one result
/// per fixture.
#[test]
fn a_fixture_trybuild_runs_twice_is_unsupported() {
    let cases = [
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/a.rs\");\n\
         t.pass(\"tests/ui/a.rs\");",
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/a.rs\");\n\
         t.compile_fail(\"tests/ui/*.rs\");",
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/a.rs\");\n\
         t.pass(\"tests/ui/../ui/a.rs\");",
        "trybuild::TestCases::new().pass(\"tests/ui/a.rs\");\n\
         let u = trybuild::TestCases::new();\n\
         u.pass(\"tests/ui/a.rs\");",
    ];
    for body in cases {
        let tmp = crate_with(&[("tests/ui/a.rs", "fn main() {}\n")], body);
        let out = discover(tmp.path(), &[]).expect("discover succeeds");
        assert_eq!(relative_paths(&out.fixtures), ["tests/ui/a.rs"], "{body}");
        let why = out.fixtures[0].unsupported.as_deref().unwrap_or_default();
        assert!(why.contains("trybuild runs it 2 times"), "{body}: {why}");
        assert_eq!(out.fixtures[0].registrations.len(), 2, "{body}");
    }
}

/// A fixture reached through a symbolic link to its directory, or `..`,
/// is named by where it is: two spellings are one fixture.
#[cfg(unix)]
#[test]
fn a_fixture_is_named_by_its_resolved_directory() {
    let tmp = crate_with(
        &[("tests/ui/a.rs", "fn main() {}\n")],
        "trybuild::TestCases::new().pass(\"tests/linked/a.rs\");",
    );
    std::os::unix::fs::symlink(tmp.path().join("tests/ui"), tmp.path().join("tests/linked"))
        .unwrap();
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(relative_paths(&out.fixtures), ["tests/ui/a.rs"]);
    assert_eq!(out.fixtures[0].unsupported, None);
    assert_eq!(out.fixtures[0].trybuild_paths, ["tests/linked/a.rs"]);
}

/// A fixture that is itself a symbolic link is listed, unsupported:
/// compat compiles a fixture where it lives and keeps its snapshot beside
/// the file itself.
#[cfg(unix)]
#[test]
fn a_symlinked_fixture_is_unsupported() {
    let tmp = crate_with(
        &[("tests/real/x.rs", "fn main() {}\n")],
        "trybuild::TestCases::new().pass(\"tests/ui/*.rs\");",
    );
    std::fs::create_dir_all(tmp.path().join("tests/ui")).unwrap();
    std::os::unix::fs::symlink(
        tmp.path().join("tests/real/x.rs"),
        tmp.path().join("tests/ui/link.rs"),
    )
    .unwrap();
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(relative_paths(&out.fixtures), ["tests/ui/link.rs"]);
    let why = out.fixtures[0].unsupported.as_deref().unwrap_or_default();
    assert!(why.contains("symbolic link"), "{why}");
}

/// What a glob matches that is not a file — a directory — is listed,
/// unsupported, instead of being dropped: trybuild tries to compile it.
#[test]
fn a_directory_a_glob_matches_is_unsupported() {
    let tmp = crate_with(
        &[
            ("tests/ui/a.rs", "fn main() {}\n"),
            ("tests/ui/sub/inner.rs", "fn main() {}\n"),
        ],
        "trybuild::TestCases::new().pass(\"tests/ui/*\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/a.rs", "tests/ui/sub"]
    );
    assert_eq!(fixture(&out, "tests/ui/a.rs").unsupported, None);
    let why = fixture(&out, "tests/ui/sub")
        .unsupported
        .as_deref()
        .unwrap_or_default();
    assert!(why.contains("directory"), "{why}");
}

/// Two fixtures whose snapshot is one file (`a.rs` and `a` both use
/// `a.stderr`) are unsupported, each naming the other.
#[test]
fn fixtures_sharing_a_snapshot_are_unsupported() {
    let tmp = crate_with(
        &[
            ("tests/ui/a.rs", "fn main() {}\n"),
            ("tests/ui/a", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.pass(\"tests/ui/a.rs\");\n\
         t.pass(\"tests/ui/a\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/ui/a", "tests/ui/a.rs"]
    );
    for (name, other) in [
        ("tests/ui/a", "tests/ui/a.rs"),
        ("tests/ui/a.rs", "tests/ui/a"),
    ] {
        let why = fixture(&out, name)
            .unsupported
            .as_deref()
            .unwrap_or_default();
        assert!(
            why.contains("a.stderr") && why.contains(other),
            "{name}: {why}"
        );
    }
}

/// A binding in an inner block shadows only inside it: discovery used to
/// forget the outer `TestCases` after the block (missing `y.rs`) and to
/// let an inner one leak out after its block (adding `z.rs`).
#[test]
fn bindings_follow_block_scopes() {
    let tmp = crate_with(
        &[
            ("tests/ui/x.rs", "fn main() {}\n"),
            ("tests/ui/y.rs", "fn main() {}\n"),
            ("tests/ui/z.rs", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         {\n\
             let t = String::new();\n\
             t.pass(\"tests/ui/x.rs\");\n\
         }\n\
         t.compile_fail(\"tests/ui/y.rs\");\n\
         {\n\
             let u = trybuild::TestCases::new();\n\
         }\n\
         u.pass(\"tests/ui/z.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(relative_paths(&out.fixtures), ["tests/ui/y.rs"]);
    assert_eq!(out.fixtures[0].kind, CompatFixtureKind::CompileFail);
}

/// A closure parameter, a `for` binding, a `match` arm, and an `if let`
/// binding named like a `TestCases` binding shadow it inside their
/// bodies only: discovery used to treat calls on them as registrations.
#[test]
fn pattern_binders_shadow_inside_their_bodies() {
    let tmp = crate_with(
        &[
            ("tests/ui/a.rs", "fn main() {}\n"),
            ("tests/ui/b.rs", "fn main() {}\n"),
            ("tests/ui/c.rs", "fn main() {}\n"),
            ("tests/ui/d.rs", "fn main() {}\n"),
            ("tests/ui/e.rs", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         let f = |t: Other| t.pass(\"tests/ui/a.rs\");\n\
         for t in others() { t.pass(\"tests/ui/b.rs\"); }\n\
         match other() { t => t.pass(\"tests/ui/c.rs\"), }\n\
         if let Some(t) = other() { t.pass(\"tests/ui/d.rs\"); }\n\
         t.pass(\"tests/ui/e.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(relative_paths(&out.fixtures), ["tests/ui/e.rs"]);
}

/// A call on a `TestCases` a function receives as a parameter is
/// reported: which value it is depends on the caller.
#[test]
fn a_testcases_parameter_is_reported() {
    let tmp = crate_with(
        &[("tests/ui/a.rs", "fn main() {}\n")],
        "let t = trybuild::TestCases::new();\n\
         helper(&t);\n\
         }\n\
         fn helper(t: &trybuild::TestCases) {\n\
         t.pass(\"tests/ui/a.rs\");",
    );
    let out = discover(tmp.path(), &[]).expect("discover succeeds");
    assert!(out.fixtures.is_empty(), "{:?}", out.fixtures);
    assert_eq!(out.unrecognized.len(), 1, "{:?}", out.unrecognized);
    assert!(
        out.unrecognized[0].detail.contains("parameter"),
        "{:?}",
        out.unrecognized[0]
    );
}

/// For a workspace member, fixtures are named relative to the repository
/// root (the workspace), as every other path in the report is, while
/// registered paths still resolve against the member's own root.
#[test]
fn a_member_fixture_is_named_relative_to_the_repository_root() {
    let tmp = tempfile::tempdir().unwrap();
    let member = tmp.path().join("crates/member");
    std::fs::create_dir_all(member.join("tests/ui")).unwrap();
    std::fs::write(member.join("tests/ui/a.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        member.join("tests/trybuild.rs"),
        "#[test]\nfn ui() {\n    trybuild::TestCases::new().pass(\"tests/ui/*.rs\");\n}\n",
    )
    .unwrap();
    let out = lihaaf::compat_discover_in(&member, tmp.path(), &[]).expect("discover succeeds");
    assert_eq!(
        relative_paths(&out.fixtures),
        ["crates/member/tests/ui/a.rs"]
    );
    assert_eq!(out.fixtures[0].trybuild_paths, ["tests/ui/a.rs"]);
    assert_eq!(out.fixtures[0].unsupported, None);
}

/// A glob matches names as the `glob` crate does, which passes over a
/// name that is not UTF-8 — so neither glob expansion nor trybuild runs
/// it. One the pattern would match is reported (the registration is
/// unrecognized) instead of left out of the comparison silently; one it
/// would not match is no concern. A path discovery cannot inspect — here
/// a link loop, on a glob's way and under a literal — is reported too,
/// where it read as nothing there.
#[cfg(unix)]
#[test]
fn glob_entries_discovery_cannot_read_are_reported() {
    use std::os::unix::ffi::OsStrExt;

    let tmp = crate_with(
        &[
            ("tests/ui/a.rs", "fn main() {}\n"),
            ("tests/other/d.rs", "fn main() {}\n"),
            ("tests/deep/ok/x.rs", "fn main() {}\n"),
            ("tests/sub/s.rs", "fn main() {}\n"),
        ],
        "let t = trybuild::TestCases::new();\n\
         t.compile_fail(\"tests/ui/*.rs\");\n\
         t.compile_fail(\"tests/other/*.rs\");\n\
         t.compile_fail(\"tests/*/s.rs\");\n\
         t.pass(\"tests/deep/*/x.rs\");\n\
         t.pass(\"tests/deep/loop/x.rs\");",
    );
    let root = tmp.path();
    for (dir, name) in [
        ("tests/ui", &b"b\xff.rs"[..]),
        ("tests/other", b"e\xff.txt"),
    ] {
        std::fs::write(
            root.join(dir).join(std::ffi::OsStr::from_bytes(name)),
            "fn main() {}\n",
        )
        .unwrap();
    }
    // A link to itself: inspecting anything through it fails, and not as
    // "not found".
    std::os::unix::fs::symlink("loop", root.join("tests/deep/loop")).unwrap();

    let out = discover(root, &[]).expect("discover succeeds");
    let details: Vec<&str> = out.unrecognized.iter().map(|u| u.detail.as_str()).collect();
    assert!(
        details
            .iter()
            .any(|d| d.starts_with("glob `tests/ui/*.rs`") && d.contains("not UTF-8")),
        "{details:?}"
    );
    assert!(
        details
            .iter()
            .any(|d| d.starts_with("glob `tests/deep/*/x.rs`") && d.contains("cannot inspect")),
        "{details:?}"
    );
    assert!(
        details
            .iter()
            .any(|d| d.contains("`tests/deep/loop/x.rs` names") && d.contains("cannot inspect")),
        "{details:?}"
    );
    assert_eq!(details.len(), 3, "{details:?}");
    // `tests/*/s.rs` passes `tests/trybuild.rs` (a file, so nothing is
    // below it) on its way to `tests/sub/s.rs`.
    assert_eq!(
        relative_paths(&out.fixtures),
        ["tests/other/d.rs", "tests/sub/s.rs"]
    );
}
