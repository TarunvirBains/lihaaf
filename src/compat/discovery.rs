//! Compat mode's fixture-invocation discovery, via a syn AST walk.
//!
//! Implements `docs/compatibility-plan.md` §3.2.1: static AST analysis of
//! every `tests/*.rs` file in the adopter's package, surfacing one of
//! three recognized invocation patterns or, when the shape is outside
//! the recognized set, a typed `discovery_unrecognized` entry that
//! the §3.3 envelope will carry verbatim.
//!
//! The output is one entry per fixture file, named as the report names
//! it, with the paths trybuild prints for it and every registration that
//! named it. A fixture compat cannot run one-to-one is still listed, with
//! the reason (see [`DiscoveredFixture::unsupported`]), so the report can
//! account for it.
//!
//! ## Recognized patterns (spec §3.2.1)
//!
//! 1. **Direct `TestCases` calls.** A method-call chain rooted at
//!    `trybuild::TestCases::new()` whose terminal method is `pass` or
//!    `compile_fail`, with a single string-literal argument. The argument
//!    is the fixture path.
//! 2. **Glob arguments.** A literal containing `*` is a glob, expanded as
//!    trybuild expands it (see "Paths and globs" below).
//! 3. **`#[test]`-wrapped invocations.** `#[test] fn name() { let t =
//!    trybuild::TestCases::new(); t.compile_fail(<lit>); }`. The
//!    visitor descends into the test function body, tracks `let`
//!    bindings of `TestCases::new()` (or a custom-macro alias) with
//!    Rust's scoping, and applies pattern 1 to subsequent `.pass()` /
//!    `.compile_fail()` calls on that binding.
//!
//! ## Paths and globs
//!
//! trybuild resolves a registered path against the directory `cargo test`
//! runs it in — the package root — and only a path containing `*` is a
//! glob, expanded with the `glob` crate's rules: `?` matches one
//! character, `*` any run of characters (a leading `.` included), and
//! `[...]` / `[!...]` a character from (or not from) a set of characters
//! and ranges (`[a-z]`); a literal without `*` names one file even when it
//! contains `?` or `[`. Discovery follows the same rules, so it names
//! exactly the files trybuild runs: a relative path is never looked for
//! beside the test file instead, and a glob is matched against the
//! package root alone. `**` is not supported and is reported as
//! unrecognized, as is a pattern the `glob` crate rejects. Expansion
//! follows symbolic links to directories as `glob` does; matched entries
//! that are not files stay in the output, unsupported.
//!
//! ## Registration rules
//!
//! Each `TestCases` value (one `TestCases::new()` call) is one trybuild
//! run with its own list of tests, applied in source order as trybuild
//! applies it: registering a path a glob of the same value already
//! produced changes that test's kind (the idiom `t.pass("tests/ui/*.rs");
//! t.compile_fail("tests/ui/bad.rs");`); registering it again otherwise
//! adds a second test for it. A file trybuild would therefore run more
//! than once — twice in one value, or in two values — is listed once,
//! unsupported: the report has one result per fixture.
//!
//! ## Fixture identity
//!
//! A fixture is the file trybuild compiles: its directory resolved
//! through symbolic links and `..`, its own name kept. Its report name
//! ([`DiscoveredFixture::relative_path`]) is that path relative to the
//! repository root (`--compat-root`), in forward-slash form; two
//! spellings of one file are one fixture. A fixture outside the
//! repository root, one that is itself a symbolic link or not a regular
//! file, one whose path cannot be named unambiguously (not UTF-8, or on
//! Unix a backslash in a name), and two fixtures sharing one snapshot
//! file are unsupported.
//!
//! ## Custom-macro escape hatch
//!
//! `--compat-trybuild-macro <PATH>` (a command-line flag, plumbed through
//! [`crate::compat::cli::CompatArgs::compat_trybuild_macro`]) accepts a
//! fully-qualified path that the visitor treats as an alias for
//! `trybuild::TestCases::new()`. Multiple flags are OR'd. The constraint
//! the spec carries forward is that the alias must end in a no-argument
//! constructor (`::new()` shape); the visitor matches against the path
//! string verbatim.
//!
//! `use trybuild::TestCases as Foo;` aliases ARE detected at the
//! `ItemUse` level: the visitor records every rename whose source
//! ident is `TestCases` in the scope the `use` appears in. When a
//! subsequent `Foo::new()` (or `let t = Foo::new(); t.<method>(...)`)
//! call site uses the alias, the visitor emits a
//! `discovery_unrecognized` entry naming the file/line so the operator
//! sees the misconfiguration. The emission only fires when the local
//! name is NOT registered via `--compat-trybuild-macro`; adopters
//! silence the warning either by registering the local name (e.g.
//! `--compat-trybuild-macro Foo`) or by avoiding the rename and using
//! the canonical `trybuild::TestCases::new()` form at the call site.
//!
//! ## Macro-generated invocations
//!
//! Calls produced by an unexpanded macro (`make_tests!()` that expands
//! to a `TestCases::new().pass(...)` chain at compile time) are NOT
//! recognized — the discovery pass operates on the source AST, not on
//! the post-expansion token tree. Module-level macro invocations
//! (`Item::Macro`, e.g. `make_tests!();` at file scope in a
//! `tests/*.rs`) surface as one `discovery_unrecognized` entry naming
//! the macro path + file + line; discovery does not abort and
//! continues with the rest of the file. Macros at expression positions
//! inside function bodies are NOT flagged — `assert_eq!`, `println!`,
//! and similar are pervasive and would produce noise. A fixture
//! registered where discovery cannot see it still shows up: the
//! baseline names every fixture trybuild ran, and one discovery did not
//! recognize is reported (see [`crate::compat::baseline`]).
//!
//! ## Determinism
//!
//! For the enumerated patterns two runs from clean state produce the
//! same fixture vector: fixtures are named by repo-relative
//! forward-slash paths and sorted by ASCII byte order. Unrecognized
//! entries are sorted by `(file, line)` ASCII. The test suite asserts
//! byte-equal `Debug` output across runs.
//!
//! ## Path-matching rules
//!
//! Match is purely syntactic — there is no type resolution. The visitor
//! recognizes:
//!
//! - `trybuild::TestCases::new()` (canonical form).
//! - `TestCases::new()` at the call site WHEN paired with a
//!   `use trybuild::TestCases;` (no-rename) import in scope. Strict
//!   prefix match (`["trybuild"]` only): a `use somelib::TestCases;` is
//!   NOT recognized because the visitor cannot prove the re-export
//!   points at trybuild's `TestCases`.
//! - `<alias>::new()` for any `alias` registered via
//!   `--compat-trybuild-macro`. The alias must be the literal path
//!   string passed on the flag; segment-by-segment equality is required.
//! - The leading `::` form (`::trybuild::TestCases::new()`) is NOT
//!   recognized. The spec's canonical form omits the leading
//!   separator and accepting it would broaden the match surface without
//!   improving determinism. There is no `--compat-trybuild-macro`
//!   workaround for this: alias-flag values are parsed by
//!   splitting on `::` and dropping empty segments, and the matcher
//!   itself rejects every path whose `leading_colon` is set — so even
//!   a `--compat-trybuild-macro ::trybuild::TestCases` registration
//!   would not match a leading-`::` call site. Adopters writing the
//!   absolute form must rewrite the call site to the canonical form
//!   (or open a spec discussion).
//! - `crate::TestCases::new()` (re-exported locally) is NOT recognized;
//!   register via `--compat-trybuild-macro`.
//!
//! ## Scoping
//!
//! Bindings follow Rust's scopes: a block, a closure, a `match` arm, a
//! `for` loop, and the body of an `if let` / `while let` each open one, a
//! `let` or a pattern binds from the point it appears, and a binding in an
//! inner scope shadows the outer one only inside it. A function, method,
//! or module starts without the bindings around it; a `use` applies to
//! its scope and those nested in it, up to the enclosing module. A
//! `.pass()` / `.compile_fail()` call on a `TestCases` a function receives
//! as a parameter is reported as unrecognized: which value it is depends
//! on the caller.
//!
//! ## `#[cfg]` / `#[cfg_attr]` gates
//!
//! A function with ANY `#[cfg(...)]` or `#[cfg_attr(...)]` attribute is
//! conservatively recorded as `discovery_unrecognized` and its body is
//! NOT descended into. The cfg's truth value depends on the adopter's
//! `--features` selection at `cargo build` time; the discovery walk
//! does not resolve cfgs, and silently descending would produce a
//! phantom fixture whenever the feature is disabled. Under-discovery
//! (with operator visibility through the `discovery_unrecognized`
//! emission) is the safe failure mode.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::error::Error;
use crate::util;

/// Pass / compile_fail dichotomy mirrored from
/// `crate::discovery::FixtureKind`, kept compat-local so the compat
/// driver's report writer does not couple to the dispatch-side
/// discovery module.
///
/// Marked `pub` (not `pub(crate)`) so the `#[doc(hidden)]` re-export at
/// the crate root can surface the type into the integration-test
/// crate. The compat-mode public-API contract is still that adopters
/// drive lihaaf via `cargo lihaaf --compat`, not via the Rust surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixtureKind {
    /// `.pass(...)` — the fixture is expected to compile cleanly.
    Pass,
    /// `.compile_fail(...)` — the fixture is expected to fail with a
    /// snapshot-checked diagnostic.
    CompileFail,
}

impl FixtureKind {
    /// The `TestCases` method that registers this kind: `pass` or
    /// `compile_fail`. The report names a fixture's kind by it.
    pub fn method(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::CompileFail => "compile_fail",
        }
    }
}

impl From<crate::discovery::FixtureKind> for FixtureKind {
    fn from(k: crate::discovery::FixtureKind) -> Self {
        match k {
            crate::discovery::FixtureKind::CompilePass => Self::Pass,
            crate::discovery::FixtureKind::CompileFail => Self::CompileFail,
        }
    }
}

/// One fixture file trybuild runs, as compat names and runs it. `pub` for
/// the same reason as [`FixtureKind`] — the `#[doc(hidden)]` re-export at
/// the crate root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFixture {
    /// The fixture file as compat compiles it, where it lives: its
    /// directory resolved through symbolic links and `..`, its own name
    /// kept. For an unsupported fixture whose directory cannot be
    /// resolved, the path trybuild opens, unresolved.
    pub fixture_path: PathBuf,
    /// The fixture's name in the report: its path relative to the
    /// repository root, forward-slash form. The §3.3 envelope key, the
    /// sort key, and what `--compat-filter` matches. A fixture outside
    /// the root is named `outside-base/<path>`.
    pub relative_path: String,
    /// Pass or compile_fail: what trybuild runs it as, after its
    /// registration rules (see the module docs).
    pub kind: FixtureKind,
    /// The first registration that named the fixture.
    pub call_site: CallSite,
    /// Every registration that named it, in source order (a glob that
    /// matched it counts).
    pub registrations: Vec<CallSite>,
    /// The paths trybuild prints for the fixture's tests — a registered
    /// literal, or a path a glob expanded to — sorted. The baseline
    /// matches trybuild's result lines by these exactly.
    pub trybuild_paths: Vec<String>,
    /// Why compat cannot run the fixture one-to-one, or `None` when it
    /// can: trybuild runs it more than once, it lies outside the
    /// repository root, it is a symbolic link or not a regular file, its
    /// path cannot be named unambiguously, or it shares a snapshot file
    /// with another fixture. Such a fixture is excluded from the run with
    /// this reason, and the report cannot score clean.
    pub unsupported: Option<String>,
}

/// Source citation for a discovered call. `pub` for the same reason as
/// [`FixtureKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSite {
    /// Absolute path to the `tests/*.rs` file containing the call.
    pub file: PathBuf,
    /// Line number (1-indexed) where the trybuild method was invoked.
    pub line: usize,
    /// The Rust test function name when the call was inside a
    /// `#[test]`-wrapped function; `None` for top-level invocations.
    pub enclosing_test_fn: Option<String>,
}

/// One AST node that did not match the recognized set. `pub` for
/// the same reason as [`FixtureKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryUnrecognized {
    /// File containing the unrecognized node.
    pub file: PathBuf,
    /// Line number (1-indexed) of the node.
    pub line: usize,
    /// Short human-readable description of why the node was
    /// unrecognized (e.g. `non-literal argument to .pass()`,
    /// `parse_failed`, `glob ** not supported`).
    pub detail: String,
}

/// Discovery walk result. `pub` for the same reason as
/// [`FixtureKind`].
#[derive(Debug, Clone)]
pub struct DiscoveryOutput {
    /// One entry per fixture file, sorted by `relative_path` ASCII byte
    /// order.
    pub fixtures: Vec<DiscoveredFixture>,
    /// Unrecognized AST shapes, sorted by `(file, line)` ASCII.
    pub unrecognized: Vec<DiscoveryUnrecognized>,
}

/// [`discover_in`] a package that is its own repository root.
///
/// # Errors
///
/// As [`discover_in`].
pub fn discover(crate_root: &Path, custom_macros: &[String]) -> Result<DiscoveryOutput, Error> {
    discover_in(crate_root, crate_root, custom_macros)
}

/// Walk every `tests/*.rs` file in `package_root/tests/` (flat — no
/// recursion into `tests/<subdir>/`) and run the AST visitor; resolve
/// what each registration names as trybuild run from `package_root`
/// would, and name each fixture relative to `repo_root` (the
/// `--compat-root` checkout, which holds the package).
///
/// `custom_macros` is the parsed `--compat-trybuild-macro` arguments: a
/// list of fully-qualified paths the visitor treats as aliases for
/// `trybuild::TestCases::new()`. Order is irrelevant; duplicates are
/// idempotent.
///
/// When `package_root/tests/` does not exist (a target crate with no
/// integration tests at all), the result is an empty output — neither
/// fixtures nor unrecognized entries. This matches the spec's
/// "discovery does not abort on the empty case" invariant.
///
/// A parse failure on any individual file produces a single
/// `discovery_unrecognized` entry with `detail = "parse_failed: <msg>"`
/// and the walk continues to the next file. The §3.2.1 contract is
/// that discovery is best-effort across files; one malformed file does
/// not stop the rest. A registration whose path names no file, and a
/// glob that matches none, is unrecognized too.
///
/// # Errors
///
/// [`Error::Io`] when the repository root cannot be resolved or a test
/// file or the `tests/` directory cannot be read.
pub fn discover_in(
    package_root: &Path,
    repo_root: &Path,
    custom_macros: &[String],
) -> Result<DiscoveryOutput, Error> {
    let canonical_repo = std::fs::canonicalize(repo_root).map_err(|e| {
        Error::io(
            e,
            "resolving the repository root for compat discovery",
            Some(repo_root.to_path_buf()),
        )
    })?;
    let tests_dir = package_root.join("tests");
    let mut registrations: Vec<Registration> = Vec::new();
    let mut unrecognized: Vec<DiscoveryUnrecognized> = Vec::new();

    let test_files = match list_top_level_test_files(&tests_dir) {
        Ok(v) => v,
        Err(e) => match e {
            ListError::DoesNotExist => Vec::new(),
            ListError::Io(err) => return Err(err),
        },
    };

    let alias_set: Vec<&str> = custom_macros.iter().map(String::as_str).collect();

    for test_file in test_files {
        let source = match std::fs::read_to_string(&test_file) {
            Ok(s) => s,
            Err(e) => {
                return Err(Error::io(
                    e,
                    "reading test file for compat discovery",
                    Some(test_file.clone()),
                ));
            }
        };
        let ast = match syn::parse_file(&source) {
            Ok(ast) => ast,
            Err(parse_err) => {
                // §3.2.1: a malformed file produces one unrecognized
                // entry. The error's span line is approximate (some syn
                // parse failures point at the next token); we render
                // line 1 when no span is available.
                let line = parse_err.span().start().line.max(1);
                unrecognized.push(DiscoveryUnrecognized {
                    file: test_file.clone(),
                    line,
                    detail: format!("parse_failed: {parse_err}"),
                });
                continue;
            }
        };

        // A file-level inner cfg attribute (`#![cfg(unix)]` at the top
        // of the file) gates the ENTIRE file's contents — every item,
        // every test, every module. `syn::parse_file` parses inner
        // attributes into `File.attrs` (via `Attribute::parse_inner`),
        // so the same `find_cfg_attribute` helper applies. Without
        // this check the visitor would descend through the file as if
        // it were compiled on every platform, surfacing phantom
        // fixtures on the disabled cfg arm.
        if let Some(cfg_attr) = find_cfg_attribute(&ast.attrs) {
            let attr_kind = if cfg_attr.meta.path().is_ident("cfg_attr") {
                "cfg_attr"
            } else {
                "cfg"
            };
            let line = cfg_attr.pound_token.span.start().line.max(1);
            unrecognized.push(DiscoveryUnrecognized {
                file: test_file.clone(),
                line,
                detail: format!(
                    "file is cfg-gated at the inner attribute level (`#![{attr_kind}(...)]`); \
                     trybuild discovery cannot evaluate the cfg without resolution. \
                     Treat as unrecognized."
                ),
            });
            continue;
        }

        let mut visitor = DiscoveryVisitor::new(&test_file, &alias_set);
        visitor.visit_file(&ast);

        // Each hit names one path (a literal) or several (a glob),
        // resolved as trybuild resolves them.
        for hit in visitor.hits {
            match registered_paths(package_root, &hit.literal) {
                Ok(paths) if paths.is_empty() => {
                    // A literal naming nothing (trybuild reports it as a
                    // failing test) or a glob matching nothing: either
                    // is a divergence the operator should see.
                    let detail = if hit.literal.contains('*') {
                        format!(
                            "glob `{}` matches no file under the package root",
                            hit.literal
                        )
                    } else {
                        format!(
                            "`{}` names no file: trybuild resolves a registered path against \
                             the package root",
                            hit.literal
                        )
                    };
                    unrecognized.push(DiscoveryUnrecognized {
                        file: hit.call_site.file.clone(),
                        line: hit.call_site.line,
                        detail,
                    });
                }
                Ok(paths) => {
                    for path in paths {
                        registrations.push(Registration {
                            runner: hit.runner.clone(),
                            kind: hit.kind,
                            path,
                            call_site: hit.call_site.clone(),
                        });
                    }
                }
                Err(detail) => {
                    unrecognized.push(DiscoveryUnrecognized {
                        file: hit.call_site.file.clone(),
                        line: hit.call_site.line,
                        detail,
                    });
                }
            }
        }
        unrecognized.extend(visitor.unrecognized);
    }

    let fixtures = resolve_fixtures(merge_registrations(registrations), &canonical_repo);

    unrecognized.sort_by(|a, b| {
        let af = a.file.as_os_str().as_encoded_bytes();
        let bf = b.file.as_os_str().as_encoded_bytes();
        af.cmp(bf)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.detail.as_bytes().cmp(b.detail.as_bytes()))
    });

    Ok(DiscoveryOutput {
        fixtures,
        unrecognized,
    })
}

/// Outcome of the tests-directory listing helper. `DoesNotExist` is
/// significant in its own right — discovery treats "no `tests/`" as a
/// well-defined empty discovery, not an error.
enum ListError {
    DoesNotExist,
    Io(Error),
}

/// List every `<crate_root>/tests/<name>.rs` file (flat — not
/// recursive). Subdirectories under `tests/` are skipped per spec
/// §3.2.1 ("the discovery pass walks every `tests/*.rs` file"); the
/// flat shape is the trybuild convention.
fn list_top_level_test_files(tests_dir: &Path) -> Result<Vec<PathBuf>, ListError> {
    let entries = match std::fs::read_dir(tests_dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ListError::DoesNotExist);
        }
        Err(e) => {
            return Err(ListError::Io(Error::io(
                e,
                "reading tests/ directory for compat discovery",
                Some(tests_dir.to_path_buf()),
            )));
        }
    };

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            ListError::Io(Error::io(
                e,
                "reading tests/ directory entry for compat discovery",
                Some(tests_dir.to_path_buf()),
            ))
        })?;
        let ft = entry.file_type().map_err(|e| {
            ListError::Io(Error::io(
                e,
                "stat-ing tests/ directory entry for compat discovery",
                Some(entry.path()),
            ))
        })?;
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        files.push(path);
    }
    files.sort_by(|a, b| {
        a.as_os_str()
            .as_encoded_bytes()
            .cmp(b.as_os_str().as_encoded_bytes())
    });
    Ok(files)
}

/// Which `TestCases` value a registration was made on: the position of
/// the `TestCases::new()` call that created it. Each value is one trybuild
/// run with its own list of tests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RunnerKey {
    file: PathBuf,
    line: usize,
    column: usize,
}

/// One recognized visitor hit before its literal is resolved.
struct VisitorHit {
    kind: FixtureKind,
    literal: String,
    call_site: CallSite,
    runner: RunnerKey,
}

/// One path a registration names, as trybuild has it.
#[derive(Debug, Clone)]
struct RegisteredPath {
    /// The path trybuild keys its tests by and prints: the literal, or a
    /// path a glob expanded to.
    shown: PathBuf,
    /// Where it is: `shown` joined to the package root when relative.
    on_disk: PathBuf,
    /// Whether a glob produced it: a later registration of the same path
    /// on the same value changes such a test's kind rather than adding a
    /// test.
    from_glob: bool,
}

/// One path a recognized call registered on a `TestCases` value.
struct Registration {
    runner: RunnerKey,
    kind: FixtureKind,
    path: RegisteredPath,
    call_site: CallSite,
}

/// One test a trybuild run holds after its registrations.
struct RunnerTest {
    path: RegisteredPath,
    kind: FixtureKind,
    registrations: Vec<CallSite>,
}

/// The tests trybuild runs for `registrations`: per `TestCases` value, in
/// source order, a path a glob of the same value already produced takes
/// the later registration's kind; any other registration adds a test.
/// trybuild keys tests by path, comparing paths component by component
/// (`tests/./a.rs` is `tests/a.rs`; `./tests/a.rs` is another path).
fn merge_registrations(registrations: Vec<Registration>) -> Vec<RunnerTest> {
    struct Runner {
        key: RunnerKey,
        tests: Vec<RunnerTest>,
        latest: BTreeMap<PathBuf, usize>,
    }
    let mut runners: Vec<Runner> = Vec::new();
    for registration in registrations {
        let index = match runners.iter().position(|r| r.key == registration.runner) {
            Some(index) => index,
            None => {
                runners.push(Runner {
                    key: registration.runner.clone(),
                    tests: Vec::new(),
                    latest: BTreeMap::new(),
                });
                runners.len() - 1
            }
        };
        let runner = &mut runners[index];
        if let Some(&existing) = runner.latest.get(&registration.path.shown)
            && runner.tests[existing].path.from_glob
        {
            let test = &mut runner.tests[existing];
            test.kind = registration.kind;
            test.registrations.push(registration.call_site);
            continue;
        }
        runner
            .latest
            .insert(registration.path.shown.clone(), runner.tests.len());
        runner.tests.push(RunnerTest {
            path: registration.path,
            kind: registration.kind,
            registrations: vec![registration.call_site],
        });
    }
    runners.into_iter().flat_map(|r| r.tests).collect()
}

/// Where a test's file is: its directory resolved, and its name.
struct ResolvedFile {
    /// The fixture as compat compiles it (resolved directory and name).
    source: PathBuf,
    /// The report name.
    name: String,
    /// The file's identity for grouping: its resolved directory and name.
    /// `None` when the directory cannot be resolved.
    key: Option<(PathBuf, OsString)>,
    /// Why it cannot run, when it cannot.
    problem: Option<String>,
}

/// Resolve the file `on_disk` names: its directory through symbolic
/// links and `..`, its name as it is.
fn resolve_file(on_disk: &Path, canonical_repo: &Path) -> ResolvedFile {
    let lexical = || util::to_forward_slash(&on_disk.to_string_lossy());
    let unresolved = |problem: String| ResolvedFile {
        source: on_disk.to_path_buf(),
        name: util::relative_to(on_disk, canonical_repo).unwrap_or_else(|e| e.non_absolute_path()),
        key: None,
        problem: Some(problem),
    };
    let Some(name) = on_disk.file_name() else {
        return unresolved(format!(
            "`{}` names a directory, not a fixture file",
            lexical()
        ));
    };
    let parent = match on_disk.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let directory = match std::fs::canonicalize(parent) {
        Ok(directory) => directory,
        Err(e) => {
            return unresolved(format!(
                "the directory of `{}` cannot be resolved: {e}",
                lexical()
            ));
        }
    };
    let source = directory.join(name);
    let key = Some((directory.clone(), name.to_os_string()));
    let (report_name, mut problem) = match source.strip_prefix(canonical_repo) {
        Ok(relative) => match crate::discovery::report_name(relative, "fixture") {
            Ok(report_name) => (report_name, None),
            Err(problem) => (
                util::to_forward_slash(&relative.to_string_lossy()),
                Some(format!(
                    "{problem}, so the report cannot name it unambiguously"
                )),
            ),
        },
        Err(_) => (
            util::non_absolute_outside_base_path(&source),
            Some(
                "it lies outside the repository root (`--compat-root`), so the report has no \
                 stable name for it"
                    .to_string(),
            ),
        ),
    };
    if problem.is_none() {
        problem = match std::fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_file() => None,
            Ok(metadata) if metadata.file_type().is_symlink() => Some(
                "it is a symbolic link; compat compiles each fixture where it lives and keeps \
                 its snapshot beside the file itself"
                    .to_string(),
            ),
            Ok(metadata) if metadata.is_dir() => {
                Some("it is a directory, not a fixture file".to_string())
            }
            Ok(_) => Some("it is not a regular file".to_string()),
            Err(e) => Some(format!("it cannot be inspected: {e}")),
        };
    }
    ResolvedFile {
        source,
        name: report_name,
        key,
        problem,
    }
}

/// Where `call_site` is, for a message: `file:line`, relative to the
/// repository root when inside it.
fn call_site_label(call_site: &CallSite, canonical_repo: &Path) -> String {
    let file = util::relative_to(&call_site.file, canonical_repo)
        .unwrap_or_else(|_| util::to_forward_slash(&call_site.file.to_string_lossy()));
    format!("{file}:{}", call_site.line)
}

/// One fixture per file the tests name, with the reason it cannot run
/// one-to-one where there is one.
fn resolve_fixtures(tests: Vec<RunnerTest>, canonical_repo: &Path) -> Vec<DiscoveredFixture> {
    // Tests per file, in first-registration order; a test whose file
    // cannot be resolved stands alone.
    let mut groups: Vec<(ResolvedFile, Vec<RunnerTest>)> = Vec::new();
    for test in tests {
        let resolved = resolve_file(&test.path.on_disk, canonical_repo);
        let found = resolved.key.as_ref().and_then(|key| {
            groups
                .iter()
                .position(|(other, _)| other.key.as_ref() == Some(key))
        });
        match found {
            Some(index) => groups[index].1.push(test),
            None => groups.push((resolved, vec![test])),
        }
    }

    let mut fixtures: Vec<DiscoveredFixture> = groups
        .into_iter()
        .filter_map(|(resolved, tests)| {
            let first = tests.first()?;
            let mut unsupported = resolved.problem;
            if tests.len() > 1 && unsupported.is_none() {
                let names = tests
                    .iter()
                    .map(|test| {
                        format!(
                            "`{}` registered at {}",
                            test.path.shown.display(),
                            test.registrations
                                .iter()
                                .map(|site| call_site_label(site, canonical_repo))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                unsupported = Some(format!(
                    "trybuild runs it {} times ({names}); the report has one result per fixture",
                    tests.len()
                ));
            }
            let call_site = first.registrations.first()?.clone();
            let mut trybuild_paths: Vec<String> = tests
                .iter()
                .map(|test| test.path.shown.to_string_lossy().into_owned())
                .collect();
            trybuild_paths.sort();
            trybuild_paths.dedup();
            Some(DiscoveredFixture {
                fixture_path: resolved.source,
                relative_path: resolved.name,
                kind: first.kind,
                call_site,
                registrations: tests
                    .iter()
                    .flat_map(|test| test.registrations.iter().cloned())
                    .collect(),
                trybuild_paths,
                unsupported,
            })
        })
        .collect();

    reject_shared_snapshots(&mut fixtures);
    fixtures.sort_by(|a, b| a.relative_path.as_bytes().cmp(b.relative_path.as_bytes()));
    fixtures
}

/// Mark every fixture whose snapshot file is also another fixture's — the
/// file named by swapping its extension for `stderr` (`foo.rs` and `foo`
/// both use `foo.stderr`), or itself (`foo.stderr`) — as unsupported:
/// trybuild compares both against one file, and compat could not keep
/// their results apart.
fn reject_shared_snapshots(fixtures: &mut [DiscoveredFixture]) {
    let snapshot =
        |fixture: &DiscoveredFixture| crate::snapshot::snapshot_path(&fixture.fixture_path);
    let mut by_snapshot: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (index, fixture) in fixtures.iter().enumerate() {
        if fixture.unsupported.is_none() {
            by_snapshot
                .entry(snapshot(fixture))
                .or_default()
                .push(index);
        }
    }
    for (snapshot_path, indexes) in by_snapshot {
        let names: Vec<String> = indexes
            .iter()
            .map(|&index| fixtures[index].relative_path.clone())
            .collect();
        for &index in &indexes {
            let fixture = &mut fixtures[index];
            if fixture.fixture_path == snapshot_path {
                fixture.unsupported = Some(
                    "its own name is its snapshot's (`.stderr`), so it would be compared with \
                     itself"
                        .to_string(),
                );
            } else if indexes.len() > 1 {
                fixture.unsupported = Some(format!(
                    "it shares its snapshot `{}` with {}",
                    snapshot_path
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                    names
                        .iter()
                        .filter(|name| **name != fixture.relative_path)
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
}

/// What a binding in scope is, for the purpose of recognizing calls.
#[derive(Debug, Clone)]
enum Binding {
    /// A `TestCases` value made at `RunnerKey`.
    Receiver(RunnerKey),
    /// A value made with an unregistered `use ... as` alias of
    /// `TestCases`.
    Aliased,
    /// A `TestCases` received as a function parameter: which value it is
    /// depends on the caller.
    Parameter,
    /// Anything else (a later binding of the same name shadows).
    Other,
}

/// What opens a scope, which decides how far lookups reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// A block, closure, `match` arm, loop body, or `if let` body:
    /// bindings and imports of enclosing scopes are visible.
    Block,
    /// A function or method body: the locals around it are not visible;
    /// imports are.
    Item,
    /// A file or inline module: nothing around it is visible.
    Module,
}

/// One scope's bindings and imports.
#[derive(Debug)]
struct Scope {
    kind: ScopeKind,
    bindings: BTreeMap<String, Binding>,
    /// Local names of `use trybuild::TestCases;` (no rename) imports.
    imported: BTreeSet<String>,
    /// Local names of `use ... TestCases as <name>;` renames.
    aliased: BTreeSet<String>,
}

impl Scope {
    fn new(kind: ScopeKind) -> Self {
        Self {
            kind,
            bindings: BTreeMap::new(),
            imported: BTreeSet::new(),
            aliased: BTreeSet::new(),
        }
    }
}

/// Single-pass AST visitor. State mutates through `&mut self`; the
/// `syn::visit::Visit<'ast>` trait in syn 2 takes `&mut self` on every
/// override (verified by direct implementation — no `RefCell` needed).
struct DiscoveryVisitor<'a> {
    /// Absolute path of the file being walked. Read-only for the
    /// duration of `visit_file`; stamped onto every recognized hit.
    current_file: &'a Path,
    /// Pre-computed segment vectors for each `--compat-trybuild-macro`
    /// alias, plus a parallel vector with `::new` appended. Splitting
    /// once at visitor construction lets the hot path compare against
    /// borrowed `&str` slices instead of allocating a fresh `String`
    /// per `Expr::Path` node.
    alias_segments: Vec<Vec<String>>,
    alias_with_new_segments: Vec<Vec<String>>,

    /// Name of the enclosing `#[test]` function, or `None` for
    /// top-level / non-`#[test]` calls.
    enclosing_test_fn: Option<String>,
    /// The scopes from the file inward (see [`ScopeKind`]).
    scopes: Vec<Scope>,

    /// Recognized hits, awaiting path resolution.
    hits: Vec<VisitorHit>,
    /// Unrecognized AST nodes (e.g. `t.pass(format!(...))`).
    unrecognized: Vec<DiscoveryUnrecognized>,
}

impl<'a> DiscoveryVisitor<'a> {
    fn new(current_file: &'a Path, custom_macros: &'a [&'a str]) -> Self {
        let alias_segments: Vec<Vec<String>> = custom_macros
            .iter()
            .map(|alias| {
                alias
                    .split("::")
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .collect();
        let alias_with_new_segments: Vec<Vec<String>> = alias_segments
            .iter()
            .map(|segs| {
                let mut v = segs.clone();
                v.push("new".to_string());
                v
            })
            .collect();
        Self {
            current_file,
            alias_segments,
            alias_with_new_segments,
            enclosing_test_fn: None,
            scopes: vec![Scope::new(ScopeKind::Module)],
            hits: Vec::new(),
            unrecognized: Vec::new(),
        }
    }

    /// Run `walk` inside a new scope of `kind`.
    fn scoped(&mut self, kind: ScopeKind, walk: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope::new(kind));
        walk(self);
        self.scopes.pop();
    }

    /// The innermost scope (the file's, at least).
    fn innermost(&mut self) -> &mut Scope {
        if self.scopes.is_empty() {
            self.scopes.push(Scope::new(ScopeKind::Module));
        }
        let last = self.scopes.len() - 1;
        &mut self.scopes[last]
    }

    /// Bind `name` in the innermost scope.
    fn bind(&mut self, name: String, binding: Binding) {
        self.innermost().bindings.insert(name, binding);
    }

    /// Bind every name `pat` introduces as [`Binding::Other`]: a pattern
    /// binder (a closure parameter, a `match` arm, a `for` loop, an
    /// `if let`) never makes a `TestCases` value discovery can name.
    fn bind_pattern(&mut self, pat: &syn::Pat) {
        for name in pattern_names(pat) {
            self.bind(name, Binding::Other);
        }
    }

    /// The binding `name` resolves to: the innermost scope that binds it,
    /// looking no further out than the nearest function or module.
    fn binding(&self, name: &str) -> Option<&Binding> {
        for scope in self.scopes.iter().rev() {
            if let Some(binding) = scope.bindings.get(name) {
                return Some(binding);
            }
            if scope.kind != ScopeKind::Block {
                return None;
            }
        }
        None
    }

    /// Whether `name` is a `use trybuild::TestCases;` import (`aliased:
    /// false`) or a `use ... TestCases as <name>;` rename (`aliased:
    /// true`) in scope: looking no further out than the nearest module.
    fn imports(&self, name: &str, aliased: bool) -> bool {
        for scope in self.scopes.iter().rev() {
            let set = if aliased {
                &scope.aliased
            } else {
                &scope.imported
            };
            if set.contains(name) {
                return true;
            }
            if scope.kind == ScopeKind::Module {
                return false;
            }
        }
        false
    }

    /// The `TestCases` value `expr` refers to: a recognized constructor
    /// call (its own value), a binding of one, or a method chain rooted
    /// at either.
    fn receiver_runner(&self, expr: &syn::Expr) -> Option<RunnerKey> {
        match expr {
            syn::Expr::Call(_) => self.constructor_runner(expr),
            // Chained method calls: receiver is itself a `.foo()` call;
            // descend to the leftmost root.
            syn::Expr::MethodCall(inner) => self.receiver_runner(&inner.receiver),
            syn::Expr::Path(path_expr) => match self.path_binding(path_expr) {
                Some(Binding::Receiver(runner)) => Some(runner.clone()),
                _ => None,
            },
            // Reference (`&t.pass(...)`), parenthesized expression,
            // group — descend through transparent wrappers.
            syn::Expr::Reference(r) => self.receiver_runner(&r.expr),
            syn::Expr::Paren(p) => self.receiver_runner(&p.expr),
            syn::Expr::Group(g) => self.receiver_runner(&g.expr),
            _ => None,
        }
    }

    /// The binding a plain identifier expression names.
    fn path_binding(&self, path_expr: &syn::ExprPath) -> Option<&Binding> {
        if !path_expr.attrs.is_empty() || path_expr.qself.is_some() {
            return None;
        }
        let ident = path_expr.path.get_ident()?;
        self.binding(&ident.to_string())
    }

    /// The value a recognized no-argument constructor call `expr` makes,
    /// identified by the call's position.
    fn constructor_runner(&self, expr: &syn::Expr) -> Option<RunnerKey> {
        match expr {
            syn::Expr::Call(call)
                if call.args.is_empty() && self.is_testcases_constructor_path(&call.func) =>
            {
                let start = call.span().start();
                Some(RunnerKey {
                    file: self.current_file.to_path_buf(),
                    line: start.line,
                    column: start.column,
                })
            }
            syn::Expr::Paren(p) => self.constructor_runner(&p.expr),
            syn::Expr::Group(g) => self.constructor_runner(&g.expr),
            _ => None,
        }
    }

    /// Returns `true` when `expr` is a path call to
    /// `trybuild::TestCases::new` or `<alias>::new` (custom-macro
    /// alias's `::new` form), or to a no-rename-imported `<local>::new`
    /// in scope.
    fn is_testcases_constructor_path(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::Path(p) = expr else {
            return false;
        };
        // Reject explicit-self (`<T>::new`) and attribute-decorated
        // paths to keep the match surface tight.
        if p.qself.is_some() || !p.attrs.is_empty() {
            return false;
        }
        // Canonical form. Leading `::` is rejected — `path_matches_segments`
        // enforces `leading_colon.is_none()` to mirror the spec.
        if path_matches_segments(&p.path, &["trybuild", "TestCases", "new"]) {
            return true;
        }
        // No-rename import form: `use trybuild::TestCases;` makes the
        // local name `TestCases` (or whatever the segment was if the
        // adopter used a group-import) refer to the canonical trybuild
        // type. `<local>::new()` at the call site is a 2-segment path.
        if p.path.leading_colon.is_none() && p.path.segments.len() == 2 {
            let first = p.path.segments[0].ident.to_string();
            if p.path.segments[1].ident == "new" && self.imports(&first, false) {
                return true;
            }
        }
        // Alias form: an entry in `custom_macros` is matched against
        // its `::new` suffix. The flag accepts the constructor's
        // owning path (e.g. `mycrate::ui_tests`); the actual call site
        // is `mycrate::ui_tests::new()` or, for adopter convenience,
        // `mycrate::ui_tests()` (no `::new`). Recognize both shapes.
        for (alias_segs, with_new_segs) in self
            .alias_segments
            .iter()
            .zip(self.alias_with_new_segments.iter())
        {
            if path_matches_string_segments(&p.path, with_new_segs)
                || path_matches_string_segments(&p.path, alias_segs)
            {
                return true;
            }
        }
        false
    }

    /// Whether `path` is the unregistered-alias constructor shape.
    /// Accepts both forms — `<aliased>::new()` (the canonical
    /// constructor-suffix idiom) AND `<aliased>()` (the
    /// no-`::new` form a registered alias would also accept via
    /// [`Self::is_testcases_constructor_path`]'s `alias_segs` arm).
    fn is_aliased_testcases_constructor(&self, expr: &syn::Expr) -> bool {
        let syn::Expr::Path(p) = expr else {
            return false;
        };
        if p.qself.is_some() || !p.attrs.is_empty() || p.path.leading_colon.is_some() {
            return false;
        }
        match p.path.segments.len() {
            // `Foo::new()` — `<alias>::new`.
            2 => {
                let first = p.path.segments[0].ident.to_string();
                p.path.segments[1].ident == "new" && self.imports(&first, true)
            }
            // `Foo()` — single-segment alias path.
            1 => self.imports(&p.path.segments[0].ident.to_string(), true),
            _ => false,
        }
    }

    /// Whether `expr` is `<aliased>::new()` (no args) — the alias-case
    /// counterpart to [`Self::constructor_runner`].
    fn is_aliased_testcases_constructor_expr(&self, expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Call(call) => {
                self.is_aliased_testcases_constructor(&call.func) && call.args.is_empty()
            }
            syn::Expr::Paren(p) => self.is_aliased_testcases_constructor_expr(&p.expr),
            syn::Expr::Group(g) => self.is_aliased_testcases_constructor_expr(&g.expr),
            _ => false,
        }
    }

    /// What the receiver chain of a terminal call roots at when it is not
    /// a recognized `TestCases` value: an unregistered alias, a
    /// parameter, or neither (`None`).
    fn unrecognized_receiver(&self, expr: &syn::Expr) -> Option<Binding> {
        match expr {
            syn::Expr::Call(call) => (self.is_aliased_testcases_constructor(&call.func)
                && call.args.is_empty())
            .then_some(Binding::Aliased),
            syn::Expr::MethodCall(inner) => self.unrecognized_receiver(&inner.receiver),
            syn::Expr::Path(path_expr) => match self.path_binding(path_expr) {
                Some(binding @ (Binding::Aliased | Binding::Parameter)) => Some(binding.clone()),
                _ => None,
            },
            syn::Expr::Reference(r) => self.unrecognized_receiver(&r.expr),
            syn::Expr::Paren(p) => self.unrecognized_receiver(&p.expr),
            syn::Expr::Group(g) => self.unrecognized_receiver(&g.expr),
            _ => None,
        }
    }

    /// Pull the call-site span line off the method ident.
    fn make_call_site(&self, method: &syn::Ident) -> CallSite {
        CallSite {
            file: self.current_file.to_path_buf(),
            line: method.span().start().line.max(1),
            enclosing_test_fn: self.enclosing_test_fn.clone(),
        }
    }

    /// Extract the single string-literal argument from a method call.
    /// Returns `None` when the call has zero args, more than one arg,
    /// or a non-literal first arg.
    fn extract_string_literal_arg(node: &syn::ExprMethodCall) -> Option<String> {
        if node.args.len() != 1 {
            return None;
        }
        let arg = node.args.first()?;
        match arg {
            syn::Expr::Lit(lit) if lit.attrs.is_empty() => match &lit.lit {
                syn::Lit::Str(s) => Some(s.value()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Try to record one of the recognized terminal method calls
    /// (`.pass` / `.compile_fail`).
    fn try_record_terminal_call(&mut self, node: &syn::ExprMethodCall) {
        let method_str = node.method.to_string();
        let kind = match method_str.as_str() {
            "pass" => FixtureKind::Pass,
            "compile_fail" => FixtureKind::CompileFail,
            _ => return,
        };
        let Some(runner) = self.receiver_runner(&node.receiver) else {
            // The receiver isn't a recognized value, but it MAY be an
            // unregistered `use trybuild::TestCases as Foo;` alias, or a
            // `TestCases` the function receives. Surface those as
            // `discovery_unrecognized` rather than silently dropping the
            // call.
            let detail = match self.unrecognized_receiver(&node.receiver) {
                Some(Binding::Aliased) => format!(
                    ".{method_str}() called via an unregistered `use ... as` alias — \
                     register the originating constructor path via \
                     --compat-trybuild-macro so discovery can match the call site"
                ),
                Some(Binding::Parameter) => format!(
                    ".{method_str}() called on a `TestCases` this function receives as a \
                     parameter — which value it is depends on the caller, so discovery \
                     cannot tell which trybuild run registers the fixture"
                ),
                _ => return,
            };
            let call_site = self.make_call_site(&node.method);
            self.unrecognized.push(DiscoveryUnrecognized {
                file: call_site.file,
                line: call_site.line,
                detail,
            });
            return;
        };
        let call_site = self.make_call_site(&node.method);
        match Self::extract_string_literal_arg(node) {
            Some(literal) => {
                self.hits.push(VisitorHit {
                    kind,
                    literal,
                    call_site,
                    runner,
                });
            }
            None => {
                self.unrecognized.push(DiscoveryUnrecognized {
                    file: call_site.file,
                    line: call_site.line,
                    detail: format!(
                        "non-literal or multi-argument call to .{method_str}() — \
                         only `<TestCases>.{method_str}(\"<path>\")` is recognized"
                    ),
                });
            }
        }
    }

    /// Record `node` (an item gated by `#[cfg]` / `#[cfg_attr]`) as
    /// unrecognized; returns whether it was gated.
    fn skip_cfg_gated(&mut self, attrs: &[syn::Attribute], what: &str, ident: &syn::Ident) -> bool {
        let Some(cfg_attr) = find_cfg_attribute(attrs) else {
            return false;
        };
        let attr_kind = if cfg_attr.meta.path().is_ident("cfg_attr") {
            "cfg_attr"
        } else {
            "cfg"
        };
        self.unrecognized.push(DiscoveryUnrecognized {
            file: self.current_file.to_path_buf(),
            line: ident.span().start().line.max(1),
            detail: format!(
                "{what} `{ident}` is cfg-gated (`#[{attr_kind}(...)]`); trybuild discovery \
                 cannot evaluate the cfg without resolution. Treat as unrecognized."
            ),
        });
        true
    }

    /// Walk a function or method: `#[test]` marks its calls, its
    /// parameters are bound (a `TestCases` parameter as
    /// [`Binding::Parameter`]), and the locals around it are not visible.
    fn visit_function(
        &mut self,
        attrs: &[syn::Attribute],
        sig: &syn::Signature,
        walk: impl FnOnce(&mut Self),
    ) {
        let saved_enclosing = self.enclosing_test_fn.take();
        if is_test_attribute(attrs) {
            self.enclosing_test_fn = Some(sig.ident.to_string());
        }
        self.scoped(ScopeKind::Item, |visitor| {
            for input in &sig.inputs {
                if let syn::FnArg::Typed(typed) = input {
                    let binding = if type_is_testcases(&typed.ty) {
                        Binding::Parameter
                    } else {
                        Binding::Other
                    };
                    for name in pattern_names(&typed.pat) {
                        visitor.bind(name, binding.clone());
                    }
                }
            }
            walk(visitor);
        });
        self.enclosing_test_fn = saved_enclosing;
    }
}

/// Every name `pat` binds.
fn pattern_names(pat: &syn::Pat) -> Vec<String> {
    struct Names(Vec<String>);
    impl<'ast> Visit<'ast> for Names {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.0.push(node.ident.to_string());
            syn::visit::visit_pat_ident(self, node);
        }
    }
    let mut names = Names(Vec::new());
    names.visit_pat(pat);
    names.0
}

/// Whether `ty`, through references, is a path ending in `TestCases`.
fn type_is_testcases(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::Reference(reference) => type_is_testcases(&reference.elem),
        syn::Type::Paren(paren) => type_is_testcases(&paren.elem),
        syn::Type::Group(group) => type_is_testcases(&group.elem),
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "TestCases"),
        _ => false,
    }
}

/// Whether `expr` (an `if` or `while` condition) contains a `let`, whose
/// bindings are visible in the body only.
fn condition_binds(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Let(_) => true,
        syn::Expr::Binary(binary) if matches!(binary.op, syn::BinOp::And(_)) => {
            condition_binds(&binary.left) || condition_binds(&binary.right)
        }
        syn::Expr::Paren(paren) => condition_binds(&paren.expr),
        syn::Expr::Group(group) => condition_binds(&group.expr),
        _ => false,
    }
}

impl<'ast, 'a> Visit<'ast> for DiscoveryVisitor<'a> {
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        // `#[cfg(...)]`-gated functions cannot be evaluated at AST
        // time — the cfg's truth value depends on the adopter's
        // `--features` selection at `cargo build`. A function with ANY
        // `#[cfg]` / `#[cfg_attr]` attribute is therefore recorded as
        // `discovery_unrecognized` and its body is NOT descended into.
        // Under-discovery (with operator visibility) is the safe
        // failure mode: a feature-disabled trybuild call would
        // otherwise produce a phantom fixture in the discovery output
        // that the dispatch run could never match.
        if self.skip_cfg_gated(&node.attrs, "function", &node.sig.ident) {
            return;
        }
        self.visit_function(&node.attrs, &node.sig, move |visitor| {
            visitor.visit_block(&node.block);
        });
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        // A `#[cfg(...)]`-gated impl method cannot be evaluated at AST
        // time. Surface as `discovery_unrecognized` and skip the body.
        if self.skip_cfg_gated(&node.attrs, "function", &node.sig.ident) {
            return;
        }
        self.visit_function(&node.attrs, &node.sig, move |visitor| {
            visitor.visit_block(&node.block);
        });
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if self.skip_cfg_gated(&node.attrs, "function", &node.sig.ident) {
            return;
        }
        self.visit_function(&node.attrs, &node.sig, move |visitor| {
            if let Some(block) = &node.default {
                visitor.visit_block(block);
            }
        });
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        // `#[cfg(...)]` / `#[cfg_attr(...)]` on the module itself gates
        // the ENTIRE inline body — every `use`, every `#[test] fn`,
        // every nested module. Without resolving the cfg we cannot
        // descend safely: a `#[cfg(unix)] mod tests { ... }` on Windows
        // must NOT contribute fixtures, and vice-versa.
        if self.skip_cfg_gated(&node.attrs, "module", &node.ident) {
            return;
        }
        // A module sees nothing of the scopes around it: neither their
        // bindings nor their imports.
        self.scoped(ScopeKind::Module, move |visitor| {
            syn::visit::visit_item_mod(visitor, node);
        });
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        self.scoped(ScopeKind::Block, move |visitor| {
            syn::visit::visit_block(visitor, node);
        });
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        // The initializer runs before the binding exists: `let t = t;`
        // reads the outer `t`, and a `let ... else` block cannot see the
        // new names.
        for attr in &node.attrs {
            self.visit_attribute(attr);
        }
        if let Some(init) = &node.init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        // Pattern 3 binding tracker: `let <ident> = <TestCases::new()>;`
        // binds a value discovery can name; `let <ident> = <alias>::new();`
        // one it flags; any other binding shadows.
        if let syn::Pat::Ident(pat_ident) = &node.pat
            && pat_ident.attrs.is_empty()
            && pat_ident.by_ref.is_none()
            && pat_ident.subpat.is_none()
        {
            let binding = match &node.init {
                Some(init) => match self.constructor_runner(&init.expr) {
                    Some(runner) => Binding::Receiver(runner),
                    None if self.is_aliased_testcases_constructor_expr(&init.expr) => {
                        Binding::Aliased
                    }
                    None => Binding::Other,
                },
                None => Binding::Other,
            };
            self.bind(pat_ident.ident.to_string(), binding);
        } else {
            self.bind_pattern(&node.pat);
        }
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.scoped(ScopeKind::Block, move |visitor| {
            for input in &node.inputs {
                visitor.bind_pattern(input);
            }
            visitor.visit_expr(&node.body);
        });
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        self.scoped(ScopeKind::Block, move |visitor| {
            visitor.bind_pattern(&node.pat);
            if let Some((_, guard)) = &node.guard {
                visitor.visit_expr(guard);
            }
            visitor.visit_expr(&node.body);
        });
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        // The iterator is evaluated outside the loop's bindings.
        self.visit_expr(&node.expr);
        self.scoped(ScopeKind::Block, move |visitor| {
            visitor.bind_pattern(&node.pat);
            visitor.visit_block(&node.body);
        });
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        if !condition_binds(&node.cond) {
            syn::visit::visit_expr_if(self, node);
            return;
        }
        // `if let` bindings are visible in the `then` block only.
        self.scoped(ScopeKind::Block, move |visitor| {
            visitor.visit_expr(&node.cond);
            visitor.visit_block(&node.then_branch);
        });
        if let Some((_, else_branch)) = &node.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        if !condition_binds(&node.cond) {
            syn::visit::visit_expr_while(self, node);
            return;
        }
        self.scoped(ScopeKind::Block, move |visitor| {
            visitor.visit_expr(&node.cond);
            visitor.visit_block(&node.body);
        });
    }

    fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
        // Inside an `if` / `while` condition: the scrutinee first, then
        // the pattern's names, in the scope the caller opened.
        self.visit_expr(&node.expr);
        self.bind_pattern(&node.pat);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        // Pattern 1 (and pattern 3 terminal): direct `TestCases::new`
        // chain or local-binding chain.
        self.try_record_terminal_call(node);
        // Descend into the receiver and args so nested chains (e.g.
        // `t.pass("a").compile_fail("b")`) still surface every
        // terminal.
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        // syn 2.0: `ItemMacro` covers BOTH `macro_rules! name { ... }`
        // definitions AND module-level invocations like `make_tests!();`.
        // The two are distinguished by `node.ident`: a definition carries
        // `Some(name)` (the `example` in `macro_rules! example { ... }`),
        // an invocation carries `None`. Only invocations are unrecognized
        // for §3.2.1 purposes — a `macro_rules!` definition is a local
        // helper and naming it would generate spurious operator noise.
        if node.ident.is_some() {
            syn::visit::visit_item_macro(self, node);
            return;
        }

        // §3.2.1: macro-generated invocations like `make_tests!();` at
        // module level surface as a single `discovery_unrecognized`
        // entry naming the macro's file + line; the visitor cannot
        // expand macros at AST time and so cannot tell whether the
        // macro wraps a trybuild call or does something unrelated.
        // Adopters with macro-wrapped trybuild invocations register
        // the wrapper's expanded constructor path via
        // `--compat-trybuild-macro`.
        let path_str = path_segments_string(&node.mac.path);
        // The bang token (`!`) is the most precise span for the macro
        // invocation; it sits right next to the macro name.
        let line = node.mac.bang_token.span.start().line.max(1);
        self.unrecognized.push(DiscoveryUnrecognized {
            file: self.current_file.to_path_buf(),
            line,
            detail: format!(
                "macro invocation `{path_str}!` at module level is not a recognized \
                 trybuild shape (discovery operates on the source AST, not on \
                 post-expansion tokens)"
            ),
        });
        syn::visit::visit_item_macro(self, node);
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        // A `#[cfg(...)]`-gated type alias is NOT materially present
        // when the cfg is disabled at adopter build time. Surfacing
        // `discovery_unrecognized` for an item that does not exist in
        // the compiled crate is noise — the operator cannot act on it.
        if find_cfg_attribute(&node.attrs).is_some() {
            return;
        }

        // `type Foo = trybuild::TestCases;` — a type alias is out of
        // scope: type resolution is non-syntactic and the visitor
        // operates on the source AST. If the adopter writes a type
        // alias whose RHS ends in `TestCases`, surface a
        // `discovery_unrecognized` entry so the operator knows the
        // 'Foo::new()' call site will be silently dropped.
        if let syn::Type::Path(p) = &*node.ty
            && p.qself.is_none()
            && let Some(last) = p.path.segments.last()
            && last.ident == "TestCases"
        {
            let alias_ident = node.ident.to_string();
            let rhs = path_segments_string(&p.path);
            let line = node.ident.span().start().line.max(1);
            self.unrecognized.push(DiscoveryUnrecognized {
                file: self.current_file.to_path_buf(),
                line,
                detail: format!(
                    "type alias `{alias_ident} = {rhs}` is not recognized; trybuild detection \
                     requires the canonical `trybuild::TestCases::new()` form OR a registered \
                     `--compat-trybuild-macro` alias for the alias's `::new` path"
                ),
            });
        }
        syn::visit::visit_item_type(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        // A `#[cfg(...)]`-gated `use` declaration is NOT in scope at
        // adopter build time when the cfg is disabled. Recording it
        // could recognize (or flag) a call gated under another cfg arm;
        // skipping it leaves such a call unrecognized, the safe
        // under-discovery outcome.
        if find_cfg_attribute(&node.attrs).is_some() {
            return;
        }

        // Two flavors of `use` are interesting here:
        //
        // 1. `use trybuild::TestCases as <name>;` (or any path ending
        //    in `TestCases as <name>;`): recorded as an alias, so a
        //    call through it is flagged unless the adopter registers it.
        // 2. `use trybuild::TestCases;` (no rename): the strict
        //    `prefix == ["trybuild"]` shape makes `TestCases::new()` in
        //    scope a recognized constructor.
        let scope = self.innermost();
        let mut sink = UseTreeSink {
            renamed: &mut scope.aliased,
            imported: &mut scope.imported,
        };
        collect_use_for_testcases(
            &node.tree,
            /* prefix */ Vec::new(),
            /* leading_colon */ node.leading_colon.is_some(),
            &mut sink,
        );
        syn::visit::visit_item_use(self, node);
    }
}

/// Returns `true` when any attribute in `attrs` is `#[test]`. Recognized
/// shapes: `#[test]` (single segment), `::test`, `core::test`. The
/// strict-syntactic match is the same one libtest uses on the
/// proc-macro path.
fn is_test_attribute(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.meta.path().is_ident("test") {
            return true;
        }
        let segments = path_segments_string(attr.meta.path());
        matches!(
            segments.as_str(),
            "test" | "::test" | "core::test" | "::core::test" | "std::test" | "::std::test"
        )
    })
}

/// Returns the cfg-gating attribute (if any) on `attrs`. Recognized
/// shapes: `#[cfg(...)]` and `#[cfg_attr(...)]` in their unqualified
/// (single-segment) form. Qualified forms (`::core::cfg`, etc.) are not
/// expected in user code — `cfg` is a built-in attribute, not a
/// re-exported item — and would not trigger here, but if a downstream
/// adopter writes one the under-discovery cost is the same as the
/// unguarded body walk.
///
/// Returned reference points into `attrs` so the caller can render the
/// attribute's textual form into the `discovery_unrecognized` detail.
fn find_cfg_attribute(attrs: &[syn::Attribute]) -> Option<&syn::Attribute> {
    attrs.iter().find(|attr| {
        let path = attr.meta.path();
        path.is_ident("cfg") || path.is_ident("cfg_attr")
    })
}

/// Render a `syn::Path` as a `::`-separated string. The leading `::`
/// (if `path.leading_colon` is set) is preserved. Path arguments
/// (`<T>`) are stripped — the discovery pass cares about identity, not
/// generic instantiation.
fn path_segments_string(path: &syn::Path) -> String {
    let mut s = String::new();
    if path.leading_colon.is_some() {
        s.push_str("::");
    }
    for (i, seg) in path.segments.iter().enumerate() {
        if i > 0 {
            s.push_str("::");
        }
        s.push_str(&seg.ident.to_string());
    }
    s
}

/// Returns `true` when `path` has no leading `::` and its segment
/// idents match `expected` element-wise. Borrowing comparison —
/// avoids the `String` allocation that `path_segments_string` would
/// otherwise force on every `Expr::Path` node in the visitor's hot
/// path.
fn path_matches_segments(path: &syn::Path, expected: &[&str]) -> bool {
    if path.leading_colon.is_some() || path.segments.len() != expected.len() {
        return false;
    }
    path.segments
        .iter()
        .zip(expected.iter())
        .all(|(seg, exp)| seg.ident == *exp)
}

/// `String`-segment variant of [`path_matches_segments`] for the
/// pre-computed `--compat-trybuild-macro` alias tables on
/// [`DiscoveryVisitor`].
fn path_matches_string_segments(path: &syn::Path, expected: &[String]) -> bool {
    if path.leading_colon.is_some() || path.segments.len() != expected.len() {
        return false;
    }
    path.segments
        .iter()
        .zip(expected.iter())
        .all(|(seg, exp)| seg.ident == *exp.as_str())
}

/// Mutable sinks for [`collect_use_for_testcases`].
///
/// Keeping the two sets behind one borrow rather than two parallel
/// `&mut` borrows lets the walker stay recursive on a single helper
/// without aliasing the visitor's `&mut self` across separate fields.
struct UseTreeSink<'a> {
    /// Receives renamed locals (`use ... TestCases as <name>;`).
    /// Populated regardless of the prefix shape — the adopter may
    /// have a re-export chain; the spec's alias-detection signal is
    /// the trailing `TestCases` ident.
    renamed: &'a mut BTreeSet<String>,
    /// Receives no-rename canonical imports (`use trybuild::TestCases;`).
    /// ONLY populated when the prefix is exactly `["trybuild"]` so a
    /// `use somelib::TestCases;` is NOT silently treated as canonical.
    imported: &'a mut BTreeSet<String>,
}

/// Walk a `syn::UseTree` and record:
///
/// - `<path-ending-in-TestCases> as <local>` renames into
///   `sink.renamed` (later flagged as `discovery_unrecognized` at the
///   terminal-call site).
/// - `trybuild::TestCases` no-rename imports into `sink.imported`
///   (the canonical idiom; the local `<name>::new()` call site is
///   then RECOGNIZED as a fixture).
///
/// `prefix` accumulates the parent `UsePath` segments as the walk
/// descends so `use trybuild::TestCases;` produces `prefix =
/// ["trybuild"]` at the `UseTree::Name { ident: "TestCases" }` leaf.
/// `_leading_colon` is reserved for future absolute-path variants
/// (`use ::trybuild::TestCases;`); discovery records either shape
/// indiscriminately because the spec's signal is the trailing
/// `TestCases` segment.
fn collect_use_for_testcases(
    tree: &syn::UseTree,
    prefix: Vec<String>,
    _leading_colon: bool,
    sink: &mut UseTreeSink<'_>,
) {
    match tree {
        syn::UseTree::Path(path) => {
            let mut next = prefix;
            next.push(path.ident.to_string());
            collect_use_for_testcases(&path.tree, next, _leading_colon, sink);
        }
        syn::UseTree::Rename(rename) => {
            // `use <prefix>::<rename.ident> as <rename.rename>;`
            // Only renames whose source ident is `TestCases` are
            // recorded; the prefix is not constrained (the adopter may
            // have a re-export chain).
            if rename.ident == "TestCases" && !prefix.is_empty() {
                sink.renamed.insert(rename.rename.to_string());
            }
        }
        syn::UseTree::Group(group) => {
            for item in &group.items {
                collect_use_for_testcases(item, prefix.clone(), _leading_colon, sink);
            }
        }
        syn::UseTree::Name(name) => {
            // `use <prefix>::<name>;` — recognized strictly: the
            // trailing ident must be `TestCases` AND the prefix must be
            // exactly `["trybuild"]`.
            if name.ident == "TestCases" && prefix.as_slice() == ["trybuild"] {
                sink.imported.insert(name.ident.to_string());
            }
        }
        // `Glob` (`use foo::*;`): nothing to record — `TestCases` is
        // not named explicitly so we cannot identify the local.
        syn::UseTree::Glob(_) => {}
    }
}

// -----------------------------------------------------------------
// Paths and globs, resolved as trybuild resolves them (no regex, no
// `glob` crate)
// -----------------------------------------------------------------

/// `shown` as it is on disk: joined to the package root when relative.
fn on_disk(package_root: &Path, shown: &Path) -> PathBuf {
    if shown.is_absolute() {
        shown.to_path_buf()
    } else {
        package_root.join(shown)
    }
}

/// The paths a registered `literal` names, as trybuild resolves it run
/// from `package_root`: a literal containing `*` is a glob (see
/// [`expand_glob`]); any other names one path, when something is there.
/// An empty vector when nothing matches.
///
/// # Errors
///
/// A description, for a `discovery_unrecognized` entry, of a glob compat
/// cannot expand (`**`, a pattern the `glob` crate rejects, a path it
/// cannot inspect), or of a literal whose path compat cannot inspect (an
/// error that does not say nothing is there: what is there, if anything,
/// is unknown, so neither its presence nor its absence is taken for
/// granted).
fn registered_paths(package_root: &Path, literal: &str) -> Result<Vec<RegisteredPath>, String> {
    if literal.contains('*') {
        return Ok(expand_glob(package_root, literal)?
            .into_iter()
            .map(|shown| RegisteredPath {
                on_disk: on_disk(package_root, &shown),
                shown,
                from_glob: true,
            })
            .collect());
    }
    let shown = PathBuf::from(literal);
    let path = on_disk(package_root, &shown);
    // Anything there — even a link to nothing — is what trybuild would
    // try to compile; whether compat can run it is decided later.
    if !entry_exists(&path).map_err(|e| {
        format!(
            "compat cannot inspect `{}`, which `{literal}` names: {e}",
            path.display()
        )
    })? {
        return Ok(Vec::new());
    }
    Ok(vec![RegisteredPath {
        on_disk: path,
        shown,
        from_glob: false,
    }])
}

/// Whether an inspection error says nothing is there: not found, or a
/// path through something that is not a directory (`a.rs/x.rs`).
fn nothing_there(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Whether anything — a file, a directory, a link even to nothing — is
/// at `path`.
///
/// # Errors
///
/// The error of inspecting `path` when it does not say nothing is there
/// (see [`nothing_there`]): whether something is there is then unknown.
fn entry_exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if nothing_there(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `path` is a directory, following a link at it.
///
/// # Errors
///
/// The error of inspecting it when it does not say nothing is there
/// (nothing there, or a link to nothing, is no directory).
fn is_directory(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(e) if nothing_there(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Expand the glob `pattern` from `package_root` as the `glob` crate
/// (which trybuild uses) expands it from the current directory, and as
/// trybuild orders the result: the paths, sorted, spelled as `glob`
/// spells them (`./tests/*.rs` gives `tests/a.rs`).
///
/// # Errors
///
/// A description, for a `discovery_unrecognized` entry, of a pattern the
/// `glob` crate rejects, one with `**` (recursive directories, which
/// compat does not expand), one ending in a separator (it matches only
/// directories), a directory that cannot be read, a path that cannot be
/// inspected (an error that does not say nothing is there), or an entry the pattern
/// would match whose name is not UTF-8. `glob` passes over the last two
/// without a word — as if nothing were there, and so does trybuild — so
/// compat reports them rather than leave a fixture out of the comparison
/// silently.
fn expand_glob(package_root: &Path, pattern: &str) -> Result<Vec<PathBuf>, String> {
    GlobPattern::parse(pattern)
        .map_err(|msg| format!("glob `{pattern}` is not a pattern trybuild can expand: {msg}"))?;
    if pattern.ends_with(std::path::is_separator) {
        return Err(format!(
            "glob `{pattern}` ends in a separator, so it matches only directories, never a \
             fixture file"
        ));
    }

    // The root, as `glob` finds it: a leading root (and, on Windows, a
    // prefix), if any; the components after it are matched one by one.
    let mut components = Path::new(pattern).components().peekable();
    while matches!(
        components.peek(),
        Some(std::path::Component::Prefix(_) | std::path::Component::RootDir)
    ) {
        components.next();
    }
    let rest: PathBuf = components.map(|c| c.as_os_str()).collect();
    let normalized: PathBuf = Path::new(pattern).iter().collect();
    let root_len = normalized
        .as_os_str()
        .len()
        .saturating_sub(rest.as_os_str().len());
    let (scope, tail) = if root_len > 0 {
        (
            PathBuf::from(pattern.get(..root_len).unwrap_or(pattern)),
            pattern.get(root_len..).unwrap_or(""),
        )
    } else {
        (PathBuf::from("."), pattern)
    };
    let segments = tail
        .split_terminator(std::path::is_separator)
        .map(GlobPattern::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|msg| format!("glob `{pattern}` is not a pattern trybuild can expand: {msg}"))?;
    if segments.iter().any(|segment| segment.is_recursive) {
        return Err(format!(
            "glob `{pattern}` uses `**`, which compat discovery does not support"
        ));
    }
    if segments.is_empty() {
        return Ok(Vec::new());
    }

    let mut found: Vec<PathBuf> = Vec::new();
    walk_glob(package_root, &segments, 0, &scope, &mut found)
        .map_err(|problem| format!("glob `{pattern}`: {problem}"))?;
    found.sort();
    found.dedup();
    Ok(found)
}

/// One step of [`expand_glob`]: match `segments[index]` under `path` (as
/// `glob` spells it) and record what the last segment matches.
fn walk_glob(
    package_root: &Path,
    segments: &[GlobPattern],
    index: usize,
    path: &Path,
    found: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let Some(segment) = segments.get(index) else {
        return Ok(());
    };
    let last = index + 1 == segments.len();
    let here = on_disk(package_root, path);
    let is_dir = is_directory(&here)
        .map_err(|e| format!("compat cannot inspect `{}`: {e}", here.display()))?;
    let current = path == Path::new(".");
    let next = |found: &mut Vec<PathBuf>, next_path: PathBuf| -> Result<(), String> {
        if last {
            found.push(next_path);
            Ok(())
        } else {
            walk_glob(package_root, segments, index + 1, &next_path, found)
        }
    };

    if !segment.has_metachars {
        // A literal segment: no directory listing, just the entry.
        let literal = segment.original.as_str();
        let special = literal == "." || literal == "..";
        let next_path = if current {
            PathBuf::from(literal)
        } else {
            path.join(literal)
        };
        let target = on_disk(package_root, &next_path);
        let exists = if special {
            is_dir
        } else {
            entry_exists(&target)
                .map_err(|e| format!("compat cannot inspect `{}`: {e}", target.display()))?
        };
        if exists {
            next(found, next_path)?;
        }
        return Ok(());
    }
    if !is_dir {
        return Ok(());
    }
    let entries =
        std::fs::read_dir(&here).map_err(|e| format!("walk error in `{}`: {e}", here.display()))?;
    let mut names: Vec<OsString> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("walk entry error in `{}`: {e}", here.display()))?;
        names.push(entry.file_name());
    }
    names.sort();
    for name in names {
        // `glob` never matches a name that is not UTF-8 (nor, so, does
        // trybuild run it); one the pattern would match is reported, not
        // left out silently.
        let Some(text) = name.to_str() else {
            if segment.matches(&name.to_string_lossy()) {
                return Err(format!(
                    "it would match `{}`, whose name is not UTF-8, which glob expansion (and so \
                     trybuild) passes over; rename the entry",
                    here.join(&name).display()
                ));
            }
            continue;
        };
        if segment.matches(text) {
            let next_path = if current {
                PathBuf::from(&name)
            } else {
                path.join(&name)
            };
            next(found, next_path)?;
        }
    }
    // `.` and `..` match only a segment that starts with a literal `.`.
    if segment.tokens.first() == Some(&GlobToken::Char('.')) {
        for special in [".", ".."] {
            if segment.matches(special) {
                next(found, path.join(special))?;
            }
        }
    }
    Ok(())
}

/// One token of a glob pattern, as the `glob` crate reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GlobToken {
    Char(char),
    AnyChar,
    AnySequence,
    AnyRecursiveSequence,
    AnyWithin(Vec<CharSpecifier>),
    AnyExcept(Vec<CharSpecifier>),
}

/// One member of a `[...]` set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharSpecifier {
    Single(char),
    Range(char, char),
}

/// How a (sub)pattern fared against a name, as in the `glob` crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchResult {
    Match,
    SubPatternDoesntMatch,
    EntirePatternDoesntMatch,
}

/// A glob pattern, parsed with the `glob` crate's rules and matched with
/// the options trybuild uses (its defaults: case-sensitive, `*` and `?`
/// match a leading `.`). trybuild expands globs with that crate; compat
/// reimplements its matching so it names exactly the files trybuild runs
/// without depending on it.
#[derive(Debug, Clone)]
struct GlobPattern {
    original: String,
    tokens: Vec<GlobToken>,
    is_recursive: bool,
    has_metachars: bool,
}

impl GlobPattern {
    /// Parse `pattern` as `glob::Pattern::new` does.
    ///
    /// # Errors
    ///
    /// The `glob` crate's message for `***` (or longer), a `**` that is
    /// not a whole path component, or a `[` that opens no valid set.
    fn parse(pattern: &str) -> Result<Self, String> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut tokens = Vec::new();
        let mut is_recursive = false;
        let mut has_metachars = false;
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '?' => {
                    has_metachars = true;
                    tokens.push(GlobToken::AnyChar);
                    i += 1;
                }
                '*' => {
                    has_metachars = true;
                    let old = i;
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    let count = i - old;
                    if count > 2 {
                        return Err("wildcards are either regular `*` or recursive `**`".into());
                    }
                    if count == 2 {
                        // `**` must be a whole path component.
                        let starts_component = old == 0 || std::path::is_separator(chars[old - 1]);
                        if !starts_component {
                            return Err(
                                "recursive wildcards must form a single path component".into()
                            );
                        }
                        if i < chars.len() && std::path::is_separator(chars[i]) {
                            i += 1;
                        } else if i != chars.len() {
                            return Err(
                                "recursive wildcards must form a single path component".into()
                            );
                        }
                        if tokens.last() != Some(&GlobToken::AnyRecursiveSequence) {
                            is_recursive = true;
                            tokens.push(GlobToken::AnyRecursiveSequence);
                        }
                    } else {
                        tokens.push(GlobToken::AnySequence);
                    }
                }
                '[' => {
                    has_metachars = true;
                    if i + 4 <= chars.len() && chars[i + 1] == '!' {
                        if let Some(j) = chars[i + 3..].iter().position(|c| *c == ']') {
                            let set = &chars[i + 2..i + 3 + j];
                            tokens.push(GlobToken::AnyExcept(parse_char_specifiers(set)));
                            i += j + 4;
                            continue;
                        }
                    } else if i + 3 <= chars.len()
                        && chars[i + 1] != '!'
                        && let Some(j) = chars[i + 2..].iter().position(|c| *c == ']')
                    {
                        let set = &chars[i + 1..i + 2 + j];
                        tokens.push(GlobToken::AnyWithin(parse_char_specifiers(set)));
                        i += j + 3;
                        continue;
                    }
                    return Err("invalid range pattern".into());
                }
                c => {
                    tokens.push(GlobToken::Char(c));
                    i += 1;
                }
            }
        }
        Ok(Self {
            original: pattern.to_string(),
            tokens,
            is_recursive,
            has_metachars,
        })
    }

    /// Whether `name` (one path component) matches the whole pattern.
    fn matches(&self, name: &str) -> bool {
        self.matches_from(true, name.chars(), 0) == MatchResult::Match
    }

    /// `glob::Pattern::matches_from`, with trybuild's options.
    fn matches_from(
        &self,
        mut follows_separator: bool,
        mut file: std::str::Chars<'_>,
        i: usize,
    ) -> MatchResult {
        for (ti, token) in self.tokens[i..].iter().enumerate() {
            if matches!(
                token,
                GlobToken::AnySequence | GlobToken::AnyRecursiveSequence
            ) {
                // The empty match first, then one more character at a
                // time.
                match self.matches_from(follows_separator, file.clone(), i + ti + 1) {
                    MatchResult::SubPatternDoesntMatch => {}
                    m => return m,
                }
                while let Some(c) = file.next() {
                    follows_separator = std::path::is_separator(c);
                    if *token == GlobToken::AnyRecursiveSequence && !follows_separator {
                        continue;
                    }
                    match self.matches_from(follows_separator, file.clone(), i + ti + 1) {
                        MatchResult::SubPatternDoesntMatch => {}
                        m => return m,
                    }
                }
                // As in `glob`, an exhausted name moves on to the next
                // token, which then fails or matches the empty rest.
                continue;
            }
            let Some(c) = file.next() else {
                return MatchResult::EntirePatternDoesntMatch;
            };
            let matched = match token {
                GlobToken::AnyChar => true,
                GlobToken::AnyWithin(set) => in_char_specifiers(set, c),
                GlobToken::AnyExcept(set) => !in_char_specifiers(set, c),
                GlobToken::Char(expected) => chars_eq(c, *expected),
                // Handled above.
                GlobToken::AnySequence | GlobToken::AnyRecursiveSequence => false,
            };
            if !matched {
                return MatchResult::SubPatternDoesntMatch;
            }
            follows_separator = std::path::is_separator(c);
        }
        if file.next().is_none() {
            MatchResult::Match
        } else {
            MatchResult::SubPatternDoesntMatch
        }
    }
}

/// The members of a `[...]` set, as `glob` reads them: `a-z` is a range,
/// anything else one character.
fn parse_char_specifiers(chars: &[char]) -> Vec<CharSpecifier> {
    let mut specifiers = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if i + 3 <= chars.len() && chars[i + 1] == '-' {
            specifiers.push(CharSpecifier::Range(chars[i], chars[i + 2]));
            i += 3;
        } else {
            specifiers.push(CharSpecifier::Single(chars[i]));
            i += 1;
        }
    }
    specifiers
}

/// Whether `c` is in the set `specifiers`.
fn in_char_specifiers(specifiers: &[CharSpecifier], c: char) -> bool {
    specifiers.iter().any(|specifier| match *specifier {
        CharSpecifier::Single(single) => chars_eq(c, single),
        CharSpecifier::Range(start, end) => start <= c && c <= end,
    })
}

/// Case-sensitive character equality, as `glob` compares; on Windows any
/// two separators are equal.
fn chars_eq(a: char, b: char) -> bool {
    (cfg!(windows) && std::path::is_separator(a) && std::path::is_separator(b)) || a == b
}

/// Whether the single path segment `name` matches the glob segment
/// `pattern`, with the `glob` crate's rules (see [`GlobPattern`]): `?`,
/// `*`, and `[...]` / `[!...]` sets with ranges. A pattern `glob` rejects,
/// or bytes that are not UTF-8, match nothing.
///
/// `pub(super)` so the workspace-member resolver in `overlay.rs` matches
/// `[workspace.members]` globs (which Cargo expands with the same crate)
/// by the same rules.
pub(super) fn glob_segment_matches(pattern: &[u8], name: &[u8]) -> bool {
    let (Ok(pattern), Ok(name)) = (std::str::from_utf8(pattern), std::str::from_utf8(name)) else {
        return false;
    };
    GlobPattern::parse(pattern).is_ok_and(|pattern| pattern.matches(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::report;
    use std::path::Path;

    #[test]
    fn glob_segment_matches_star() {
        assert!(glob_segment_matches(b"*.rs", b"foo.rs"));
        assert!(glob_segment_matches(b"*.rs", b".rs")); // empty match is OK
        assert!(!glob_segment_matches(b"*.rs", b"foo.txt"));
        assert!(glob_segment_matches(b"*", b"anything"));
    }

    #[test]
    fn glob_segment_matches_question_mark() {
        assert!(glob_segment_matches(b"foo?.rs", b"foo1.rs"));
        assert!(glob_segment_matches(b"foo?.rs", b"fooX.rs"));
        assert!(!glob_segment_matches(b"foo?.rs", b"foo.rs"));
        assert!(!glob_segment_matches(b"foo?.rs", b"foo12.rs"));
    }

    #[test]
    fn glob_segment_matches_character_class() {
        assert!(glob_segment_matches(b"fix[abc].rs", b"fixa.rs"));
        assert!(glob_segment_matches(b"fix[abc].rs", b"fixb.rs"));
        assert!(glob_segment_matches(b"fix[abc].rs", b"fixc.rs"));
        assert!(!glob_segment_matches(b"fix[abc].rs", b"fixd.rs"));
    }

    #[test]
    fn glob_segment_matches_literal_dot_in_pattern() {
        // `.` is a literal byte; matches only itself.
        assert!(glob_segment_matches(b"foo.rs", b"foo.rs"));
        assert!(!glob_segment_matches(b"foo.rs", b"fooArs"));
    }

    #[test]
    fn glob_segment_matches_combined_star_class() {
        assert!(glob_segment_matches(b"*[xy].rs", b"foox.rs"));
        assert!(glob_segment_matches(b"*[xy].rs", b"fooy.rs"));
        assert!(!glob_segment_matches(b"*[xy].rs", b"fooz.rs"));
    }

    /// Sets are read as the `glob` crate reads them: ranges, negation, a
    /// `]` right after the opening bracket, and `-` at either end.
    #[test]
    fn glob_sets_follow_the_glob_crate() {
        assert!(glob_segment_matches(b"fix[a-c].rs", b"fixb.rs"));
        assert!(!glob_segment_matches(b"fix[a-c].rs", b"fix-.rs"));
        assert!(!glob_segment_matches(b"fix[a-c].rs", b"fixd.rs"));
        assert!(glob_segment_matches(b"fix[!a].rs", b"fixb.rs"));
        assert!(!glob_segment_matches(b"fix[!a].rs", b"fixa.rs"));
        assert!(glob_segment_matches(b"[]]x", b"]x"));
        assert!(glob_segment_matches(b"[!]]x", b"ax"));
        assert!(!glob_segment_matches(b"[!]]x", b"]x"));
        assert!(glob_segment_matches(b"x[a-]", b"x-"));
    }

    /// `*` and `?` match a leading `.` (trybuild uses the crate's default
    /// options), and matching is by character, not byte.
    #[test]
    fn glob_wildcards_match_leading_dots_and_characters() {
        assert!(glob_segment_matches(b"*.rs", b".hidden.rs"));
        assert!(glob_segment_matches(b"?a.rs", b".a.rs"));
        assert!(glob_segment_matches("?.rs".as_bytes(), "é.rs".as_bytes()));
    }

    /// Patterns the `glob` crate rejects are rejected, and match nothing.
    #[test]
    fn glob_patterns_the_crate_rejects_are_errors() {
        for pattern in ["***", "a**", "**b", "x[", "x[!]", "x[]"] {
            assert!(GlobPattern::parse(pattern).is_err(), "{pattern}");
            assert!(!glob_segment_matches(pattern.as_bytes(), b"x"), "{pattern}");
        }
        assert!(GlobPattern::parse("**").unwrap().is_recursive);
        assert!(!GlobPattern::parse("plain.rs").unwrap().has_metachars);
    }

    #[test]
    fn path_segments_string_no_leading() {
        let p: syn::Path = syn::parse_str("trybuild::TestCases::new").unwrap();
        assert_eq!(path_segments_string(&p), "trybuild::TestCases::new");
    }

    #[test]
    fn path_segments_string_with_leading() {
        let p: syn::Path = syn::parse_str("::trybuild::TestCases::new").unwrap();
        assert_eq!(path_segments_string(&p), "::trybuild::TestCases::new");
    }

    #[test]
    fn is_test_attribute_bare() {
        let attr: syn::Attribute = syn::parse_quote!(#[test]);
        assert!(is_test_attribute(&[attr]));
    }

    #[test]
    fn is_test_attribute_qualified() {
        let attr: syn::Attribute = syn::parse_quote!(#[core::test]);
        assert!(is_test_attribute(&[attr]));
    }

    #[test]
    fn is_test_attribute_rejects_other() {
        let attr: syn::Attribute = syn::parse_quote!(#[cfg(test)]);
        assert!(!is_test_attribute(&[attr]));
    }

    fn envelope_with_mismatch_fixture(fixture: String) -> report::CompatEnvelope {
        report::CompatEnvelope {
            schema_version: 1,
            mode: "compat".into(),
            crate_name: "demo".into(),
            commit: String::new(),
            commands: report::Commands {
                baseline: "cargo test".into(),
                lihaaf: "cargo lihaaf --compat --compat-root .".into(),
            },
            results: report::Results {
                baseline: report::BaselineCounts {
                    pass: 0,
                    fail: 1,
                    unknown_count: 0,
                    exit_code: 0,
                    dur_ms: 0,
                },
                lihaaf: report::LihaafCounts {
                    pass: 0,
                    fail: 0,
                    exit_code: 0,
                    dur_ms: 0,
                    toolchain: "rustc 1.95.0 (abc 2026-01-01)".into(),
                },
                mismatch_count: 1,
            },
            mismatch_examples: vec![report::MismatchExample {
                fixture,
                mismatch_type: "baseline_only_fail".into(),
                notes: String::new(),
            }],
            errors: Vec::new(),
            excluded_fixtures: Vec::new(),
            generated_paths: Vec::new(),
            overlay: report::OverlayMetadata {
                generated: true,
                dropped_comments: Vec::new(),
                upstream_already_has_dylib: false,
            },
            toolchain: "rustc 1.95.0 (abc 2026-01-01)".into(),
            fixtures: Vec::new(),
        }
    }

    #[test]
    fn outside_root_absolute_fixture_does_not_serialize_as_absolute_mismatch_fixture() {
        let crate_root = tempfile::tempdir().unwrap();
        let outside_root = tempfile::tempdir().unwrap();
        let tests_dir = crate_root.path().join("tests");
        std::fs::create_dir(&tests_dir).unwrap();

        let outside_fixture = outside_root.path().join("external.rs");
        std::fs::write(&outside_fixture, "fn main() {}\n").unwrap();
        std::fs::write(
            tests_dir.join("trybuild.rs"),
            format!(
                r#"
#[test]
fn ui() {{
    trybuild::TestCases::new().compile_fail("{}");
}}
"#,
                outside_fixture.display()
            ),
        )
        .unwrap();

        let output = discover(crate_root.path(), &[]).unwrap();
        assert_eq!(output.fixtures.len(), 1);
        assert!(
            output.fixtures[0]
                .unsupported
                .as_deref()
                .is_some_and(|why| why.contains("outside the repository root")),
            "{:?}",
            output.fixtures[0]
        );
        let fixture = output.fixtures[0].relative_path.clone();
        assert!(
            !Path::new(&fixture).is_absolute(),
            "discovery must not hand an absolute fixture path to the envelope; got `{fixture}`"
        );

        let mut envelope = envelope_with_mismatch_fixture(fixture);
        let report_path = crate_root.path().join("compat-report.json");
        report::write_envelope(&mut envelope, &report_path).unwrap();
        let text = std::fs::read_to_string(report_path).unwrap();

        assert!(
            !text.contains(r#""fixture": "/"#),
            "mismatch_examples[].fixture must not serialize as an absolute POSIX path; got:\n{text}"
        );
        assert!(
            text.contains(r#""fixture": "outside-base/"#),
            "out-of-root absolute fixtures must use the explicit non-absolute fallback; got:\n{text}"
        );
    }
}
