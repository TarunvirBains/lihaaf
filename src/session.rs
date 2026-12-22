//! Session lifecycle and command flow.
//!
//! ## Orchestration
//!
//! `run` follows a staged flow. Failure in any stage stops immediately
//! with a report; this keeps behavior predictable. The flow maps onto:
//!
//! 1. Configuration load → [`crate::config::load`].
//! 2. Suite selection — apply `--suite` filtering across `config.suites`,
//!    then fixture discovery → [`crate::discovery::collect`] and
//!    `--filter` for every selected suite. A run that would select no
//!    fixture stops here, before it touches the target directory;
//!    `--list` stops here too, having run no Cargo or compiler command.
//! 3. The session's directory — the root of the configuration package's
//!    workspace, as Cargo reports it, whatever directory lihaaf was
//!    started in — and toolchain capture there
//!    (`crate::toolchain::capture_in`). Every Cargo and compiler run of
//!    the session starts in that directory. Then, before anything is
//!    removed or recreated (and again under the session lock), no input of
//!    the run — every suite's fixture directories, selected or not, the
//!    selected fixtures' directories and snapshot homes, the package's
//!    directory — may lie inside lihaaf's directories in the target
//!    directory, and nothing but a directory holding lihaaf's marker (see
//!    [`crate::managed_fs::OwnedDir`]) may sit at the name of one of them:
//!    `lihaaf/` is checked before the session lock it holds, the others
//!    under it.
//! 4. Checks, for every selected suite before any build: the staged
//!    suite workspace → [`crate::suite_workspace::prepare`] and the
//!    normalization root.
//! 5. Builds, for every selected suite before any fixture runs (in
//!    declared metadata order):
//!    a. Dylib build for the suite's feature set → [`crate::dylib::build`]
//!    or [`crate::suite_workspace::build`] for opted-in dev-dep
//!    collector suites, then resolution of `extern_crates` / `dev_deps`
//!    against the dependency graph that build reported, which also
//!    recreates the fixture dependency directory →
//!    [`crate::dylib::DependencyArtifacts::fixture_dependencies`].
//!    b. The managed dylib is placed in that directory first: a copy, or
//!    a link with `--use-symlink`.
//!    c. Manifest refresh — per-suite manifest path under
//!    `target/lihaaf/manifest{,-<suite>}.json`.
//! 6. Dispatch, suite by suite: toolchain drift check, then the worker
//!    pool → [`crate::worker::dispatch_pool`], then per-suite
//!    aggregation. A session-level failure here returns
//!    [`Error::Interrupted`] carrying the verdicts already reached.
//! 7. Cross-suite result aggregation → [`Report`].
//! 8. Exit → caller maps [`Report::exit_code`] to a process exit code.
//!
//! Running every check and build first means a configuration or build
//! error in any selected suite stops the session before a single fixture
//! runs or snapshot is blessed.
//!
//! ## Multi-suite
//!
//! A session always runs at least one suite (the implicit "default"
//! suite from the top-level `[package.metadata.lihaaf]` table). Adopters
//! that declare `[[package.metadata.lihaaf.suite]]` entries get an
//! independent dylib build per suite — `cargo lihaaf` without
//! `--suite` runs every defined suite in declared metadata order, and
//! `--suite NAME` (repeatable) restricts the run to the named subset.
//!
//! Each suite's build artifacts live under a suite-namespaced
//! `target/lihaaf-build{-<name>}` cargo target dir so different feature
//! sets do not thrash each other's incremental cache. The default suite
//! retains the default `target/lihaaf-build/` and `target/lihaaf/manifest.json`
//! paths so adopters who never add a named suite see no cache-key change.
//!
//! ## Why one function (and not a builder)
//!
//! The binary is the main caller and clap is the argument source, so
//! a single entry point is kept. A builder would be extra complexity for
//! the current usage model. A second consumer would warrant revisiting this.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crate::cargo_probe;
use crate::cli::Cli;
use crate::config::{self, Config, Suite};
use crate::declarations;
use crate::discovery;
use crate::dylib;
use crate::error::{Error, Outcome};
use crate::exit::ExitCode;
use crate::freshness::FreshnessSnapshot;
use crate::lock;
use crate::manifest::{self, Manifest};
use crate::normalize::NormalizationContext;
use crate::suite_workspace;
use crate::toolchain::{self, Toolchain};
use crate::util;
use crate::verdict::{FixtureResult, Unfinished, UnfinishedFixture};
use crate::worker::{self, WorkerContext};

/// Aggregate result of a session run.
///
/// Produced by [`run`]; `#[non_exhaustive]` so fields can be added in a
/// compatible release.
#[derive(Debug)]
#[non_exhaustive]
pub struct Report {
    /// Per-fixture results across every suite that ran. Ordered by
    /// suite-execution order, then lexicographically within each suite.
    ///
    /// A run that could not produce a verdict of its own — a panic inside
    /// lihaaf, say — is `WORKER_CRASHED` here. A selected fixture without
    /// a result is in [`Self::unfinished`], with the reason.
    pub results: Vec<FixtureResult>,
    /// True when at least one cleanup error accumulated. Maps onto the
    /// `CLEANUP_RESIDUE` outcome.
    pub cleanup_residue: bool,
    /// Total wall-clock for the worker pool dispatch loop across every
    /// suite that ran, in milliseconds. Excludes per-suite dylib build
    /// time and discovery so the value is comparable across single-suite
    /// and multi-suite runs.
    pub wall_ms: u64,
    /// Names of suites whose fixtures all ran, in execution order.
    /// Useful for tests and CI scripts that want to confirm a
    /// `--suite NAME` invocation routed correctly. In the report of an
    /// [`Error::Interrupted`] it lists the suites that finished before the
    /// failure (the interrupted suite's completed fixtures are in
    /// [`Self::results`]).
    pub suites_run: Vec<String>,
    /// Every selected fixture without a verdict, with the reason: empty
    /// for a session that finished; in the report of an
    /// [`Error::Interrupted`], the fixtures that did not start (in the
    /// interrupted suite and every suite after it), those whose run ended
    /// in the environment failure that stopped the session, and those
    /// whose out-of-memory retry was given up. Together with
    /// [`Self::results`] it accounts for every selected fixture exactly
    /// once.
    pub unfinished: Vec<crate::verdict::UnfinishedFixture>,
}

impl Report {
    /// Compute the binary's exit code: the most severe code of the
    /// verdicts and outcomes (spec §10.3). A fixture without a verdict
    /// ([`Self::unfinished`]) counts as `WORKER_CRASHED`, so a report never
    /// passes a fixture that did not run; for an interrupted session the
    /// outcome's code ([`Error::exit_code`]) is the session's, and it is
    /// higher.
    pub fn exit_code(&self) -> ExitCode {
        let mut code = ExitCode::Ok;
        for r in &self.results {
            code = code.merge(r.verdict.exit_code());
        }
        if !self.unfinished.is_empty() {
            code = code.merge(ExitCode::WorkerCrashed);
        }
        if self.cleanup_residue {
            code = code.merge(ExitCode::CleanupResidue);
        }
        code
    }
}

/// Run the full session.
///
/// A session runs in three phases so that a failure in one suite cannot
/// surface after another suite already ran fixtures or blessed
/// snapshots:
///
/// 1. **Checks** — for every selected suite, everything that needs no
///    Cargo build: fixture discovery and `--filter` (an empty selection
///    is `CONFIG_INVALID`), the staged suite workspace (for
///    `build_targets = ["tests"]` suites), and the normalization root.
/// 2. **Builds** — for every selected suite, the Cargo build, resolution
///    of `extern_crates` / `dev_deps`, the fixture dependency directory,
///    and the manifest.
/// 3. **Dispatch** — suite by suite, in declared order, the fixtures.
///
/// Only dispatch can fail after fixtures ran: a toolchain or freshness
/// drift, or a fixture environment failure (`CRATE_LOAD_FAILED`).
///
/// # Errors
///
/// - [`Error::Session`] for a session-level failure during the checks or
///   builds (configuration invalid, dylib build failed, ...): no fixture
///   ran and no snapshot was written.
/// - [`Error::Interrupted`] for a session-level failure during dispatch. It
///   carries the outcome and a [`Report`] of every verdict reached
///   before the failure (including snapshots already blessed); the
///   session prints that partial summary before returning.
/// - [`Error::Cli`] (clap's usage code, 2) when `cli` combines flags
///   inconsistently, or selects compat mode, which runs through
///   `cargo lihaaf --compat` rather than this function.
/// - Other [`Error`] variants for I/O and subprocess failures.
pub fn run(cli: Cli) -> Result<Report, Error> {
    let start_dir =
        std::env::current_dir().map_err(|e| Error::io(e, "reading the current directory", None))?;
    run_with(
        cli,
        SessionInputs {
            start_dir,
            session_dir: None,
            fixtures: None,
            protected: Vec::new(),
        },
    )
}

/// What a session takes besides its command line, for callers inside
/// lihaaf: [`run`] supplies the process's own values, and compat mode the
/// ones of the checkout it compares.
#[derive(Debug, Clone)]
pub(crate) struct SessionInputs {
    /// The directory lihaaf was started in. A relative `--manifest-path`,
    /// and the search for a manifest without one, start there; nothing
    /// else does.
    pub(crate) start_dir: PathBuf,
    /// The directory every Cargo and compiler run of the session starts
    /// in ([`Toolchain::cwd`]) — where Cargo reads its configuration, a
    /// rustup proxy picks its toolchain, and a fixture's rustc finds the
    /// sources of the crates it links. `None` takes the root of the
    /// workspace Cargo reports for the configuration package (see
    /// [`declarations::workspace_root`]), so a normal session's verdicts
    /// and snapshot bytes do not depend on where it was started. Compat
    /// mode gives its compat root, where its baseline runs.
    pub(crate) session_dir: Option<PathBuf>,
    /// The fixtures of the session's one selected suite, given instead of
    /// discovered in its `fixture_dirs`: compat mode enumerates the
    /// trybuild fixtures it converted, each compiled where it lives with
    /// its snapshot in the staged tree (see
    /// [`discovery::Fixture::snapshot`]). `None` discovers them. A session
    /// given fixtures that selects other than exactly one suite is
    /// `CONFIG_INVALID`.
    pub(crate) fixtures: Option<Vec<discovery::Fixture>>,
    /// Further inputs of the run, each `(what, path)` — files or
    /// directories that no directory lihaaf removes or recreates may hold,
    /// besides the session's own fixtures and packages (see
    /// [`run_inputs`]). Compat mode lists every trybuild fixture it
    /// discovered, the ones `--compat-filter` or an unsupported shape
    /// leaves out of the run too, and the checkout's package directories.
    pub(crate) protected: Vec<(String, PathBuf)>,
}

/// [`run`] with the session's inputs given (see [`SessionInputs`]).
///
/// # Errors
///
/// As [`run`].
pub(crate) fn run_with(cli: Cli, inputs: SessionInputs) -> Result<Report, Error> {
    // Mode-consistency validation. This is also enforced in
    // `cli::parse_from`, but a Rust caller can adjust the public fields
    // of a parsed `Cli` (and the compat driver builds one directly), which
    // would otherwise bypass it — `--compat-root` without `--compat` is a
    // silent no-op in the non-compat session path, which is exactly
    // the shape the validator exists to reject. Calling here closes
    // the gap on both entry points. Idempotent: a second invocation
    // (after `parse_from` already validated) returns `Ok(())`.
    cli.validate_mode_consistency()?;
    // Compat mode is a different workflow (a trybuild comparison with its
    // own report) that the binary routes before reaching `run`; running
    // a compat command line as a normal session would silently ignore
    // every `--compat*` flag.
    if cli.compat {
        return Err(Error::Cli {
            clap_exit_code: 2,
            message: "error: `lihaaf::run` runs a normal session, but this command line selects \
                      compat mode (`compat` is set); compat mode runs through `cargo lihaaf \
                      --compat`. Clear `compat` and the `compat_*` fields to run a normal \
                      session."
                .to_string(),
        });
    }

    // A worker count of zero cannot run anything; `parse_from` rejects
    // `-j 0`, and a value set on the parsed `Cli` is held to the same rule.
    let jobs = match cli.jobs {
        None => None,
        Some(jobs) => Some(
            NonZeroUsize::new(usize::try_from(jobs).unwrap_or(usize::MAX)).ok_or_else(|| {
                Error::Cli {
                    clap_exit_code: 2,
                    message: "error: `jobs` is 0, and a session needs at least one worker (`-j 0` \
                              is rejected); leave `jobs` unset to use the default"
                        .to_string(),
                }
            })?,
        ),
    };

    let SessionInputs {
        start_dir,
        session_dir,
        fixtures: mut supplied,
        protected,
    } = inputs;

    // Stage 1 — configuration load.
    let manifest_path = resolve_manifest_path(&cli, &start_dir)?;
    let crate_root = derive_crate_root(&manifest_path);
    let config = config::load(&manifest_path)?;

    // Stage 2 — suite selection.
    let selected_indexes = select_suites_by_cli(&config.suites, &cli.suite)?;
    let multi_suite = selected_indexes.len() > 1;

    // Fixture discovery for every selected suite, then `--filter`. It
    // reads only the fixture directories, so a mistyped directory or a
    // filter that matches nothing stops the session before it touches the
    // target directory.
    let mut discovered: Vec<(&Suite, Vec<discovery::Fixture>)> =
        Vec::with_capacity(selected_indexes.len());
    let mut selection: Vec<SuiteSelection<'_>> = Vec::with_capacity(selected_indexes.len());
    if supplied.is_some() && selected_indexes.len() != 1 {
        return Err(crate::error::ConfigDiagnostic::new(
            format!(
                "this session was given its fixtures, which belong to one suite, but it selects \
                 {} suites.",
                selected_indexes.len()
            ),
            "lihaaf cannot tell which suite's build the given fixtures should run against.",
            "select one suite with `--suite`.",
        )
        .into_error());
    }
    for &idx in &selected_indexes {
        let suite = &config.suites[idx];
        let all = match supplied.take() {
            Some(fixtures) => fixtures,
            None => discovery::collect(suite, &crate_root)?,
        };
        let discovered_count = all.len();
        let fixtures = discovery::filter(all, &cli.filter);
        selection.push(SuiteSelection {
            suite: &suite.name,
            discovered: discovered_count,
            selected: fixtures.len(),
        });
        discovered.push((suite, fixtures));
    }
    check_fixture_selection(&selection, &cli.filter)?;
    // Every suite's fixture directories, selected or not, filtered or not:
    // the checks below protect them all.
    let fixture_dirs = config
        .suites
        .iter()
        .map(|suite| {
            Ok((
                suite,
                discovery::configured_fixture_dirs(suite, &crate_root)?,
            ))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    check_shared_fixture_dirs(&fixture_dirs)?;

    // List mode short-circuits before any Cargo or compiler run.
    // Multi-suite list mode prints each selected suite's fixtures; the
    // per-suite header is only emitted when more than one suite is
    // selected so single-suite output stays unchanged.
    if cli.list {
        for (suite, fixtures) in &discovered {
            if multi_suite {
                eprintln!("# suite \"{}\"", suite.name);
            }
            for f in fixtures {
                println!("{}", f.relative_path);
            }
        }
        return Ok(Report {
            results: Vec::new(),
            cleanup_residue: false,
            wall_ms: 0,
            suites_run: selected_indexes
                .iter()
                .map(|&i| config.suites[i].name.clone())
                .collect(),
            unfinished: Vec::new(),
        });
    }

    // Stage 3 — the session's directory, and the toolchain captured there.
    // Every Cargo and compiler run of the session starts in the workspace
    // root, whatever directory lihaaf was started in: Cargo records the
    // sources of workspace members relative to it, and a fixture's rustc
    // quotes them in diagnostics only when they resolve from its own
    // directory, so a session started elsewhere would record snapshots
    // without those lines. Cargo's configuration and a rustup proxy's
    // toolchain come from that directory too.
    let session_dir = match session_dir {
        Some(dir) => dir,
        None => declarations::workspace_root(&manifest_path, &crate_root)?,
    };
    let toolchain = toolchain::capture_in(session_dir)?;

    // The package's workspace as Cargo sees it: the target directory
    // lihaaf builds under (Cargo's own: `CARGO_TARGET_DIR`,
    // `build.target-dir`, or the workspace root's `target/`), and for a
    // staged suite the root its snapshots normalize against, the tables and
    // `Cargo.lock` its staged workspace carries over, and where a split
    // dylib crate lives.
    // The dylib crate must be a member of that workspace (the
    // configuration package or another): lihaaf builds it there and reads
    // its declarations — those of the configuration package too — from the
    // same `cargo metadata` run.
    let (workspace, base_declarations) =
        declarations::read_workspace(&manifest_path, &config.dylib_crate, &toolchain)?;
    // Printed even under `--quiet`, like every `lihaaf: warning:` line: a
    // path package `cargo metadata` could not read was read from its own
    // manifest instead.
    for warning in &workspace.warnings {
        eprintln!("lihaaf: warning: {warning}");
    }
    let workspace_target = workspace.target_directory.clone();

    // The target directory is the root of everything lihaaf manages: it
    // is opened once (symbolic links on the way to it are the adopter's
    // choice), and lihaaf's directories inside it — `lihaaf/`,
    // `lihaaf-build[-<suite>]/`, the session temp dir — are reached through
    // that handle without following a link, and written into or removed
    // only when they hold lihaaf's marker (see `managed_fs`).
    let target_root = open_target_root(&workspace_target)?;
    let managed_names: Vec<String> = std::iter::once(LIHAAF_DIR.to_string())
        .chain(
            config
                .suites
                .iter()
                .map(|suite| dylib::build_dir_name(&suite.name)),
        )
        .collect();
    let input_sources = RunInputSources {
        fixture_dirs: &fixture_dirs,
        selected: &discovered,
        crate_root: &crate_root,
        workspace: &workspace,
        protected: &protected,
    };
    // No input of the run may lie inside one of lihaaf's directories,
    // whoever created it. Checked first: removing a directory without
    // lihaaf's marker (the advice of the ownership checks below) would
    // remove such an input with it.
    check_managed_overlap(&run_inputs(&input_sources)?, &target_root, &managed_names)?;
    // `lihaaf/`, which holds the session lock, must be lihaaf's own before
    // anything is written into it.
    let lihaaf_dir = open_lihaaf_dir(&target_root, &config.suites)?;

    // Held for the remainder of `run` to serialize concurrent
    // `cargo lihaaf` sessions that share a `CARGO_TARGET_DIR`. Acquire
    // after read-only `--list`, but before `--no-cache` can remove
    // generated session state. The binding is intentionally kept only
    // for its `Drop`.
    let _session_lock = lock::SessionLock::acquire(&lihaaf_dir)?;

    // Again under the lock, before anything is removed or recreated, so no
    // other session changes lihaaf's directories between this check and
    // what follows. Then nothing but a directory holding lihaaf's marker
    // may sit at the name of one of its other directories — checked under
    // the lock, where no other session is halfway through removing one of
    // its own.
    check_managed_overlap(&run_inputs(&input_sources)?, &target_root, &managed_names)?;
    check_ownership(&target_root, &lihaaf_dir, &config.suites)?;

    // `--no-cache`: force a fresh dylib build by removing
    // every per-suite manifest, lihaaf-build target dir, and fixture
    // dependency directory BEFORE any build. Removing across all suites
    // (not just the selected ones) keeps `--no-cache` semantics simple:
    // the user asked for a clean slate, they get a clean slate. Each
    // directory is removed only as lihaaf's own (checked above, and again
    // as it is removed).
    if cli.no_cache {
        for suite in &config.suites {
            let manifest_name = manifest::manifest_file_name(&suite.name);
            lihaaf_dir
                .remove_file(std::ffi::OsStr::new(&manifest_name))
                .map_err(|e| {
                    Error::io(
                        e,
                        "removing prior session cache manifest",
                        Some(lihaaf_dir.path().join(&manifest_name)),
                    )
                })?;
            remove_owned(
                &target_root,
                &dylib::build_dir_name(&suite.name),
                "prior session cache build dir",
            )?;
            remove_owned(
                &lihaaf_dir,
                &dylib::fixture_dependency_dir_name(&suite.name),
                "prior fixture dependency directory",
            )?;
        }
        if !cli.quiet {
            let n = config.suites.len();
            let plural = if n == 1 { "" } else { "s" };
            eprintln!(
                "lihaaf: --no-cache: removed any prior manifest, build directory \
                 (target/lihaaf-build[-<suite>]), and fixture dependency directory \
                 (target/lihaaf/deps[-<suite>]) across {n} suite{plural}"
            );
        }
    }

    // Once per session, even under `--quiet` like every
    // `lihaaf: warning:` line: compiler flags from the environment do not
    // reach proc macros or build scripts.
    if let Some(warning) = dylib::rustflags_warning(
        std::env::var_os("RUSTFLAGS").as_deref(),
        std::env::var_os("CARGO_ENCODED_RUSTFLAGS").as_deref(),
    ) {
        eprintln!("lihaaf: warning: {warning}");
    }

    // What Cargo resolves here — the target compiler flags from every
    // source, and its compiler — before any suite builds: every build then
    // passes exactly those flags plus `-C prefer-dynamic`.
    let probe = cargo_probe::probe(&toolchain, &lihaaf_dir)?;
    if let Some(warning) = probe.compiler.warning(&toolchain) {
        eprintln!("lihaaf: warning: {warning}");
    }
    let rustflags = cargo_probe::SuiteRustflags::new(&probe.rustflags);
    // The target every suite builds for, as `[target.<platform>]`
    // declarations are matched against it: its configuration under the
    // flags the builds pass. A query that fails matters only to an entry
    // naming a `cfg(...)` declaration, which then says why.
    let target = crate::platform::TargetPlatform::query(&toolchain, &rustflags);

    let context = SessionContext {
        config: &config,
        cli: &cli,
        crate_root: &crate_root,
        manifest_path: &manifest_path,
        toolchain: &toolchain,
        rustflags: &rustflags,
        target: &target,
        workspace: &workspace,
        declarations: &base_declarations,
        target_root: &target_root,
        lihaaf_dir: &lihaaf_dir,
        multi_suite,
        jobs,
    };

    // Checks for every selected suite.
    let prepared = discovered
        .into_iter()
        .map(|(suite, fixtures)| prepare_suite(&context, suite, fixtures))
        .collect::<Result<Vec<_>, Error>>()?;

    // Build and resolve every selected suite.
    let built = prepared
        .into_iter()
        .map(|prepared| build_suite(&context, prepared))
        .collect::<Result<Vec<_>, Error>>()?;

    // Dispatch. The per-session temp dir holds one directory per suite,
    // each holding its fixtures' work directories; cleanup-residue /
    // --keep-output behavior applies to the whole session-temp parent.
    // Every suite's directory exists before the first fixture runs.
    let session_temp = SessionTemp::create(&target_root)?;
    let work_roots = built
        .iter()
        .map(|suite| {
            let ordinal = config
                .suites
                .iter()
                .position(|configured| configured.name == suite.suite.name)
                .unwrap_or_default();
            session_temp.suite_root(ordinal, &suite.suite.name)
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let total_dispatch_start = std::time::Instant::now();
    let mut all_results: Vec<FixtureResult> = Vec::new();
    let mut unfinished: Vec<UnfinishedFixture> = Vec::new();
    let mut suites_run: Vec<String> = Vec::with_capacity(built.len());

    let mut suites = built.into_iter().zip(work_roots);
    while let Some((suite, work_root)) = suites.next() {
        let suite_name = suite.suite.name.clone();
        match dispatch_suite(&context, suite, work_root) {
            Ok(dispatched) => {
                all_results.extend(dispatched.results);
                unfinished.extend(dispatched.unfinished);
                suites_run.push(suite_name);
            }
            Err(Stopped {
                outcome,
                results,
                unfinished: stopped,
                concurrent,
            }) => {
                all_results.extend(results);
                unfinished.extend(stopped);
                // The suites after the stopped one never started.
                for (later, _) in suites.by_ref() {
                    unfinished.extend(not_started(&later.suite.name, &later.fixtures));
                }
                let wall_ms = total_dispatch_start.elapsed().as_millis() as u64;
                let residue = has_cleanup_residue(&all_results, &unfinished);
                print_aggregate(&all_results, &unfinished, wall_ms, residue);
                print_std_source_warning(&all_results, &toolchain);
                print_interruption(&suite_name, &suites_run, &all_results, &unfinished);
                let session_residue = finish_session_temp(session_temp, &cli, residue);
                return Err(Error::Interrupted {
                    outcome: *outcome,
                    report: Box::new(Report {
                        results: all_results,
                        cleanup_residue: residue || session_residue,
                        wall_ms,
                        suites_run,
                        unfinished,
                    }),
                    concurrent,
                });
            }
        }
    }

    let wall_ms = total_dispatch_start.elapsed().as_millis() as u64;
    let residue = has_cleanup_residue(&all_results, &unfinished);

    // The cross-suite aggregate report keeps the single-suite shape so CI
    // scripts that grep the `lihaaf: N ok, N failed, N timeout,
    // N memory_exhausted` line keep working.
    print_aggregate(&all_results, &unfinished, wall_ms, residue);
    print_std_source_warning(&all_results, &toolchain);
    let session_residue = finish_session_temp(session_temp, &cli, residue);

    Ok(Report {
        results: all_results,
        cleanup_residue: residue || session_residue,
        wall_ms,
        suites_run,
        unfinished,
    })
}

/// Every fixture of `fixtures` (of the suite `suite`) as not started.
fn not_started(suite: &str, fixtures: &[discovery::Fixture]) -> Vec<UnfinishedFixture> {
    fixtures
        .iter()
        .map(|fixture| UnfinishedFixture {
            suite: suite.to_string(),
            relative_path: fixture.relative_path.clone(),
            reason: Unfinished::NotStarted,
            cleanup_failure: None,
        })
        .collect()
}

/// Whether any fixture's work directory could not be removed.
fn has_cleanup_residue(results: &[FixtureResult], unfinished: &[UnfinishedFixture]) -> bool {
    results.iter().any(|r| r.cleanup_failure.is_some())
        || unfinished.iter().any(|u| u.cleanup_failure.is_some())
}

/// Finish the per-session temp directory explicitly, on every way out of
/// dispatch: keep it when `--keep-output` is set (local-development escape
/// hatch) or a workdir cleanup failed (`CLEANUP_RESIDUE`, so the residue
/// stays visible), and remove it otherwise. Returns whether the removal
/// failed — itself `CLEANUP_RESIDUE`, reported with the path and the
/// error — instead of leaving the failure to a warning when the value
/// drops.
fn finish_session_temp(mut session_temp: SessionTemp, cli: &Cli, cleanup_residue: bool) -> bool {
    if cli.keep_output {
        eprintln!(
            "lihaaf: --keep-output set; per-fixture workdirs preserved under {}",
            session_temp.path().display()
        );
        session_temp.keep = true;
        return false;
    }
    if cleanup_residue {
        eprintln!(
            "lihaaf: CLEANUP_RESIDUE detected; session-temp parent preserved at {}",
            session_temp.path().display()
        );
        session_temp.keep = true;
        return false;
    }
    match session_temp.remove() {
        Ok(()) => false,
        Err(failure) => {
            eprintln!(
                "lihaaf: CLEANUP_RESIDUE — the session temp dir could not be removed: {} ({})",
                failure.path.display(),
                failure.message
            );
            true
        }
    }
}

/// The name of lihaaf's directory in the target directory, which holds
/// the session lock, the manifests, the probe package, and the fixture
/// dependency directories.
const LIHAAF_DIR: &str = "lihaaf";

/// Create the target directory `workspace_target` when it does not exist
/// (it is Cargo's, and the adopter's), and open it as the root of lihaaf's
/// directories.
///
/// # Errors
///
/// [`Error::Io`] when the target directory cannot be created or opened.
fn open_target_root(workspace_target: &Path) -> Result<crate::managed_fs::ManagedDir, Error> {
    std::fs::create_dir_all(workspace_target).map_err(|e| {
        Error::io(
            e,
            "creating the target directory",
            Some(workspace_target.to_path_buf()),
        )
    })?;
    crate::managed_fs::ManagedDir::open_root(workspace_target).map_err(|e| {
        Error::io(
            e,
            "opening the target directory",
            Some(workspace_target.to_path_buf()),
        )
    })
}

/// Open (or create) the target directory's `lihaaf/` directory through
/// its handle, as lihaaf's own: anything else there — a directory without
/// the marker, a symbolic link — is refused rather than written into or
/// followed, so it cannot carry the session lock, the manifests, or a
/// removal anywhere. lihaaf never removes `lihaaf/` itself, so another
/// session can never be seen halfway through removing it; this runs before
/// the session lock, which lives inside it.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] for an entry that is not a directory holding
/// the marker, also naming every such entry at the build directory names of
/// `suites` — read without changing anything — so the directories a
/// release that wrote no marker left are listed at once; [`Error::Io`]
/// when a directory cannot be inspected, created, or opened.
fn open_lihaaf_dir(
    target_root: &crate::managed_fs::ManagedDir,
    suites: &[Suite],
) -> Result<crate::managed_fs::OwnedDir, Error> {
    let name = std::ffi::OsStr::new(LIHAAF_DIR);
    match target_root.ensure_owned_dir(name) {
        Ok(dir) => Ok(dir),
        Err(crate::managed_fs::OwnedDirError::NotOwned(entry)) => {
            let mut not_owned = vec![entry];
            for suite in suites {
                inspect_owned(
                    target_root,
                    &dylib::build_dir_name(&suite.name),
                    &mut not_owned,
                )?;
            }
            Err(crate::error::not_owned(&not_owned))
        }
        Err(crate::managed_fs::OwnedDirError::Io(e)) => Err(Error::io(
            e,
            "opening lihaaf's directory in the target directory",
            Some(target_root.path().join(name)),
        )),
    }
}

/// Remove `name` of `dir` — one of lihaaf's own directories — with its
/// contents (see [`crate::managed_fs::ManagedDir::remove_owned_dir`]).
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] when what is at `name` is not a directory
/// holding lihaaf's marker; [`Error::Io`] naming `what` when the removal
/// fails.
fn remove_owned(dir: &crate::managed_fs::ManagedDir, name: &str, what: &str) -> Result<(), Error> {
    dir.remove_owned_dir(std::ffi::OsStr::new(name))
        .map_err(|e| Error::owned_dir(e, format!("removing {what}"), dir.path().join(name)))
}

/// Open (or create) the Cargo target directory of `suite` in the target
/// directory, as lihaaf's own: anything but a directory holding the marker
/// at its name is refused, never built into or followed.
fn suite_build_dir(
    context: &SessionContext<'_>,
    suite: &Suite,
) -> Result<crate::managed_fs::OwnedDir, Error> {
    let name = dylib::build_dir_name(&suite.name);
    context
        .target_root
        .ensure_owned_dir(std::ffi::OsStr::new(&name))
        .map_err(|e| {
            Error::owned_dir(
                e,
                "opening a suite's build directory",
                context.target_root.path().join(&name),
            )
        })
}

/// Refuse a run while anything but a directory holding lihaaf's marker sits
/// at the name of one of its directories other than `lihaaf/` (which
/// [`open_lihaaf_dir`] opened as `lihaaf_dir`; see
/// [`crate::managed_fs::OwnedDir`]): every configured suite's build
/// directory in `target_root`, and `cargo-probe` and every suite's fixture
/// dependency directory in `lihaaf_dir`. Every suite counts, selected or
/// not: `--no-cache` removes every suite's directories. Nothing is changed,
/// and every such entry is named in one message.
///
/// Called under the session lock: another session removes one of these
/// directories only while it holds the lock, taking the marker last, so a
/// directory halfway through its removal still holds its marker and is
/// never mistaken for one without it.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] listing every such entry (see
/// [`crate::error::not_owned`]); [`Error::Io`] when an entry cannot be
/// inspected.
fn check_ownership(
    target_root: &crate::managed_fs::ManagedDir,
    lihaaf_dir: &crate::managed_fs::ManagedDir,
    suites: &[Suite],
) -> Result<(), Error> {
    let mut not_owned = Vec::new();
    for suite in suites {
        inspect_owned(
            target_root,
            &dylib::build_dir_name(&suite.name),
            &mut not_owned,
        )?;
    }
    inspect_owned(lihaaf_dir, cargo_probe::PROBE_DIR_NAME, &mut not_owned)?;
    for suite in suites {
        inspect_owned(
            lihaaf_dir,
            &dylib::fixture_dependency_dir_name(&suite.name),
            &mut not_owned,
        )?;
    }
    if not_owned.is_empty() {
        Ok(())
    } else {
        Err(crate::error::not_owned(&not_owned))
    }
}

/// Whose the entry `name` of `dir` is, for [`check_ownership`] and
/// [`open_lihaaf_dir`]: an entry that is not a directory holding lihaaf's
/// marker is added to `not_owned`; lihaaf's own directory, or nothing, adds
/// nothing.
///
/// # Errors
///
/// [`Error::Io`] when the entry cannot be inspected.
fn inspect_owned(
    dir: &crate::managed_fs::ManagedDir,
    name: &str,
    not_owned: &mut Vec<crate::managed_fs::NotOwned>,
) -> Result<(), Error> {
    match dir.ownership(std::ffi::OsStr::new(name)) {
        Ok(crate::managed_fs::Ownership::Owned(_) | crate::managed_fs::Ownership::Absent) => Ok(()),
        Ok(crate::managed_fs::Ownership::NotOwned(entry)) => {
            not_owned.push(entry);
            Ok(())
        }
        Err(e) => Err(Error::io(
            e,
            "inspecting one of lihaaf's directories in the target directory",
            Some(dir.path().join(name)),
        )),
    }
}

/// The session's temporary directory, `<target>/lihaaf-session-<random>`.
///
/// It is created as lihaaf's own (with the marker) under a new random name
/// in the target directory, and holds one directory per suite,
/// `<n>-<suite>` (`n` the suite's position in the metadata), in which every
/// fixture gets its work directory (see [`worker::WorkerContext::work_root`]).
/// Unless it is kept, it is removed when this value drops — on every exit
/// from [`run`], a panic included — relative to the target directory's
/// open handle and without following any link inside it.
struct SessionTemp {
    /// The target directory the session directory lives in.
    parent: crate::managed_fs::ManagedDir,
    /// The session directory's name in `parent`.
    name: std::ffi::OsString,
    /// The session directory.
    dir: crate::managed_fs::OwnedDir,
    /// Leave the directory in place when this value drops.
    keep: bool,
}

impl SessionTemp {
    /// Create the session directory in `target_root`, the opened target
    /// directory.
    fn create(target_root: &crate::managed_fs::ManagedDir) -> Result<Self, Error> {
        let io = |e| {
            Error::io(
                e,
                "creating session temp dir",
                Some(target_root.path().to_path_buf()),
            )
        };
        let parent = target_root.try_clone().map_err(io)?;
        let (name, dir) = parent
            .create_unique_owned_dir("lihaaf-session-")
            .map_err(io)?;
        Ok(Self {
            parent,
            name,
            dir,
            keep: false,
        })
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Remove the session directory now, saying what could not be removed;
    /// dropping the value afterwards does nothing.
    fn remove(mut self) -> Result<(), crate::verdict::CleanupFailure> {
        self.keep = true;
        self.parent
            .remove_owned_dir(&self.name)
            .map_err(|e| crate::verdict::CleanupFailure {
                path: self.path().to_path_buf(),
                message: e.to_string(),
            })
    }

    /// Create the work root of the suite at position `ordinal` in the
    /// metadata.
    fn suite_root(
        &self,
        ordinal: usize,
        suite: &str,
    ) -> Result<std::sync::Arc<crate::managed_fs::ManagedDir>, Error> {
        // Suite names are ASCII letters, digits, `-`, and `_` (see
        // `config::parse`), so the name is one plain path component.
        let name = std::ffi::OsString::from(format!("{ordinal}-{suite}"));
        self.dir
            .create_dir_new(&name)
            .map(std::sync::Arc::new)
            .map_err(|e| {
                Error::io(
                    e,
                    "creating a suite's directory in the session temp dir",
                    Some(self.path().join(&name)),
                )
            })
    }
}

impl Drop for SessionTemp {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // Drop cannot return the error; say what is left behind instead.
        if let Err(error) = self.parent.remove_owned_dir(&self.name) {
            eprintln!(
                "lihaaf: warning: could not remove the session temp dir {}: {error}",
                self.path().display()
            );
        }
    }
}

/// The progress line printed when dispatch stops early: which suites
/// finished, what the interrupted session already did to the tree (its
/// verdicts and blessed snapshots), and how many selected fixtures have
/// no verdict, and why ([`Report::unfinished`] lists them).
fn print_interruption(
    suite: &str,
    completed: &[String],
    results: &[FixtureResult],
    unfinished: &[UnfinishedFixture],
) {
    eprintln!(
        "{}",
        interruption_summary(suite, completed, results, unfinished)
    );
}

/// See [`print_interruption`].
fn interruption_summary(
    suite: &str,
    completed: &[String],
    results: &[FixtureResult],
    unfinished: &[UnfinishedFixture],
) -> String {
    let blessed = results
        .iter()
        .filter(|r| matches!(r.verdict, crate::verdict::Verdict::Blessed { .. }))
        .count();
    let completed = if completed.is_empty() {
        "no suite completed".to_string()
    } else {
        format!(
            "completed suite{} {}",
            if completed.len() == 1 { "" } else { "s" },
            completed
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let count = |reason: fn(&Unfinished) -> bool| {
        unfinished
            .iter()
            .filter(|fixture| reason(&fixture.reason))
            .count()
    };
    let parts: Vec<String> = [
        (
            count(|reason| matches!(reason, Unfinished::NotStarted)),
            "not started",
            "not started",
        ),
        (
            count(|reason| matches!(reason, Unfinished::EnvironmentFailure { .. })),
            "environment failure",
            "environment failures",
        ),
        (
            count(|reason| matches!(reason, Unfinished::RetryNotRun)),
            "out-of-memory retry not run",
            "out-of-memory retries not run",
        ),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect();
    let without = if parts.is_empty() {
        "every selected fixture has a verdict".to_string()
    } else {
        format!(
            "{} fixture{} without a verdict: {}",
            unfinished.len(),
            if unfinished.len() == 1 { "" } else { "s" },
            parts.join(", ")
        )
    };
    format!(
        "lihaaf: session stopped while running suite \"{suite}\" ({completed}); {} fixture \
         verdict{} recorded and {blessed} snapshot{} blessed before the failure; {without}.",
        results.len(),
        if results.len() == 1 { "" } else { "s" },
        if blessed == 1 { "" } else { "s" },
    )
}

#[cfg(test)]
mod verdict_detail_tests {
    use super::{progress_line, verdict_details};
    use crate::verdict::{FixtureResult, MalformedSource, Verdict};

    /// The progress lines, as printed: every result normally, and under
    /// `--quiet` every verdict but `OK` — `BLESSED` included, since it
    /// says which snapshots `--bless` rewrote.
    #[test]
    fn progress_lines_print_every_verdict_but_ok_under_quiet() {
        let ok = FixtureResult::new("tests/ok.rs", Verdict::Ok, 12);
        let blessed = FixtureResult::new(
            "tests/blessed.rs",
            Verdict::Blessed {
                snapshot_path: "tests/blessed.stderr".into(),
            },
            34,
        );
        let diff = FixtureResult::new(
            "tests/diff.rs",
            Verdict::SnapshotDiff {
                diff: "-x\n+y".into(),
            },
            56,
        );
        assert_eq!(
            [&ok, &blessed, &diff].map(|r| progress_line(r, false)),
            [
                Some("lihaaf:                         OK tests/ok.rs (12 ms)".to_string()),
                Some("lihaaf:                    BLESSED tests/blessed.rs (34 ms)".to_string()),
                Some("lihaaf:              SNAPSHOT_DIFF tests/diff.rs (56 ms)".to_string()),
            ]
        );
        assert_eq!(
            [&ok, &blessed, &diff].map(|r| progress_line(r, true)),
            [
                None,
                Some("lihaaf: BLESSED tests/blessed.rs".to_string()),
                Some("lihaaf: SNAPSHOT_DIFF tests/diff.rs".to_string()),
            ]
        );
    }

    /// A crashed worker's cause and where a malformed diagnostic was found
    /// are printed after the summary — under `--quiet` and in an
    /// interrupted session too, which print the same summary — in fixture
    /// order among the diff blocks; the label alone said nothing of why.
    #[test]
    fn crash_causes_and_malformed_details_are_printed() {
        let results = [
            FixtureResult::new(
                "tests/a.rs",
                Verdict::WorkerCrashed {
                    cause: "rustc reported an internal compiler error: boom".into(),
                },
                1,
            ),
            FixtureResult::new(
                "tests/b.rs",
                Verdict::SnapshotDiff {
                    diff: "-x\n+y".into(),
                },
                1,
            ),
            FixtureResult::new(
                "tests/c.rs",
                Verdict::MalformedDiagnostic {
                    byte_offset: 17,
                    source: MalformedSource::RustcJson,
                    total_bytes: 240,
                },
                1,
            ),
            FixtureResult::new("tests/d.rs", Verdict::Ok, 1),
        ];
        assert_eq!(
            verdict_details(&results),
            [
                "\n=== tests/a.rs (WORKER_CRASHED) ===\nrustc reported an internal compiler error: \
                 boom"
                    .to_string(),
                "\n=== tests/b.rs (SNAPSHOT_DIFF) ===\n-x\n+y".to_string(),
                "\n=== tests/c.rs (MALFORMED_DIAGNOSTIC) ===\na line of rustc's output starts like a \
                 JSON diagnostic but is not a complete one: at byte 17 of 240; nothing was \
                 compared or blessed"
                    .to_string(),
            ]
        );
    }
}

#[cfg(test)]
mod session_temp_parent_tests {
    use super::SessionTemp;

    #[test]
    fn creates_missing_target_parent_before_session_tempdir() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("fixture-crate").join("target");

        let target_root = super::open_target_root(&target).unwrap();
        let session_temp = SessionTemp::create(&target_root).unwrap();

        assert!(target.is_dir());
        assert!(session_temp.path().starts_with(&target));
    }

    /// Suite roots are numbered children of the session directory, which
    /// is removed when it drops unless kept.
    #[test]
    fn suite_roots_live_in_the_session_directory_until_it_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let target_root = super::open_target_root(tmp.path()).unwrap();
        let session_temp = SessionTemp::create(&target_root).unwrap();
        let root = session_temp.suite_root(1, "spatial").unwrap();
        assert_eq!(root.path(), session_temp.path().join("1-spatial"));
        let session_path = session_temp.path().to_path_buf();
        assert!(
            session_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lihaaf-session-")
        );
        drop(root);
        drop(session_temp);
        assert!(!session_path.exists());

        let mut kept = SessionTemp::create(&target_root).unwrap();
        kept.keep = true;
        let kept_path = kept.path().to_path_buf();
        drop(kept);
        assert!(kept_path.is_dir());
    }

    /// A session directory that cannot be removed is reported — the
    /// session counts it as `CLEANUP_RESIDUE` — instead of a warning on
    /// drop that left the exit code unchanged; a kept one is not removed.
    #[cfg(unix)]
    #[test]
    fn a_session_directory_that_cannot_be_removed_is_cleanup_residue() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` reads no memory and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Permission bits do not stop root, so the removal cannot be
            // made to fail this way.
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let target_root = super::open_target_root(tmp.path()).unwrap();
        let cli = crate::cli::parse_from(vec!["cargo-lihaaf".into()]).unwrap();

        let session_temp = SessionTemp::create(&target_root).unwrap();
        let path = session_temp.path().to_path_buf();
        let stuck = path.join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("file"), b"").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        let failed = super::finish_session_temp(session_temp, &cli, false);
        let kept = path.exists();
        // Writable again before any assertion, so a failing one leaves
        // nothing the test's temporary directory cannot remove.
        if stuck.exists() {
            std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(failed, "the failed removal is reported");
        assert!(kept, "the residue stays visible");

        let session_temp = SessionTemp::create(&target_root).unwrap();
        let path = session_temp.path().to_path_buf();
        assert!(!super::finish_session_temp(session_temp, &cli, false));
        assert!(!path.exists());
        let session_temp = SessionTemp::create(&target_root).unwrap();
        let path = session_temp.path().to_path_buf();
        assert!(!super::finish_session_temp(session_temp, &cli, true));
        assert!(path.exists(), "a session with residue keeps its directory");
    }

    /// A link the session directory holds is removed as a link: the
    /// directory it points at keeps its contents.
    #[cfg(unix)]
    #[test]
    fn removing_the_session_directory_does_not_follow_links_inside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("sentinel"), b"precious").unwrap();
        let target_root = super::open_target_root(tmp.path()).unwrap();
        let session_temp = SessionTemp::create(&target_root).unwrap();
        std::os::unix::fs::symlink(outside.path(), session_temp.path().join("link")).unwrap();
        drop(session_temp);
        assert_eq!(
            std::fs::read(outside.path().join("sentinel")).unwrap(),
            b"precious"
        );
    }
}

/// Session-wide inputs every phase reads.
struct SessionContext<'a> {
    config: &'a Config,
    cli: &'a Cli,
    crate_root: &'a Path,
    manifest_path: &'a Path,
    toolchain: &'a Toolchain,
    rustflags: &'a cargo_probe::SuiteRustflags,
    /// The target the suites build for (see [`crate::platform`]).
    target: &'a crate::platform::TargetPlatform,
    /// The configuration package's workspace as Cargo reports it.
    workspace: &'a declarations::WorkspaceLayout,
    /// The declarations of the dylib package and the configuration
    /// package, read with the workspace.
    declarations: &'a declarations::Declarations,
    /// The target directory, opened once (see [`open_target_root`]).
    target_root: &'a crate::managed_fs::ManagedDir,
    /// Its `lihaaf/` directory.
    lihaaf_dir: &'a crate::managed_fs::ManagedDir,
    multi_suite: bool,
    /// `--jobs`, validated non-zero.
    jobs: Option<NonZeroUsize>,
}

/// A suite that passed every check that needs no Cargo build.
struct PreparedSuite<'a> {
    suite: &'a Suite,
    fixtures: Vec<discovery::Fixture>,
    /// The synthesized workspace of a `build_targets = ["tests"]` suite.
    staged: Option<suite_workspace::StagedWorkspace>,
    normalization_root: PathBuf,
}

/// A suite built and resolved, ready to dispatch.
struct BuiltSuite<'a> {
    suite: &'a Suite,
    fixtures: Vec<discovery::Fixture>,
    normalization_root: PathBuf,
    managed_path: PathBuf,
    fixture_dependencies: dylib::FixtureDependencies,
    dylib_lib_name: String,
    freshness_snapshot: FreshnessSnapshot,
}

/// A suite's dispatch that finished.
struct Dispatched {
    results: Vec<FixtureResult>,
    /// Empty: a finished dispatch gives every fixture a verdict. Carried
    /// so that, should one ever lack it, the report says so.
    unfinished: Vec<UnfinishedFixture>,
}

/// A session-level failure during dispatch, with the verdicts the
/// stopped suite reached before it and its fixtures without one. The
/// outcomes are boxed: they are large, and this is the error side of
/// every dispatch result.
struct Stopped {
    /// The most severe outcome of the stop.
    outcome: Box<Outcome>,
    /// The verdicts the suite reached before the stop.
    results: Vec<FixtureResult>,
    /// The suite's fixtures without a verdict.
    unfinished: Vec<UnfinishedFixture>,
    /// A less severe outcome seen in the same dispatch (a freshness drift
    /// beside the environment failure that decides the exit code), kept so
    /// it is not lost (see [`Error::Interrupted`]).
    concurrent: Option<Box<Outcome>>,
}

/// The checks for one suite beyond fixture discovery (which `run` does
/// for every selected suite first): everything else that needs no Cargo
/// build. That is the staged suite workspace of a
/// `build_targets = ["tests"]` suite (every `dev_deps` entry must name a
/// `[dev-dependencies]` entry; unsupported manifest shapes are rejected)
/// and the normalization root (which asks Cargo for the workspace of a
/// staged suite's package).
fn prepare_suite<'a>(
    context: &SessionContext<'_>,
    suite: &'a Suite,
    fixtures: Vec<discovery::Fixture>,
) -> Result<PreparedSuite<'a>, Error> {
    let staged = if suite.build_targets.is_empty() {
        None
    } else {
        let build_dir = suite_build_dir(context, suite)?;
        Some(suite_workspace::prepare(
            &suite_workspace::BuildParams {
                dylib_crate: &context.config.dylib_crate,
                suite,
                metadata_manifest_path: context.manifest_path,
                target_dir: build_dir.path(),
                toolchain: context.toolchain,
                rustflags: context.rustflags,
            },
            &build_dir,
            context.workspace,
            context.declarations,
        )?)
    };
    let normalization_root = normalization_root_for_suite(suite, context.crate_root, || {
        Ok(context.workspace.root.clone())
    })?;
    Ok(PreparedSuite {
        suite,
        fixtures,
        staged,
        normalization_root,
    })
}

/// The build for one suite: the Cargo build, resolution of `extern_crates`
/// / `dev_deps`, the fixture dependency directory with the managed dylib,
/// and the manifest. Resolution failures stop the session here, before
/// any suite's fixtures run, so a missing crate can never become a
/// blessable diagnostic.
fn build_suite<'a>(
    context: &SessionContext<'_>,
    prepared: PreparedSuite<'a>,
) -> Result<BuiltSuite<'a>, Error> {
    let SessionContext {
        config,
        cli,
        manifest_path,
        toolchain,
        ..
    } = *context;
    let suite = prepared.suite;

    // Per-suite cargo target dir. The default suite uses the unsuffixed
    // `target/lihaaf-build/` for cache-key stability; named suites get
    // `target/lihaaf-build-<suite>/` so different feature sets do not
    // thrash each other's incremental cache.
    let build_dir = suite_build_dir(context, suite)?;
    let lihaaf_build_dir = build_dir.path().to_path_buf();

    // Stage 4a — dylib build with this suite's features.
    let build_started = std::time::Instant::now();
    let build_out = match &prepared.staged {
        None => dylib::build(&dylib::BuildParams {
            crate_name: &config.dylib_crate,
            features: &suite.features,
            manifest_path,
            target_dir: &lihaaf_build_dir,
            toolchain,
            rustflags: context.rustflags,
        })?,
        Some(staged) => suite_workspace::build(
            staged,
            &suite_workspace::BuildParams {
                dylib_crate: &config.dylib_crate,
                suite,
                metadata_manifest_path: manifest_path,
                target_dir: &lihaaf_build_dir,
                toolchain,
                rustflags: context.rustflags,
            },
        )?,
    };
    if !cli.quiet {
        let secs = build_started.elapsed().as_secs_f64();
        if context.multi_suite {
            eprintln!(
                "lihaaf: built {} dylib for suite \"{}\" in {secs:.1}s",
                config.dylib_crate, suite.name
            );
        } else {
            eprintln!("lihaaf: built {} dylib in {secs:.1}s", config.dylib_crate);
        }
    }

    // Resolve the suite's extern crates against the graph Cargo just
    // reported, and recreate the suite's fixture dependency directory with
    // the managed dylib (copied, or linked with `--use-symlink`) placed
    // first. Warnings print even under `--quiet`: each one describes a
    // dependency choice the adopter cannot otherwise see.
    // A staged suite's declarations are read from the staged workspace
    // too: its path dependencies point at the copies Cargo built, while
    // the original manifests name the tables messages cite.
    let mut declarations = context.declarations.clone();
    if let Some(staged) = &prepared.staged {
        declarations.staged = Some(declarations::load_staged(
            staged.root_manifest(),
            &config.dylib_crate,
            suite_workspace::COLLECTOR_PACKAGE,
            toolchain,
        )?);
    }
    // The lockfile the build just wrote: it says which package each
    // registry or git declaration resolved to, and the root manifest's
    // `[patch]` tables say which sources Cargo may have redirected. A
    // staged suite builds in its own workspace, with its own lockfile and
    // a root manifest carrying the workspace root's patches.
    let root_manifest = match &prepared.staged {
        None => context.workspace.root.join("Cargo.toml"),
        Some(staged) => staged.root_manifest().to_path_buf(),
    };
    let lockfile = root_manifest
        .parent()
        .map_or_else(|| PathBuf::from("Cargo.lock"), |dir| dir.join("Cargo.lock"));
    let lock = crate::lockfile::BuildLock::read(lockfile, &root_manifest);
    let host_lib_dir = toolchain
        .sysroot
        .join("lib")
        .join("rustlib")
        .join(&toolchain.host)
        .join("lib");
    let inherited_loader_path = std::env::var_os("LD_LIBRARY_PATH");
    let resolved =
        build_out
            .dependencies
            .fixture_dependencies(&dylib::FixtureDependencyRequest {
                dylib_crate: &config.dylib_crate,
                suite,
                declarations: Some(&declarations),
                lock: Some(&lock),
                target: context.target,
                host_lib_dir: &host_lib_dir,
                inherited_loader_path: inherited_loader_path.as_deref(),
                lihaaf_dir: context.lihaaf_dir,
                dir_name: &dylib::fixture_dependency_dir_name(&suite.name),
                primary: dylib::PrimaryDylib {
                    cargo_path: &build_out.cargo_dylib_path,
                    symlink: cli.use_symlink,
                },
            })?;
    for warning in &resolved.warnings {
        eprintln!("lihaaf: warning: {warning}");
    }
    let managed_path = resolved.managed_dylib.clone();

    // Capture the four freshness invariants from per-suite startup state:
    // the managed dylib's mtime, SHA-256, and identity, read through one
    // open handle. Re-checked per-fixture inside the worker pool dispatch
    // loop. The snapshot is per-suite because each suite has its own
    // managed dylib (different feature sets produce different SHA-256s).
    let freshness_snapshot = FreshnessSnapshot::capture(&managed_path, cli.use_symlink, toolchain)?;

    // Stage 4c — manifest refresh. Per-suite path so different suite
    // builds do not stomp on each other's cached state.
    let metadata_snapshot = toml_value_to_json(&config.raw_metadata);
    let manifest_obj = Manifest {
        lihaaf_version: crate::VERSION.to_string(),
        suite_name: suite.name.clone(),
        rustc_release: toolchain.release_line.clone(),
        rustc_commit_hash: toolchain.commit_hash.clone(),
        host_triple: toolchain.host.clone(),
        sysroot: toolchain.sysroot.clone(),
        dylib_crate: config.dylib_crate.clone(),
        cargo_dylib_path: build_out.cargo_dylib_path.clone(),
        managed_dylib_path: managed_path.clone(),
        dylib_sha256: freshness_snapshot.original_sha256.clone(),
        dylib_mtime_unix_secs: freshness_snapshot.original_mtime_unix_secs,
        use_symlink: cli.use_symlink,
        features: suite
            .features
            .iter()
            .map(|feature| feature.as_str().to_string())
            .collect(),
        extern_crates: suite.extern_crates.clone(),
        edition: suite.edition.clone(),
        metadata_snapshot,
    };
    manifest_obj.write_in(
        context.lihaaf_dir,
        &manifest::manifest_file_name(&suite.name),
    )?;

    Ok(BuiltSuite {
        suite,
        fixtures: prepared.fixtures,
        normalization_root: prepared.normalization_root,
        managed_path,
        fixture_dependencies: resolved.fixture,
        dylib_lib_name: build_out.dylib_lib_name,
        freshness_snapshot,
    })
}

/// Dispatch for one suite: the toolchain drift check, then the fixtures.
/// A session-level failure comes back as [`Stopped`] with the verdicts
/// this suite reached before it.
fn dispatch_suite(
    context: &SessionContext<'_>,
    built: BuiltSuite<'_>,
    work_root: std::sync::Arc<crate::managed_fs::ManagedDir>,
) -> Result<Dispatched, Stopped> {
    let SessionContext {
        cli,
        crate_root,
        toolchain,
        multi_suite,
        jobs,
        ..
    } = *context;
    let suite = built.suite;
    if multi_suite && !cli.quiet {
        eprintln!("lihaaf: === suite \"{}\" ===", suite.name);
    }
    if !cli.quiet {
        let cf = built
            .fixtures
            .iter()
            .filter(|f| matches!(f.kind, discovery::FixtureKind::CompileFail))
            .count();
        let cp = built.fixtures.len() - cf;
        eprintln!(
            "lihaaf: {} fixtures discovered (compile_fail: {cf}, compile_pass: {cp})",
            built.fixtures.len()
        );
    }

    // Parallelism cap (spec §5.2). Recomputed per-suite because the
    // RAM cap is derived from the suite's `per_fixture_memory_mb`, which
    // adopters may set higher for a heavier feature set. Each suite gets
    // a fresh dispatch pool, so OOM-driven parallelism reductions do not
    // carry across suites.
    let parallelism = compute_parallelism(jobs, suite);
    if !cli.quiet {
        eprintln!("lihaaf: parallelism = {parallelism}");
    }

    // The compat driver (`compat::mod::build_inner_cli`) sets
    // `inner_compat_normalize = true` on the inner Cli so this session
    // emits trybuild-shaped short-form `$CARGO/<crate>-<ver>/...`
    // snapshots per §3.2.2. Non-compat callers leave the flag at its
    // default `false`.
    let norm_ctx = NormalizationContext::new(built.normalization_root, toolchain.sysroot.clone())
        .with_rust_commit_hash(&toolchain.commit_hash)
        .with_compat_short_cargo(cli.inner_compat_normalize);
    let worker_ctx = WorkerContext::new(
        crate_root.to_path_buf(),
        built.managed_path,
        built.fixture_dependencies,
        &context.config.dylib_crate,
        &built.dylib_lib_name,
        suite,
        cli.effective_bless(),
        cli.verbose,
        cli.keep_output,
        work_root,
        norm_ctx,
        toolchain,
        built.freshness_snapshot,
    );

    // The fixtures must still be what discovery found: the builds before
    // this point can take minutes.
    let changed = discovery::changed_since_discovery(&built.fixtures);
    if !changed.is_empty() {
        return Err(Stopped {
            outcome: Box::new(Outcome::ConfigInvalid {
                message: format!(
                    "suite \"{}\": fixtures changed after lihaaf discovered them:\n{}\n\
                     Why this matters: a fixture that is gone, or a directory replaced, would \
                     reach rustc as a missing file, whose error output could be compared or \
                     blessed as the fixture's diagnostic.\n\
                     Fix: run again once the fixtures stop changing.",
                    suite.name,
                    changed
                        .iter()
                        .map(|line| format!("  - {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            }),
            results: Vec::new(),
            unfinished: not_started(&suite.name, &built.fixtures),
            concurrent: None,
        });
    }

    // Toolchain drift check (spec §4.6) before this suite's fixtures:
    // the captured rustc identity is compared against a fresh capture
    // across the four-field key (release_line, host, commit_hash,
    // sysroot). The rendered Outcome carries the full key for both sides
    // so a host/commit_hash/sysroot drift names the dimension.
    let post_capture = match toolchain::recapture(toolchain) {
        Ok(capture) => capture,
        // A rustc that can no longer report its identity drifted too.
        Err(error) => {
            return Err(Stopped {
                outcome: Box::new(Outcome::ToolchainDrift {
                    original: toolchain::format_drift_key(toolchain),
                    current: format!("rustc could not be captured: {error}"),
                }),
                results: Vec::new(),
                unfinished: not_started(&suite.name, &built.fixtures),
                concurrent: None,
            });
        }
    };
    if !toolchain::matches(toolchain, &post_capture) {
        return Err(Stopped {
            outcome: Box::new(Outcome::ToolchainDrift {
                original: toolchain::format_drift_key(toolchain),
                current: toolchain::format_drift_key(&post_capture),
            }),
            results: Vec::new(),
            unfinished: not_started(&suite.name, &built.fixtures),
            concurrent: None,
        });
    }

    // Stage 4e — worker pool dispatch.
    let progress_quiet = cli.quiet;
    let dispatch_outcome =
        worker::dispatch_pool(&built.fixtures, &worker_ctx, parallelism, move |r| {
            if let Some(line) = progress_line(r, progress_quiet) {
                eprintln!("{line}");
            }
            // Emit any non-fatal per-fixture warning on a separate line,
            // independent of `--quiet` (a warning that the adopter asked
            // for visibility into shouldn't be hidden by a verdict-only
            // quiet mode), including the LARGE_SNAPSHOT line.
            emit_fixture_warnings(r);
        });

    let worker::DispatchOutcome {
        results,
        freshness_failure,
        environment_failures,
        unfinished: runs,
    } = dispatch_outcome;
    // Every fixture without a verdict, in dispatch (lexicographic) order.
    let mut unfinished: Vec<UnfinishedFixture> = environment_failures
        .iter()
        .map(|failure| UnfinishedFixture {
            suite: suite.name.clone(),
            relative_path: failure.fixture.clone(),
            reason: Unfinished::EnvironmentFailure {
                cause: failure.cause.clone(),
            },
            cleanup_failure: failure.cleanup_failure.clone(),
        })
        .chain(runs.into_iter().map(|run| UnfinishedFixture {
            suite: suite.name.clone(),
            relative_path: run.fixture,
            reason: run.reason,
            cleanup_failure: run.cleanup_failure,
        }))
        .collect();
    unfinished.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    match stop_outcomes(&suite.name, freshness_failure, environment_failures) {
        Some((outcome, concurrent)) => Err(Stopped {
            outcome,
            results,
            unfinished,
            concurrent,
        }),
        None => {
            if multi_suite {
                print_per_suite_aggregate(suite, &results);
            }
            Ok(Dispatched {
                results,
                unfinished,
            })
        }
    }
}

/// The outcome a dispatch that stopped ends the session with, and a less
/// severe one seen in the same dispatch, or `None` when it did not stop.
///
/// With an environment failure and a freshness drift in one dispatch, the
/// outcome is the more severe `CRATE_LOAD_FAILED` (68 over 67), naming
/// the first fixture (in dispatch order) that hit it; the drift — often
/// why crates stopped loading — comes back beside it, as the error's
/// `concurrent` outcome, rather than lost.
fn stop_outcomes(
    suite: &str,
    freshness_failure: Option<crate::freshness::FreshnessFailure>,
    environment_failures: Vec<worker::CrateLoadFailure>,
) -> Option<(Box<Outcome>, Option<Box<Outcome>>)> {
    let drift = freshness_failure.map(|failure| {
        Box::new(Outcome::FreshnessDrift {
            invariant: failure.invariant_label().to_string(),
            detail: failure.detail(),
        })
    });
    let environment = environment_failures.into_iter().next().map(|failure| {
        Box::new(Outcome::CrateLoadFailed {
            suite: suite.to_string(),
            fixture: failure.fixture,
            cause: failure.cause,
            diagnostics: failure.diagnostics,
        })
    });
    match (environment, drift) {
        (Some(outcome), concurrent) => Some((outcome, concurrent)),
        (None, Some(outcome)) => Some((outcome, None)),
        (None, None) => None,
    }
}

/// Resolve the user's `--suite` selection against the parsed
/// [`Config::suites`] list. Returns indices in declared metadata order
/// — explicitly NOT in CLI argument order, so a multi-suite invocation
/// produces deterministic suite ordering regardless of how the user
/// arranged their `--suite` flags.
///
/// An empty CLI selection (the user passed no `--suite`) selects every
/// suite. An unknown name (no match in `config.suites`) is rejected
/// with the list of valid names so the adopter can fix the typo.
pub fn select_suites_by_cli(
    suites: &[Suite],
    cli_selection: &[String],
) -> Result<Vec<usize>, Error> {
    if cli_selection.is_empty() {
        return Ok((0..suites.len()).collect());
    }
    // Build the set of requested names (de-duplicated) and verify each
    // matches a known suite. Iteration order is metadata-declared order.
    let mut requested: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for name in cli_selection {
        if !suites.iter().any(|s| s.name == *name) {
            let known: Vec<String> = suites.iter().map(|s| format!("\"{}\"", s.name)).collect();
            return Err(Error::Session(Outcome::ConfigInvalid {
                message: format!(
                    "--suite \"{name}\" does not match any suite in [package.metadata.lihaaf]. Known suites: [{}].\nWhy this matters: lihaaf only runs suites that are declared in metadata; --suite cannot create a new one.",
                    known.join(", ")
                ),
            }));
        }
        requested.insert(name.as_str());
    }
    Ok(suites
        .iter()
        .enumerate()
        .filter(|(_, s)| requested.contains(s.name.as_str()))
        .map(|(i, _)| i)
        .collect())
}

/// How many fixtures one selected suite has, before and after `--filter`.
#[derive(Debug, Clone, Copy)]
struct SuiteSelection<'a> {
    suite: &'a str,
    discovered: usize,
    selected: usize,
}

/// Reject a run that would run no fixture at all: `--filter` matched
/// none of the selected suites' fixtures.
///
/// Discovery already rejects a suite without fixtures, so only a filter
/// can empty the selection. A run that tests nothing would exit 0 — a
/// mistyped filter in CI would look like a pass. A filter that matches
/// only some suites' fixtures is fine: the other suites run none.
fn check_fixture_selection(
    selection: &[SuiteSelection<'_>],
    filters: &[String],
) -> Result<(), Error> {
    if selection.iter().any(|suite| suite.selected > 0) {
        return Ok(());
    }
    let discovered: usize = selection.iter().map(|suite| suite.discovered).sum();
    let suites = selection
        .iter()
        .map(|suite| format!("\"{}\"", suite.suite))
        .collect::<Vec<_>>()
        .join(", ");
    let selector = if filters.is_empty() {
        // Unreachable through discovery, which rejects empty suites;
        // still worded for the case rather than assumed away.
        "the selection".to_string()
    } else {
        format!(
            "--filter {}",
            filters
                .iter()
                .map(|filter| format!("\"{filter}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Err(Error::Session(Outcome::ConfigInvalid {
        message: format!(
            "{selector} matched none of the {discovered} fixture{} in the selected suite{} \
             ({suites}).\nWhy this matters: a run that tests nothing would exit 0, so a \
             mistyped filter would look like a pass.\nFix: `--filter` matches a case-sensitive \
             substring of each fixture's path relative to the crate root, as `cargo lihaaf \
             --list` prints it; several filters select the fixtures any of them matches.",
            if discovered == 1 { "" } else { "s" },
            if selection.len() == 1 { "" } else { "s" },
        ),
    }))
}

/// Reject fixture directories of different suites that are one directory
/// on disk — through a symbolic link, `..`, or a spelling the
/// configuration's lexical check does not equate. Their snapshots would be
/// one set of files, written by suites built with different features.
/// Every suite is checked, selected or not: sharing a directory is a
/// configuration error whichever suites a run selects. Compared by
/// canonical path and, where the platform reports one, by directory
/// identity. `fixture_dirs` is every suite's located directories (see
/// [`discovery::configured_fixture_dirs`]).
fn check_shared_fixture_dirs(
    fixture_dirs: &[(&Suite, Vec<discovery::ConfiguredDir>)],
) -> Result<(), Error> {
    let mut seen: Vec<(&str, &discovery::ConfiguredDir)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for (suite, dirs) in fixture_dirs {
        for dir in dirs.iter().filter(|dir| dir.located.is_dir()) {
            let located = &dir.located;
            if let Some((other, other_dir)) = seen.iter().find(|(other, other_dir)| {
                *other != suite.name
                    && (other_dir.located.canonical() == located.canonical()
                        || (located.identity().is_some()
                            && other_dir.located.identity() == located.identity()))
            }) {
                problems.push(format!(
                    "\"{}\" in suite \"{}\" and \"{}\" in suite \"{other}\" are one directory ({})",
                    dir.configured.display(),
                    suite.name,
                    other_dir.configured.display(),
                    located.canonical().display()
                ));
            }
            seen.push((&suite.name, dir));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::Session(Outcome::ConfigInvalid {
        message: format!(
            "fixture_dirs of different suites name the same directory:\n{}\n\
             Why this matters: snapshot files (.stderr) live next to the .rs fixtures; two suites \
             sharing a directory would write conflicting snapshots.\n\
             Fix: give each suite a fixture directory of its own.",
            problems
                .iter()
                .map(|line| format!("  - {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    }))
}

/// One input of a run, where it is: a directory it reads fixtures,
/// snapshots, or sources from, which no directory lihaaf removes or
/// recreates may hold.
#[derive(Debug)]
struct Input {
    /// What it is, for messages.
    what: String,
    located: crate::managed_fs::Located,
}

/// What [`run_inputs`] collects the inputs of a run from.
struct RunInputSources<'a> {
    /// Every suite's configured fixture directories.
    fixture_dirs: &'a [(&'a Suite, Vec<discovery::ConfiguredDir>)],
    /// The fixtures the run selected, by suite.
    selected: &'a [(&'a Suite, Vec<discovery::Fixture>)],
    /// The configuration package's directory.
    crate_root: &'a Path,
    /// The workspace Cargo reports for the configuration package, with
    /// the packages outside it that path dependencies name.
    workspace: &'a declarations::WorkspaceLayout,
    /// The caller's further inputs (see [`SessionInputs::protected`]).
    protected: &'a [(String, PathBuf)],
}

/// The inputs of a run (see [`check_managed_overlap`]), each existing
/// directory once: every fixture directory of every suite
/// (`fixture_dirs`, see [`discovery::configured_fixture_dirs`]) —
/// selected or not, whatever `--filter` kept, holding fixtures or only
/// helpers or nothing — the directory of every selected fixture and of
/// its snapshot (in compat mode, the checkout's sources and the staged
/// snapshots), the configuration package's directory, the package
/// directory of every member of its workspace (the dylib package among
/// them), the directory of every package outside the workspace that a
/// path dependency names — a member's, or in turn such a package's, in
/// any dependency table (see [`declarations::PathPackage`]) — and the
/// caller's further inputs (for a file, its directory). Every one of them
/// is the adopter's: a package lihaaf builds or Cargo reads with it, or a
/// fixture or snapshot it compiles, compares, or writes.
///
/// # Errors
///
/// [`Error::Io`] naming a directory lihaaf cannot inspect.
fn run_inputs(sources: &RunInputSources<'_>) -> Result<Vec<Input>, Error> {
    fn add(inputs: &mut Vec<Input>, what: String, located: crate::managed_fs::Located) {
        if !inputs
            .iter()
            .any(|input| input.located.canonical() == located.canonical())
        {
            inputs.push(Input { what, located });
        }
    }
    let mut inputs: Vec<Input> = Vec::new();
    for (suite, dirs) in sources.fixture_dirs {
        for dir in dirs {
            add(
                &mut inputs,
                format!(
                    "suite \"{}\"'s fixture directory \"{}\"",
                    suite.name,
                    dir.configured.display()
                ),
                dir.located.clone(),
            );
        }
    }
    let locate = |path: &Path, what: &str| {
        crate::managed_fs::Located::find(path).map_err(|e| {
            Error::io(
                e,
                format!(
                    "inspecting {what} (lihaaf checks every input of a run before it removes or \
                     recreates its own directories)"
                ),
                Some(path.to_path_buf()),
            )
        })
    };
    // A fixture's directory, and its snapshot's (elsewhere in compat
    // mode, where `--bless` writes): each distinct directory once.
    let mut seen: std::collections::BTreeSet<&Path> = std::collections::BTreeSet::new();
    for (suite, fixtures) in sources.selected {
        for fixture in fixtures {
            for (dir, role) in [
                (fixture.path.parent(), "directory"),
                (fixture.snapshot.anchor.parent(), "snapshot directory"),
            ] {
                let Some(dir) = dir else {
                    continue;
                };
                if !seen.insert(dir) {
                    continue;
                }
                let what = format!(
                    "the {role} of suite \"{}\"'s fixture {}",
                    suite.name, fixture.relative_path
                );
                if let Some(located) = locate(dir, &what)? {
                    add(&mut inputs, what, located);
                }
            }
        }
    }
    let mut packages: Vec<(String, PathBuf)> = vec![(
        "the configuration package's directory".to_string(),
        sources.crate_root.to_path_buf(),
    )];
    for (name, manifest) in &sources.workspace.members {
        if let Some(dir) = manifest.parent() {
            packages.push((
                format!("the directory of workspace member `{name}`"),
                dir.to_path_buf(),
            ));
        }
    }
    for package in &sources.workspace.path_packages {
        packages.push((format!("the directory of {package}"), package.dir.clone()));
    }
    for (what, path) in packages {
        if let Some(located) = locate(&path, &what)? {
            add(&mut inputs, what, located);
        }
    }
    for (what, path) in sources.protected {
        let Some(located) = locate(path, what)? else {
            continue;
        };
        // A file is where its directory is: what would remove it is a
        // removal of that directory.
        let located = match (located.is_dir(), path.parent()) {
            (false, Some(dir)) => match locate(dir, what)? {
                Some(dir) => dir,
                None => continue,
            },
            _ => located,
        };
        add(&mut inputs, what.clone(), located);
    }
    Ok(inputs)
}

/// Whether `name`, an entry of the target directory, is one of lihaaf's
/// directories there: `lihaaf`, `lihaaf-build`, `lihaaf-build-<suite>`, or
/// `lihaaf-session-<random>` — in any letter case. On a filesystem that
/// folds case, `LIHAAF-BUILD` is the directory lihaaf removes as
/// `lihaaf-build`, and lihaaf cannot tell whether the target directory's
/// filesystem folds case, so it never takes such a name for an adopter's.
fn is_managed_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        let name = name.to_lowercase();
        name == "lihaaf"
            || name == "lihaaf-build"
            || name.starts_with("lihaaf-build-")
            || name.starts_with("lihaaf-session-")
    })
}

/// Reject a run with an input (see [`run_inputs`]) inside one of the
/// directories lihaaf manages in the target directory, `target_root` —
/// `lihaaf/`, `lihaaf-build[-<suite>]/`, `lihaaf-session-<random>/` — which
/// it removes and recreates: `--no-cache` removes every suite's, and every
/// run recreates the selected suites' dependency directories and staged
/// workspaces. An input there could vanish during this run or a later one,
/// whichever suites and fixtures it selects. `generated` are the names
/// lihaaf removes or recreates this run (`lihaaf`, and every configured
/// suite's build directory).
///
/// An input is inside one when its canonical path leads through one of
/// those names, in any letter case, or — where the platform reports
/// identities — when one of the directories on its way is one of lihaaf's
/// directories as they exist now (see [`managed_directories`]): the same
/// directory however it is spelled, also in another letter case on a
/// filesystem that folds case.
///
/// # Errors
///
/// [`Outcome::ConfigInvalid`] naming every such input; [`Error::Io`] when
/// the target directory cannot be read.
fn check_managed_overlap(
    inputs: &[Input],
    target_root: &crate::managed_fs::ManagedDir,
    generated: &[String],
) -> Result<(), Error> {
    let io = |e, context: &str| {
        Error::io(
            e,
            context.to_string(),
            Some(target_root.path().to_path_buf()),
        )
    };
    let target = target_root
        .canonical_path()
        .map_err(|e| io(e, "resolving the target directory"))?;
    let managed = managed_directories(target_root, generated)
        .map_err(|e| io(e, "inspecting lihaaf's directories in the target directory"))?;
    let problems = overlaps(inputs, &target, &managed);
    if problems.is_empty() {
        return Ok(());
    }
    Err(crate::error::ConfigDiagnostic::new(
        format!(
            "inputs of the run inside a directory lihaaf manages:\n{}",
            problems
                .iter()
                .map(|line| format!("  - {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        "lihaaf removes and recreates its directories in the target directory — `--no-cache` \
         every suite's, selected or not — so fixtures, snapshots, helpers, or sources in one of \
         them could disappear during a run, whichever suites and fixtures it selects.",
        "keep fixture directories and packages outside `target/lihaaf/`, \
         `target/lihaaf-build*/`, and `target/lihaaf-session-*/` (in any letter case).",
    )
    .into_error())
}

/// lihaaf's directories in the target directory `target_root` as they
/// exist now, each with its identity (where the platform reports one):
/// every name of `generated` — what lihaaf removes or recreates this run —
/// opened as lihaaf spells it, which on a filesystem that folds case opens
/// the directory in whatever case it was created, and every entry whose
/// name is one of lihaaf's (see [`is_managed_name`]). A name holding
/// something other than a real directory (a symbolic link lihaaf removes
/// or refuses as a link) holds nothing of lihaaf's.
///
/// # Errors
///
/// The I/O error of reading the target directory or opening an entry.
fn managed_directories(
    target_root: &crate::managed_fs::ManagedDir,
    generated: &[String],
) -> std::io::Result<Vec<(std::ffi::OsString, Option<crate::managed_fs::FileIdentity>)>> {
    let mut names: Vec<std::ffi::OsString> =
        generated.iter().map(std::ffi::OsString::from).collect();
    for name in target_root.child_names()? {
        if is_managed_name(&name) && !names.contains(&name) {
            names.push(name);
        }
    }
    let mut managed = Vec::new();
    for name in names {
        if let Some(dir) = target_root.open_existing_dir(&name)? {
            managed.push((name, dir.identity()));
        }
    }
    Ok(managed)
}

/// One line per input of `inputs` inside one of lihaaf's directories in
/// the target directory `target` (canonical): by the first name of its
/// path below `target`, or by the identities of `managed` (each existing
/// directory's name and identity) — see [`check_managed_overlap`].
fn overlaps(
    inputs: &[Input],
    target: &Path,
    managed: &[(std::ffi::OsString, Option<crate::managed_fs::FileIdentity>)],
) -> std::collections::BTreeSet<String> {
    let mut problems = std::collections::BTreeSet::new();
    for input in inputs {
        let canonical = input.located.canonical();
        let by_name = canonical
            .strip_prefix(target)
            .ok()
            .and_then(|inside| inside.components().next())
            .map(|first| first.as_os_str().to_os_string())
            .filter(|first| is_managed_name(first));
        let by_identity = || {
            managed.iter().find_map(|(name, identity)| {
                identity
                    .is_some_and(|identity| input.located.is_within(identity))
                    .then(|| name.clone())
            })
        };
        if let Some(name) = by_name.or_else(by_identity) {
            problems.insert(format!(
                "{}: {} is inside {}",
                input.what,
                canonical.display(),
                target.join(name).display()
            ));
        }
    }
    problems
}

/// Print [`std_source_warning`] for this run, if it applies.
fn print_std_source_warning(results: &[FixtureResult], toolchain: &Toolchain) {
    if let Some(warning) = std_source_warning(results, rust_src_installed(toolchain)) {
        eprintln!("lihaaf: warning: {warning}");
    }
}

/// Whether the toolchain has the `rust-src` component: the file rustc
/// itself checks before it reads standard-library sources.
fn rust_src_installed(toolchain: &Toolchain) -> bool {
    toolchain
        .sysroot
        .join("lib/rustlib/src/rust/library/std/src/lib.rs")
        .is_file()
}

/// The warning a run prints when snapshots of diagnostics that point into
/// the standard library were at stake and the `rust-src` component may
/// explain the outcome; `None` otherwise.
///
/// rustc renders a standard-library span differently when it cannot read
/// the source: it quotes nothing, may pick another span or drop a label,
/// and sizes the line-number gutter without that file. lihaaf normalizes
/// the path (see [`NormalizationContext::with_rust_commit_hash`]), but not
/// the layout, so a snapshot recorded with `rust-src` installed differs
/// from a run without it, and the reverse. Without `rust-src`, the warning
/// names the fixtures whose snapshot bytes were at stake (a diff, a missing
/// or blessed snapshot): this run's output is the one that differs. With
/// it, the warning names the fixtures whose snapshots differ, which were
/// perhaps recorded without it. A passing comparison means the snapshot
/// was recorded the same way, so it is never named.
fn std_source_warning(results: &[FixtureResult], rust_src_installed: bool) -> Option<String> {
    use crate::normalize::STD_SOURCE_PLACEHOLDER;
    use crate::verdict::Verdict;
    let differs = |verdict: &Verdict| match verdict {
        Verdict::SnapshotDiff { diff } => diff.contains(STD_SOURCE_PLACEHOLDER),
        Verdict::SnapshotDiffTooLarge {
            actual_head,
            expected_head,
            ..
        } => {
            actual_head.contains(STD_SOURCE_PLACEHOLDER)
                || expected_head.contains(STD_SOURCE_PLACEHOLDER)
        }
        _ => false,
    };
    let affected: Vec<&str> = results
        .iter()
        .filter(|r| {
            differs(&r.verdict)
                || (!rust_src_installed
                    && match &r.verdict {
                        // What was blessed is the output the run compared,
                        // so the result says it without reading the
                        // snapshot back.
                        Verdict::SnapshotMissing { .. } | Verdict::Blessed { .. } => {
                            r.output_points_into_std
                        }
                        _ => false,
                    })
        })
        .map(|r| r.relative_path.as_str())
        .collect();
    if affected.is_empty() {
        return None;
    }
    const SHOWN: usize = 5;
    let mut named = affected
        .iter()
        .take(SHOWN)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if affected.len() > SHOWN {
        named.push_str(&format!(", and {} more", affected.len() - SHOWN));
    }
    let one = affected.len() == 1;
    let count = affected.len();
    let plural = if one { "" } else { "s" };
    Some(if rust_src_installed {
        format!(
            "{count} fixture snapshot{plural} pointing into the standard library {} from this run \
             ({named}). This toolchain has the rust-src component; a snapshot recorded without it \
             quotes no source for such spans and may show other spans, labels, and line-number \
             widths. If {} recorded without rust-src, re-bless {} here and install rust-src \
             everywhere lihaaf runs (`rustup component add rust-src`).",
            if one { "differs" } else { "differ" },
            if one { "it was" } else { "they were" },
            if one { "it" } else { "them" },
        )
    } else {
        format!(
            "{count} fixture snapshot{plural} pointing into the standard library {} compared or \
             blessed without the toolchain's rust-src component ({named}). Without the standard \
             library's source, rustc quotes no source for such spans and may choose other spans, \
             labels, and line-number widths, so a snapshot recorded with rust-src installed \
             differs from this run, and the reverse. Run lihaaf with rust-src installed everywhere \
             (`rustup component add rust-src`), or nowhere.",
            if one { "was" } else { "were" },
        )
    })
}

fn print_aggregate(
    results: &[FixtureResult],
    unfinished: &[UnfinishedFixture],
    wall_ms: u64,
    cleanup_residue: bool,
) {
    let mut counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    for r in results {
        *counts.entry(r.verdict.label()).or_insert(0) += 1;
    }
    let mut summary = String::new();
    for (label, n) in &counts {
        if !summary.is_empty() {
            summary.push_str(", ");
        }
        summary.push_str(&format!("{n} {label}"));
    }
    if results.is_empty() {
        summary.push_str("0 results");
    }
    eprintln!("lihaaf: {summary}");

    // The aggregate line is kept to four buckets (`ok`, `failed`,
    // `summary` above carry every verdict label; this line re-projects
    // the four buckets reported as `ok`, `failed`, `timeout`,
    // adopter-friendly shape `<n> ok, <n> failed, <n> timeout, <n>
    // memory_exhausted` so CI greps and dashboards have a single fixed
    // line to anchor on regardless of which exotic verdicts a run
    // produced. `failed` aggregates everything that is neither pass
    // nor the named timeout/memory_exhausted buckets.
    let aggregate = aggregate_counts(results);
    eprintln!(
        "lihaaf: {} ok, {} failed, {} timeout, {} memory_exhausted",
        aggregate.ok, aggregate.failed, aggregate.timeout, aggregate.memory_exhausted
    );

    eprintln!("lihaaf: total wall-clock: {:.1}s", wall_ms as f64 / 1000.0);
    if cleanup_residue {
        eprintln!("lihaaf: CLEANUP_RESIDUE — one or more workdirs could not be removed:");
        let failures = results
            .iter()
            .map(|r| (&r.relative_path, &r.cleanup_failure))
            .chain(
                unfinished
                    .iter()
                    .map(|u| (&u.relative_path, &u.cleanup_failure)),
            );
        for (fixture, failure) in failures {
            if let Some(c) = failure {
                eprintln!(
                    "  {} (path={}, error={})",
                    fixture,
                    c.path.display(),
                    c.message
                );
            }
        }
    }

    // Render diff verdicts in full so adopters see the change, and the
    // cause of every verdict whose label alone does not say what happened.
    for detail in verdict_details(results) {
        eprintln!("{detail}");
    }
}

/// The detail block [`print_aggregate`] prints after the summary for each
/// result whose label alone does not say what happened: a diff, a missing
/// snapshot, an unexpected pass or failure, a snapshot past the size
/// ceiling, a crashed worker's cause, and where a malformed diagnostic
/// was found. Each starts with an empty line and `=== <fixture> (<LABEL>)
/// ===`.
fn verdict_details(results: &[FixtureResult]) -> Vec<String> {
    results.iter().filter_map(verdict_detail).collect()
}

/// The detail block of one result, if its verdict has one (see
/// [`verdict_details`]).
fn verdict_detail(r: &FixtureResult) -> Option<String> {
    use crate::verdict::{MalformedSource, Verdict};
    let header = format!("\n=== {} ({}) ===", r.relative_path, r.verdict.label());
    let body = match &r.verdict {
        Verdict::SnapshotDiff { diff } => diff.clone(),
        Verdict::SnapshotMissing { actual } => {
            format!("--- actual normalized stderr ---\n{actual}")
        }
        Verdict::ExpectedFailButPassed => {
            "fixture compiled successfully but is in a compile_fail dir".to_string()
        }
        Verdict::ExpectedPassButFailed { stderr } => stderr.clone(),
        Verdict::SnapshotDiffTooLarge {
            actual_lines,
            expected_lines,
            actual_head,
            expected_head,
        } => format!(
            "actual: {actual_lines} lines, expected: {expected_lines} lines\n--- actual head ---\n\
             {actual_head}\n--- expected head ---\n{expected_head}"
        ),
        Verdict::WorkerCrashed { cause } => cause.clone(),
        Verdict::MalformedDiagnostic {
            byte_offset,
            source,
            total_bytes,
        } => {
            let what = match source {
                MalformedSource::RustcRendered => "rustc's output holds bytes that are not UTF-8",
                MalformedSource::RustcJson => {
                    "a line of rustc's output starts like a JSON diagnostic but is not a \
                     complete one"
                }
                MalformedSource::Snapshot => "the snapshot holds bytes that are not UTF-8",
            };
            format!(
                "{what}: at byte {byte_offset} of {total_bytes}; nothing was compared or blessed"
            )
        }
        _ => return None,
    };
    Some(format!("{header}\n{body}"))
}

/// The progress line printed when a fixture's result arrives, or `None`
/// when `--quiet` leaves it out.
///
/// Normally every result prints `lihaaf: <VERDICT, right-aligned> <path>
/// (<ms> ms)`. Under `--quiet` only a verdict other than `OK` prints, as
/// `lihaaf: <VERDICT> <path>`: a failure, and `BLESSED`, which says
/// `--bless` rewrote that fixture's snapshot — what `git diff` should be
/// read for.
fn progress_line(r: &FixtureResult, quiet: bool) -> Option<String> {
    if quiet {
        (!matches!(r.verdict, crate::verdict::Verdict::Ok))
            .then(|| format!("lihaaf: {} {}", r.verdict.label(), r.relative_path))
    } else {
        Some(format!(
            "lihaaf: {:>26} {} ({} ms)",
            r.verdict.label(),
            r.relative_path,
            r.wall_ms
        ))
    }
}

/// One-line per-suite aggregate emitted between suites in a multi-suite
/// run. Skipped on single-suite runs so output stays byte-identical for
/// adopters who never declare a named suite.
///
/// Format pinned to:
/// `lihaaf: suite "<name>": <n> ok, <n> failed, <n> timeout, <n> memory_exhausted`
fn print_per_suite_aggregate(suite: &Suite, results: &[FixtureResult]) {
    let agg = aggregate_counts(results);
    eprintln!(
        "lihaaf: suite \"{}\": {} ok, {} failed, {} timeout, {} memory_exhausted",
        suite.name, agg.ok, agg.failed, agg.timeout, agg.memory_exhausted
    );
}

/// Render the notes attached to a fixture result, on lines of their own
/// after its verdict line, whatever `--quiet` says: the `LARGE_SNAPSHOT`
/// warning (the diff complexity ceiling, spec §7.2) and why `--bless`
/// did not record a snapshot ([`fixture_notes`]).
fn emit_fixture_warnings(r: &FixtureResult) {
    for line in fixture_notes(r) {
        eprintln!("{line}");
    }
}

/// The lines [`emit_fixture_warnings`] prints for `r`, in fixed formats:
///
/// - `lihaaf: LARGE_SNAPSHOT <path> (<expected>/<actual> lines)`;
/// - `lihaaf: warning: <path>: the snapshot was not blessed: <why>
///   (<snapshot path>)`;
/// - `lihaaf: warning: <path>: rustc cannot find ...` when the fixture
///   imports the dylib crate by its package name, which fixtures do not
///   receive (it is passed under its library name).
///
/// Neither alters the fixture's verdict or the session's exit code; a
/// snapshot that was not blessed keeps its `SNAPSHOT_DIFF` /
/// `SNAPSHOT_MISSING` verdict, which already fails the run.
fn fixture_notes(r: &FixtureResult) -> Vec<String> {
    use crate::verdict::FixtureWarning;
    let mut lines = Vec::new();
    if let Some(FixtureWarning::LargeSnapshot {
        expected_lines,
        actual_lines,
    }) = &r.warning
    {
        lines.push(format!(
            "lihaaf: LARGE_SNAPSHOT {} ({}/{} lines)",
            r.relative_path, expected_lines, actual_lines
        ));
    }
    if let Some(failure) = &r.bless_failure {
        lines.push(format!(
            "lihaaf: warning: {}: the snapshot was not blessed: {} ({})",
            r.relative_path,
            failure.message,
            failure.snapshot_path.display()
        ));
    }
    if let Some(import) = &r.library_name_import {
        lines.push(format!(
            "lihaaf: warning: {}: rustc cannot find `{package_crate}`: fixtures receive the dylib \
             crate under its library name `{library}`, not its package name `{package}` — write \
             `{library}::...` in the fixture, then re-bless if its snapshot recorded this error",
            r.relative_path,
            package_crate = import.package.replace('-', "_"),
            library = import.library,
            package = import.package,
        ));
    }
    lines
}

/// Bucketed counts for the aggregate line. Captures the four
/// names the worked example calls out (`ok`, `failed`, `timeout`,
/// `memory_exhausted`); every other verdict folds into `failed` so the
/// line stays at four buckets regardless of how exotic a run got.
#[derive(Debug, Default, Clone, Copy)]
struct AggregateCounts {
    ok: usize,
    failed: usize,
    timeout: usize,
    memory_exhausted: usize,
}

/// Bucket per-fixture verdicts into the four buckets the aggregate line names.
///
/// `Ok` and `Blessed` count as `ok` (verdict-table footnote: "Treated as
/// OK for exit-code purposes"). `Timeout` and `MemoryExhausted` are
/// dedicated buckets. Everything else (`SnapshotDiff`,
/// `SnapshotMissing`, `WorkerCrashed`, `MalformedDiagnostic`,
/// `SnapshotDiffTooLarge`, `ExpectedFailButPassed`,
/// `ExpectedPassButFailed`) folds into `failed` — the worked
/// example's "failed" bucket is the catch-all for "fixture did not pass
/// for a reason other than timeout or memory_exhausted."
fn aggregate_counts(results: &[FixtureResult]) -> AggregateCounts {
    use crate::verdict::Verdict;
    let mut a = AggregateCounts::default();
    for r in results {
        match &r.verdict {
            Verdict::Ok | Verdict::Blessed { .. } => a.ok += 1,
            Verdict::Timeout => a.timeout += 1,
            Verdict::MemoryExhausted => a.memory_exhausted += 1,
            _ => a.failed += 1,
        }
    }
    a
}

/// The suite's worker count: `--jobs` (validated non-zero) or the CPU
/// count, capped by how many fixtures at the suite's
/// `per_fixture_memory_mb` fit in RAM; at least one.
fn compute_parallelism(jobs: Option<NonZeroUsize>, suite: &Suite) -> NonZeroUsize {
    let cpu_cap = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let ram_cap = match util::total_ram_mb() {
        Some(total) => total
            .checked_div(u64::from(suite.per_fixture_memory_mb))
            .and_then(|cap| usize::try_from(cap).ok())
            .and_then(NonZeroUsize::new)
            .unwrap_or(NonZeroUsize::MIN),
        None => cpu_cap, // honest fallback when the platform doesn't expose RAM
    };
    jobs.unwrap_or(cpu_cap).min(ram_cap)
}

/// The manifest a session reads: `--manifest-path`, resolved against the
/// directory lihaaf was started in, `cwd`, when relative, or the first
/// `Cargo.toml` in `cwd` or one of its ancestors.
fn resolve_manifest_path(cli: &Cli, cwd: &Path) -> Result<PathBuf, Error> {
    if let Some(p) = &cli.manifest_path {
        // Absolutize relative manifest paths so downstream
        // [`derive_crate_root`] never falls into the
        // single-component-relative trap: `Path::parent` of
        // `PathBuf::from("Cargo.toml")` is `Some("")`, not `None`, so
        // a naive `parent().unwrap_or_else(|| ".".into())` would set
        // `CARGO_MANIFEST_DIR=""` for the bare `--manifest-path
        // Cargo.toml` invocation, which is not Cargo-equivalent.
        // Cargo's own `CARGO_MANIFEST_DIR` is absolute, so we match
        // that shape by joining against the starting directory (lexical
        // absolutization, no symlink resolution — Cargo itself does
        // not canonicalize).
        let p = absolutize_manifest_path(p, cwd);
        if !p.is_file() {
            return Err(Error::Session(Outcome::ConfigInvalid {
                message: format!(
                    "--manifest-path={} does not point at an existing file.\nWhy this matters: lihaaf needs the consumer's Cargo.toml.\nFix: pass the path of the crate's Cargo.toml, absolute or relative to {}.",
                    p.display(),
                    cwd.display()
                ),
            }));
        }
        return Ok(p);
    }
    // Walk up from the starting directory looking for Cargo.toml. It is
    // absolute (the process's current directory, or a canonical compat
    // root), so candidates produced here are already absolute and need
    // no further normalization.
    let mut dir = cwd.to_path_buf();
    loop {
        let candidate = dir.join("Cargo.toml");
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !dir.pop() {
            return Err(Error::Session(Outcome::ConfigInvalid {
                message: format!(
                    "no Cargo.toml found in {} or any parent.\nWhy this matters: lihaaf reads \
                     `[package.metadata.lihaaf]` from the consumer crate.\nFix: cd into a crate \
                     directory or pass --manifest-path.",
                    cwd.display()
                ),
            }));
        }
    }
}

/// Lexically absolutize a manifest path supplied via `--manifest-path`.
///
/// If the path is already absolute, return it unchanged. Otherwise,
/// join it against the starting directory `cwd` (absolute). Symlinks
/// are not resolved — Cargo's own manifest-path handling is lexical,
/// and resolving symlinks here would produce a `CARGO_MANIFEST_DIR`
/// that diverges from what `cargo build --manifest-path …` would set.
fn absolutize_manifest_path(p: &Path, cwd: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Derive the consumer-crate root from a (preferably absolute)
/// manifest path.
///
/// Production callers route through [`resolve_manifest_path`], which
/// absolutizes `--manifest-path` inputs, so `manifest_path.parent()`
/// is always non-empty on that path. The defensive `is_empty` guard
/// below handles direct callers and any future refactor that bypasses
/// the absolutize step: a single-component relative path like
/// `PathBuf::from("Cargo.toml")` has `parent() == Some("")` (not
/// `None`), so the bare `.unwrap_or_else(|| ".".into())` fallback
/// never fires and the env var would be set to the empty string.
/// Falling back to `.` keeps downstream
/// `cmd.env("CARGO_MANIFEST_DIR", &crate_root)` working against the
/// rustc child's current working directory rather than silently
/// emitting an empty value — itself a non-Cargo-equivalent path shape.
fn derive_crate_root(manifest_path: &Path) -> PathBuf {
    match manifest_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The directory a suite's `$WORKSPACE` placeholder stands for: the
/// configuration package's directory `crate_root`, except for a staged
/// suite (`build_targets`), whose staged dylib reports sibling members
/// by absolute path — it uses the root of the workspace Cargo puts the
/// package in, `workspace_root()`, called only then.
fn normalization_root_for_suite(
    suite: &Suite,
    crate_root: &Path,
    workspace_root: impl FnOnce() -> Result<PathBuf, Error>,
) -> Result<PathBuf, Error> {
    if suite.build_targets.is_empty() {
        Ok(crate_root.to_path_buf())
    } else {
        workspace_root()
    }
}

fn toml_value_to_json(v: &toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s.clone()),
        toml::Value::Integer(i) => serde_json::Value::Number((*i).into()),
        toml::Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        toml::Value::Boolean(b) => serde_json::Value::Bool(*b),
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
        toml::Value::Array(a) => {
            serde_json::Value::Array(a.iter().map(toml_value_to_json).collect())
        }
        toml::Value::Table(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t {
                map.insert(k.clone(), toml_value_to_json(v));
            }
            serde_json::Value::Object(map)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_SUITE_NAME;

    fn suite(name: &str, per_fixture_mb: u32) -> Suite {
        Suite {
            name: name.into(),
            extern_crates: vec!["x".into()],
            fixture_dirs: vec![],
            features: vec![],
            allow_lints: vec![],
            edition: "2021".into(),
            dev_deps: vec![],
            build_targets: Default::default(),
            compile_fail_marker: "compile_fail".into(),
            fixture_timeout_secs: 90,
            per_fixture_memory_mb: per_fixture_mb,
            extra_substitutions: vec![],
            strip_lines: vec![],
            strip_line_prefixes: vec![],
            keep_foreign_span_bodies: false,
            inherited: Default::default(),
        }
    }

    /// Helper: build a `Cli` with every flag in its non-compat default
    /// posture, then let each test override the specific fields it
    /// cares about. Keeps unit tests insulated from purely-additive
    /// struct extensions (the compat-mode fields, etc.).
    fn default_test_cli() -> Cli {
        Cli {
            bless: false,
            compat: false,
            compat_cargo_test_argv: None,
            compat_commit: None,
            compat_filter: vec![],
            compat_manifest: None,
            compat_package: None,
            compat_report: None,
            compat_root: None,
            compat_trybuild_macro: vec![],
            filter: vec![],
            jobs: None,
            suite: vec![],
            no_cache: false,
            manifest_path: None,
            list: false,
            quiet: true,
            verbose: false,
            use_symlink: false,
            keep_output: false,
            inner_compat_normalize: false,
        }
    }

    #[test]
    fn parallelism_respects_explicit_jobs() {
        let p = compute_parallelism(NonZeroUsize::new(2), &suite(DEFAULT_SUITE_NAME, 1024));
        assert!(p.get() <= 2);
        let p2 = compute_parallelism(NonZeroUsize::new(1), &suite(DEFAULT_SUITE_NAME, 1024));
        assert_eq!(p2.get(), 1);
    }

    #[test]
    fn parallelism_is_at_least_one() {
        // Even with an absurd per-fixture cap — or none at all, which a
        // deserialized suite could carry — there is one worker, and no
        // division by zero.
        for per_fixture_mb in [u32::MAX / 2, 0] {
            let p = compute_parallelism(None, &suite(DEFAULT_SUITE_NAME, per_fixture_mb));
            assert!(p.get() >= 1);
        }
    }

    /// A `Cli` adjusted to `jobs = 0` after parsing (which rejects `-j 0`)
    /// is refused as a usage error before anything runs, rather than
    /// reaching dispatch with no worker.
    #[test]
    fn zero_jobs_set_after_parsing_are_refused() {
        let mut cli = default_test_cli();
        cli.jobs = Some(0);
        cli.manifest_path = Some(PathBuf::from("/nonexistent/Cargo.toml"));
        match run(cli) {
            Err(Error::Cli {
                clap_exit_code,
                message,
            }) => {
                assert_eq!(clap_exit_code, 2);
                assert!(message.contains("`jobs` is 0"), "{message}");
            }
            other => panic!("expected a usage error, got {other:?}"),
        }
    }

    /// With an environment failure and a freshness drift in one dispatch,
    /// the session ends with the more severe `CRATE_LOAD_FAILED` (68, over
    /// 67), naming the first failing fixture, and keeps the drift beside it.
    #[test]
    fn an_environment_failure_outranks_a_concurrent_drift() {
        let failure = |fixture: &str| worker::CrateLoadFailure {
            fixture: fixture.into(),
            cause: crate::error::CrateLoadCause::MissingCrate,
            diagnostics: "error[E0463]".into(),
            cleanup_failure: None,
        };
        let drift = || crate::freshness::FreshnessFailure::DylibMissing {
            path: PathBuf::from("/p/libconsumer.so"),
        };
        let (outcome, concurrent) = stop_outcomes(
            "default",
            Some(drift()),
            vec![failure("tests/a.rs"), failure("tests/b.rs")],
        )
        .unwrap();
        assert_eq!(outcome.exit_code(), ExitCode::CrateLoadFailed);
        assert!(
            matches!(&*outcome, Outcome::CrateLoadFailed { fixture, .. } if fixture == "tests/a.rs"),
            "{outcome:?}"
        );
        assert_eq!(
            concurrent.map(|outcome| outcome.exit_code()),
            Some(ExitCode::ToolchainDrift)
        );
        let (outcome, concurrent) = stop_outcomes("default", Some(drift()), Vec::new()).unwrap();
        assert_eq!(outcome.exit_code(), ExitCode::ToolchainDrift);
        assert!(concurrent.is_none());
        let (outcome, concurrent) =
            stop_outcomes("default", None, vec![failure("tests/a.rs")]).unwrap();
        assert_eq!(outcome.exit_code(), ExitCode::CrateLoadFailed);
        assert!(concurrent.is_none());
        assert!(stop_outcomes("default", None, Vec::new()).is_none());
    }

    #[test]
    fn std_source_warning_names_snapshots_at_stake_without_rust_src() {
        use crate::verdict::{FixtureResult, Verdict};
        let result = |path: &str, verdict| FixtureResult::new(path, verdict, 0);
        // What a blessed result says about its output is read from the
        // result: the snapshot is not read back (here it does not even
        // exist).
        let mut blessed = result(
            "b.rs",
            Verdict::Blessed {
                snapshot_path: PathBuf::from("/nonexistent/blessed.stderr"),
            },
        );
        blessed.output_points_into_std = true;
        let std_diff = "-   --> $RUST/lib/rustlib/src/rust/library/core/src/option.rs\n";
        let results = vec![
            result(
                "a.rs",
                Verdict::SnapshotDiff {
                    diff: std_diff.into(),
                },
            ),
            blessed,
            result(
                "c.rs",
                Verdict::SnapshotDiff {
                    diff: "- error: x\n".into(),
                },
            ),
            result("d.rs", Verdict::Ok),
        ];
        let warning = std_source_warning(&results, false).unwrap();
        assert!(
            warning.starts_with(
                "2 fixture snapshots pointing into the standard library were compared or \
                 blessed without the toolchain's rust-src component (a.rs, b.rs)."
            ),
            "{warning}"
        );
        assert!(
            warning.contains("rustup component add rust-src"),
            "{warning}"
        );
        // With no standard-library span at stake, there is nothing to say.
        assert_eq!(std_source_warning(&results[2..], false), None);
        assert_eq!(std_source_warning(&results[2..], true), None);

        // With rust-src installed, a differing snapshot may have been
        // recorded without it; a blessed or missing one is this run's own
        // output, recorded the recommended way.
        let warning = std_source_warning(&results, true).unwrap();
        assert!(
            warning.starts_with(
                "1 fixture snapshot pointing into the standard library differs from this run \
                 (a.rs). This toolchain has the rust-src component;"
            ),
            "{warning}"
        );
        assert!(
            warning.contains("If it was recorded without rust-src, re-bless it here"),
            "{warning}"
        );
        let mut missing = result(
            "e.rs",
            Verdict::SnapshotMissing {
                actual: std_diff.into(),
            },
        );
        missing.output_points_into_std = true;
        let missing = [missing];
        assert_eq!(std_source_warning(&missing, true), None);
        assert!(std_source_warning(&missing, false).is_some());
    }

    /// A snapshot `--bless` did not write is named with the reason, next
    /// to any `LARGE_SNAPSHOT` warning: the verdict alone (still
    /// `SNAPSHOT_DIFF`) used to be all a refused bless left behind.
    #[test]
    fn fixture_notes_name_large_snapshots_and_refused_blesses() {
        use crate::verdict::{BlessFailure, FixtureResult, FixtureWarning, Verdict};
        let mut result = FixtureResult::new(
            "tests/compile_fail/x.rs",
            Verdict::SnapshotDiff { diff: "d".into() },
            0,
        );
        assert!(fixture_notes(&result).is_empty());
        result.warning = Some(FixtureWarning::LargeSnapshot {
            expected_lines: 10_001,
            actual_lines: 10_002,
        });
        result.bless_failure = Some(BlessFailure {
            snapshot_path: PathBuf::from("/p/tests/compile_fail/x.stderr"),
            message: "the snapshot changed after lihaaf compared against it".into(),
        });
        assert_eq!(
            fixture_notes(&result),
            [
                "lihaaf: LARGE_SNAPSHOT tests/compile_fail/x.rs (10001/10002 lines)",
                "lihaaf: warning: tests/compile_fail/x.rs: the snapshot was not blessed: the \
                 snapshot changed after lihaaf compared against it \
                 (/p/tests/compile_fail/x.stderr)",
            ]
        );
    }

    #[test]
    fn interruption_summary_names_completed_suites_and_blessed_snapshots() {
        use crate::verdict::{FixtureResult, Verdict};
        let result = |verdict| FixtureResult::new("x", verdict, 0);
        let results = vec![
            result(Verdict::Ok),
            result(Verdict::Blessed {
                snapshot_path: PathBuf::from("a.stderr"),
            }),
        ];
        let unfinished = |path: &str, reason| UnfinishedFixture {
            suite: "spatial".into(),
            relative_path: path.into(),
            reason,
            cleanup_failure: None,
        };
        let without = [
            unfinished("a.rs", Unfinished::NotStarted),
            unfinished("b.rs", Unfinished::NotStarted),
            unfinished(
                "c.rs",
                Unfinished::EnvironmentFailure {
                    cause: crate::error::CrateLoadCause::MissingCrate,
                },
            ),
            unfinished("d.rs", Unfinished::RetryNotRun),
        ];
        assert_eq!(
            interruption_summary("spatial", &["default".to_string()], &results, &without),
            "lihaaf: session stopped while running suite \"spatial\" (completed suite \
             \"default\"); 2 fixture verdicts recorded and 1 snapshot blessed before the failure; \
             4 fixtures without a verdict: 2 not started, 1 environment failure, 1 out-of-memory \
             retry not run."
        );
        assert_eq!(
            interruption_summary("default", &[], &[], &[]),
            "lihaaf: session stopped while running suite \"default\" (no suite completed); 0 \
             fixture verdicts recorded and 0 snapshots blessed before the failure; every selected \
             fixture has a verdict."
        );
    }

    #[test]
    fn fixture_warnings_default_to_none_on_construction() {
        // The dispatch loop has a hard invariant: no FixtureResult is
        // constructed in worker.rs without an explicit `warning` field.
        // This test exercises the default-None case so a future change
        // that drops the field would fail to compile, signaling intent.
        use crate::verdict::{FixtureResult, Verdict};
        let r = FixtureResult::new("x", Verdict::Ok, 0);
        assert!(r.warning.is_none());
    }

    #[test]
    fn aggregate_counts_buckets_per_section_3_3() {
        use crate::verdict::{FixtureResult, Verdict};
        let r = |label: &str, v: Verdict| FixtureResult::new(label.to_string(), v, 0);
        let results = vec![
            r("a", Verdict::Ok),
            r(
                "b",
                Verdict::Blessed {
                    snapshot_path: PathBuf::from("/tmp/x.stderr"),
                },
            ),
            r("c", Verdict::Timeout),
            r("d", Verdict::Timeout),
            r("e", Verdict::MemoryExhausted),
            r(
                "f",
                Verdict::SnapshotDiff {
                    diff: "diff".into(),
                },
            ),
            r("g", Verdict::ExpectedFailButPassed),
            r(
                "h",
                Verdict::WorkerCrashed {
                    cause: "signal: 11".into(),
                },
            ),
        ];
        let agg = aggregate_counts(&results);
        // Ok + Blessed → 2 ok. SnapshotDiff + ExpectedFailButPassed +
        // WorkerCrashed → 3 failed. Two Timeout, one MemoryExhausted.
        assert_eq!(agg.ok, 2);
        assert_eq!(agg.failed, 3);
        assert_eq!(agg.timeout, 2);
        assert_eq!(agg.memory_exhausted, 1);
    }

    /// Run `derive_crate_root` against `input` and assert:
    /// 1. The returned path equals `PathBuf::from(expected)`.
    /// 2. The returned path is NEVER the empty path. A bare `Cargo.toml`
    ///    has `parent() == Some("")`, so callers must not let the empty
    ///    parent propagate to `CARGO_MANIFEST_DIR`.
    fn assert_derive_crate_root_equals(input: &str, expected: &str) {
        let root = derive_crate_root(&PathBuf::from(input));
        assert_eq!(root, PathBuf::from(expected));
        assert!(
            !root.as_os_str().is_empty(),
            "crate root must never be the empty path"
        );
    }

    /// A single-component manifest path must not yield an empty
    /// crate-root. `Path::parent()` returns `Some("")` for such inputs,
    /// not `None`, so `derive_crate_root` must normalize the empty parent
    /// to the current directory.
    #[test]
    fn derive_crate_root_handles_bare_cargo_toml() {
        assert_derive_crate_root_equals("Cargo.toml", ".");
    }

    /// A `parent()` of `None` (the original assumed case) must also
    /// resolve to `.`. The empty path itself is the trivial input that
    /// produces this shape.
    #[test]
    fn derive_crate_root_falls_back_for_parentless_input() {
        assert_derive_crate_root_equals("", ".");
    }

    /// Absolute manifest paths produce absolute crate roots — the
    /// Cargo-equivalent shape adopters expect.
    #[test]
    fn derive_crate_root_returns_parent_of_absolute_manifest() {
        #[cfg(unix)]
        assert_derive_crate_root_equals("/abs/pkg/Cargo.toml", "/abs/pkg");
        #[cfg(windows)]
        assert_derive_crate_root_equals(r"C:\abs\pkg\Cargo.toml", r"C:\abs\pkg");
    }

    /// Multi-component relative paths already had a non-empty
    /// `parent()`, but the invariant is pinned here so a future
    /// refactor cannot regress them either.
    #[test]
    fn derive_crate_root_returns_parent_of_relative_workspace_member() {
        assert_derive_crate_root_equals("member/Cargo.toml", "member");
    }

    #[test]
    fn default_suite_normalization_root_stays_at_crate_root_under_workspace() {
        let crate_root = PathBuf::from("/w/axum-macros");
        let root =
            normalization_root_for_suite(&suite(DEFAULT_SUITE_NAME, 1024), &crate_root, || {
                panic!("a suite without build_targets never asks Cargo for its workspace")
            })
            .unwrap();
        assert_eq!(root, crate_root);
    }

    fn staged_suite() -> Suite {
        let mut staged = suite("from_request", 1024);
        staged.build_targets = crate::config::BuildTargets::try_from(vec!["tests".into()]).unwrap();
        staged.dev_deps = vec!["axum".into()];
        staged
    }

    /// `$WORKSPACE` for a staged suite is the root of the workspace Cargo
    /// reports for the configuration package.
    fn staged_root(manifest: &Path) -> PathBuf {
        normalization_root_for_suite(&staged_suite(), manifest.parent().unwrap(), || {
            declarations::workspace_layout(manifest, &Toolchain::for_tests())
                .map(|workspace| workspace.root)
        })
        .unwrap()
    }

    fn write_package(dir: &Path, name: &str, extra: &str) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n{extra}"
            ),
        )
        .unwrap();
    }

    #[test]
    fn staged_suite_normalization_root_is_the_cargo_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace_root = tmp.path();
        let member_dir = workspace_root.join("axum-macros");
        let sibling_dir = workspace_root.join("axum").join("src");
        write_package(&member_dir, "axum-macros", "");
        write_package(&workspace_root.join("axum"), "axum", "");
        std::fs::write(
            workspace_root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"axum-macros\", \"axum\"]\n",
        )
        .unwrap();
        let member_manifest = member_dir.join("Cargo.toml");

        let root = staged_root(&member_manifest);
        let ctx = NormalizationContext::new(root.clone(), PathBuf::from("/rust"));
        let actual = crate::normalize::normalize(
            &format!(
                "note: required by a bound\n   --> {}/method_routing.rs:167:16\n",
                sibling_dir.display()
            ),
            &ctx,
            &member_dir.join("tests/from_request/fail"),
        );

        // The usual layout: the same root the ancestor workspace has.
        assert_eq!(root, workspace_root);
        assert!(actual.contains("$WORKSPACE/axum/src/method_routing.rs"));
        assert!(
            !actual.contains(workspace_root.to_string_lossy().as_ref()),
            "local absolute workspace path leaked through: {actual}"
        );
    }

    /// Layouts an ancestor walk gets wrong: a member excluded from the
    /// workspace above it, a package that is its own workspace inside
    /// another, a package that names its workspace with
    /// `package.workspace`, and a checkout reached through a symlink.
    #[test]
    fn staged_suite_normalization_root_follows_cargo_not_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        std::fs::create_dir_all(&outer).unwrap();
        std::fs::write(
            outer.join("Cargo.toml"),
            "[workspace]\nmembers = [\"member\"]\nexclude = [\"excluded\", \"nested\"]\n",
        )
        .unwrap();
        write_package(&outer.join("member"), "member", "");
        write_package(&outer.join("excluded"), "excluded", "");
        write_package(&outer.join("nested"), "nested", "\n[workspace]\n");
        assert_eq!(staged_root(&outer.join("member/Cargo.toml")), outer);
        assert_eq!(
            staged_root(&outer.join("excluded/Cargo.toml")),
            outer.join("excluded")
        );
        assert_eq!(
            staged_root(&outer.join("nested/Cargo.toml")),
            outer.join("nested")
        );

        // `package.workspace` names a workspace that is not an ancestor.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("Cargo.toml"),
            "[workspace]\nmembers = [\"../pointer\"]\n",
        )
        .unwrap();
        write_package(
            &tmp.path().join("pointer"),
            "pointer",
            "workspace = \"../elsewhere\"\n",
        );
        assert_eq!(
            staged_root(&tmp.path().join("pointer/Cargo.toml")),
            elsewhere
        );

        // Reached through a symlink, the root keeps the path the session
        // was given, which is the form diagnostics carry.
        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&outer, &link).unwrap();
            assert_eq!(staged_root(&link.join("member/Cargo.toml")), link);
        }
    }

    /// `resolve_manifest_path` must absolutize a relative
    /// `--manifest-path` so the derived crate root has Cargo's
    /// absolute shape rather than a relative `.`/empty fragment.
    /// The session-startup path then feeds an absolute
    /// `CARGO_MANIFEST_DIR` to every per-fixture rustc — matching what
    /// `cargo build --manifest-path Cargo.toml` would set.
    #[test]
    fn absolutize_manifest_path_promotes_bare_cargo_toml_to_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let abs = absolutize_manifest_path(&PathBuf::from("Cargo.toml"), &cwd);
        assert!(
            abs.is_absolute(),
            "absolutized manifest path must be absolute, got {abs:?}"
        );
        let root = derive_crate_root(&abs);
        assert!(
            root.is_absolute(),
            "derived crate root must be absolute, got {root:?}"
        );
        assert!(
            !root.as_os_str().is_empty(),
            "derived crate root must never be empty"
        );
        // The crate root is precisely the session directory, because
        // `Cargo.toml` is a single-segment file name.
        assert_eq!(root, cwd);
    }

    /// An already-absolute `--manifest-path` round-trips unchanged.
    #[test]
    fn absolutize_manifest_path_preserves_absolute_input() {
        #[cfg(unix)]
        let input = PathBuf::from("/etc/Cargo.toml");
        #[cfg(windows)]
        let input = PathBuf::from(r"C:\etc\Cargo.toml");
        let out = absolutize_manifest_path(&input, Path::new("/elsewhere"));
        assert_eq!(out, input);
    }

    /// A workspace of no members, for tests of the inputs of a run.
    fn no_workspace() -> declarations::WorkspaceLayout {
        declarations::WorkspaceLayout {
            root: PathBuf::from("/nonexistent/w"),
            members: std::collections::BTreeMap::new(),
            target_directory: PathBuf::from("/nonexistent/w/target"),
            path_packages: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// The inputs of a run with these fixture directories and fixtures,
    /// configuration package directory, workspace, and further inputs.
    fn inputs_of(
        fixture_dirs: &[(&Suite, Vec<discovery::ConfiguredDir>)],
        selected: &[(&Suite, Vec<discovery::Fixture>)],
        crate_root: &Path,
        workspace: &declarations::WorkspaceLayout,
        protected: &[(String, PathBuf)],
    ) -> Result<Vec<Input>, Error> {
        run_inputs(&RunInputSources {
            fixture_dirs,
            selected,
            crate_root,
            workspace,
            protected,
        })
    }

    /// The names a session with only the default suite removes or
    /// recreates.
    fn default_names() -> Vec<String> {
        vec!["lihaaf".to_string(), "lihaaf-build".to_string()]
    }

    /// A fixture whose snapshot lives in one of lihaaf's own directories
    /// is refused like a fixture that does: `--no-cache` or the session
    /// could delete the snapshot `--bless` writes there. A snapshot staged
    /// elsewhere in the target directory — where compat mode stages them —
    /// is fine.
    #[test]
    fn a_snapshot_home_inside_a_managed_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        for dir in ["lihaaf/staged", "compat-staged"] {
            std::fs::create_dir_all(target.join(dir)).unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("tests/ui")).unwrap();
        let source = tmp.path().join("tests/ui/a.rs");
        let fixture = |anchor: PathBuf| discovery::Fixture {
            path: source.clone(),
            relative_path: "tests/ui/a.rs".into(),
            stem: "a".into(),
            kind: discovery::FixtureKind::CompileFail,
            dir_identity: None,
            snapshot: discovery::SnapshotHome {
                anchor,
                dir_identity: None,
            },
        };
        let suite = suite(DEFAULT_SUITE_NAME, 1024);
        let target_root = crate::managed_fs::ManagedDir::open_root(&target).unwrap();
        let check = |anchor: PathBuf| {
            let selected = vec![(&suite, vec![fixture(anchor)])];
            check_managed_overlap(
                &inputs_of(&[], &selected, tmp.path(), &no_workspace(), &[]).unwrap(),
                &target_root,
                &default_names(),
            )
        };
        let message = match check(target.join("lihaaf/staged/a.rs")) {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        };
        crate::error::assert_config_diagnostic(&message);
        assert!(
            message.contains("the snapshot directory of suite \"default\"'s fixture tests/ui/a.rs")
                && message.contains("lihaaf/staged"),
            "{message}"
        );
        check(target.join("compat-staged/a.rs")).unwrap();
    }

    /// Every input of a run is protected, not only the fixtures a run
    /// selects: every suite's existing fixture directories (a missing one
    /// is no input, a file named as one is), the selected fixtures'
    /// directories, and the configuration package's directory, each
    /// directory once.
    #[test]
    fn the_inputs_of_a_run_cover_every_configured_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["cases/compile_fail", "named/helpers-only/support"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("cases/compile_fail/a.rs"), "").unwrap();
        std::fs::write(root.join("a-file"), "").unwrap();
        let mut default = suite(DEFAULT_SUITE_NAME, 1024);
        default.fixture_dirs = vec!["cases/compile_fail".into()];
        let mut named = suite("named", 1024);
        named.fixture_dirs = vec![
            "named/helpers-only".into(),
            "a-file".into(),
            "missing/dir".into(),
        ];
        let fixture_dirs = [&default, &named]
            .into_iter()
            .map(|suite| {
                (
                    suite,
                    discovery::configured_fixture_dirs(suite, root).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let selected = vec![(&default, discovery::collect(&default, root).unwrap())];
        let inputs = inputs_of(&fixture_dirs, &selected, root, &no_workspace(), &[]).unwrap();
        let mut whats: Vec<&str> = inputs.iter().map(|input| input.what.as_str()).collect();
        whats.sort_unstable();
        assert_eq!(
            whats,
            [
                "suite \"default\"'s fixture directory \"cases/compile_fail\"",
                "suite \"named\"'s fixture directory \"a-file\"",
                "suite \"named\"'s fixture directory \"named/helpers-only\"",
                "the configuration package's directory",
            ]
        );
    }

    /// The packages a run builds are inputs too: every member of the
    /// workspace (the dylib package among them, wherever it lives), every
    /// package outside it that a path dependency names — a member's, or in
    /// turn such a package's — and the caller's further inputs, a file
    /// counting as its directory. A member or path dependency inside
    /// `lihaaf-build/` used to go unchecked, and `--no-cache` removed it;
    /// so did a path dependency of a path dependency. A path package whose
    /// directory is missing is no input.
    #[test]
    fn the_inputs_of_a_run_cover_workspace_members_path_dependencies_and_given_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in [
            "member",
            "leaf",
            "deeper",
            "elsewhere/cases",
            "missing-parent",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("elsewhere/cases/filtered.rs"), "").unwrap();
        let path_package = |dir: &str, key: &str, declarer: &str| declarations::PathPackage {
            dir: root.join(dir),
            key: key.into(),
            declarer: declarer.into(),
        };
        let workspace = declarations::WorkspaceLayout {
            root: root.to_path_buf(),
            members: std::collections::BTreeMap::from([
                ("consumer".to_string(), root.join("Cargo.toml")),
                ("dylib-pkg".to_string(), root.join("member/Cargo.toml")),
            ]),
            target_directory: root.join("target"),
            path_packages: vec![
                path_package("leaf", "alias", "dylib-pkg"),
                path_package("deeper", "deeper", "leaf"),
                path_package("gone", "gone", "leaf"),
            ],
            warnings: Vec::new(),
        };
        let protected = [
            (
                "the trybuild fixture filtered.rs".to_string(),
                root.join("elsewhere/cases/filtered.rs"),
            ),
            ("nothing".to_string(), root.join("missing-parent/gone.rs")),
        ];
        let inputs = inputs_of(&[], &[], &root.join("member"), &workspace, &protected).unwrap();
        let located: Vec<(&str, PathBuf)> = inputs
            .iter()
            .map(|input| (input.what.as_str(), input.located.canonical().to_path_buf()))
            .collect();
        let canonical = |rel: &str| root.join(rel).canonicalize().unwrap();
        assert_eq!(
            located,
            [
                ("the configuration package's directory", canonical("member")),
                (
                    "the directory of workspace member `consumer`",
                    canonical("")
                ),
                (
                    "the directory of `alias`, a path dependency of `dylib-pkg`",
                    canonical("leaf")
                ),
                (
                    "the directory of `deeper`, a path dependency of `leaf`",
                    canonical("deeper")
                ),
                (
                    "the trybuild fixture filtered.rs",
                    canonical("elsewhere/cases")
                ),
            ],
            "the dylib member's directory is the configuration package's, named once"
        );
    }

    /// A configured directory lihaaf cannot inspect is an error, not a
    /// directory that is not there: it could be inside one of lihaaf's
    /// directories. A missing one, a dangling link included, is no input.
    #[cfg(unix)]
    #[test]
    fn a_fixture_directory_that_cannot_be_inspected_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("locked/cases")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
        let mut named = suite("named", 1024);
        named.fixture_dirs = vec!["dangling".into(), "nowhere/cases".into()];
        assert!(
            discovery::configured_fixture_dirs(&named, root)
                .unwrap()
                .is_empty()
        );
        named.fixture_dirs = vec!["locked/cases".into()];
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let searchable = std::fs::read_dir(root.join("locked")).is_ok();
        let result = discovery::configured_fixture_dirs(&named, root);
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        if searchable {
            // Permission bits do not stop this user (root): nothing to check.
            return;
        }
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("inspecting suite \"named\"'s fixture directory \"locked/cases\""),
            "{error}"
        );
    }

    /// An input is inside one of lihaaf's directories by the first name of
    /// its path below the target directory, or by identity: a directory on
    /// its way that is one of lihaaf's directories, however the path spells
    /// it — another letter case on a filesystem that folds case, a mount of
    /// it elsewhere. Neighbors with similar names are not lihaaf's.
    #[test]
    fn an_input_is_inside_a_managed_directory_by_name_or_by_identity() {
        use crate::managed_fs::{FileIdentity, Located};

        let target = Path::new("/w/target");
        let input = |what: &str, canonical: &str, chain: &[u64]| Input {
            what: what.to_string(),
            located: Located::for_tests(
                canonical.into(),
                chain.iter().copied().map(FileIdentity::for_tests).collect(),
            ),
        };
        let managed = [
            ("lihaaf-build".into(), Some(FileIdentity::for_tests(7))),
            ("lihaaf".into(), None),
        ];
        let inputs = [
            input("named", "/w/target/lihaaf-build-fast/cases", &[1, 2, 3]),
            input("session", "/w/target/lihaaf-session-1a2b/x", &[4]),
            input("folded", "/w/target/LIHAAF-BUILD/cases", &[8, 7, 3]),
            input("mounted", "/mnt/cases", &[9, 7]),
            input("neighbor", "/w/target/lihaaf-buildx/cases", &[10, 3]),
            input("overlay", "/w/target/lihaaf-overlay/tests", &[11, 3]),
            input("outside", "/w/tests/ui", &[12]),
        ];
        let problems: Vec<String> = overlaps(&inputs, target, &managed).into_iter().collect();
        assert_eq!(
            problems,
            [
                "folded: /w/target/LIHAAF-BUILD/cases is inside /w/target/LIHAAF-BUILD",
                "mounted: /mnt/cases is inside /w/target/lihaaf-build",
                "named: /w/target/lihaaf-build-fast/cases is inside \
                 /w/target/lihaaf-build-fast",
                "session: /w/target/lihaaf-session-1a2b/x is inside \
                 /w/target/lihaaf-session-1a2b",
            ]
        );
    }

    /// A symbolic link at one of lihaaf's names is no directory of lihaaf's:
    /// the session refuses it (see [`check_ownership`]) and never follows
    /// it, so what it points at — inputs included — is safe. A real
    /// directory there may hold inputs.
    #[cfg(unix)]
    #[test]
    fn only_real_directories_at_managed_names_hold_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let elsewhere = tmp.path().join("elsewhere/cases");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), target.join("lihaaf-build"))
            .unwrap();
        let target_root = crate::managed_fs::ManagedDir::open_root(&target).unwrap();
        let inputs = [Input {
            what: "linked".into(),
            located: crate::managed_fs::Located::find(&elsewhere)
                .unwrap()
                .unwrap(),
        }];
        check_managed_overlap(&inputs, &target_root, &default_names()).unwrap();

        std::fs::create_dir_all(target.join("lihaaf-build-fast/cases")).unwrap();
        let inputs = [Input {
            what: "inside".into(),
            located: crate::managed_fs::Located::find(&target.join("lihaaf-build-fast/cases"))
                .unwrap()
                .unwrap(),
        }];
        let message = check_managed_overlap(&inputs, &target_root, &default_names())
            .unwrap_err()
            .to_string();
        assert!(message.contains("inside: "), "{message}");
    }

    /// Everything at its names that is not a directory holding lihaaf's
    /// marker is named in one message — every suite's build directory,
    /// selected or not, and inside lihaaf's own `lihaaf/` its probe package
    /// and every suite's fixture dependency directory — while lihaaf's own
    /// directories, names it does not use, and missing ones pass. Nothing is
    /// created or changed. A `lihaaf/` without the marker is refused before
    /// anything is written into it, naming the build directories without
    /// the marker too.
    #[cfg(unix)]
    #[test]
    fn every_entry_not_marked_as_lihaafs_own_at_its_names_is_refused_at_once() {
        let suites = [
            suite(DEFAULT_SUITE_NAME, 1024),
            suite("fast", 1024),
            suite("slow", 1024),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let target_root = open_target_root(&target).unwrap();
        let lihaaf = open_lihaaf_dir(&target_root, &suites).unwrap();
        // Nothing else yet: nothing to refuse.
        check_ownership(&target_root, &lihaaf, &suites).unwrap();
        // The same directory, opened again as lihaaf's.
        assert_eq!(
            open_lihaaf_dir(&target_root, &suites).unwrap().identity(),
            lihaaf.identity()
        );

        target_root
            .create_owned_dir(std::ffi::OsStr::new("lihaaf-build"))
            .unwrap();
        lihaaf
            .create_owned_dir(std::ffi::OsStr::new("cargo-probe"))
            .unwrap();
        std::fs::create_dir_all(target.join("lihaaf-build-fast/cases")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), target.join("lihaaf-build-slow")).unwrap();
        std::fs::create_dir_all(target.join("lihaaf/deps-fast")).unwrap();
        std::fs::create_dir_all(target.join("lihaaf-build-unconfigured")).unwrap();
        std::fs::create_dir_all(target.join("release")).unwrap();
        let before = std::fs::read_dir(&target).unwrap().count();

        let message = match check_ownership(&target_root, &lihaaf, &suites) {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        };
        crate::error::assert_config_diagnostic(&message);
        assert!(
            message.starts_with(
                "These entries, at the names of lihaaf's directories, are not marked as lihaaf's \
                 own:\n"
            ),
            "{message}"
        );
        let listed: Vec<&str> = message
            .lines()
            .filter_map(|line| line.strip_prefix("  - "))
            .collect();
        assert_eq!(
            listed,
            [
                format!(
                    "`{}` is a directory without lihaaf's `.lihaaf-owned` marker",
                    target.join("lihaaf-build-fast").display()
                ),
                format!(
                    "`{}` is a symbolic link (lihaaf does not follow links inside the \
                     directories it manages)",
                    target.join("lihaaf-build-slow").display()
                ),
                // Empty: what an interrupted removal leaves, and said so.
                format!(
                    "`{}` is an empty directory without lihaaf's `.lihaaf-owned` marker (a \
                     removal by lihaaf that is interrupted after it takes the marker away leaves \
                     one behind; it holds nothing: delete it by hand)",
                    target.join("lihaaf/deps-fast").display()
                ),
            ],
            "{message}"
        );
        assert!(message.contains("before 0.3.0"), "{message}");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), before);

        // A `lihaaf/` without the marker is refused with the build
        // directories without it; nothing inside it is looked at, and
        // nothing is written into it.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("lihaaf/deps")).unwrap();
        std::fs::create_dir_all(tmp.path().join("lihaaf-build/debug")).unwrap();
        let root = crate::managed_fs::ManagedDir::open_root(tmp.path()).unwrap();
        let message = match open_lihaaf_dir(&root, &suites) {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        };
        assert!(
            message.starts_with(&format!(
                "These entries, at the names of lihaaf's directories, are not marked as lihaaf's \
                 own:\n  - `{}` \
                 is a directory without lihaaf's `.lihaaf-owned` marker\n  - `{}` is a directory \
                 without lihaaf's `.lihaaf-owned` marker\nWhy this matters: ",
                tmp.path().join("lihaaf").display(),
                tmp.path().join("lihaaf-build").display()
            )),
            "{message}"
        );
        assert!(!message.contains("lihaaf/deps"), "{message}");
        assert_eq!(
            std::fs::read_dir(tmp.path().join("lihaaf"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            ["deps"]
        );
    }

    /// lihaaf's directories are found by the names it removes and
    /// recreates, opened as it spells them — which on a filesystem that
    /// folds case opens the directory in whatever case it was created —
    /// and by every entry whose name is one of lihaaf's in any letter case.
    /// The names used to be filtered case-sensitively before any was
    /// opened, so `LIHAAF-BUILD` was never looked at.
    #[cfg(unix)]
    #[test]
    fn managed_directories_are_opened_by_name_in_any_case() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        for dir in [
            "LIHAAF-BUILD",
            "Lihaaf-Session-x",
            "lihaaf-build-fast",
            "unrelated",
        ] {
            std::fs::create_dir_all(target.join(dir)).unwrap();
        }
        let target_root = crate::managed_fs::ManagedDir::open_root(&target).unwrap();
        let identity = |dir: &str| {
            crate::managed_fs::Located::find(&target.join(dir))
                .unwrap()
                .unwrap()
                .identity()
        };
        let mut managed = managed_directories(&target_root, &default_names()).unwrap();
        managed.sort_by(|a, b| a.0.cmp(&b.0));
        let folds = target.join("lihaaf-build").is_dir();
        let mut expected: Vec<(std::ffi::OsString, Option<crate::managed_fs::FileIdentity>)> = vec![
            ("LIHAAF-BUILD".into(), identity("LIHAAF-BUILD")),
            ("Lihaaf-Session-x".into(), identity("Lihaaf-Session-x")),
            ("lihaaf-build-fast".into(), identity("lihaaf-build-fast")),
        ];
        if folds {
            // The generated name opens the directory created in capitals.
            expected.push(("lihaaf-build".into(), identity("LIHAAF-BUILD")));
        }
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(managed, expected);

        let inside = [Input {
            what: "capitals".into(),
            located: crate::managed_fs::Located::find(&target.join("LIHAAF-BUILD"))
                .unwrap()
                .unwrap(),
        }];
        let message = check_managed_overlap(&inside, &target_root, &default_names())
            .unwrap_err()
            .to_string();
        assert!(message.contains("capitals: "), "{message}");
    }

    /// A relative `--manifest-path`, and the search for a manifest without
    /// one, start from the starting directory the session is given, not
    /// the process's: compat mode starts its inner session in the compat
    /// root whatever directory lihaaf was started in.
    #[test]
    fn manifest_paths_resolve_against_the_starting_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let session_dir = tmp.path().join("checkout");
        std::fs::create_dir_all(session_dir.join("nested")).unwrap();
        std::fs::write(session_dir.join("Cargo.toml"), "[package]\n").unwrap();

        let mut cli = default_test_cli();
        cli.manifest_path = Some(PathBuf::from("Cargo.toml"));
        assert_eq!(
            resolve_manifest_path(&cli, &session_dir).unwrap(),
            session_dir.join("Cargo.toml")
        );
        cli.manifest_path = None;
        assert_eq!(
            resolve_manifest_path(&cli, &session_dir.join("nested")).unwrap(),
            session_dir.join("Cargo.toml")
        );
        cli.manifest_path = Some(PathBuf::from("missing/Cargo.toml"));
        let message = match resolve_manifest_path(&cli, &session_dir) {
            Err(Error::Session(Outcome::ConfigInvalid { message })) => message,
            other => panic!("expected CONFIG_INVALID, got {other:?}"),
        };
        crate::error::assert_config_diagnostic(&message);
    }

    #[test]
    fn toml_to_json_round_trips_table_shape() {
        let toml_text = r#"
            a = 1
            b = "two"
            c = [3, 4]
            [d]
            e = true
        "#;
        // toml 1.x: parse a document via `from_str`, not `parse()`
        // (the latter now parses a single value).
        let v: toml::Value = toml::from_str(toml_text).unwrap();
        let j = toml_value_to_json(&v);
        assert_eq!(j["a"], serde_json::json!(1));
        assert_eq!(j["b"], serde_json::json!("two"));
        assert_eq!(j["c"], serde_json::json!([3, 4]));
        assert_eq!(j["d"]["e"], serde_json::json!(true));
    }

    // ---- Suite selection ----

    fn suites_named(names: &[&str]) -> Vec<Suite> {
        names.iter().map(|n| suite(n, 1024)).collect()
    }

    #[test]
    fn select_suites_empty_cli_returns_all_in_declared_order() {
        let suites = suites_named(&["default", "spatial", "extra"]);
        let idx = select_suites_by_cli(&suites, &[]).unwrap();
        assert_eq!(idx, vec![0, 1, 2]);
    }

    #[test]
    fn select_suites_filters_to_named_subset_in_declared_order() {
        let suites = suites_named(&["default", "spatial", "extra"]);
        // CLI argument order is "extra" then "spatial" but execution
        // order is metadata-declared order (spatial before extra).
        let idx =
            select_suites_by_cli(&suites, &["extra".to_string(), "spatial".to_string()]).unwrap();
        assert_eq!(idx, vec![1, 2]);
    }

    #[test]
    fn select_suites_dedups_repeated_cli_names() {
        let suites = suites_named(&["default", "spatial"]);
        let idx = select_suites_by_cli(
            &suites,
            &[
                "spatial".to_string(),
                "spatial".to_string(),
                "default".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(idx, vec![0, 1]);
    }

    #[test]
    fn select_suites_unknown_name_rejected_with_known_list() {
        let suites = suites_named(&["default", "spatial"]);
        let err = select_suites_by_cli(&suites, &["unknown".to_string()]).unwrap_err();
        match err {
            Error::Session(Outcome::ConfigInvalid { message }) => {
                assert!(message.contains("\"unknown\""));
                assert!(message.contains("\"default\""));
                assert!(message.contains("\"spatial\""));
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }

    #[test]
    fn select_suites_default_is_addressable_by_cli_name() {
        let suites = suites_named(&["default", "spatial"]);
        let idx = select_suites_by_cli(&suites, &["default".to_string()]).unwrap();
        assert_eq!(idx, vec![0]);
    }

    fn selection(entries: &[(&'static str, usize, usize)]) -> Vec<SuiteSelection<'static>> {
        entries
            .iter()
            .map(|&(suite, discovered, selected)| SuiteSelection {
                suite,
                discovered,
                selected,
            })
            .collect()
    }

    /// A filter that matches nothing used to run zero fixtures and exit 0.
    #[test]
    fn a_filter_that_selects_no_fixture_is_config_invalid() {
        let filters = ["typo".to_string(), "other".to_string()];
        let err = check_fixture_selection(
            &selection(&[("default", 3, 0), ("spatial", 2, 0)]),
            &filters,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::ConfigInvalid);
        let message = err.to_string();
        assert!(
            message.contains(
                "--filter \"typo\", \"other\" matched none of the 5 fixtures in the selected \
                 suites (\"default\", \"spatial\")"
            ),
            "{message}"
        );
    }

    /// Suites a filter does not reach run no fixture; that is not an error
    /// while another suite runs some.
    #[test]
    fn a_filter_that_selects_fixtures_in_one_suite_passes() {
        check_fixture_selection(
            &selection(&[("default", 3, 0), ("spatial", 2, 1)]),
            &["spatial_only".to_string()],
        )
        .unwrap();
        check_fixture_selection(&selection(&[("default", 1, 1)]), &[]).unwrap();
    }
}
