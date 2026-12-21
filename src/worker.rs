//! Per-fixture worker dispatch.
//!
//! ## Dispatch choices worth calling out
//!
//! - **RSS sampling (Linux / macOS / Windows):** per-platform live RSS
//!   is sampled for running worker children via the platform's native API.
//!   Linux reads `/proc/<pid>/statm` (2nd field × page-size); macOS calls
//!   `libc::proc_pidinfo(PROC_PIDTASKINFO)` and reads `pti_resident_size`;
//!   Windows calls `OpenProcess` + `GetProcessMemoryInfo` and reads
//!   `WorkingSetSize`. On other Unixes (FreeBSD, NetBSD, etc.) the
//!   sampler returns `None` and the OS OOMkiller backstops, with runaway
//!   workers surfacing as `WORKER_CRASHED` rather than `MEMORY_EXHAUSTED`.
//!
//! - **Sampling interval:** 100 ms on Linux. This is short enough to catch
//!   runaway work before the OS OOMkiller usually triggers, while staying
//!   out of the worker's critical path.
//!
//! - **Termination signal pair:** SIGTERM, then SIGKILL after
//!   a 2-second grace. SIGTERM gives rustc a chance to clean up, while
//!   SIGKILL is the hard fallback.
//!
//! ## Determinism
//!
//! Within a single invocation with `-j 1`, fixture verdicts are
//! emitted in lexicographic order. With `-j > 1`, verdicts are emitted
//! in completion order; the final aggregate report sorts them back.
//! [`dispatch_pool`] runs worker threads that take fixtures from a
//! [`Scheduler`] (one thread for `-j 1`) and hand each outcome to the
//! calling thread over a channel.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Suite;
use crate::diff::DiffResult;
use crate::discovery::{Fixture, FixtureKind};
use crate::dylib::FixtureDependencies;
use crate::error::CrateLoadCause;
use crate::freshness::{self, FreshnessFailure, FreshnessSnapshot};
use crate::managed_fs::ManagedDir;
use crate::normalize::{self, NormalizationContext};
use crate::rustc_output::{self, Assessment, CompilerExit, RustcOutput};
use crate::scheduler::{Scheduler, Slot};
use crate::snapshot;
use crate::toolchain::Toolchain;
use crate::verdict::{
    CleanupFailure, FixtureResult, FixtureWarning, MalformedSource, Unfinished, Verdict,
};

/// Per-session worker context. Shared (read-only) across all worker
/// dispatches.
#[derive(Debug, Clone)]
pub struct WorkerContext {
    /// Resolved consumer-crate root (parent of Cargo.toml).
    pub crate_root: PathBuf,
    /// Path to the lihaaf-managed dylib (spec §4.3).
    pub managed_dylib: PathBuf,
    /// The suite build's dependency graph as each fixture's rustc sees
    /// it: the fixture dependency directory (the only dependency search
    /// path) and the resolved `--extern` entries.
    pub dependencies: FixtureDependencies,
    /// Crate names (rustc spelling) lihaaf supplies to every fixture: the
    /// dylib's library name, and for every resolved `extern_crates` /
    /// `dev_deps` entry the name its `--extern` carries and the library's
    /// own crate name (they differ for a renamed dependency). The entries'
    /// spellings are not included: a package name or version selector is
    /// not a name a fixture can import. rustc failing to load one of
    /// these is an environment failure, never a fixture diagnostic — see
    /// [`crate::rustc_output::assess`].
    pub provided_crates: BTreeSet<String>,
    /// Every crate name a fixture's rustc can load: [`Self::provided_crates`],
    /// every library in the fixture dependency directory (the entries'
    /// dependencies), and the standard library's crates. Two builds of one
    /// of these meeting in a fixture is an environment failure.
    pub graph_crates: BTreeSet<String>,
    /// The dylib's library name in rustc's spelling: the name its
    /// `--extern` carries and fixtures write.
    pub dylib_extern_name: String,
    /// The dylib's package name (`dylib_crate`): fixtures do not receive
    /// the dylib under it unless it is also the library name.
    pub dylib_package: String,
    /// The `--cfg` value for each of the suite's features of the dylib
    /// package, `feature="<name>"` (see [`crate::config::Feature`]). A
    /// feature of one of its dependencies configures that dependency and
    /// gives fixtures no `cfg`.
    pub feature_cfgs: Vec<String>,
    /// `allow_lints` from the suite. Each becomes a `-A <lint>` flag on
    /// the per-fixture rustc invocation.
    pub allow_lints: Vec<String>,
    /// Edition.
    pub edition: String,
    /// Per-fixture timeout in seconds.
    pub timeout_secs: u32,
    /// Per-fixture RSS ceiling in MB.
    pub memory_mb_ceiling: u32,
    /// Bless mode active?
    pub bless: bool,
    /// Verbose mode active?
    pub verbose: bool,
    /// Keep per-fixture work directories?
    pub keep_output: bool,
    /// The suite's directory in the session's temporary tree. Each
    /// dispatched fixture gets a new work directory inside it (see
    /// [`run_one`]), named by its dispatch position, never by its path.
    pub work_root: Arc<ManagedDir>,
    /// Normalization context (re-used per fixture; cheap to clone).
    pub norm_ctx: NormalizationContext,
    /// Sysroot lib dir for `LD_LIBRARY_PATH`. Required when the dylib
    /// uses `-C prefer-dynamic` (it depends on `libstd.so` from the
    /// toolchain).
    pub sysroot_lib_dir: PathBuf,
    /// The compiler every fixture runs with: the session toolchain's,
    /// the same one Cargo built the dylib with (see
    /// [`crate::toolchain`]).
    pub rustc: std::ffi::OsString,
    /// The directory every fixture's rustc runs in: the session's (see
    /// [`crate::toolchain::Toolchain::cwd`]).
    pub cwd: PathBuf,
    /// How long to wait for the end of rustc's stderr once it exited
    /// (see [`MonitorKind::CaptureFailed`]).
    pub stderr_grace: Duration,
    /// Snapshot of the four freshness invariants captured at session
    /// startup. Re-checked right before every run (and retry) via
    /// [`crate::freshness::check`]; on drift, [`dispatch_pool`] stops
    /// and hands back a [`FreshnessFailure`] for [`crate::session::run`]
    /// to turn into an `Outcome::FreshnessDrift` exit.
    pub freshness_snapshot: FreshnessSnapshot,
}

impl WorkerContext {
    /// Build a context from the validated suite + the dylib's package and
    /// library names + resolved suite dependencies + session-startup
    /// state.
    ///
    /// The dylib crate is owned by the top-level [`Config`] (one per
    /// session), not the suite — see `config::Config` rustdoc for why
    /// `dylib_crate` is intentionally NOT a per-suite key. Everything
    /// else (`features`, `extern_crates`, `edition`, `dev_deps`,
    /// timeout, memory ceiling, `allow_lints`, `extra_substitutions`,
    /// `strip_lines`, `strip_line_prefixes`) is per-suite and read
    /// from `suite`. `extern_crates` and `dev_deps` arrive already
    /// resolved in `dependencies` (see
    /// [`crate::dylib::DependencyArtifacts::fixture_dependencies`]), which
    /// also determine [`Self::provided_crates`].
    ///
    /// The three adopter-defined normalizer override fields
    /// (`extra_substitutions`, `strip_lines`, `strip_line_prefixes`)
    /// are forwarded into `norm_ctx` here via the dedicated builders
    /// so the caller's `NormalizationContext` arrives carrying the
    /// suite's per-suite override values. When the suite has all
    /// three at default (empty), the builders are no-ops and no
    /// adopter overrides are applied.
    ///
    /// [`Config`]: crate::config::Config
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        crate_root: PathBuf,
        managed_dylib: PathBuf,
        dependencies: FixtureDependencies,
        dylib_crate: &str,
        dylib_extern_name: &str,
        suite: &Suite,
        bless: bool,
        verbose: bool,
        keep_output: bool,
        work_root: Arc<ManagedDir>,
        norm_ctx: NormalizationContext,
        toolchain: &Toolchain,
        freshness_snapshot: FreshnessSnapshot,
    ) -> Self {
        let provided_crates: BTreeSet<String> = std::iter::once(dylib_extern_name.to_string())
            .chain(
                dependencies
                    .externs
                    .iter()
                    .flat_map(|e| [e.name.clone(), e.crate_name.clone()]),
            )
            .collect();
        let graph_crates = provided_crates
            .iter()
            .cloned()
            .chain(dependencies.library_crates.iter().cloned())
            .chain(
                rustc_output::SYSROOT_CRATES
                    .iter()
                    .map(|name| name.to_string()),
            )
            .collect();
        let norm_ctx = norm_ctx
            .with_extra_substitutions(suite.extra_substitutions.clone())
            .with_strip_lines(
                suite
                    .strip_lines
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect(),
            )
            .with_strip_line_prefixes(
                suite
                    .strip_line_prefixes
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect(),
            )
            .with_keep_foreign_span_bodies(suite.keep_foreign_span_bodies);
        Self {
            crate_root,
            managed_dylib,
            dependencies,
            provided_crates,
            graph_crates,
            dylib_extern_name: dylib_extern_name.to_string(),
            dylib_package: dylib_crate.to_string(),
            feature_cfgs: suite
                .features
                .iter()
                .filter_map(|feature| feature.fixture_cfg(dylib_crate))
                .collect(),
            allow_lints: suite.allow_lints.clone(),
            edition: suite.edition.clone(),
            timeout_secs: suite.fixture_timeout_secs,
            memory_mb_ceiling: suite.per_fixture_memory_mb,
            bless,
            verbose,
            keep_output,
            work_root,
            norm_ctx,
            sysroot_lib_dir: toolchain.sysroot.join("lib"),
            rustc: toolchain.rustc.clone(),
            cwd: toolchain.cwd.clone(),
            stderr_grace: STDERR_GRACE,
            freshness_snapshot,
        }
    }

    /// Every `--extern` a fixture's rustc receives, as `(name, path)`: the
    /// dylib under its library name, then each resolved entry.
    fn passed_externs(&self) -> Vec<(String, PathBuf)> {
        std::iter::once((self.dylib_extern_name.clone(), self.managed_dylib.clone()))
            .chain(
                self.dependencies
                    .externs
                    .iter()
                    .map(|resolved| (resolved.name.clone(), resolved.path.clone())),
            )
            .collect()
    }
}

/// Result of a worker-pool dispatch: every dispatched fixture accounted
/// for exactly once, as a verdict, an environment failure, or an
/// unfinished run.
///
/// Dispatch stops starting runs when a fixture's freshness check drifts
/// or a run shows an environment failure; runs already active finish and
/// are reported normally, and the fixtures that never started are listed
/// as such. [`crate::session::run`] turns a stop into the session's
/// outcome.
#[derive(Debug)]
pub struct DispatchOutcome {
    /// Every fixture with a verdict, in dispatch (lexicographic) order.
    /// A run lihaaf lost — its worker panicked outside the run — is here
    /// as `WORKER_CRASHED`.
    pub results: Vec<FixtureResult>,
    /// The first freshness drift a check saw, if dispatch stopped on one.
    pub freshness_failure: Option<FreshnessFailure>,
    /// Every fixture whose run showed an unusable environment, in dispatch
    /// order. Such a run has no verdict by design.
    pub environment_failures: Vec<CrateLoadFailure>,
    /// Every other fixture without a verdict, in dispatch order: it never
    /// started, or dispatch stopped before its out-of-memory retry.
    pub unfinished: Vec<UnfinishedRun>,
}

/// A dispatched fixture without a verdict that was no environment
/// failure (see [`DispatchOutcome::unfinished`]).
#[derive(Debug, Clone)]
pub struct UnfinishedRun {
    /// Fixture path relative to the crate root, forward slashes.
    pub fixture: String,
    /// Why it has no verdict.
    pub reason: Unfinished,
    /// The run's work directory could not be removed (a retry that did
    /// not run leaves the first attempt's).
    pub cleanup_failure: Option<CleanupFailure>,
}

/// A fixture whose rustc run showed that the fixture environment lihaaf
/// built is unusable: a crate lihaaf supplies could not be loaded, two
/// builds of one crate met, rustc could not link or write, or it failed
/// before reporting any diagnostic (see [`CrateLoadCause`]).
///
/// This is an environment failure, not a fixture verdict: the rest of
/// that rustc output describes the broken environment instead of the
/// code under test, so it is never compared against a snapshot and
/// never blessed. [`crate::session::run`] reports it as
/// [`crate::error::Outcome::CrateLoadFailed`].
#[derive(Debug, Clone)]
pub struct CrateLoadFailure {
    /// Fixture path relative to the crate root, forward slashes.
    pub fixture: String,
    /// What rustc reported, classified.
    pub cause: CrateLoadCause,
    /// The rendered rustc diagnostics that identified the failure, or
    /// rustc's whole output when no diagnostic is to blame.
    pub diagnostics: String,
    /// The run's work directory could not be removed.
    pub cleanup_failure: Option<CleanupFailure>,
}

/// Lock `mutex`, recovering the data when a thread panicked while holding
/// the lock. Every structure lihaaf shares between workers stays valid
/// across such a panic (each update is a single assignment or push), and
/// propagating the poison would turn one failure into a crash of every
/// worker — losing their verdicts.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One fixture as dispatch hands it to a runner.
///
/// `position` is the fixture's index in the dispatched slice: unique
/// within a dispatch, it names the fixture's work directory and keys its
/// verdict while the dispatch runs. The fixture's report name never
/// becomes a filesystem path, and two fixtures are never told apart by it.
#[derive(Debug, Clone)]
struct Job {
    position: usize,
    fixture: Fixture,
}

/// Grants a fixture's out-of-memory retry.
trait RetryGate {
    /// The first attempt of the fixture at `position` was killed for
    /// exceeding its memory ceiling: wait until its retry may run (alone,
    /// see [`crate::scheduler`]). `false` when dispatch stopped first — or
    /// a freshness check right before the retry drifted — and the retry
    /// must not run.
    fn begin_retry(&self, position: usize) -> bool;
}

/// Runs one fixture: [`run_one`] in a session; tests inject their own.
trait FixtureRunner: Fn(&Job, &WorkerContext, &dyn RetryGate) -> RunCompletion + Send + Sync {}

impl<F: Fn(&Job, &WorkerContext, &dyn RetryGate) -> RunCompletion + Send + Sync> FixtureRunner
    for F
{
}

/// The points of a dispatch that tests replace: the freshness check, and
/// two places to inject a panic outside a fixture's run.
trait DispatchHooks: Send + Sync {
    /// The check right before each run starts (and before a retry).
    fn check(&self, ctx: &WorkerContext) -> Result<(), FreshnessFailure> {
        freshness::check(&ctx.freshness_snapshot)
    }
    /// Called by a worker before it asks for the next fixture.
    fn before_admit(&self) {}
    /// Called by a worker after a run, before it hands the outcome on.
    fn before_send(&self, _position: usize) {}
}

/// The hooks of a real dispatch.
struct SessionHooks;

impl DispatchHooks for SessionHooks {}

/// Run one fixture with `runner`, turning a panic into the fixture's
/// `WORKER_CRASHED` verdict. A bug in lihaaf's handling of one fixture
/// must neither abort the session nor lose this or any other fixture's
/// verdict.
///
/// `AssertUnwindSafe` holds: the runner reads the shared context and
/// writes only to the fixture's own work directory and snapshot (written
/// atomically), so no state a later fixture reads can be left half
/// updated. The work directory a panicking run leaves behind is removed
/// with the session's temporary directory.
fn run_guarded(
    runner: &impl FixtureRunner,
    job: &Job,
    ctx: &WorkerContext,
    retry: &dyn RetryGate,
) -> RunCompletion {
    let started = Instant::now();
    match std::panic::catch_unwind(AssertUnwindSafe(|| runner(job, ctx, retry))) {
        Ok(completion) => completion,
        Err(payload) => RunCompletion::Finished(crashed(
            &job.fixture.relative_path,
            format!("lihaaf worker panicked: {}", panic_message(&*payload)),
            started.elapsed().as_millis() as u64,
        )),
    }
}

/// The message a panic carried: the `&str` or `String` passed to
/// `panic!`, or a placeholder for any other payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "the panic payload is not a string".to_string()
    }
}

/// A `WORKER_CRASHED` result for the fixture at `relative_path`.
fn crashed(relative_path: &str, cause: String, wall_ms: u64) -> FixtureResult {
    FixtureResult::new(relative_path, Verdict::WorkerCrashed { cause }, wall_ms)
}

/// Run all fixtures in a worker pool of up to `parallelism` threads.
/// Verdicts emit in completion order via `progress` (with one thread,
/// that is dispatch order); the returned results are in `fixtures` order
/// (discovery sorts it lexicographically by `relative_path`) for the
/// deterministic final report.
///
/// Admission goes through a [`Scheduler`]: at most `parallelism` runs at
/// once, lowered by one at each out-of-memory kill before that fixture's
/// retry, which runs alone (spec §5.4). Right before each run, the
/// worker re-checks the four freshness invariants (existence / mtime /
/// SHA-256 / rustc release); a drift, or a run that shows an environment
/// failure, stops dispatch: no run starts afterwards, runs already active
/// finish and are reported, and a waiting retry is given up.
///
/// Every dispatched fixture ends exactly once in the returned
/// [`DispatchOutcome`]: a run that panics is its fixture's
/// `WORKER_CRASHED` verdict, and so is a fixture whose worker died outside
/// the run, or that no worker reached although dispatch never stopped.
pub fn dispatch_pool(
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    parallelism: NonZeroUsize,
    progress: impl Fn(&FixtureResult) + Send + Sync + 'static,
) -> DispatchOutcome {
    dispatch_pool_with(fixtures, ctx, parallelism, progress, run_one, SessionHooks)
}

/// What a worker hands to the collector for each run it settles.
type Completion = (usize, RunCompletion);

/// The [`RetryGate`] of a dispatch: the scheduler's turn, then a
/// freshness check (a retry is a new run).
struct DispatchGate<'a, H: DispatchHooks> {
    scheduler: &'a Scheduler,
    ctx: &'a WorkerContext,
    hooks: &'a H,
    freshness: &'a Mutex<Option<FreshnessFailure>>,
}

impl<H: DispatchHooks> RetryGate for DispatchGate<'_, H> {
    fn begin_retry(&self, position: usize) -> bool {
        if !self.scheduler.begin_retry(position) {
            return false;
        }
        match self.hooks.check(self.ctx) {
            Ok(()) => true,
            Err(drift) => {
                lock(self.freshness).get_or_insert(drift);
                self.scheduler.stop();
                false
            }
        }
    }
}

/// One worker's loop: take a fixture, check freshness, run it, hand the
/// outcome on, until the scheduler admits no more.
fn work<H: DispatchHooks>(
    scheduler: &Scheduler,
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    runner: &impl FixtureRunner,
    hooks: &H,
    freshness: &Mutex<Option<FreshnessFailure>>,
    completions: &mpsc::Sender<Completion>,
) {
    loop {
        hooks.before_admit();
        let Some(admission) = scheduler.admit() else {
            return;
        };
        let position = admission.position();
        if let Err(drift) = hooks.check(ctx) {
            lock(freshness).get_or_insert(drift);
            scheduler.stop();
            admission.cancel();
            return;
        }
        let job = Job {
            position,
            fixture: fixtures[position].clone(),
        };
        let gate = DispatchGate {
            scheduler,
            ctx,
            hooks,
            freshness,
        };
        let completion = run_guarded(runner, &job, ctx, &gate);
        if matches!(completion, RunCompletion::CrateLoadFailed(_)) {
            // No fixture started after this point could run in a working
            // environment.
            scheduler.stop();
        }
        hooks.before_send(position);
        // The receiver outlives every worker; should the send fail
        // anyway, the fixture is accounted for as lost below.
        let sent = completions.send((position, completion)).is_ok();
        if sent {
            admission.finish();
        } else {
            return;
        }
    }
}

/// [`dispatch_pool`] with an injectable fixture runner and hooks.
fn dispatch_pool_with<R: FixtureRunner + 'static, H: DispatchHooks + 'static>(
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    parallelism: NonZeroUsize,
    progress: impl Fn(&FixtureResult) + Send + Sync + 'static,
    runner: R,
    hooks: H,
) -> DispatchOutcome {
    let shared = Arc::new((
        Scheduler::new(fixtures.len(), parallelism),
        fixtures.to_vec(),
        ctx.clone(),
        runner,
        hooks,
        Mutex::new(None::<FreshnessFailure>),
    ));
    let (sender, receiver) = mpsc::channel::<Completion>();
    let threads = parallelism.get().min(fixtures.len()).max(1);
    let mut handles = Vec::with_capacity(threads);
    for index in 0..threads {
        let shared = Arc::clone(&shared);
        let sender = sender.clone();
        let spawned = thread::Builder::new()
            .name(format!("lihaaf-worker-{index}"))
            .spawn(move || {
                let (scheduler, fixtures, ctx, runner, hooks, freshness) = &*shared;
                work(scheduler, fixtures, ctx, runner, hooks, freshness, &sender);
            });
        match spawned {
            Ok(handle) => handles.push(handle),
            // Fewer workers only means less parallelism; with none at
            // all, the fixtures are run on this thread below.
            Err(_) => break,
        }
    }
    let (scheduler, fixtures, ctx_shared, runner, hooks, freshness) = &*shared;
    if handles.is_empty() {
        work(
            scheduler, fixtures, ctx_shared, runner, hooks, freshness, &sender,
        );
    }
    drop(sender);

    let mut received: Vec<Option<RunCompletion>> = (0..fixtures.len()).map(|_| None).collect();
    let mut progress_failed = false;
    let mut report = |result: &FixtureResult| {
        // Printing a verdict can panic (stderr closed under us); the
        // workers' verdicts still count, so the run goes on unprinted.
        if !progress_failed {
            progress_failed =
                std::panic::catch_unwind(AssertUnwindSafe(|| progress(result))).is_err();
        }
    };
    for (position, completion) in receiver {
        if let RunCompletion::Finished(result) = &completion {
            report(result);
        }
        received[position] = Some(completion);
    }
    let thread_panics: Vec<String> = handles
        .into_iter()
        .filter_map(|handle| handle.join().err())
        .map(|payload| panic_message(&*payload))
        .collect();

    // Every fixture ends exactly once.
    let stopped = scheduler.stopped();
    let lost_cause = match thread_panics.first() {
        Some(message) => format!(
            "lihaaf lost this fixture's verdict: the worker thread running it panicked \
             ({message})"
        ),
        None => "lihaaf lost this fixture's verdict: the worker running it stopped without \
                 reporting one"
            .to_string(),
    };
    let unreached_cause = format!(
        "lihaaf could not run this fixture: its worker threads stopped before it started{}",
        thread_panics
            .first()
            .map(|message| format!(" (a worker panicked: {message})"))
            .unwrap_or_default()
    );
    let mut outcome = DispatchOutcome {
        results: Vec::new(),
        freshness_failure: lock(freshness).take(),
        environment_failures: Vec::new(),
        unfinished: Vec::new(),
    };
    for ((position, completion), slot) in received.into_iter().enumerate().zip(scheduler.slots()) {
        let fixture = fixtures[position].relative_path.clone();
        match completion {
            Some(RunCompletion::Finished(result)) => outcome.results.push(result),
            Some(RunCompletion::CrateLoadFailed(failure)) => {
                outcome.environment_failures.push(failure)
            }
            Some(RunCompletion::RetryNotRun { cleanup_failure }) => {
                outcome.unfinished.push(UnfinishedRun {
                    fixture,
                    reason: Unfinished::RetryNotRun,
                    cleanup_failure,
                })
            }
            None if slot == Slot::Queued && stopped => outcome.unfinished.push(UnfinishedRun {
                fixture,
                reason: Unfinished::NotStarted,
                cleanup_failure: None,
            }),
            None => {
                let cause = if slot == Slot::Queued {
                    unreached_cause.clone()
                } else {
                    lost_cause.clone()
                };
                let result = crashed(&fixture, cause, 0);
                report(&result);
                outcome.results.push(result);
            }
        }
    }
    outcome
}

/// What one fixture run produced.
#[derive(Debug)]
enum RunCompletion {
    /// A verdict — the normal case.
    Finished(FixtureResult),
    /// The run showed an unusable environment; there is no verdict to
    /// report, and dispatch stops.
    CrateLoadFailed(CrateLoadFailure),
    /// The first attempt was killed for memory, and dispatch stopped
    /// before the retry could run.
    RetryNotRun {
        /// The work directory could not be removed.
        cleanup_failure: Option<CleanupFailure>,
    },
}

/// A finished rustc run, classified.
#[derive(Debug)]
enum Classified {
    /// The fixture's verdict (with any non-fatal warning and blessable
    /// output).
    Verdict(Classification),
    /// The fixture environment is unusable; there is no verdict.
    CrateLoadFailed(EnvironmentFailure),
}

/// A verdict plus what the bless path needs to act on it.
#[derive(Debug)]
struct Classification {
    verdict: Verdict,
    warning: Option<FixtureWarning>,
    /// For a compile_fail fixture whose snapshot differs or is missing:
    /// the normalized stderr of the run that produced `verdict`, and what
    /// the comparison found at the snapshot's path. With `--bless`,
    /// exactly these bytes are written — the snapshot always records the
    /// run that was classified, never a second rustc run that could have
    /// seen a different environment — and only while the snapshot is still
    /// what the comparison saw (see [`snapshot::bless`]).
    blessable: Option<(String, snapshot::Seen)>,
    /// Whether the normalized output that was compared points into the
    /// standard library (see [`FixtureResult::output_points_into_std`]).
    output_points_into_std: bool,
    /// The fixture imports the dylib crate by its package name (see
    /// [`library_name_import`]).
    library_name_import: Option<crate::verdict::LibraryNameImport>,
}

impl Classification {
    fn plain(verdict: Verdict) -> Self {
        Self {
            verdict,
            warning: None,
            blessable: None,
            output_points_into_std: false,
            library_name_import: None,
        }
    }
}

/// An environment failure found in a failed rustc run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EnvironmentFailure {
    cause: CrateLoadCause,
    diagnostics: String,
}

/// The file every fixture compiles to inside its attempt directory. A
/// fixed name keeps rustc's output inside that directory whatever the
/// fixture is called: the stem of `...rs` is `..`.
const FIXTURE_OUTPUT: &str = "fixture";

/// The name of the work directory of the fixture at dispatch `position`
/// inside [`WorkerContext::work_root`]: the position, zero-padded, then
/// the fixture's file stem with every byte other than an ASCII letter,
/// digit, `-`, or `_` replaced by `_` and cut to 48 characters.
///
/// The position alone makes the name unique within a dispatch; the stem
/// only helps a reader of a `--keep-output` tree find a fixture. Because
/// the name is built from these safe characters, it is always one plain
/// path component: a fixture's path never becomes part of a path lihaaf
/// creates or removes.
fn work_dir_name(position: usize, fx: &Fixture) -> OsString {
    let readable: String = fx
        .stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    OsString::from(format!("{position:04}-{readable}"))
}

/// Run one fixture: spawn rustc, monitor RSS + timeout, capture
/// stderr, classify, normalize, diff, optionally bless. Cleanup is
/// unconditional unless `keep_output` is set — also when the run ends in
/// an environment failure or its retry is given up.
///
/// The fixture's work directory, [`work_dir_name`] in the suite's work
/// root, is created exclusively as lihaaf's own (with its marker; see
/// [`crate::managed_fs::OwnedDir`]), and each rustc run compiles into a new
/// attempt directory inside it (`attempt-1`, and `attempt-2` for the retry
/// after an OOM kill) as [`FIXTURE_OUTPUT`]. Nothing is reused from an
/// earlier run, and cleanup removes the work directory only as lihaaf's
/// own, without following any link inside it.
///
/// Before rustc runs, the fixture must still be the regular file
/// discovery found in its directory: one removed since then never reaches
/// rustc, whose report about a missing input could otherwise pass for the
/// fixture's diagnostic.
///
/// After an OOM kill of the first attempt, `retry` decides when the retry
/// runs: the dispatch lowers its parallelism at once and runs the retry
/// alone (see [`crate::scheduler`]), or gives it up when dispatch stops.
fn run_one(job: &Job, ctx: &WorkerContext, retry: &dyn RetryGate) -> RunCompletion {
    let fx = &job.fixture;
    let started = Instant::now();
    let work_name = work_dir_name(job.position, fx);
    let crash = |cause: String| {
        RunCompletion::Finished(crashed(
            &fx.relative_path,
            cause,
            started.elapsed().as_millis() as u64,
        ))
    };
    if let Err(problem) = crate::discovery::still_discovered(fx) {
        return crash(format!(
            "the fixture changed after lihaaf discovered it: {problem}"
        ));
    }
    // Decided once, so the invocation and the reading of its output agree.
    let crate_name = fixture_crate_name(&fx.path);
    let crate_name = crate_name.as_deref();
    let work_dir = match ctx.work_root.create_owned_dir(&work_name) {
        Ok(dir) => dir,
        Err(e) => {
            return crash(format!(
                "could not create the work directory {}: {e}",
                ctx.work_root.path().join(&work_name).display()
            ));
        }
    };
    let work_path = work_dir.path().to_path_buf();
    // Cleanup, with the cleanup-failure policy (spec §5.3).
    let clean_up = || -> Option<CleanupFailure> {
        if ctx.keep_output {
            return None;
        }
        ctx.work_root
            .remove_owned_dir(&work_name)
            .err()
            .map(|e| CleanupFailure {
                path: work_path.clone(),
                message: e.to_string(),
            })
    };
    let attempt_dir = |attempt: u8| {
        let name = OsString::from(format!("attempt-{attempt}"));
        work_dir.create_dir_new(&name).map_err(|e| {
            format!(
                "could not create the attempt directory {}: {e}",
                work_dir.path().join(&name).display()
            )
        })
    };
    let first = match attempt_dir(1) {
        Ok(dir) => dir,
        Err(cause) => {
            let completion = crash(cause);
            return with_cleanup(completion, clean_up());
        }
    };

    let (final_kind, attempt) = match spawn_and_monitor(fx, ctx, &first, crate_name) {
        MonitorKind::HarnessKilledMemory => {
            // First OOM. The retry runs once, serially, in an attempt
            // directory of its own — nothing the killed attempt left
            // behind reaches it — when the dispatch grants it: the
            // parallelism drops at once and the runs still active finish
            // first. A dispatch that stops meanwhile gives it up.
            if !retry.begin_retry(job.position) {
                drop(first);
                drop(work_dir);
                return RunCompletion::RetryNotRun {
                    cleanup_failure: clean_up(),
                };
            }
            match attempt_dir(2) {
                Ok(retry_dir) => (
                    spawn_and_monitor(fx, ctx, &retry_dir, crate_name),
                    retry_dir,
                ),
                Err(cause) => (MonitorKind::ExternalKill { cause }, first),
            }
        }
        kind => (kind, first),
    };
    let wall_ms = started.elapsed().as_millis() as u64;
    let classified = classify_monitor(fx, ctx, &attempt, final_kind, crate_name);
    drop(attempt);
    drop(work_dir);

    match classified {
        Classified::CrateLoadFailed(failure) => {
            // No verdict and no bless: the session ends with
            // CRATE_LOAD_FAILED.
            RunCompletion::CrateLoadFailed(CrateLoadFailure {
                fixture: fx.relative_path.clone(),
                cause: failure.cause,
                diagnostics: failure.diagnostics,
                cleanup_failure: clean_up(),
            })
        }
        Classified::Verdict(classification) => {
            let library_name_import = classification.library_name_import.clone();
            let settled = bless_if_requested(fx, ctx, classification);
            RunCompletion::Finished(FixtureResult {
                relative_path: fx.relative_path.clone(),
                verdict: settled.verdict,
                cleanup_failure: clean_up(),
                wall_ms,
                warning: settled.warning,
                bless_failure: settled.bless_failure,
                output_points_into_std: settled.output_points_into_std,
                library_name_import,
            })
        }
    }
}

/// `completion` with `cleanup_failure` recorded where it has a place.
fn with_cleanup(
    completion: RunCompletion,
    cleanup_failure: Option<CleanupFailure>,
) -> RunCompletion {
    match completion {
        RunCompletion::Finished(mut result) => {
            result.cleanup_failure = cleanup_failure;
            RunCompletion::Finished(result)
        }
        RunCompletion::CrateLoadFailed(mut failure) => {
            failure.cleanup_failure = cleanup_failure;
            RunCompletion::CrateLoadFailed(failure)
        }
        RunCompletion::RetryNotRun { .. } => RunCompletion::RetryNotRun { cleanup_failure },
    }
}

/// Map a finished rustc spawn to a [`Classified`] result.
///
/// rustc's output is parsed once ([`rustc_output::parse`]) and assessed
/// ([`rustc_output::assess`]) before anything else reads it, so neither an
/// environment failure nor malformed or incomplete output can reach the
/// snapshot comparison — where a snapshot that recorded the same broken
/// output would say `OK` — or the bless path. `HarnessKilledMemory` here
/// is the retry's second OOM (the first is handled by [`run_one`]).
/// `attempt` is the directory the run wrote into, and `crate_name` the
/// `--crate-name` the run passed ([`fixture_crate_name`]).
fn classify_monitor(
    fx: &Fixture,
    ctx: &WorkerContext,
    attempt: &ManagedDir,
    kind: MonitorKind,
    crate_name: Option<&str>,
) -> Classified {
    match kind {
        MonitorKind::Exited { exit, stderr } => {
            classify_exit(fx, ctx, attempt, exit, &stderr, crate_name)
        }
        MonitorKind::HarnessKilledMemory => {
            Classified::Verdict(Classification::plain(Verdict::MemoryExhausted))
        }
        MonitorKind::Timeout => Classified::Verdict(Classification::plain(Verdict::Timeout)),
        MonitorKind::CaptureFailed { cause } | MonitorKind::ExternalKill { cause } => {
            Classified::Verdict(Classification::plain(Verdict::WorkerCrashed { cause }))
        }
    }
}

/// Classify a run rustc finished on its own (status 0 or 1) from its
/// parsed output (see [`classify_monitor`]):
///
/// - output that is not a readable diagnostic stream is
///   `MALFORMED_DIAGNOSTIC`;
/// - an environment failure stops dispatch ([`Classified::CrateLoadFailed`]);
/// - a run rustc did not complete (an internal compiler error, a crate
///   name it refused, a fixture it could not read, a successful exit with
///   errors) is `WORKER_CRASHED`;
/// - a successful run counts only with the fixture binary it must have
///   written ([`verify_output`]);
/// - a failed run's normalized output is the compile_pass fixture's
///   failure, or what a compile_fail fixture's snapshot is compared with —
///   unless normalization left no text, which no snapshot can record
///   (`WORKER_CRASHED`).
fn classify_exit(
    fx: &Fixture,
    ctx: &WorkerContext,
    attempt: &ManagedDir,
    exit: CompilerExit,
    stderr: &[u8],
    crate_name: Option<&str>,
) -> Classified {
    let output = match rustc_output::parse(stderr) {
        Ok(output) => output,
        Err(malformed) => {
            return Classified::Verdict(Classification::plain(Verdict::MalformedDiagnostic {
                byte_offset: malformed.byte_offset,
                source: malformed.source,
                total_bytes: malformed.total_bytes,
            }));
        }
    };
    let externs = ctx.passed_externs();
    let source = source_argument(&fx.path);
    let supplied = rustc_output::Supplied {
        provided: &ctx.provided_crates,
        graph: &ctx.graph_crates,
        externs: &externs,
        source: &source,
        output_dir: attempt.path(),
        crate_name: match crate_name {
            Some(name) => rustc_output::CrateName::Passed(name),
            None => fx
                .path
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .map_or(
                    rustc_output::CrateName::Unnamed,
                    rustc_output::CrateName::FromFileStem,
                ),
        },
    };
    match rustc_output::assess(&output, exit, &supplied) {
        Assessment::Environment {
            mut cause,
            diagnostics,
        } => {
            attach_selection(&mut cause, &ctx.dependencies.externs);
            Classified::CrateLoadFailed(EnvironmentFailure { cause, diagnostics })
        }
        Assessment::Incomplete { cause } => {
            Classified::Verdict(Classification::plain(Verdict::WorkerCrashed { cause }))
        }
        Assessment::Compiled { failed: false } => {
            Classified::Verdict(Classification::plain(match verify_output(attempt) {
                Err(cause) => Verdict::WorkerCrashed { cause },
                Ok(()) => match fx.kind {
                    FixtureKind::CompilePass => Verdict::Ok,
                    FixtureKind::CompileFail => Verdict::ExpectedFailButPassed,
                },
            }))
        }
        Assessment::Compiled { failed: true } => {
            let normalized = normalize_output(&output, fx, ctx);
            let mut classification = match fx.kind {
                FixtureKind::CompilePass => {
                    Classification::plain(Verdict::ExpectedPassButFailed { stderr: normalized })
                }
                // rustc reported errors about the source, but nothing of
                // them is left to compare: an empty snapshot would match
                // every such failure, and blessing would record one.
                FixtureKind::CompileFail if normalized.trim().is_empty() => {
                    Classification::plain(Verdict::WorkerCrashed {
                        cause: "rustc reported errors about the fixture, but normalization — the \
                                built-in rules with the suite's `strip_lines`, \
                                `strip_line_prefixes`, and `extra_substitutions` — left no text, \
                                so there is nothing to compare with the snapshot or bless"
                            .to_string(),
                    })
                }
                FixtureKind::CompileFail => compare_with_snapshot(fx, normalized),
            };
            classification.library_name_import = library_name_import(&output, ctx);
            Classified::Verdict(classification)
        }
    }
}

/// Check that a successful rustc run wrote the fixture's binary: a
/// regular, non-empty [`FIXTURE_OUTPUT`] in the attempt directory, which
/// lihaaf created empty right before the run, so the file is that run's.
/// A compiler that exits 0 without it — or with a symbolic link or another
/// kind of file in its place — did not compile the fixture.
fn verify_output(attempt: &ManagedDir) -> Result<(), String> {
    let path = attempt.path().join(FIXTURE_OUTPUT);
    match attempt.file_size(std::ffi::OsStr::new(FIXTURE_OUTPUT)) {
        Ok(Some(len)) if len > 0 => Ok(()),
        Ok(Some(_)) => Err(format!(
            "rustc exited successfully but wrote an empty fixture binary ({})",
            path.display()
        )),
        Ok(None) => Err(format!(
            "rustc exited successfully but wrote no fixture binary ({} does not exist)",
            path.display()
        )),
        Err(e) => Err(format!(
            "rustc exited successfully but did not write the fixture binary: {e}"
        )),
    }
}

/// The normalized text of rustc's output: what a compile_fail fixture's
/// snapshot holds.
fn normalize_output(output: &RustcOutput, fx: &Fixture, ctx: &WorkerContext) -> String {
    let fixture_dir = fx.path.parent().unwrap_or(Path::new("."));
    normalize::normalize(&output.rendered(), &ctx.norm_ctx, fixture_dir)
}

/// A classified run after the bless path: the final verdict and what the
/// fixture's result reports beside it.
struct Settled {
    verdict: Verdict,
    warning: Option<FixtureWarning>,
    bless_failure: Option<crate::verdict::BlessFailure>,
    output_points_into_std: bool,
}

/// Bless path: with `--bless`, a `SnapshotDiff` or `SnapshotMissing`
/// verdict writes the classified run's normalized stderr to the snapshot
/// and becomes `Blessed`. rustc is not run again: a second run could see
/// a different environment and would record output nobody classified.
/// The bless transition keeps any `LARGE_SNAPSHOT` warning — the warning
/// is about the input's size, not the verdict.
///
/// A snapshot that cannot be written leaves the verdict unchanged, so the
/// run still reports the difference instead of claiming it was blessed,
/// and the reason is kept as the result's [`FixtureResult::bless_failure`]
/// (the session prints it) instead of being dropped.
fn bless_if_requested(
    fx: &Fixture,
    ctx: &WorkerContext,
    classification: Classification,
) -> Settled {
    let Classification {
        verdict,
        warning,
        blessable,
        output_points_into_std,
        library_name_import: _,
    } = classification;
    let (true, Some((actual, seen))) = (ctx.bless, blessable) else {
        return Settled {
            verdict,
            warning,
            bless_failure: None,
            output_points_into_std,
        };
    };
    match snapshot::bless(fx, &actual, &seen) {
        Ok(snapshot_path) => Settled {
            verdict: Verdict::Blessed { snapshot_path },
            warning,
            bless_failure: None,
            output_points_into_std,
        },
        Err(error) => Settled {
            verdict,
            warning,
            bless_failure: Some(crate::verdict::BlessFailure {
                snapshot_path: fx.snapshot_path(),
                message: match error {
                    crate::error::Error::Io { source, .. } => source.to_string(),
                    other => other.to_string(),
                },
            }),
            output_points_into_std,
        },
    }
}

/// The dylib crate's package name when a fixture's errors say rustc could
/// not find a crate of that name — an unresolved import (E0432), an
/// unresolved path (E0433), or a missing crate (E0463) naming it — while
/// fixtures receive the dylib under a different library name; `None`
/// otherwise. Such a fixture was written for a lihaaf that passed the
/// dylib under its package name, and its output describes that, not the
/// code under test: the session says so, so it is migrated, not blessed.
fn library_name_import(
    output: &RustcOutput,
    ctx: &WorkerContext,
) -> Option<crate::verdict::LibraryNameImport> {
    let package = ctx.dylib_package.replace('-', "_");
    if package == ctx.dylib_extern_name {
        return None;
    }
    let quoted = format!("`{package}`");
    output
        .diagnostics()
        .any(|diagnostic| {
            diagnostic.level.starts_with("error")
                && matches!(
                    diagnostic.code.as_deref(),
                    Some("E0432" | "E0433" | "E0463")
                )
                && diagnostic.message.contains(&quoted)
        })
        .then(|| crate::verdict::LibraryNameImport {
            package: ctx.dylib_package.clone(),
            library: ctx.dylib_extern_name.clone(),
        })
}

/// When `cause` is a duplicate crate that an entry's `@<version>`
/// supplied — an extern passing that crate carries the selection — attach
/// the selection, so the advice can name the entry and the other builds
/// instead of suggesting a rebuild.
fn attach_selection(cause: &mut CrateLoadCause, externs: &[crate::dylib::ResolvedExtern]) {
    if let CrateLoadCause::DuplicateCrate {
        crate_name,
        selection,
    } = cause
        && selection.is_none()
    {
        *selection = externs
            .iter()
            .filter(|e| e.crate_name == *crate_name || e.name == *crate_name)
            .find_map(|e| e.selection.clone())
            .map(Box::new);
    }
}

/// Compare a compile_fail fixture's normalized output (rustc failed with
/// errors about its source) with its snapshot: a verdict plus an optional
/// warning and, for a snapshot that differs or is missing, the normalized
/// output `--bless` would record.
///
/// The size ceilings (spec §7.2) apply first, whether the snapshot exists
/// or not: output or a snapshot past the hard ceiling is
/// `SNAPSHOT_DIFF_TOO_LARGE` — never blessable, so a missing snapshot is
/// not created from output that large — and past the soft ceiling the
/// verdict carries a `LARGE_SNAPSHOT` warning, also when the snapshot
/// matches or is missing. A snapshot lihaaf cannot read (an I/O error, a
/// fixture directory replaced during the run) is `WORKER_CRASHED` with the
/// error, not a made-up malformed offset.
fn compare_with_snapshot(fx: &Fixture, normalized: String) -> Classification {
    let output_points_into_std = normalized.contains(normalize::STD_SOURCE_PLACEHOLDER);
    let (expected, seen) = match snapshot::try_read(fx) {
        Err(error) => {
            return Classification::plain(Verdict::WorkerCrashed {
                cause: format!("lihaaf could not read the snapshot: {error}"),
            });
        }
        Ok(snapshot::ReadOutcome::Malformed {
            byte_offset,
            total_bytes,
        }) => {
            return Classification::plain(Verdict::MalformedDiagnostic {
                byte_offset,
                source: MalformedSource::Snapshot,
                total_bytes,
            });
        }
        Ok(snapshot::ReadOutcome::Missing) => (None, snapshot::Seen::Missing),
        Ok(snapshot::ReadOutcome::Found {
            normalized: expected,
            seen,
        }) => (Some(expected), seen),
    };
    let expected_text = expected.as_deref().unwrap_or("");
    if let Some(DiffResult::TooLarge {
        actual_lines,
        expected_lines,
        actual_head,
        expected_head,
    }) = crate::diff::past_hard_ceiling(expected_text, &normalized)
    {
        return Classification {
            output_points_into_std,
            library_name_import: None,
            ..Classification::plain(Verdict::SnapshotDiffTooLarge {
                actual_lines,
                expected_lines,
                actual_head,
                expected_head,
            })
        };
    }
    let expected_lines = crate::diff::line_count(expected_text);
    let actual_lines = crate::diff::line_count(&normalized);
    let warning = (expected_lines.max(actual_lines) > crate::diff::SOFT_LINE_CEILING).then_some(
        FixtureWarning::LargeSnapshot {
            expected_lines,
            actual_lines,
        },
    );
    let Some(expected) = expected else {
        return Classification {
            verdict: Verdict::SnapshotMissing {
                actual: normalized.clone(),
            },
            warning,
            blessable: Some((normalized, snapshot::Seen::Missing)),
            output_points_into_std,
            library_name_import: None,
        };
    };
    let (verdict, blessable) = match crate::diff::unified_diff(&expected, &normalized) {
        DiffResult::NoChange => (Verdict::Ok, None),
        DiffResult::Diff { diff, .. } => (Verdict::SnapshotDiff { diff }, Some((normalized, seen))),
        // Both sides are under the hard ceiling (checked above), so the
        // diff never reports them too large; should it, the verdict says
        // so rather than comparing.
        DiffResult::TooLarge {
            actual_lines,
            expected_lines,
            actual_head,
            expected_head,
        } => (
            Verdict::SnapshotDiffTooLarge {
                actual_lines,
                expected_lines,
                actual_head,
                expected_head,
            },
            None,
        ),
    };
    Classification {
        verdict,
        warning,
        blessable,
        output_points_into_std,
        library_name_import: None,
    }
}

/// How one rustc run ended.
enum MonitorKind {
    /// rustc exited on its own with status 0 or 1, and `stderr` is all it
    /// wrote, read to the end. The bytes are validated by
    /// [`rustc_output::parse`]; lossy decoding here would erase the byte
    /// offset a `MALFORMED_DIAGNOSTIC` verdict reports.
    Exited {
        exit: CompilerExit,
        stderr: Vec<u8>,
    },
    /// rustc exited, but lihaaf could not read all it wrote to stderr
    /// (`cause` says why). What was read is no complete account of the
    /// run, so it is neither classified nor compared.
    CaptureFailed {
        cause: String,
    },
    HarnessKilledMemory,
    Timeout,
    ExternalKill {
        cause: String,
    },
}

/// How long lihaaf waits, once rustc has exited, for the end of its
/// stderr. rustc has written everything by then; only a process it started
/// that still holds the pipe can keep it open, and the output is then
/// incomplete (see [`MonitorKind::CaptureFailed`]).
const STDERR_GRACE: Duration = Duration::from_secs(5);

/// How long lihaaf gives rustc to exit after `SIGTERM` before it sends
/// `SIGKILL`.
#[cfg(unix)]
const TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// A running fixture compiler and the thread reading its stderr.
///
/// When this value drops, the process is killed and reaped unless it was
/// reaped already, so no early return — a failed wait, a panic in lihaaf —
/// leaves a compiler running past its fixture, or a zombie behind.
struct CompilerProcess {
    child: Child,
    reaped: bool,
    /// What the reader thread read: everything rustc wrote, or the error
    /// that stopped the read.
    stderr: mpsc::Receiver<std::io::Result<Vec<u8>>>,
}

impl CompilerProcess {
    /// Spawn `cmd`, whose stderr is piped, and start reading its stderr on
    /// a thread of its own, so a compiler that writes a lot never blocks
    /// on a full pipe while lihaaf samples it.
    ///
    /// # Errors
    ///
    /// The I/O error of the spawn, or of starting the reader thread (the
    /// process is then killed and reaped).
    fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
        let mut child = cmd.spawn()?;
        let pipe = child.stderr.take();
        let (sender, receiver) = mpsc::channel();
        let process = Self {
            child,
            reaped: false,
            stderr: receiver,
        };
        let Some(mut pipe) = pipe else {
            return Err(std::io::Error::other("rustc's stderr was not captured"));
        };
        thread::Builder::new()
            .name("lihaaf-rustc-stderr".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                let read = std::io::Read::read_to_end(&mut pipe, &mut bytes).map(|_| bytes);
                // The receiver is gone only when the monitor stopped
                // waiting for this output (the run was killed, or a process
                // rustc started kept the pipe open); nobody is left to tell.
                let _unwanted: Result<(), mpsc::SendError<_>> = sender.send(read);
            })?;
        Ok(process)
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    /// The exit status, if the process has exited (it is reaped then).
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    /// Stop the process: `SIGTERM`, then `SIGKILL` after
    /// [`TERMINATE_GRACE`] (on other platforms, kill at once), and reap
    /// it.
    fn terminate(&mut self) {
        #[cfg(unix)]
        if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: `kill` reads no memory. The id is this child's, which
            // is not reaped yet (`terminate` runs only while it is not), so
            // it cannot name another process. Its result needs no check:
            // a process that is already gone is reaped below either way.
            let _signalled: libc::c_int = unsafe { libc::kill(pid, libc::SIGTERM) };
            let deadline = Instant::now() + TERMINATE_GRACE;
            while Instant::now() < deadline {
                match self.try_wait() {
                    Ok(Some(_)) => return,
                    _ => thread::sleep(Duration::from_millis(50)),
                }
            }
        }
        self.kill_and_reap();
    }

    /// Kill the process unless it was reaped, then reap it.
    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        // An error means the process already exited (the wait below reaps
        // it) or cannot be signalled at all; either way reaping is what is
        // left to do.
        let _killed: std::io::Result<()> = self.child.kill();
        if self.child.wait().is_ok() {
            self.reaped = true;
        }
    }

    /// rustc's stderr, read to the end; see [`captured`].
    fn stderr(&self, grace: Duration) -> Result<Vec<u8>, String> {
        captured(&self.stderr, grace)
    }
}

impl Drop for CompilerProcess {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// What the stderr reader sent on `receiver`, waiting at most `grace`.
///
/// # Errors
///
/// A cause for [`MonitorKind::CaptureFailed`] when the read failed, when
/// the reader stopped without sending (it panicked), or when the pipe was
/// still open after `grace` — a process rustc started holds it, so more
/// output may follow.
fn captured(
    receiver: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    grace: Duration,
) -> Result<Vec<u8>, String> {
    match receiver.recv_timeout(grace) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) => Err(format!("lihaaf could not read rustc's stderr: {error}")),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("the thread reading rustc's stderr stopped before the end of it".to_string())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "rustc exited, but its stderr was still open {:.1} s later: a process it started \
             holds the pipe, so its output may be incomplete",
            grace.as_secs_f64()
        )),
    }
}

/// Apply the per-fixture rustc env block to `cmd`.
///
/// Two variables are propagated:
///
/// * **`LD_LIBRARY_PATH`** — the dylib is linked with `-C
///   prefer-dynamic`, so the loader needs the fixture dependency
///   directory (the managed dylib and every Rust `dylib` dependency,
///   including those a proc macro needs when rustc loads it), the native
///   library directories build scripts produced inside the build (which
///   the managed dylib or a proc macro may depend on), and the sysroot's
///   `rustlib/<host>/lib` (for `libstd-<hash>.so`), then the entries the
///   session started with. The suite's resolution joins it once, failing
///   loudly when a directory cannot be part of a search path
///   ([`FixtureDependencies::loader_path`]); it is always set, so an
///   inherited value never stands in for it.
///
/// * **`CARGO_MANIFEST_DIR`** — proc macros that call
///   [`proc_macro_crate::crate_name`] read this at expansion time to
///   locate the consumer's `Cargo.toml` and resolve renamed
///   dependencies. `cargo` sets it automatically during `cargo build` /
///   `cargo test`, but because lihaaf's per-fixture rustc invocations
///   bypass cargo, it must be supplied explicitly here. Without it the
///   macro fails with `` `CARGO_MANIFEST_DIR` env variable not set ``
///   before the compile-fail / compile-pass assertion can be evaluated.
///   The consumer crate root (the directory containing the consumer's
///   `Cargo.toml`, resolved in [`crate::session::run`]) is the value
///   cargo would set; it is already tracked in `ctx.crate_root`.
///
/// Extracted as a discrete helper so the regression test drives the
/// same code path as production rather than asserting against a
/// hand-rolled copy — removing or mutating either `cmd.env` call
/// below trips the unit test.
///
/// [`proc_macro_crate::crate_name`]: https://docs.rs/proc-macro-crate/latest/proc_macro_crate/fn.crate_name.html
fn apply_rustc_env(cmd: &mut Command, ctx: &WorkerContext) {
    // The loader path the suite's resolution joined (and checked) once:
    // the fixture dependency directory, the build's native library
    // directories, the host's standard library, then the session's own
    // entries. Always set, so nothing inherited replaces it.
    cmd.env("LD_LIBRARY_PATH", &ctx.dependencies.loader_path);

    // CARGO_MANIFEST_DIR — see function-level rustdoc.
    cmd.env("CARGO_MANIFEST_DIR", &ctx.crate_root);
}

/// One rustc argument made of a flag and its value: `-A` and `dead_code`
/// give `-Adead_code`, `--extern=` and `a=/p/liba.rlib` give
/// `--extern=a=/p/liba.rlib`.
///
/// rustc reads an argument that starts with `@` as a file of further
/// arguments, and does so before it parses flags — also when the argument
/// is the value that follows a flag, as in `-A @args`. Attaching every
/// value to its flag means no argument lihaaf passes starts with `@`, so a
/// value (a lint name from the configuration, a search path a build script
/// reported, a feature cfg) can only ever be that value, never more
/// compiler flags. Built as an `OsString`, so a non-UTF-8 path reaches
/// rustc unchanged.
fn attached(flag: &str, value: impl AsRef<std::ffi::OsStr>) -> OsString {
    let mut arg = OsString::from(flag);
    arg.push(value);
    arg
}

/// The `--extern` value `<name>=<path>`.
fn extern_value(name: &str, path: &Path) -> OsString {
    let mut value = OsString::from(name);
    value.push("=");
    value.push(path);
    value
}

/// Append one `--cfg=<cfg>` per entry of `feature_cfgs` (each already
/// `feature="<name>"`, see [`WorkerContext::feature_cfgs`]).
fn apply_feature_cfgs(cmd: &mut Command, feature_cfgs: &[String]) {
    for cfg in feature_cfgs {
        cmd.arg(attached("--cfg=", cfg));
    }
}

/// Append one `-A<lint>` per entry of `lints` (see [`attached`]): a lint
/// name, even one that starts with `@`, stays a lint name — rustc warns
/// about an unknown one.
fn apply_allow_lints(cmd: &mut Command, lints: &[String]) {
    for lint in lints {
        cmd.arg(attached("-A", lint));
    }
}

/// Append the suite build's dependency graph to a fixture's rustc
/// command: the fixture dependency directory as the only
/// `-Ldependency=<dir>` search path, the native search paths the build
/// scripts of the crates the dylib links reported (`-L<spec>`), then one
/// `--extern=<name>=<path>` per resolved `extern_crates[1..]` /
/// `dev_deps` entry.
fn apply_dependency_args(cmd: &mut Command, deps: &FixtureDependencies) {
    if let Some(dir) = &deps.dependency_dir {
        cmd.arg(attached("-Ldependency=", dir));
    }
    // Native libraries the linked crates' build scripts asked for, as
    // Cargo passes them to a crate that links those crates.
    for spec in &deps.native_search_paths {
        cmd.arg(attached("-L", spec));
    }
    for resolved in &deps.externs {
        cmd.arg(attached(
            "--extern=",
            extern_value(&resolved.name, &resolved.path),
        ));
    }
}

/// The source argument of a fixture's rustc, last on its command line.
/// Discovery gives an absolute path; a relative one is spelled
/// `./<path>`, so the only argument without a flag cannot start with `@`
/// either.
fn source_argument(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(".").join(path)
    }
}

/// The `--crate-name` a fixture's rustc needs, or `None` when rustc's own
/// choice works.
///
/// Without one, rustc names the fixture's crate after its file's stem, a
/// `-` read as `_` — unless the source names it with a crate-root
/// `#![crate_name]` attribute (see [`names_its_crate`]) — and refuses the
/// whole invocation, before it compiles a line, when the stem is no crate
/// name (`a.b.rs`, `with space.rs`, `-x.rs`): its error would describe the
/// file name, not the fixture. A stem that is a crate name keeps rustc's
/// choice, so such a fixture's diagnostics do not change, and so does a
/// source with that attribute, which names the crate (a `--crate-name`
/// that differs from it is an error). A mention of `crate_name` anywhere
/// else — a comment, a string, an identifier — names nothing, and the
/// fixture gets a name of its own like any other. That name is the stem
/// with each character other than a letter or digit (of any script) or
/// `_` replaced by `_` (`a_b`, `with_space`, `_x`) — the same on every run,
/// so diagnostics that name the crate are too. A stem that is not Unicode,
/// or a source lihaaf cannot read, is left to rustc, which reports it.
fn fixture_crate_name(source: &Path) -> Option<String> {
    let stem = source.file_stem()?.to_str()?;
    if is_crate_name(stem) {
        return None;
    }
    let text = std::fs::read(source).ok()?;
    if names_its_crate(&text) {
        return None;
    }
    Some(
        stem.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect(),
    )
}

/// Whether `source` names its crate the way rustc reads a crate name
/// instead of the file stem: an inner attribute at the crate root — among
/// the `#![...]` before the first item, after a shebang line, comments, and
/// inner doc comments — that is `crate_name`, or a `cfg_attr` one of whose
/// attributes is (rustc refuses that with an error about the fixture's own
/// attribute, which a `--crate-name` of lihaaf's would add to).
///
/// The source is read as Rust tokens (proc-macro2's lexer), so a mention in
/// a comment, a string literal, or an identifier, a module's inner
/// attribute, and an attribute after an item or an outer doc comment —
/// none of which names the crate — are not taken for one. A source that is
/// not UTF-8 or does not lex names nothing: rustc reports that first,
/// whether or not it is given a crate name.
fn names_its_crate(source: &[u8]) -> bool {
    use proc_macro2::{Delimiter, TokenTree};

    let Ok(text) = std::str::from_utf8(source) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(tokens) = without_shebang(text).parse::<proc_macro2::TokenStream>() else {
        return false;
    };
    let mut tokens = tokens.into_iter();
    loop {
        match (tokens.next(), tokens.next(), tokens.next()) {
            (
                Some(TokenTree::Punct(hash)),
                Some(TokenTree::Punct(bang)),
                Some(TokenTree::Group(attribute)),
            ) if hash.as_char() == '#'
                && bang.as_char() == '!'
                && attribute.delimiter() == Delimiter::Bracket =>
            {
                if attribute_names_crate(attribute.stream()) {
                    return true;
                }
            }
            _ => return false,
        }
    }
}

/// Whether the attribute whose content is `attribute` (`crate_name = "x"`,
/// `cfg_attr(<predicate>, <attribute>, ...)`) is `crate_name` — also
/// spelled `r#crate_name` — or a `cfg_attr` one of whose attributes is.
/// The predicate of a `cfg_attr` names a configuration, not an attribute.
fn attribute_names_crate(attribute: proc_macro2::TokenStream) -> bool {
    use proc_macro2::{Delimiter, TokenTree};

    let mut tokens = attribute.into_iter();
    let Some(TokenTree::Ident(name)) = tokens.next() else {
        return false;
    };
    let name = name.to_string();
    match name.strip_prefix("r#").unwrap_or(&name) {
        "crate_name" => true,
        "cfg_attr" => match tokens.next() {
            Some(TokenTree::Group(arguments))
                if arguments.delimiter() == Delimiter::Parenthesis =>
            {
                let mut parts: Vec<Vec<TokenTree>> = vec![Vec::new()];
                for token in arguments.stream() {
                    match &token {
                        TokenTree::Punct(comma) if comma.as_char() == ',' => {
                            parts.push(Vec::new());
                        }
                        _ => {
                            if let Some(part) = parts.last_mut() {
                                part.push(token);
                            }
                        }
                    }
                }
                parts
                    .into_iter()
                    .skip(1)
                    .any(|part| attribute_names_crate(part.into_iter().collect()))
            }
            _ => false,
        },
        _ => false,
    }
}

/// `text` without a shebang line, as rustc reads a source: a first line
/// starting with `#!` is a shebang unless the first token after the `#!`,
/// past whitespace and comments other than doc comments, is `[` — then the
/// line starts an inner attribute.
fn without_shebang(text: &str) -> &str {
    let Some(tail) = text.strip_prefix("#!") else {
        return text;
    };
    let mut rest = tail;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("//") {
            let doc =
                after.starts_with('!') || (after.starts_with('/') && !after.starts_with("//"));
            if doc {
                break;
            }
            rest = after.split_once('\n').map_or("", |(_, next)| next);
        } else if let Some(after) = rest.strip_prefix("/*") {
            let doc = after.starts_with('!')
                || (after.starts_with('*') && !after.starts_with("**") && !after.starts_with("*/"));
            if doc {
                break;
            }
            match after_block_comment(after) {
                Some(next) => rest = next,
                None => break,
            }
        } else {
            break;
        }
    }
    if rest.starts_with('[') {
        text
    } else {
        tail.find('\n').map_or("", |newline| &tail[newline..])
    }
}

/// What follows the block comment whose `/*` precedes `text`, comments
/// nesting as in Rust; `None` when it does not end.
fn after_block_comment(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut at = 0;
    while at + 1 < bytes.len() {
        match (bytes[at], bytes[at + 1]) {
            (b'/', b'*') => {
                depth += 1;
                at += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                at += 2;
                if depth == 0 {
                    return Some(&text[at..]);
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// Whether rustc takes the file stem `stem` as a crate name: it does not
/// start with `-`, and every character is a letter or digit (of any
/// script), `_`, or `-` (which rustc reads as `_`). rustc 1.88 through 1.100
/// accept exactly these (`1abc`, `self`, and `ünïcode` included).
fn is_crate_name(stem: &str) -> bool {
    !stem.is_empty()
        && !stem.starts_with('-')
        && stem
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// The rustc invocation for `fx`, compiling into `attempt_dir` (see
/// [`run_one`]) and naming the crate `crate_name` when one is given (see
/// [`fixture_crate_name`]). Every flag and its value are one argument (see
/// [`attached`]), and every path reaches rustc as the operating system
/// spells it, never through a lossy display.
fn fixture_command(
    fx: &Fixture,
    ctx: &WorkerContext,
    attempt_dir: &Path,
    crate_name: Option<&str>,
) -> Command {
    let mut cmd = crate::toolchain::rustc_command_in(&ctx.rustc, &ctx.cwd);
    cmd.arg(attached("--edition=", &ctx.edition))
        .arg("--crate-type=bin");
    if let Some(name) = crate_name {
        cmd.arg(attached("--crate-name=", name));
    }
    cmd.arg("--error-format=json")
        .arg("-Cprefer-dynamic")
        .arg(attached("-o", attempt_dir.join(FIXTURE_OUTPUT)))
        .arg(attached("-Lnative=", &ctx.sysroot_lib_dir))
        // The dylib comes through as the canonical extern.
        .arg(attached(
            "--extern=",
            extern_value(&ctx.dylib_extern_name, &ctx.managed_dylib),
        ));

    apply_dependency_args(&mut cmd, &ctx.dependencies);
    apply_feature_cfgs(&mut cmd, &ctx.feature_cfgs);
    apply_allow_lints(&mut cmd, &ctx.allow_lints);

    cmd.arg(source_argument(&fx.path));

    cmd.stderr(Stdio::piped());
    cmd.stdout(Stdio::null());

    apply_rustc_env(&mut cmd, ctx);
    cmd
}

fn spawn_and_monitor(
    fx: &Fixture,
    ctx: &WorkerContext,
    attempt: &ManagedDir,
    crate_name: Option<&str>,
) -> MonitorKind {
    let mut cmd = fixture_command(fx, ctx, attempt.path(), crate_name);
    if ctx.verbose {
        // The command that runs, in shell form: pasting it reruns the
        // fixture's rustc (while the session's directories exist).
        eprintln!(
            "lihaaf: rustc invocation:\n  {}",
            crate::command_line::render(&cmd)
        );
    }

    let mut process = match CompilerProcess::spawn(&mut cmd) {
        Ok(process) => process,
        Err(e) => {
            return MonitorKind::ExternalKill {
                cause: format!(
                    "could not spawn rustc ({}): {e}",
                    Path::new(&ctx.rustc).display()
                ),
            };
        }
    };

    let timeout = Duration::from_secs(ctx.timeout_secs as u64);
    let ceiling_kib = (ctx.memory_mb_ceiling as u64) * 1024;
    let start = Instant::now();
    loop {
        match process.try_wait() {
            Ok(Some(status)) => {
                let stderr = process.stderr(ctx.stderr_grace);
                if ctx.verbose
                    && let Ok(bytes) = &stderr
                {
                    eprintln!("{}", verbose_stderr(&fx.relative_path, bytes));
                }
                return exited(status, stderr);
            }
            Ok(None) => {
                // Still running.
                if start.elapsed() >= timeout {
                    process.terminate();
                    return MonitorKind::Timeout;
                }
                if let Some(rss_kib) = sample_rss_kib(process.id())
                    && rss_kib > ceiling_kib
                {
                    process.terminate();
                    return MonitorKind::HarnessKilledMemory;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return MonitorKind::ExternalKill {
                    cause: format!("wait failed: {e}"),
                };
            }
        }
    }
}

/// What `--verbose` prints of a fixture's rustc stderr: everything rustc
/// wrote, before normalization, under a line naming the fixture.
fn verbose_stderr(relative_path: &str, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim_end();
    if text.is_empty() {
        format!("lihaaf: rustc stderr for {relative_path}: (empty)")
    } else {
        format!("lihaaf: rustc stderr for {relative_path}:\n{text}")
    }
}

/// A [`MonitorKind`] for a rustc that exited on its own with `status`,
/// given what reading its stderr produced.
///
/// rustc returns 1 for compilation errors and 0 for success; anything
/// else — 101 for an internal compiler error, a signal that lihaaf did not
/// send — is crash territory (spec §5.5), whatever stderr holds.
fn exited(status: std::process::ExitStatus, stderr: Result<Vec<u8>, String>) -> MonitorKind {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let exit = match (status.code(), signal) {
        (Some(0), _) => CompilerExit::Success,
        (Some(1), _) => CompilerExit::Failure,
        (Some(code), _) => {
            return MonitorKind::ExternalKill {
                cause: format!("exit code: {code}"),
            };
        }
        (None, Some(sig)) => {
            return MonitorKind::ExternalKill {
                cause: format!("signal: {sig}"),
            };
        }
        (None, None) => {
            return MonitorKind::ExternalKill {
                cause: "process exited without code or signal".into(),
            };
        }
    };
    match stderr {
        Ok(stderr) => MonitorKind::Exited { exit, stderr },
        Err(cause) => MonitorKind::CaptureFailed { cause },
    }
}

/// Sample per-process RSS in KiB. Dispatches to the platform-native
/// implementation. Returns `None` on unsupported platforms (FreeBSD,
/// NetBSD, etc.) — the OS OOMkiller backstops and the worker surfaces
/// as `WORKER_CRASHED` rather than `MEMORY_EXHAUSTED` on those targets.
fn sample_rss_kib(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        sample_rss_kib_linux(pid)
    }
    #[cfg(target_os = "macos")]
    {
        sample_rss_kib_macos(pid)
    }
    #[cfg(windows)]
    {
        sample_rss_kib_windows(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        // Other Unixes (FreeBSD, NetBSD, OpenBSD, Solaris, etc.) —
        // still unsupported. The OS OOMkiller backstops; runaway worker
        // surfaces as WORKER_CRASHED, not MEMORY_EXHAUSTED.
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
fn sample_rss_kib_linux(pid: u32) -> Option<u64> {
    let path = format!("/proc/{pid}/statm");
    let text = std::fs::read_to_string(&path).ok()?;
    // statm: size resident shared text lib data dt — all in pages.
    let mut tokens = text.split_whitespace();
    tokens.next()?; // size
    let resident_pages: u64 = tokens.next()?.parse().ok()?;
    // Page size: assume 4096 unless overridden via env (testing).
    let page_kib = page_size_kib();
    Some(resident_pages * page_kib)
}

#[cfg(target_os = "linux")]
fn page_size_kib() -> u64 {
    // Most Linux platforms run a 4 KiB page. ARM64 servers occasionally
    // use 16 KiB or 64 KiB. The live value is read via `libc::sysconf`,
    // falling back to 4 if anything goes wrong.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if raw <= 0 { 4 } else { (raw as u64) / 1024 }
}

#[cfg(target_os = "macos")]
fn sample_rss_kib_macos(pid: u32) -> Option<u64> {
    use std::mem::{MaybeUninit, size_of};
    let mut info: MaybeUninit<libc::proc_taskinfo> = MaybeUninit::zeroed();
    let size = size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: libc::proc_pidinfo writes into info; size matches the buffer.
    // On success returns the number of bytes written (== size); on failure
    // returns -1 with errno set. We treat anything other than `size` as
    // unsamplable and return None.
    let rc = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if rc != size {
        return None;
    }
    // SAFETY: rc == size implies proc_pidinfo fully populated the buffer.
    let info = unsafe { info.assume_init() };
    Some(info.pti_resident_size / 1024)
}

#[cfg(windows)]
fn sample_rss_kib_windows(pid: u32) -> Option<u64> {
    use std::mem::{MaybeUninit, size_of};
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: pid is u32 (PID type on Windows is DWORD); OpenProcess
    // returns a null handle on failure for this access mask, which we
    // check below. `windows-sys` 0.59 types `HANDLE` as a raw pointer
    // (`*mut c_void`), not an integer, so we must use `.is_null()`
    // rather than integer comparisons; same pattern as Spec B's
    // `src/lock.rs` (which uses `as _` casts for the FFI).
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if handle.is_null() {
        return None;
    }

    // `cb` MUST be set to the struct size BEFORE GetProcessMemoryInfo
    // per the Microsoft documented contract. Zero-initializing the
    // buffer leaves `cb = 0`, which the kernel uses as a version /
    // size discriminator and rejects with FALSE — silently disabling
    // RSS sampling on Windows if we forget. Initialize the field
    // explicitly.
    let mut counters: MaybeUninit<PROCESS_MEMORY_COUNTERS> = MaybeUninit::zeroed();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: `counters.as_mut_ptr()` is a valid pointer to a
    // zero-initialized buffer of exactly `PROCESS_MEMORY_COUNTERS` size;
    // writing the primitive `u32` `cb` field is sound.
    unsafe {
        std::ptr::addr_of_mut!((*counters.as_mut_ptr()).cb).write(size);
    }

    // SAFETY: handle is non-null and obtained from OpenProcess above;
    // counters is sized correctly and has its `cb` field set; size
    // matches the struct.
    let rc = unsafe { GetProcessMemoryInfo(handle, counters.as_mut_ptr(), size) };
    // SAFETY: handle is non-null and owned by us; CloseHandle returns
    // non-zero on success. Return value intentionally ignored — the
    // sample succeeded or failed already, and this is a cleanup path
    // with no error-propagation lane.
    let _ = unsafe { CloseHandle(handle) };

    if rc == 0 {
        return None;
    }
    // SAFETY: rc != 0 implies GetProcessMemoryInfo fully populated the buffer.
    let counters = unsafe { counters.assume_init() };
    Some((counters.WorkingSetSize as u64) / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::discovery::SnapshotHome;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A gate for runs outside a dispatch: every retry runs at once.
    struct Granted;

    impl RetryGate for Granted {
        fn begin_retry(&self, _: usize) -> bool {
            true
        }
    }

    /// A gate that grants every retry and counts the requests.
    #[derive(Default)]
    struct CountingGate {
        asked: AtomicUsize,
    }

    impl RetryGate for CountingGate {
        fn begin_retry(&self, _: usize) -> bool {
            self.asked.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    /// Dispatch hooks made of closures.
    struct Hooks<C, A, S> {
        check: C,
        before_admit: A,
        before_send: S,
    }

    impl<C, A, S> DispatchHooks for Hooks<C, A, S>
    where
        C: Fn() -> Result<(), FreshnessFailure> + Send + Sync,
        A: Fn() + Send + Sync,
        S: Fn(usize) + Send + Sync,
    {
        fn check(&self, _: &WorkerContext) -> Result<(), FreshnessFailure> {
            (self.check)()
        }
        fn before_admit(&self) {
            (self.before_admit)()
        }
        fn before_send(&self, position: usize) {
            (self.before_send)(position)
        }
    }

    /// Hooks whose check always passes and that inject nothing.
    fn quiet_hooks() -> impl DispatchHooks + 'static {
        Hooks {
            check: || Ok(()),
            before_admit: || {},
            before_send: |_| {},
        }
    }

    /// A drift, as a freshness check reports one.
    fn drift() -> FreshnessFailure {
        FreshnessFailure::DylibMissing {
            path: PathBuf::from("/p/target/lihaaf/deps/libconsumer.so"),
        }
    }

    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    /// A context for dispatch tests with injected runners: a work root
    /// under `dir` (the runners never use it).
    fn dispatch_ctx(dir: &Path) -> WorkerContext {
        let mut ctx = unit_test_ctx();
        let session = dir.join("session");
        std::fs::create_dir_all(&session).unwrap();
        ctx.work_root = Arc::new(ManagedDir::open_root(&session).unwrap());
        ctx
    }

    /// compile_fail fixtures named `stems` under `dir` (never written:
    /// the injected runners below do not read them).
    fn named_fixtures(dir: &Path, stems: &[&str]) -> Vec<Fixture> {
        stems
            .iter()
            .map(|stem| {
                let path = dir.join(format!("tests/compile_fail/{stem}.rs"));
                Fixture {
                    snapshot: SnapshotHome::beside(&path, None),
                    path,
                    relative_path: format!("tests/compile_fail/{stem}.rs"),
                    stem: (*stem).to_string(),
                    kind: FixtureKind::CompileFail,
                    dir_identity: None,
                }
            })
            .collect()
    }

    /// An `OK` run of `fx`.
    fn ok_run(fx: &Fixture) -> RunCompletion {
        RunCompletion::Finished(FixtureResult::new(fx.relative_path.clone(), Verdict::Ok, 1))
    }

    /// Run `dispatch` on another thread, failing the test instead of
    /// hanging when it has not finished within a minute.
    fn within_a_minute<T: Send + 'static>(dispatch: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(dispatch());
        });
        rx.recv_timeout(Duration::from_secs(60))
            .expect("dispatch did not finish: a worker is stuck")
    }

    /// One fixture's run panics among many: at any parallelism it becomes
    /// that fixture's `WORKER_CRASHED` verdict with the panic message,
    /// every other fixture keeps its verdict, progress reports all of
    /// them, nothing is blessed for the crashed one, and the run's exit
    /// code is non-zero.
    #[test]
    fn a_panicking_run_becomes_worker_crashed_at_any_parallelism() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = dispatch_ctx(tmp.path());
        // `--bless` is on, so a snapshot for the crashed fixture would mean
        // the dispatcher blessed on its behalf.
        ctx.bless = true;
        let stems = ["a", "b", "c_boom", "d", "e", "f", "g", "h"];
        let fixtures = named_fixtures(tmp.path(), &stems);
        for parallelism in [1, 3] {
            let reported = Arc::new(Mutex::new(Vec::new()));
            let outcome = {
                let (ctx, fixtures, reported) =
                    (ctx.clone(), fixtures.clone(), Arc::clone(&reported));
                within_a_minute(move || {
                    dispatch_pool_with(
                        &fixtures,
                        &ctx,
                        nz(parallelism),
                        move |r: &FixtureResult| lock(&reported).push(r.relative_path.clone()),
                        |job: &Job, _: &WorkerContext, _: &dyn RetryGate| {
                            if job.fixture.stem == "c_boom" {
                                panic!("injected failure in {}", job.fixture.stem);
                            }
                            ok_run(&job.fixture)
                        },
                        quiet_hooks(),
                    )
                })
            };
            assert!(outcome.freshness_failure.is_none(), "-j {parallelism}");
            assert!(outcome.environment_failures.is_empty(), "-j {parallelism}");
            assert!(outcome.unfinished.is_empty(), "-j {parallelism}");
            assert_eq!(outcome.results.len(), stems.len(), "-j {parallelism}");
            assert_eq!(lock(&reported).len(), stems.len(), "-j {parallelism}");
            for result in &outcome.results {
                match &result.verdict {
                    Verdict::WorkerCrashed { cause } => {
                        assert!(result.relative_path.ends_with("/c_boom.rs"), "{result:?}");
                        assert_eq!(cause, "lihaaf worker panicked: injected failure in c_boom");
                    }
                    Verdict::Ok => {}
                    other => panic!("-j {parallelism}: unexpected {other:?}"),
                }
            }
            let code = outcome
                .results
                .iter()
                .fold(crate::exit::ExitCode::Ok, |code, r| {
                    code.merge(r.verdict.exit_code())
                });
            assert_eq!(code, crate::exit::ExitCode::WorkerCrashed);
            assert!(!snapshot::snapshot_path(&fixtures[2].path).exists());
        }
    }

    /// With two workers, a run killed for memory lowers the cap to one
    /// before its retry runs: the retry waits for the run beside it to
    /// finish, runs alone, and every later fixture runs alone too — never
    /// two compilers at once after the kill.
    #[test]
    fn a_memory_kill_lowers_parallelism_before_the_retry_runs_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let fixtures = named_fixtures(tmp.path(), &["a_oom", "b_slow", "c", "d", "e"]);
        let running = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        let after_kill = Arc::new(AtomicUsize::new(0));
        let runner = {
            let (running, killed, after_kill) = (
                Arc::clone(&running),
                Arc::clone(&killed),
                Arc::clone(&after_kill),
            );
            move |job: &Job, _: &WorkerContext, gate: &dyn RetryGate| {
                let enter = || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    if killed.load(Ordering::SeqCst) {
                        after_kill.fetch_max(now, Ordering::SeqCst);
                    }
                };
                let leave = || {
                    running.fetch_sub(1, Ordering::SeqCst);
                };
                enter();
                match job.fixture.stem.as_str() {
                    "a_oom" => {
                        thread::sleep(Duration::from_millis(30));
                        leave();
                        killed.store(true, Ordering::SeqCst);
                        assert!(gate.begin_retry(job.position));
                        enter();
                        thread::sleep(Duration::from_millis(30));
                        leave();
                    }
                    "b_slow" => {
                        thread::sleep(Duration::from_millis(300));
                        leave();
                    }
                    _ => {
                        thread::sleep(Duration::from_millis(30));
                        leave();
                    }
                }
                ok_run(&job.fixture)
            }
        };
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(2),
                |_: &FixtureResult| {},
                runner,
                quiet_hooks(),
            )
        });
        assert_eq!(outcome.results.len(), 5);
        assert!(
            outcome
                .results
                .iter()
                .all(|r| matches!(r.verdict, Verdict::Ok))
        );
        assert_eq!(
            after_kill.load(Ordering::SeqCst),
            1,
            "after the memory kill, never more than one compiler at once"
        );
    }

    /// Every fixture ends exactly once, however workers fail outside the
    /// runs: a worker that panics before it takes a fixture loses nothing;
    /// one that panics after taking a fixture (in the freshness check) or
    /// after its run (before handing the outcome on) loses that verdict,
    /// which is reported as `WORKER_CRASHED`; the other workers go on.
    #[test]
    fn every_fixture_is_accounted_for_once_when_workers_fail_outside_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let stems: Vec<String> = (0..12).map(|i| format!("f{i:02}")).collect();
        let stem_refs: Vec<&str> = stems.iter().map(String::as_str).collect();
        let fixtures = named_fixtures(tmp.path(), &stem_refs);
        let admits = Arc::new(AtomicUsize::new(0));
        let checks = Arc::new(AtomicUsize::new(0));
        let hooks = {
            let (admits, checks) = (Arc::clone(&admits), Arc::clone(&checks));
            Hooks {
                check: move || {
                    if checks.fetch_add(1, Ordering::SeqCst) == 4 {
                        panic!("injected failure after taking a fixture");
                    }
                    Ok(())
                },
                before_admit: move || {
                    if admits.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("injected failure before taking a fixture");
                    }
                },
                before_send: |position| {
                    if position == 7 {
                        panic!("injected failure before handing the outcome on");
                    }
                },
            }
        };
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(4),
                |_: &FixtureResult| {},
                |job: &Job, _: &WorkerContext, _: &dyn RetryGate| {
                    thread::sleep(Duration::from_millis(5));
                    ok_run(&job.fixture)
                },
                hooks,
            )
        });
        assert!(outcome.unfinished.is_empty());
        assert!(outcome.environment_failures.is_empty());
        let paths: Vec<&str> = outcome
            .results
            .iter()
            .map(|r| r.relative_path.as_str())
            .collect();
        let expected: Vec<String> = stems
            .iter()
            .map(|s| format!("tests/compile_fail/{s}.rs"))
            .collect();
        assert_eq!(paths, expected, "each fixture exactly once, in order");
        let lost: Vec<&FixtureResult> = outcome
            .results
            .iter()
            .filter(|r| matches!(r.verdict, Verdict::WorkerCrashed { .. }))
            .collect();
        assert_eq!(lost.len(), 2, "{lost:?}");
        assert!(
            lost.iter().any(|r| r.relative_path.ends_with("/f07.rs")),
            "{lost:?}"
        );
        for result in lost {
            match &result.verdict {
                Verdict::WorkerCrashed { cause } => {
                    assert!(
                        cause.starts_with("lihaaf lost this fixture's verdict"),
                        "{cause}"
                    )
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Workers that all die before taking a fixture leave none silently
    /// unrun: each is `WORKER_CRASHED`, saying its workers stopped.
    #[test]
    fn fixtures_no_worker_reached_are_worker_crashed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let fixtures = named_fixtures(tmp.path(), &["a", "b", "c"]);
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(2),
                |_: &FixtureResult| {},
                |job: &Job, _: &WorkerContext, _: &dyn RetryGate| ok_run(&job.fixture),
                Hooks {
                    check: || Ok(()),
                    before_admit: || panic!("every worker fails before taking a fixture"),
                    before_send: |_| {},
                },
            )
        });
        assert_eq!(outcome.results.len(), 3);
        for result in &outcome.results {
            match &result.verdict {
                Verdict::WorkerCrashed { cause } => {
                    assert!(cause.contains("stopped before it started"), "{cause}");
                    assert!(
                        cause.contains("every worker fails before taking a fixture"),
                        "{cause}"
                    );
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// A freshness drift and an environment failure in one dispatch are
    /// both kept (the session reports the more severe one and prints the
    /// other); the fixtures that never started are listed as such.
    #[test]
    fn a_drift_and_an_environment_failure_are_both_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let fixtures = named_fixtures(tmp.path(), &["a_broken", "b", "c", "d", "e"]);
        // The dylib "changes" while the broken fixture runs: from then on
        // every check drifts. The broken run reports its environment
        // failure only after a check drifted, so both reasons to stop are
        // seen in every interleaving — the first fixture is the broken one,
        // so the other worker always has a fixture left to check.
        let broken_running = Arc::new(AtomicBool::new(false));
        let drift_seen = Arc::new(AtomicBool::new(false));
        let hooks = {
            let (broken_running, drift_seen) =
                (Arc::clone(&broken_running), Arc::clone(&drift_seen));
            Hooks {
                check: move || {
                    if broken_running.load(Ordering::SeqCst) {
                        drift_seen.store(true, Ordering::SeqCst);
                        Err(drift())
                    } else {
                        Ok(())
                    }
                },
                before_admit: || {},
                before_send: |_| {},
            }
        };
        let runner = move |job: &Job, _: &WorkerContext, _: &dyn RetryGate| {
            if job.fixture.stem != "a_broken" {
                return ok_run(&job.fixture);
            }
            broken_running.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !drift_seen.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "no check drifted");
                thread::sleep(Duration::from_millis(1));
            }
            RunCompletion::CrateLoadFailed(CrateLoadFailure {
                fixture: job.fixture.relative_path.clone(),
                cause: CrateLoadCause::MissingCrate,
                diagnostics: "error[E0463]".into(),
                cleanup_failure: None,
            })
        };
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(2),
                |_: &FixtureResult| {},
                runner,
                hooks,
            )
        });
        assert!(outcome.freshness_failure.is_some());
        let environment: Vec<&str> = outcome
            .environment_failures
            .iter()
            .map(|failure| failure.fixture.as_str())
            .collect();
        assert_eq!(environment, ["tests/compile_fail/a_broken.rs"]);
        // Whether the other worker ran `b` before the drift depends on
        // scheduling; either way each fixture is accounted for once, and
        // the rest never started.
        assert!(outcome.results.len() <= 1, "{:?}", outcome.results);
        assert!(
            outcome
                .results
                .iter()
                .all(|r| matches!(r.verdict, Verdict::Ok))
        );
        assert_eq!(outcome.results.len() + outcome.unfinished.len(), 4);
        assert!(
            outcome
                .unfinished
                .iter()
                .all(|run| run.reason == Unfinished::NotStarted),
            "{:?}",
            outcome.unfinished
        );
    }

    /// A drift found right before a retry gives the retry up: the fixture
    /// is `RetryNotRun`, and the rest never start.
    #[test]
    fn a_drift_before_a_retry_gives_the_retry_up() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let fixtures = named_fixtures(tmp.path(), &["a_oom", "b", "c"]);
        let checks = Arc::new(AtomicUsize::new(0));
        let hooks = {
            let checks = Arc::clone(&checks);
            Hooks {
                check: move || {
                    if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(())
                    } else {
                        Err(drift())
                    }
                },
                before_admit: || {},
                before_send: |_| {},
            }
        };
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(1),
                |_: &FixtureResult| {},
                |job: &Job, _: &WorkerContext, gate: &dyn RetryGate| {
                    if job.fixture.stem == "a_oom" && !gate.begin_retry(job.position) {
                        return RunCompletion::RetryNotRun {
                            cleanup_failure: None,
                        };
                    }
                    ok_run(&job.fixture)
                },
                hooks,
            )
        });
        assert!(outcome.freshness_failure.is_some());
        assert!(outcome.results.is_empty(), "{:?}", outcome.results);
        let reasons: Vec<(&str, &Unfinished)> = outcome
            .unfinished
            .iter()
            .map(|run| (run.fixture.as_str(), &run.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("tests/compile_fail/a_oom.rs", &Unfinished::RetryNotRun),
                ("tests/compile_fail/b.rs", &Unfinished::NotStarted),
                ("tests/compile_fail/c.rs", &Unfinished::NotStarted),
            ]
        );
    }

    /// A progress callback that panics (stderr closed under the run, say)
    /// does not stop the dispatch: every verdict still comes back.
    #[test]
    fn a_failing_progress_report_does_not_lose_verdicts() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let fixtures = named_fixtures(tmp.path(), &["a", "b", "c", "d"]);
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                nz(2),
                |_: &FixtureResult| panic!("cannot print"),
                |job: &Job, _: &WorkerContext, _: &dyn RetryGate| ok_run(&job.fixture),
                quiet_hooks(),
            )
        });
        assert_eq!(outcome.results.len(), 4);
        assert!(
            outcome
                .results
                .iter()
                .all(|r| matches!(r.verdict, Verdict::Ok))
        );
    }

    /// A lock a panicking peer held stays usable.
    #[test]
    fn locks_poisoned_by_a_panicking_peer_are_recovered() {
        let shared = Arc::new(Mutex::new(vec![1]));
        let peer = {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let mut guard = lock(&shared);
                guard.push(2);
                panic!("peer failure while holding the lock");
            })
        };
        assert!(peer.join().is_err());
        assert!(shared.is_poisoned());
        assert_eq!(*lock(&shared), vec![1, 2]);
    }

    #[test]
    fn panic_messages_come_from_str_and_string_payloads() {
        let caught = |f: fn()| std::panic::catch_unwind(f).unwrap_err();
        assert_eq!(panic_message(&*caught(|| panic!("plain"))), "plain");
        assert_eq!(
            panic_message(&*caught(|| panic!("formatted {}", 7))),
            "formatted 7"
        );
        assert_eq!(
            panic_message(&*caught(|| std::panic::panic_any(7_u8))),
            "the panic payload is not a string"
        );
    }

    /// Minimal `WorkerContext` for unit tests of pure-function logic
    /// (e.g., `classify_exit`). Synthetic paths; no rustc spawn.
    fn unit_test_ctx() -> WorkerContext {
        WorkerContext {
            crate_root: PathBuf::from("/p"),
            managed_dylib: PathBuf::from("/p/target/lihaaf/lib.so"),
            dependencies: FixtureDependencies::default(),
            provided_crates: BTreeSet::from(["consumer".to_string()]),
            graph_crates: BTreeSet::from(["consumer".to_string()]),
            dylib_extern_name: "consumer".into(),
            dylib_package: "consumer".into(),
            feature_cfgs: vec![],
            allow_lints: vec![],
            edition: "2021".into(),
            timeout_secs: 90,
            memory_mb_ceiling: 1024,
            bless: false,
            verbose: false,
            keep_output: false,
            // Opened only: classification never creates work directories.
            work_root: Arc::new(ManagedDir::open_root(&std::env::temp_dir()).unwrap()),
            norm_ctx: NormalizationContext {
                workspace_root: PathBuf::from("/p"),
                sysroot: PathBuf::from("/r"),
                std_source_prefix: None,
                cargo_registry: None,
                compat_short_cargo: false,
                extra_substitutions: Vec::new(),
                strip_lines: Vec::new(),
                strip_line_prefixes: Vec::new(),
                keep_foreign_span_bodies: false,
            },
            sysroot_lib_dir: PathBuf::from("/r/lib"),
            rustc: "rustc".into(),
            cwd: std::env::temp_dir(),
            stderr_grace: STDERR_GRACE,
            freshness_snapshot: FreshnessSnapshot {
                managed_dylib_path: PathBuf::from("/p/target/lihaaf/lib.so"),
                original_mtime_unix_secs: 0,
                original_sha256: "0".repeat(64),
                original_toolchain: crate::toolchain::Toolchain {
                    release_line: "rustc 1.95.0 (test 2026-01-01)".into(),
                    release: "1.95.0".into(),
                    host: "x86_64-unknown-linux-gnu".into(),
                    commit_hash: "0000000000000000000000000000000000000000".into(),
                    sysroot: PathBuf::from("/r"),
                    rustc: "rustc".into(),
                    cargo: "cargo".into(),
                    cwd: std::env::temp_dir(),
                },
                original_identity: None,
                follows_link: false,
            },
        }
    }

    fn fixture_at(relative_path: &str) -> Fixture {
        let stem = relative_path
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".rs"))
            .unwrap_or(relative_path);
        let path = PathBuf::from("/p").join(relative_path);
        Fixture {
            snapshot: SnapshotHome::beside(&path, None),
            path,
            relative_path: relative_path.into(),
            stem: stem.into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        }
    }

    /// A work directory name is one plain component made of safe
    /// characters, whatever the fixture is called, and the dispatch
    /// position keeps names distinct.
    #[test]
    fn work_dir_names_are_one_safe_component() {
        let long = "x".repeat(200);
        let mut stems = vec!["..", ".", "...", "ünïcode", "with space", long.as_str()];
        if cfg!(unix) {
            stems.push("a\\b");
        }
        let mut names = BTreeSet::new();
        for (position, stem) in stems.iter().enumerate() {
            let mut fx = fixture_at("t/x.rs");
            fx.stem = (*stem).to_string();
            let name = work_dir_name(position, &fx);
            let text = name.to_str().unwrap();
            assert!(text.starts_with(&format!("{position:04}-")), "{text}");
            assert!(text.len() <= 4 + 1 + 48, "{text}");
            assert!(
                text.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                "{text}"
            );
            assert!(names.insert(name));
        }
    }

    /// rustc's output is the fixed file name inside the attempt
    /// directory: the stem of `...rs` is `..`, which used to put the output
    /// in the directory above.
    #[test]
    fn fixture_output_stays_in_the_attempt_directory() {
        let ctx = unit_test_ctx();
        let mut fx = fixture_at("t/...rs");
        fx.stem = "..".into();
        let attempt = Path::new("/t/session/0-default/0000-__/attempt-1");
        let cmd = fixture_command(&fx, &ctx, attempt, None);
        let output = cmd
            .get_args()
            .find_map(|arg| arg.to_str()?.strip_prefix("-o"))
            .unwrap();
        assert_eq!(Path::new(output), attempt.join(FIXTURE_OUTPUT));
    }

    /// rustc names a fixture's crate after its file stem and refuses a
    /// stem that is no crate name before it compiles a line, so lihaaf
    /// names those crates itself, the same way every run — and only those:
    /// a stem rustc takes, or a source whose crate-root `#![crate_name]`
    /// names the crate, keeps rustc's choice.
    #[test]
    fn only_stems_rustc_refuses_get_a_crate_name_of_their_own() {
        let tmp = tempfile::tempdir().unwrap();
        let file = |name: &str, body: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        for (name, expected) in [
            ("a.b.rs", Some("a_b")),
            ("...rs", Some("__")),
            ("..rs", Some("_")),
            ("with space.rs", Some("with_space")),
            ("-x.rs", Some("_x")),
            ("a+b.rs", Some("a_b")),
            ("r#x.rs", Some("r_x")),
            ("ünï.côde.rs", Some("ünï_côde")),
            ("ünïcode.rs", None),
            ("a-b.rs", None),
            ("1abc.rs", None),
            ("_.rs", None),
            ("self.rs", None),
        ] {
            assert_eq!(
                fixture_crate_name(&file(name, "fn main() {}\n")).as_deref(),
                expected,
                "{name}"
            );
        }
        // A crate-root attribute names the crate, however it is spelled
        // and wherever among the crate's inner attributes it is.
        for (name, body) in [
            ("attr.dot.rs", "#![crate_name = \"ab\"]\nfn main() {}\n"),
            ("raw.dot.rs", "#![r#crate_name = \"ab\"]\nfn main() {}\n"),
            (
                "later.dot.rs",
                "//! Docs.\n/* a comment */\n#![allow(unused)]\n# ! [ crate_name = \"ab\" ]\n\
                 fn main() {}\n",
            ),
            (
                "cfg.dot.rs",
                "#![cfg_attr(all(), allow(unused), crate_name = \"ab\")]\nfn main() {}\n",
            ),
            (
                "shebang.dot.rs",
                "#!/usr/bin/env run\n#![crate_name = \"ab\"]\nfn main() {}\n",
            ),
            (
                "bom.dot.rs",
                "\u{feff}#![crate_name = \"ab\"]\nfn main() {}\n",
            ),
        ] {
            assert_eq!(fixture_crate_name(&file(name, body)), None, "{name}");
        }
        // A mention that is no crate-root attribute names nothing: such a
        // fixture used to keep rustc's refusal of its stem.
        for (name, body) in [
            (
                "comment.dot.rs",
                "// No crate_name attribute here.\nfn main() {}\n",
            ),
            (
                "string.dot.rs",
                "fn main() { let crate_name = \"#![crate_name = \\\"ab\\\"]\"; }\n",
            ),
            (
                "module.dot.rs",
                "mod m { #![crate_name = \"ab\"] }\nfn main() {}\n",
            ),
            ("late.dot.rs", "fn main() {}\n#![crate_name = \"ab\"]\n"),
            (
                "outer.dot.rs",
                "/// Outer docs.\n#![crate_name = \"ab\"]\nfn main() {}\n",
            ),
            (
                "predicate.dot.rs",
                "#![cfg_attr(crate_name, allow(unused))]\nfn main() {}\n",
            ),
            (
                "unlexed.dot.rs",
                "#![crate_name = \"ab\"]\nfn main() { let _ = \"unterminated; }\n",
            ),
        ] {
            let dot = name.find('.').unwrap();
            assert_eq!(
                fixture_crate_name(&file(name, body)).as_deref(),
                Some(format!("{}_dot", &name[..dot]).as_str()),
                "{name}"
            );
        }
        std::fs::write(
            tmp.path().join("bytes.dot.rs"),
            b"fn main() { \"\xff\"; }\n",
        )
        .unwrap();
        assert_eq!(
            fixture_crate_name(&tmp.path().join("bytes.dot.rs")).as_deref(),
            Some("bytes_dot"),
            "a source that is not UTF-8 names nothing"
        );
        // A source lihaaf cannot read is rustc's to report.
        assert_eq!(fixture_crate_name(&tmp.path().join("gone.dot.rs")), None);

        // The name reaches the invocation as one argument; without one,
        // the invocation is as it always was.
        let ctx = unit_test_ctx();
        let crate_names = |cmd: &Command| -> Vec<String> {
            cmd.get_args()
                .filter_map(|arg| {
                    arg.to_str()?
                        .strip_prefix("--crate-name")
                        .map(str::to_string)
                })
                .collect()
        };
        let named = fixture_command(
            &fixture_at("t/a.b.rs"),
            &ctx,
            Path::new("/t/a"),
            Some("a_b"),
        );
        assert_eq!(crate_names(&named), ["=a_b"]);
        let unnamed = fixture_command(&fixture_at("t/x.rs"), &ctx, Path::new("/t/a"), None);
        assert!(crate_names(&unnamed).is_empty());
    }

    /// Through the real compiler, fixtures whose file stems are no crate
    /// name compile as themselves: a passing body passes, and a failing
    /// one's snapshot records its own error, never rustc's refusal of the
    /// file name — whose text a snapshot used to record. A fixture whose
    /// `#![crate_name]` names its crate compiles under that name. A source
    /// that only mentions `crate_name` — in a comment, a string, an
    /// identifier — gets a name of lihaaf's like any other: it used to meet
    /// rustc's refusal of its stem, `WORKER_CRASHED`, even with a body that
    /// compiles.
    #[cfg(unix)]
    #[test]
    fn fixtures_named_unlike_crates_compile_as_themselves() {
        let toolchain = crate::toolchain::capture().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session");
        std::fs::create_dir_all(&session).unwrap();
        let mut ctx = unit_test_ctx();
        ctx.rustc = toolchain.rustc.clone();
        ctx.sysroot_lib_dir = toolchain.sysroot.join("lib");
        ctx.crate_root = tmp.path().to_path_buf();
        ctx.work_root = Arc::new(ManagedDir::open_root(&session).unwrap());
        ctx.bless = true;
        let fixture = |dir: &str, name: &str, body: &str, kind: FixtureKind| {
            let dir = tmp.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            let dir_identity = ManagedDir::open_root(&dir).unwrap().identity();
            Fixture {
                snapshot: SnapshotHome::beside(&path, dir_identity),
                path,
                relative_path: format!("tests/{name}"),
                stem: name.trim_end_matches(".rs").to_string(),
                kind,
                dir_identity,
            }
        };
        let verdict = |completion: RunCompletion| match completion {
            RunCompletion::Finished(result) => result.verdict,
            other => panic!("expected a verdict, got {other:?}"),
        };
        let passing = "#![allow(unused)]\nfn main() {}\n";
        for (position, name) in ["a.b.rs", "with space.rs", "...rs", "-x.rs"]
            .into_iter()
            .enumerate()
        {
            let fx = fixture("compile_pass", name, passing, FixtureKind::CompilePass);
            let verdict = verdict(run_fixture(&fx, &ctx, position));
            assert!(matches!(verdict, Verdict::Ok), "{name}: {verdict:?}");
        }
        let failing = "fn main() {\n    let _: u8 = \"text\";\n}\n";
        for (position, name) in ["x.y.rs", "spaced fail.rs"].into_iter().enumerate() {
            let fx = fixture("compile_fail", name, failing, FixtureKind::CompileFail);
            let verdict = verdict(run_fixture(&fx, &ctx, 10 + position));
            assert!(
                matches!(verdict, Verdict::Blessed { .. }),
                "{name}: {verdict:?}"
            );
            let snapshot = std::fs::read_to_string(fx.snapshot_path()).unwrap();
            assert!(snapshot.contains("mismatched types"), "{name}: {snapshot}");
            assert!(!snapshot.contains("crate name"), "{name}: {snapshot}");
        }
        let attributed = fixture(
            "compile_pass",
            "attr.dot.rs",
            "#![crate_name = \"attributed\"]\nfn main() {}\n",
            FixtureKind::CompilePass,
        );
        let verdict_of_attributed = verdict(run_fixture(&attributed, &ctx, 20));
        assert!(
            matches!(verdict_of_attributed, Verdict::Ok),
            "{verdict_of_attributed:?}"
        );
        let mentions = [
            "// No crate_name attribute here.\nfn main() {}\n",
            "fn main() {\n    let crate_name = \"crate_name\";\n    let _ = crate_name;\n}\n",
        ];
        for (position, body) in mentions.into_iter().enumerate() {
            let pass = fixture(
                "compile_pass",
                &format!("mention{position}.dot.rs"),
                body,
                FixtureKind::CompilePass,
            );
            let passed = verdict(run_fixture(&pass, &ctx, 21 + position));
            assert!(matches!(passed, Verdict::Ok), "{body}: {passed:?}");
            let fail = fixture(
                "compile_fail",
                &format!("mention{position}.dot.rs"),
                body,
                FixtureKind::CompileFail,
            );
            let passed = verdict(run_fixture(&fail, &ctx, 31 + position));
            assert!(
                matches!(passed, Verdict::ExpectedFailButPassed),
                "{body}: {passed:?}"
            );
            assert!(!fail.snapshot_path().exists(), "{body}");
        }
    }

    /// A compile_fail run whose errors normalization removes entirely has
    /// nothing a snapshot could record: an empty snapshot would match
    /// every such failure. It is `WORKER_CRASHED`, compared with nothing
    /// and never blessed — whether a snapshot exists or not.
    #[test]
    fn a_failure_that_normalizes_to_nothing_is_never_compared() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.norm_ctx.strip_line_prefixes = vec!["error".to_string()];
        let lines = [source_error(Some("E0308"), "mismatched types"), summary()];
        for (case, recorded) in [None, Some(""), Some("\n")].into_iter().enumerate() {
            let dir = tmp.path().join(format!("case-{case}"));
            let fx = written_fixture(&dir, "stripped", FixtureKind::CompileFail);
            if let Some(bytes) = recorded {
                std::fs::write(fx.snapshot_path(), bytes).unwrap();
            }
            match classify_monitor(&fx, &ctx, &attempt_in(&dir), failed_run(&lines), None) {
                Classified::Verdict(Classification {
                    verdict: Verdict::WorkerCrashed { cause },
                    blessable: None,
                    ..
                }) => assert!(cause.contains("left no text"), "{cause}"),
                other => panic!("{recorded:?}: expected WorkerCrashed, got {other:?}"),
            }
        }
        // The same run with its lines kept is compared as usual.
        ctx.norm_ctx.strip_line_prefixes.clear();
        let fx = written_fixture(&tmp.path().join("kept"), "kept", FixtureKind::CompileFail);
        assert!(matches!(
            verdict_of(classify_monitor(
                &fx,
                &ctx,
                &attempt_in(&tmp.path().join("kept")),
                failed_run(&lines),
                None
            )),
            Verdict::SnapshotMissing { .. }
        ));
    }

    /// A path reaches rustc byte for byte: the native search argument for
    /// the sysroot used to go through a lossy display.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_sysroot_reaches_the_native_search_argument() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let mut ctx = unit_test_ctx();
        ctx.sysroot_lib_dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/r\xff/lib"));
        let cmd = fixture_command(&fixture_at("t/x.rs"), &ctx, Path::new("/t/a"), None);
        let native: Vec<Vec<u8>> = cmd
            .get_args()
            .filter(|arg| arg.as_bytes().starts_with(b"-Lnative="))
            .map(|arg| arg.to_os_string().into_vec())
            .collect();
        assert_eq!(native, [b"-Lnative=/r\xff/lib".to_vec()]);
    }

    #[test]
    fn sample_rss_returns_some_for_self() {
        // Every supported platform — Linux, macOS, Windows — must return
        // Some(kib) for our own PID.
        let pid = std::process::id();
        let kib = sample_rss_kib(pid);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let rss = kib.expect("expected Some(rss) on supported platforms (Linux/macOS/Windows)");
            assert!(rss > 0, "self RSS must be > 0; got {rss}");
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        assert!(kib.is_none(), "unsupported platforms still return None");
    }

    #[test]
    fn sample_rss_returns_none_for_invalid_pid() {
        // u32::MAX is virtually guaranteed to be a non-existent PID on
        // every supported platform. The sampler must return None rather
        // than panicking, returning 0, or surfacing an error.
        assert_eq!(sample_rss_kib(u32::MAX), None);
    }

    /// Per-fixture `rustc` invocations must carry `CARGO_MANIFEST_DIR`
    /// set to the consumer crate root. Any proc macro that calls
    /// `proc_macro_crate::crate_name("foo")` reads this variable at
    /// macro-expansion time to locate the consumer's `Cargo.toml` and
    /// resolve renamed dependencies. Without it, the macro fails with
    /// "`CARGO_MANIFEST_DIR` env variable not set" before the
    /// compile-fail / compile-pass assertion can be evaluated.
    ///
    /// The test invokes [`apply_rustc_env`] — the same helper that
    /// `spawn_and_monitor` calls before every per-fixture spawn — so
    /// any future regression that drops the `CARGO_MANIFEST_DIR` line
    /// trips here without needing to spawn rustc. The test also
    /// asserts that `LD_LIBRARY_PATH` is still set, guarding the
    /// dylib-loader invariant from accidental removal in the same edit.
    #[test]
    fn fixture_rustc_cmd_carries_cargo_manifest_dir() {
        let ctx = unit_test_ctx();
        let mut cmd = Command::new("rustc");
        apply_rustc_env(&mut cmd, &ctx);

        // Collect every explicitly-set env var on this command.
        let envs: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|s| s.to_os_string())))
            .collect();

        // CARGO_MANIFEST_DIR must be present and equal to crate_root.
        let manifest_dir = envs
            .iter()
            .find(|(k, _)| k == "CARGO_MANIFEST_DIR")
            .and_then(|(_, v)| v.as_ref())
            .expect("CARGO_MANIFEST_DIR must be set on every per-fixture rustc command");
        assert_eq!(
            std::path::Path::new(manifest_dir),
            ctx.crate_root.as_path(),
            "CARGO_MANIFEST_DIR must equal the consumer crate root"
        );

        // LD_LIBRARY_PATH must also be present (pre-existing invariant).
        let ld_present = envs
            .iter()
            .any(|(k, v)| k == "LD_LIBRARY_PATH" && v.is_some());
        assert!(
            ld_present,
            "LD_LIBRARY_PATH must still be set (regression guard)"
        );
    }

    /// `apply_rustc_env` must overwrite a stale `CARGO_MANIFEST_DIR`
    /// that an earlier caller or the inherited parent environment may
    /// have set to a wrong value. This is the "earlier-leg" companion
    /// to [`apply_rustc_env_does_not_lock_out_later_overrides`], which
    /// only pins the later-write-wins precedence. Without this guard
    /// a future refactor that conditionally skips the
    /// `cmd.env("CARGO_MANIFEST_DIR", …)` line (e.g. "only set it when
    /// the parent process hasn't already") would silently break: the
    /// per-fixture rustc would inherit a `CARGO_MANIFEST_DIR` pointing
    /// at the lihaaf binary's own crate root, not the consumer's, and
    /// `proc_macro_crate::crate_name` would resolve against the wrong
    /// manifest.
    #[test]
    fn apply_rustc_env_overwrites_inherited_cargo_manifest_dir() {
        let ctx = unit_test_ctx();
        let mut cmd = Command::new("rustc");
        // Simulate a wrong value an earlier hop (parent process,
        // inherited env, prior helper) might have left on the command.
        cmd.env("CARGO_MANIFEST_DIR", "/the/wrong/crate");
        apply_rustc_env(&mut cmd, &ctx);
        let manifest_dir = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "CARGO_MANIFEST_DIR").then_some(v))
            .flatten()
            .expect("CARGO_MANIFEST_DIR must remain set after apply_rustc_env");
        assert_eq!(
            std::path::Path::new(manifest_dir),
            ctx.crate_root.as_path(),
            "apply_rustc_env must overwrite a stale CARGO_MANIFEST_DIR with the consumer crate root"
        );
    }

    /// Per-fixture rustc env propagation must not silently clear an
    /// explicit override the parent process injected.
    ///
    /// `Command::env` last-write-wins, so a higher-precedence override
    /// (such as one a future feature flag may set after
    /// [`apply_rustc_env`]) is honored. The test confirms that
    /// behavior by re-setting `CARGO_MANIFEST_DIR` after the helper
    /// runs and verifying the post-helper value wins. This pins the
    /// invariant so a future "set the env once, freeze the command"
    /// refactor cannot regress it without surfacing here.
    #[test]
    fn apply_rustc_env_does_not_lock_out_later_overrides() {
        let ctx = unit_test_ctx();
        let mut cmd = Command::new("rustc");
        apply_rustc_env(&mut cmd, &ctx);

        let override_path = std::path::PathBuf::from("/tmp/lihaaf-override");
        cmd.env("CARGO_MANIFEST_DIR", &override_path);

        let manifest_dir = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "CARGO_MANIFEST_DIR").then_some(v))
            .flatten()
            .expect("CARGO_MANIFEST_DIR still present after override");
        assert_eq!(std::path::Path::new(manifest_dir), override_path.as_path());
    }

    #[test]
    fn apply_feature_cfgs_emits_quoted_feature_cfgs() {
        let mut cmd = Command::new("rustc");
        apply_feature_cfgs(
            &mut cmd,
            &[
                "feature=\"suite_demo\"".to_string(),
                "feature=\"spatial\"".to_string(),
            ],
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["--cfg=feature=\"suite_demo\"", "--cfg=feature=\"spatial\""]
        );
    }

    #[test]
    fn apply_feature_cfgs_is_noop_for_empty_feature_set() {
        let mut cmd = Command::new("rustc");
        apply_feature_cfgs(&mut cmd, &[]);
        assert_eq!(cmd.get_args().count(), 0);
    }

    #[test]
    fn apply_allow_lints_emits_dash_a_per_lint() {
        let mut cmd = Command::new("rustc");
        apply_allow_lints(
            &mut cmd,
            &["unexpected_cfgs".to_string(), "dead_code".to_string()],
        );
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["-Aunexpected_cfgs", "-Adead_code"],
            "each lint must produce exactly one `-A<lint>` argument"
        );
    }

    #[test]
    fn apply_allow_lints_is_noop_for_empty_slice() {
        let mut cmd = Command::new("rustc");
        apply_allow_lints(&mut cmd, &[]);
        assert_eq!(
            cmd.get_args().count(),
            0,
            "empty allow_lints must not append any flags"
        );
    }

    /// No argument of a fixture's rustc starts with `@` — which rustc
    /// would expand into the arguments a file holds — whatever the values
    /// are: a lint entry that bypassed configuration checks, a search path
    /// a build script reported, a cfg, an extern name.
    #[test]
    fn no_fixture_argument_can_name_an_argument_file() {
        let mut ctx = unit_test_ctx();
        ctx.allow_lints = vec!["@/tmp/args".into(), "dead_code".into()];
        ctx.feature_cfgs = vec!["feature=\"x\"".into()];
        ctx.dylib_extern_name = "@consumer".into();
        ctx.dependencies = FixtureDependencies {
            dependency_dir: Some(PathBuf::from("@deps")),
            externs: vec![crate::dylib::ResolvedExtern {
                name: "@leaf".into(),
                crate_name: "leaf".into(),
                path: PathBuf::from("@libleaf.rlib"),
                selection: None,
            }],
            native_search_paths: vec!["@native".into()],
            ..FixtureDependencies::default()
        };
        ctx.edition = "@edition".into();
        let mut fx = fixture_at("t/x.rs");
        fx.path = PathBuf::from("@relative/x.rs");
        let cmd = fixture_command(&fx, &ctx, Path::new("@attempt"), None);
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().all(|arg| !arg.starts_with('@')),
            "an argument rustc would read as a file of arguments: {args:?}"
        );
        assert!(args.contains(&"-A@/tmp/args".to_string()), "{args:?}");
        assert!(args.contains(&"-L@native".to_string()), "{args:?}");
        assert_eq!(args.last().map(String::as_str), Some("./@relative/x.rs"));
    }

    /// End to end through the real rustc: a lint entry naming an argument
    /// file used to make rustc read compiler flags from it (here a `--cfg`
    /// that trips the fixture's `compile_error!`); now it is a lint name,
    /// which rustc warns it does not know, and the fixture compiles.
    #[test]
    fn a_lint_entry_cannot_pass_more_compiler_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let args_file = tmp.path().join("args");
        std::fs::write(&args_file, "dead_code\n--cfg\nlihaaf_injected\n").unwrap();
        let fixture_dir = tmp.path().join("compile_pass");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        let path = fixture_dir.join("plain.rs");
        std::fs::write(
            &path,
            "#[cfg(lihaaf_injected)]\ncompile_error!(\"rustc read the argument file\");\nfn main() {}\n",
        )
        .unwrap();
        let work_root = tmp.path().join("session");
        std::fs::create_dir_all(&work_root).unwrap();
        let toolchain = crate::toolchain::capture().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.rustc = toolchain.rustc.clone();
        ctx.sysroot_lib_dir = toolchain.sysroot.join("lib");
        ctx.work_root = Arc::new(ManagedDir::open_root(&work_root).unwrap());
        ctx.allow_lints = vec![format!("@{}", args_file.display())];
        let job = Job {
            position: 0,
            fixture: Fixture {
                snapshot: SnapshotHome::beside(&path, None),
                path,
                relative_path: "compile_pass/plain.rs".into(),
                stem: "plain".into(),
                kind: FixtureKind::CompilePass,
                dir_identity: None,
            },
        };
        let RunCompletion::Finished(result) = run_one(&job, &ctx, &Granted) else {
            panic!("expected a verdict");
        };
        assert!(matches!(result.verdict, Verdict::Ok), "{result:?}");
    }

    #[test]
    fn apply_allow_lints_handles_namespaced_lint() {
        let mut cmd = Command::new("rustc");
        apply_allow_lints(&mut cmd, &["clippy::needless_collect".to_string()]);
        let args: Vec<_> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["-Aclippy::needless_collect"],
            "namespaced lint must be forwarded verbatim in one argument"
        );
    }

    // -- worker plumbing tests --

    /// Build a WorkerContext via the REAL WorkerContext::new from a Suite, so the
    /// keep_foreign_span_bodies forwarding code under test actually runs.
    fn worker_ctx_for_suite(suite: &Suite) -> WorkerContext {
        worker_ctx_with(suite, FixtureDependencies::default(), "consumer")
    }

    /// [`worker_ctx_for_suite`] with resolved dependencies and the dylib's
    /// library name.
    fn worker_ctx_with(
        suite: &Suite,
        dependencies: FixtureDependencies,
        dylib_extern_name: &str,
    ) -> WorkerContext {
        WorkerContext::new(
            PathBuf::from("/p"),
            PathBuf::from("/p/target/lihaaf/lib.so"),
            dependencies,
            "consumer",
            dylib_extern_name,
            suite,
            false,
            false,
            false,
            Arc::new(ManagedDir::open_root(&std::env::temp_dir()).unwrap()),
            NormalizationContext::new(PathBuf::from("/p"), PathBuf::from("/r")),
            &crate::toolchain::Toolchain {
                release_line: "rustc 1.95.0 (test 2026-01-01)".into(),
                release: "1.95.0".into(),
                host: "x86_64-unknown-linux-gnu".into(),
                commit_hash: "0".repeat(40),
                sysroot: PathBuf::from("/r"),
                rustc: "rustc".into(),
                cargo: "cargo".into(),
                cwd: std::env::temp_dir(),
            },
            FreshnessSnapshot {
                managed_dylib_path: PathBuf::from("/p/target/lihaaf/lib.so"),
                original_mtime_unix_secs: 0,
                original_sha256: "0".repeat(64),
                original_toolchain: crate::toolchain::Toolchain {
                    release_line: "rustc 1.95.0 (test 2026-01-01)".into(),
                    release: "1.95.0".into(),
                    host: "x86_64-unknown-linux-gnu".into(),
                    commit_hash: "0".repeat(40),
                    sysroot: PathBuf::from("/r"),
                    rustc: "rustc".into(),
                    cargo: "cargo".into(),
                    cwd: std::env::temp_dir(),
                },
                original_identity: None,
                follows_link: false,
            },
        )
    }

    /// Minimal Suite for the worker plumbing tests. extern_crates[0] must equal
    /// the dylib_crate "consumer" passed to worker_ctx_for_suite.
    fn plumbing_suite(keep: bool) -> Suite {
        Suite {
            name: "default".into(),
            extern_crates: vec!["consumer".into()],
            fixture_dirs: vec![PathBuf::from("tests/lihaaf/compile_fail")],
            features: vec![],
            edition: "2021".into(),
            dev_deps: vec![],
            build_targets: Default::default(),
            compile_fail_marker: "compile_fail".into(),
            fixture_timeout_secs: 90,
            per_fixture_memory_mb: 1024,
            allow_lints: vec![],
            extra_substitutions: vec![],
            strip_lines: vec![],
            strip_line_prefixes: vec![],
            keep_foreign_span_bodies: keep,
            inherited: Default::default(),
        }
    }

    /// Fixtures receive a cfg for each of the dylib package's own
    /// features, qualified or not, and none for a dependency's feature:
    /// that one configures the dependency, and no build of the dylib sets
    /// a `feature="serde/derive"` cfg.
    #[test]
    fn fixture_cfgs_name_the_dylib_packages_own_features() {
        let mut suite = plumbing_suite(false);
        suite.features = ["testing", "consumer/spatial", "serde/derive", "serde?/std"]
            .iter()
            .map(|entry| entry.parse().unwrap())
            .collect();
        let ctx = worker_ctx_for_suite(&suite);
        assert_eq!(
            ctx.feature_cfgs,
            ["feature=\"testing\"", "feature=\"spatial\""]
        );
    }

    #[test]
    fn suite_keep_foreign_span_bodies_reaches_normalization_context() {
        let suite = plumbing_suite(true);
        let ctx = worker_ctx_for_suite(&suite);
        let input = "  ::: $RUST/library/alloc/src/vec/mod.rs:438:1\n   |\n438 | pub struct Vec<T> {\n   | ^^^ ...\n   |\n";
        let out = normalize::normalize(input, &ctx.norm_ctx, &PathBuf::from("/p/tests"));
        assert!(
            out.contains("438 | pub struct Vec<T> {"),
            "opt-out keeps body; got: {out:?}"
        );
        assert!(
            out.contains("::: $RUST/library/alloc/src/vec/mod.rs") && !out.contains("mod.rs:438:1"),
            "tail stripped even under opt-out; got: {out:?}",
        );
    }

    #[test]
    fn suite_default_suppresses_foreign_span_via_worker() {
        let suite = plumbing_suite(false);
        let ctx = worker_ctx_for_suite(&suite);
        let input = "  ::: $RUST/library/alloc/src/vec/mod.rs:438:1\n   |\n438 | pub struct Vec<T> {\n   | ^^^ ...\n   |\n";
        let out = normalize::normalize(input, &ctx.norm_ctx, &PathBuf::from("/p/tests"));
        assert_eq!(
            out.matches("$RUST_SRC").count(),
            1,
            "exactly one placeholder; got: {out:?}"
        );
        assert!(
            !out.contains("pub struct Vec"),
            "body source text must be gone; got: {out:?}"
        );
    }

    // -- classification of a finished rustc run --

    fn provided(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    use crate::rustc_output::tests::{diagnostic_line, source_error, summary};

    /// A compile_fail fixture `<stem>.rs` written in `dir`, carrying the
    /// directory's identity as discovery records it.
    fn written_fixture(dir: &Path, stem: &str, kind: FixtureKind) -> Fixture {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{stem}.rs"));
        std::fs::write(&path, "fn main() {}\n").unwrap();
        let dir_identity = ManagedDir::open_root(dir).unwrap().identity();
        Fixture {
            snapshot: SnapshotHome::beside(&path, dir_identity),
            path,
            relative_path: format!("tests/{stem}.rs"),
            stem: stem.into(),
            kind,
            dir_identity,
        }
    }

    /// A fresh, empty attempt directory under `root`.
    fn attempt_in(root: &Path) -> ManagedDir {
        let dir = root.join("attempt");
        std::fs::create_dir_all(&dir).unwrap();
        ManagedDir::open_root(&dir).unwrap()
    }

    fn failed_run(lines: &[String]) -> MonitorKind {
        MonitorKind::Exited {
            exit: CompilerExit::Failure,
            stderr: lines.join("\n").into_bytes(),
        }
    }

    fn verdict_of(classified: Classified) -> Verdict {
        match classified {
            Classified::Verdict(classification) => classification.verdict,
            Classified::CrateLoadFailed(failure) => {
                panic!("expected a verdict, got the environment failure {failure:?}")
            }
        }
    }

    /// Bytes that are not UTF-8, and a line that is not one complete
    /// diagnostic, are `MALFORMED_DIAGNOSTIC` with their offset and the
    /// output's length — never compared, never blessable.
    #[test]
    fn malformed_output_is_malformed_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let fx = written_fixture(tmp.path(), "foo", FixtureKind::CompileFail);
        let attempt = attempt_in(tmp.path());
        let mut bytes: Vec<u8> = b"abc".to_vec();
        bytes.push(0xFE);
        bytes.extend_from_slice(b"def");
        let not_a_diagnostic = format!(
            "{}\n{{\"rendered\":\"error: lost\\n\"}}\n",
            source_error(Some("E0308"), "x")
        );
        for (stderr, offset, source) in [
            (bytes, 3, MalformedSource::RustcRendered),
            (vec![0xFE], 0, MalformedSource::RustcRendered),
            (
                not_a_diagnostic.clone().into_bytes(),
                not_a_diagnostic.find("\n{").unwrap() + 1,
                MalformedSource::RustcJson,
            ),
        ] {
            let total = stderr.len();
            let kind = MonitorKind::Exited {
                exit: CompilerExit::Failure,
                stderr,
            };
            match classify_monitor(&fx, &ctx, &attempt, kind, None) {
                Classified::Verdict(Classification {
                    verdict:
                        Verdict::MalformedDiagnostic {
                            byte_offset,
                            source: found,
                            total_bytes,
                        },
                    warning: None,
                    blessable: None,
                    ..
                }) => {
                    assert_eq!((byte_offset, total_bytes), (offset, total));
                    assert_eq!(found, source);
                }
                other => panic!("expected MalformedDiagnostic, got {other:?}"),
            }
        }
    }

    #[test]
    fn crate_load_failure_wins_over_a_snapshot_that_recorded_it() {
        // The false-green this guard exists for: a compile_fail snapshot
        // blessed while the environment was broken matches the broken
        // output byte for byte, so snapshot comparison alone says OK.
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let fx = written_fixture(
            &tmp.path().join("compile_fail"),
            "uses_consumer",
            FixtureKind::CompileFail,
        );
        let lines = [
            source_error(Some("E0463"), "can't find crate for `consumer`"),
            summary(),
        ];
        let output = rustc_output::parse(lines.join("\n").as_bytes()).unwrap();
        snapshot::bless(
            &fx,
            &normalize_output(&output, &fx, &ctx),
            &snapshot::Seen::Missing,
        )
        .unwrap();
        let verdict = compare_with_snapshot(&fx, normalize_output(&output, &fx, &ctx)).verdict;
        assert!(
            matches!(verdict, Verdict::Ok),
            "precondition: the poisoned snapshot matches, got {verdict:?}"
        );
        match classify_monitor(&fx, &ctx, &attempt_in(tmp.path()), failed_run(&lines), None) {
            Classified::CrateLoadFailed(failure) => {
                assert_eq!(failure.cause, CrateLoadCause::MissingCrate);
                assert!(failure.diagnostics.contains("E0463"), "{failure:?}")
            }
            other => panic!("expected CrateLoadFailed, got {other:?}"),
        }
    }

    /// Ordinary source errors reach the snapshot comparison: an
    /// undeclared crate, a codeless `compile_error!`, and a diagnostic a
    /// proc macro reports.
    #[test]
    fn ordinary_failures_still_reach_snapshot_comparison() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let fx = written_fixture(tmp.path(), "bad_attr", FixtureKind::CompileFail);
        for error in [
            source_error(Some("E0463"), "can't find crate for `not_a_real_crate`"),
            source_error(None, "custom attribute panicked"),
            diagnostic_line(
                "error",
                None,
                "expected `,`",
                true,
                &[(
                    "note",
                    "this error originates in the attribute macro",
                    false,
                )],
            ),
        ] {
            match verdict_of(classify_monitor(
                &fx,
                &ctx,
                &attempt_in(tmp.path()),
                failed_run(&[error.clone(), summary()]),
                None,
            )) {
                Verdict::SnapshotMissing { actual } => {
                    assert!(actual.starts_with("error"), "{actual}")
                }
                other => panic!("{error}: expected SnapshotMissing, got {other:?}"),
            }
        }
    }

    /// A successful exit counts only with a fresh, regular, non-empty
    /// fixture binary and without errors: rustc exiting 0 with an E0463,
    /// or without the binary, did not compile the fixture.
    #[test]
    fn a_successful_exit_needs_the_binary_and_no_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let pass = written_fixture(tmp.path(), "ok", FixtureKind::CompilePass);
        let fail = written_fixture(tmp.path(), "fails", FixtureKind::CompileFail);
        let succeeded = |lines: &[String]| MonitorKind::Exited {
            exit: CompilerExit::Success,
            stderr: lines.join("\n").into_bytes(),
        };
        let warning = diagnostic_line(
            "warning",
            Some("unused_imports"),
            "unused import",
            true,
            &[],
        );
        let with_binary = |bytes: &[u8]| {
            let attempt = tempfile::tempdir().unwrap();
            std::fs::write(attempt.path().join(FIXTURE_OUTPUT), bytes).unwrap();
            attempt
        };

        let built = with_binary(b"binary");
        let built_dir = ManagedDir::open_root(built.path()).unwrap();
        assert!(matches!(
            verdict_of(classify_monitor(
                &pass,
                &ctx,
                &built_dir,
                succeeded(std::slice::from_ref(&warning)),
                None,
            )),
            Verdict::Ok
        ));
        assert!(matches!(
            verdict_of(classify_monitor(
                &fail,
                &ctx,
                &built_dir,
                succeeded(&[]),
                None
            )),
            Verdict::ExpectedFailButPassed
        ));
        match verdict_of(classify_monitor(
            &pass,
            &ctx,
            &built_dir,
            succeeded(&[source_error(
                Some("E0463"),
                "can't find crate for `consumer`",
            )]),
            None,
        )) {
            Verdict::WorkerCrashed { cause } => {
                assert!(
                    cause.contains("exited successfully but reported 1 error"),
                    "{cause}"
                )
            }
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
        // A closing summary with a successful exit and a binary: rustc said
        // it aborted. This compile_pass fixture used to be OK.
        for fx in [&pass, &fail] {
            match verdict_of(classify_monitor(
                fx,
                &ctx,
                &built_dir,
                succeeded(&[warning.clone(), summary()]),
                None,
            )) {
                Verdict::WorkerCrashed { cause } => assert!(
                    cause.contains("exited successfully but reported 1 error (aborting due to"),
                    "{cause}"
                ),
                other => panic!("expected WorkerCrashed, got {other:?}"),
            }
        }

        let empty = with_binary(b"");
        let missing = tempfile::tempdir().unwrap();
        let linked = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            built.path().join(FIXTURE_OUTPUT),
            linked.path().join(FIXTURE_OUTPUT),
        )
        .unwrap();
        for (attempt, says) in [
            (empty.path(), "wrote an empty fixture binary"),
            (missing.path(), "wrote no fixture binary"),
            #[cfg(unix)]
            (linked.path(), "not a regular file"),
        ] {
            let attempt = ManagedDir::open_root(attempt).unwrap();
            for fx in [&pass, &fail] {
                match verdict_of(classify_monitor(
                    fx,
                    &ctx,
                    &attempt,
                    succeeded(std::slice::from_ref(&warning)),
                    None,
                )) {
                    Verdict::WorkerCrashed { cause } => assert!(cause.contains(says), "{cause}"),
                    other => panic!("expected WorkerCrashed ({says}), got {other:?}"),
                }
            }
        }
    }

    /// What the stderr reader sends decides the capture: all bytes, or a
    /// capture failure for a read error, a reader that stopped without
    /// sending (it panicked), and a pipe still open after the grace.
    #[test]
    fn stderr_capture_failures_are_reported() {
        let grace = Duration::from_millis(50);
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(b"all of it".to_vec())).unwrap();
        assert_eq!(captured(&receiver, grace).unwrap(), b"all of it");

        let (sender, receiver) = mpsc::channel();
        sender
            .send(Err(std::io::Error::other("the pipe broke")))
            .unwrap();
        let cause = captured(&receiver, grace).unwrap_err();
        assert!(
            cause.contains("could not read rustc's stderr: the pipe broke"),
            "{cause}"
        );

        let (sender, receiver) = mpsc::channel::<std::io::Result<Vec<u8>>>();
        let reader = thread::spawn(move || {
            let _held = sender;
            panic!("the reader failed");
        });
        assert!(reader.join().is_err());
        let cause = captured(&receiver, grace).unwrap_err();
        assert!(cause.contains("stopped before the end of it"), "{cause}");

        let (_sender, receiver) = mpsc::channel::<std::io::Result<Vec<u8>>>();
        let cause = captured(&receiver, grace).unwrap_err();
        assert!(cause.contains("was still open"), "{cause}");
    }

    // -- fake compilers through `run_one` --

    /// One fake rustc for every test of this module: a shell script that
    /// sets `$out` to the fixture binary path lihaaf passed (`-o<path>`)
    /// and `$src` to the source (the last argument), then sources
    /// `$CARGO_MANIFEST_DIR/scenario.sh` — lihaaf sets that variable to
    /// [`WorkerContext::crate_root`], so each test scripts its own
    /// compiler in its own directory. Written once, without this process
    /// ever holding it open for writing (see
    /// [`crate::util::test_support::write_executable`]), and sourcing a
    /// scenario never executes a newly written file.
    #[cfg(unix)]
    fn fake_rustc() -> PathBuf {
        static SCRIPT: std::sync::OnceLock<(tempfile::TempDir, PathBuf)> =
            std::sync::OnceLock::new();
        SCRIPT
            .get_or_init(|| {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("fake-rustc");
                crate::util::test_support::write_executable(
                    &path,
                    "#!/bin/sh\nout=\nsrc=\nfor arg in \"$@\"; do\n  case \"$arg\" in -o*) \
                     out=\"${arg#-o}\" ;; esac\n  src=\"$arg\"\ndone\n\
                     . \"$CARGO_MANIFEST_DIR/scenario.sh\"\n",
                );
                (dir, path)
            })
            .1
            .clone()
    }

    /// A context whose rustc is [`fake_rustc`] running `scenario` (shell,
    /// with `$out`, `$src`, and `$CARGO_MANIFEST_DIR`), blessing, with a
    /// work root under `root`.
    #[cfg(unix)]
    fn scripted_ctx(root: &Path, scenario: &str) -> WorkerContext {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join("scenario.sh"), scenario).unwrap();
        let session = root.join("session");
        std::fs::create_dir_all(&session).unwrap();
        let mut ctx = unit_test_ctx();
        ctx.rustc = fake_rustc().into();
        ctx.crate_root = root.to_path_buf();
        ctx.work_root = Arc::new(ManagedDir::open_root(&session).unwrap());
        ctx.bless = true;
        ctx
    }

    /// Write `lines`, one rustc JSON line each, to `root/<name>`.
    #[cfg(unix)]
    fn payload(root: &Path, name: &str, lines: &[String]) {
        let mut text = lines.join("\n");
        text.push('\n');
        std::fs::write(root.join(name), text).unwrap();
    }

    /// Run `fx` once through [`run_one`].
    #[cfg(unix)]
    fn run_fixture(fx: &Fixture, ctx: &WorkerContext, position: usize) -> RunCompletion {
        run_one(
            &Job {
                position,
                fixture: fx.clone(),
            },
            ctx,
            &Granted,
        )
    }

    /// Every way rustc's run can fail to be an account of the fixture's
    /// source — output that is not complete diagnostics, an internal
    /// compiler error (with status 1 or 101), errors about rustc's own
    /// invocation, no error at all, stderr a descendant kept open, a kill
    /// lihaaf did not send, a fixture removed while rustc started — is
    /// neither `OK` nor `BLESSED` under `--bless`, and leaves an existing
    /// snapshot as it was and a missing one missing.
    #[cfg(unix)]
    #[test]
    fn infrastructure_failures_are_never_compared_or_blessed() {
        let real_rustc = crate::toolchain::capture().unwrap().rustc;
        let error = source_error(Some("E0308"), "mismatched types");
        let ice = diagnostic_line(
            "error: internal compiler error",
            None,
            "unexpected panic",
            false,
            &[],
        );
        let no_rendered = error.replace(
            "\"rendered\":\"error[E0308]: mismatched types\\n\"",
            "\"rendered\":null",
        );
        let blank_rendered = error.replace(
            "\"rendered\":\"error[E0308]: mismatched types\\n\"",
            "\"rendered\":\" \\n\"",
        );
        assert_ne!(blank_rendered, error);
        let linker = diagnostic_line(
            "error",
            None,
            "linking with `cc` failed: exit status: 1",
            false,
            &[("note", "/usr/bin/ld: cannot find -lmissing", false)],
        );
        let output = diagnostic_line(
            "error",
            None,
            "couldn't create a temp dir: No space left on device (os error 28) at path \
             \"ATTEMPT_DIR/rmeta1\"",
            false,
            &[],
        );
        let crashed = |completion: &RunCompletion, says: &str| {
            matches!(completion, RunCompletion::Finished(FixtureResult {
                verdict: Verdict::WorkerCrashed { cause }, ..
            }) if cause.contains(says))
        };
        /// A scenario: its name, the fake compiler's script, and what the
        /// run must end as.
        type Case = (&'static str, String, Box<dyn Fn(&RunCompletion) -> bool>);
        let cases: Vec<Case> = vec![
            (
                "a line that is not JSON",
                "printf '%s\\n' '{not json' >&2; cat \"$CARGO_MANIFEST_DIR/error.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::Finished(FixtureResult {
                    verdict: Verdict::MalformedDiagnostic { source: MalformedSource::RustcJson, .. }, ..
                }))),
            ),
            (
                "a diagnostic without rendered text",
                "cat \"$CARGO_MANIFEST_DIR/no_rendered.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::Finished(FixtureResult {
                    verdict: Verdict::MalformedDiagnostic { source: MalformedSource::RustcJson, .. }, ..
                }))),
            ),
            (
                "an error whose rendered text is blank",
                "cat \"$CARGO_MANIFEST_DIR/blank.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::Finished(FixtureResult {
                    verdict: Verdict::MalformedDiagnostic { source: MalformedSource::RustcJson, .. }, ..
                }))),
            ),
            (
                "a closing summary with a successful exit and a binary",
                "cat \"$CARGO_MANIFEST_DIR/summary.json\" >&2; printf binary > \"$out\"; exit 0".into(),
                Box::new(move |c: &RunCompletion| crashed(c, "exited successfully but reported 1 error")),
            ),
            (
                "an internal compiler error beside an ordinary error",
                "cat \"$CARGO_MANIFEST_DIR/error.json\" \"$CARGO_MANIFEST_DIR/ice.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(move |c: &RunCompletion| crashed(c, "internal compiler error")),
            ),
            (
                "an internal compiler error with status 101",
                "cat \"$CARGO_MANIFEST_DIR/error.json\" \"$CARGO_MANIFEST_DIR/ice.json\" >&2; exit 101".into(),
                Box::new(move |c: &RunCompletion| crashed(c, "exit code: 101")),
            ),
            (
                "only rustc's closing summary",
                "cat \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::CrateLoadFailed(CrateLoadFailure {
                    cause: CrateLoadCause::NoDiagnostic, ..
                }))),
            ),
            (
                "a linker failure",
                "cat \"$CARGO_MANIFEST_DIR/linker.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::CrateLoadFailed(CrateLoadFailure {
                    cause: CrateLoadCause::LinkerFailed, ..
                }))),
            ),
            (
                "an output rustc cannot write",
                "sed \"s|ATTEMPT_DIR|$(dirname \"$out\")|\" \"$CARGO_MANIFEST_DIR/output.json\" >&2; cat \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(|c: &RunCompletion| matches!(c, RunCompletion::CrateLoadFailed(CrateLoadFailure {
                    cause: CrateLoadCause::OutputUnwritable, ..
                }))),
            ),
            (
                "stderr a process rustc started keeps open",
                "sleep 3 & cat \"$CARGO_MANIFEST_DIR/error.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1".into(),
                Box::new(move |c: &RunCompletion| crashed(c, "was still open")),
            ),
            (
                "a kill lihaaf did not send",
                "cat \"$CARGO_MANIFEST_DIR/error.json\" >&2; kill -9 $$".into(),
                Box::new(move |c: &RunCompletion| crashed(c, "signal: 9")),
            ),
            (
                "a fixture removed as rustc starts",
                format!("rm -f \"$src\"; exec '{}' \"$@\"", Path::new(&real_rustc).display()),
                Box::new(move |c: &RunCompletion| crashed(c, "could not read the fixture")),
            ),
        ];
        let tmp = tempfile::tempdir().unwrap();
        for (index, (name, scenario, expect)) in cases.iter().enumerate() {
            for recorded in [Some("error: recorded earlier\n"), None] {
                let root = tmp
                    .path()
                    .join(format!("case-{index}-{}", recorded.is_some()));
                let mut ctx = scripted_ctx(&root, scenario);
                ctx.stderr_grace = Duration::from_millis(300);
                ctx.sysroot_lib_dir = crate::toolchain::capture().unwrap().sysroot.join("lib");
                payload(&root, "error.json", std::slice::from_ref(&error));
                payload(&root, "ice.json", std::slice::from_ref(&ice));
                payload(
                    &root,
                    "no_rendered.json",
                    std::slice::from_ref(&no_rendered),
                );
                payload(&root, "blank.json", std::slice::from_ref(&blank_rendered));
                payload(&root, "summary.json", &[summary()]);
                payload(&root, "linker.json", std::slice::from_ref(&linker));
                payload(&root, "output.json", std::slice::from_ref(&output));
                let fx =
                    written_fixture(&root.join("compile_fail"), "case", FixtureKind::CompileFail);
                let snapshot = snapshot::snapshot_path(&fx.path);
                if let Some(bytes) = recorded {
                    std::fs::write(&snapshot, bytes).unwrap();
                }
                let completion = run_fixture(&fx, &ctx, index);
                assert!(expect(&completion), "{name}: {completion:?}");
                match recorded {
                    Some(bytes) => assert_eq!(
                        std::fs::read_to_string(&snapshot).unwrap(),
                        bytes,
                        "{name}: the snapshot changed"
                    ),
                    None => assert!(!snapshot.exists(), "{name}: a snapshot was created"),
                }
            }
        }
    }

    /// Positive controls for the same pipeline: a genuine source error is
    /// compared and blessed from a missing and from an existing snapshot,
    /// and a compile_pass run with warnings and its binary is `OK`.
    #[cfg(unix)]
    #[test]
    fn genuine_diagnostics_are_compared_and_blessed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("bless");
        let ctx = scripted_ctx(
            &root,
            "cat \"$CARGO_MANIFEST_DIR/error.json\" \"$CARGO_MANIFEST_DIR/summary.json\" >&2; exit 1",
        );
        payload(
            &root,
            "error.json",
            &[source_error(None, "custom error from compile_error!")],
        );
        payload(&root, "summary.json", &[summary()]);
        for (position, recorded) in [None, Some("error: stale\n")].into_iter().enumerate() {
            let fx = written_fixture(
                &root.join(format!("compile_fail_{position}")),
                "case",
                FixtureKind::CompileFail,
            );
            let snapshot = snapshot::snapshot_path(&fx.path);
            if let Some(bytes) = recorded {
                std::fs::write(&snapshot, bytes).unwrap();
            }
            let completion = run_fixture(&fx, &ctx, position);
            assert!(
                matches!(
                    &completion,
                    RunCompletion::Finished(FixtureResult {
                        verdict: Verdict::Blessed { .. },
                        ..
                    })
                ),
                "{completion:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&snapshot).unwrap(),
                "error: custom error from compile_error!\nerror: aborting due to 1 previous error\n"
            );
        }

        let root = tmp.path().join("pass");
        let ctx = scripted_ctx(
            &root,
            "cat \"$CARGO_MANIFEST_DIR/warning.json\" >&2; printf binary > \"$out\"; exit 0",
        );
        payload(
            &root,
            "warning.json",
            &[diagnostic_line(
                "warning",
                Some("unused_imports"),
                "unused import",
                true,
                &[],
            )],
        );
        let fx = written_fixture(&root.join("compile_pass"), "case", FixtureKind::CompilePass);
        let completion = run_fixture(&fx, &ctx, 0);
        assert!(
            matches!(
                &completion,
                RunCompletion::Finished(FixtureResult {
                    verdict: Verdict::Ok,
                    ..
                })
            ),
            "{completion:?}"
        );
    }

    /// A fixture removed after the pre-dispatch check, before its rustc
    /// would run, never reaches rustc: the fake compiler leaves a marker
    /// that must not appear.
    #[cfg(unix)]
    #[test]
    fn a_fixture_removed_before_its_run_never_reaches_rustc() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("gone");
        let ctx = scripted_ctx(&root, ": > \"$CARGO_MANIFEST_DIR/ran\"; exit 1");
        let fx = written_fixture(&root.join("compile_fail"), "gone", FixtureKind::CompileFail);
        std::fs::remove_file(&fx.path).unwrap();
        match run_fixture(&fx, &ctx, 0) {
            RunCompletion::Finished(FixtureResult {
                verdict: Verdict::WorkerCrashed { cause },
                ..
            }) => assert!(
                cause.contains("changed after lihaaf discovered it: it no longer exists"),
                "{cause}"
            ),
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
        assert!(
            !root.join("ran").exists(),
            "rustc ran for a fixture that is gone"
        );
        assert!(!snapshot::snapshot_path(&fx.path).exists());
    }

    /// After an out-of-memory kill the retry compiles into a fresh attempt
    /// directory, so a binary the killed attempt wrote cannot vouch for a
    /// retry that exits 0 without writing one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_needs_its_own_fixture_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("retry");
        let mut ctx = scripted_ctx(
            &root,
            "if [ ! -e \"$CARGO_MANIFEST_DIR/first\" ]; then\n  : > \"$CARGO_MANIFEST_DIR/first\"\n  \
             printf binary > \"$out\"\n  exec dd if=/dev/zero of=/dev/null bs=256M count=100000\nfi\nexit 0",
        );
        ctx.memory_mb_ceiling = 64;
        let fx = written_fixture(
            &root.join("compile_pass"),
            "retried",
            FixtureKind::CompilePass,
        );
        let gate = CountingGate::default();
        let completion = run_one(
            &Job {
                position: 0,
                fixture: fx,
            },
            &ctx,
            &gate,
        );
        assert_eq!(
            gate.asked.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the first attempt was not killed for memory"
        );
        match completion {
            RunCompletion::Finished(FixtureResult {
                verdict: Verdict::WorkerCrashed { cause },
                ..
            }) => assert!(cause.contains("wrote no fixture binary"), "{cause}"),
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
    }

    /// A retry whose attempt directory cannot be created (here the first
    /// attempt left a file at its name) is `WORKER_CRASHED` naming the
    /// directory, never the first attempt's outcome.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_that_cannot_reset_is_worker_crashed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("reset");
        let mut ctx = scripted_ctx(
            &root,
            ": > \"$(dirname \"$(dirname \"$out\")\")/attempt-2\"\n\
             exec dd if=/dev/zero of=/dev/null bs=256M count=100000",
        );
        ctx.memory_mb_ceiling = 64;
        let fx = written_fixture(
            &root.join("compile_pass"),
            "reset",
            FixtureKind::CompilePass,
        );
        match run_one(
            &Job {
                position: 0,
                fixture: fx,
            },
            &ctx,
            &CountingGate::default(),
        ) {
            RunCompletion::Finished(FixtureResult {
                verdict: Verdict::WorkerCrashed { cause },
                ..
            }) => assert!(
                cause.contains("could not create the attempt directory"),
                "{cause}"
            ),
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
    }

    /// When dispatch stops while a retry waits, the retry does not run:
    /// the fixture is `RetryNotRun`, and its work directory is removed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_retry_given_up_by_the_dispatch_is_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("given-up");
        let mut ctx = scripted_ctx(
            &root,
            ": >> \"$CARGO_MANIFEST_DIR/runs\"\nexec dd if=/dev/zero of=/dev/null bs=256M count=100000",
        );
        ctx.memory_mb_ceiling = 64;
        let fx = written_fixture(&root.join("compile_pass"), "big", FixtureKind::CompilePass);
        struct Refuse;
        impl RetryGate for Refuse {
            fn begin_retry(&self, _: usize) -> bool {
                false
            }
        }
        match run_one(
            &Job {
                position: 0,
                fixture: fx,
            },
            &ctx,
            &Refuse,
        ) {
            RunCompletion::RetryNotRun {
                cleanup_failure: None,
            } => {}
            other => panic!("expected RetryNotRun, got {other:?}"),
        }
        assert_eq!(std::fs::read_dir(root.join("session")).unwrap().count(), 0);
    }

    /// A blessable classification of `fx` whose snapshot read `seen`.
    fn blessable(verdict: Verdict, seen: snapshot::Seen) -> Classification {
        Classification {
            verdict,
            warning: None,
            blessable: Some(("error: new\n".into(), seen)),
            output_points_into_std: false,
            library_name_import: None,
        }
    }

    /// The snapshot `--bless` writes is the normalized output of the run
    /// that was classified.
    #[test]
    fn bless_writes_the_classified_output() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.bless = true;
        let fx = written_fixture(tmp.path(), "drifted", FixtureKind::CompileFail);
        std::fs::write(snapshot::snapshot_path(&fx.path), "error: old\n").unwrap();
        let settled = bless_if_requested(
            &fx,
            &ctx,
            blessable(
                Verdict::SnapshotDiff {
                    diff: "--- expected\n+++ actual\n".into(),
                },
                snapshot::Seen::Bytes(crate::util::sha256_bytes(b"error: old\n")),
            ),
        );
        assert!(
            matches!(settled.verdict, Verdict::Blessed { .. }),
            "{:?}",
            settled.verdict
        );
        assert!(settled.bless_failure.is_none());
        assert_eq!(
            std::fs::read_to_string(snapshot::snapshot_path(&fx.path)).unwrap(),
            "error: new\n"
        );
    }

    /// A snapshot that cannot be written is not reported as blessed: the
    /// fixture keeps its verdict, and the reason is kept with the result
    /// (it used to be dropped, leaving a `SNAPSHOT_DIFF` under `--bless`
    /// with no word of why).
    #[test]
    fn a_snapshot_that_cannot_be_written_keeps_the_verdict_and_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.bless = true;
        let fx = written_fixture(tmp.path(), "raced", FixtureKind::CompileFail);
        let snapshot = snapshot::snapshot_path(&fx.path);
        // Another run wrote the snapshot after this one compared against
        // its absence.
        std::fs::write(&snapshot, "error: written by another run\n").unwrap();
        for verdict in [
            Verdict::SnapshotDiff { diff: "d".into() },
            Verdict::SnapshotMissing {
                actual: "error: new\n".into(),
            },
        ] {
            let label = verdict.label();
            let settled =
                bless_if_requested(&fx, &ctx, blessable(verdict, snapshot::Seen::Missing));
            assert_eq!(settled.verdict.label(), label);
            let failure = settled.bless_failure.expect("the reason is kept");
            assert_eq!(failure.snapshot_path, snapshot);
            assert!(
                failure.message.contains("the snapshot changed"),
                "{failure:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&snapshot).unwrap(),
            "error: written by another run\n"
        );
        // Without `--bless`, nothing is attempted and nothing reported.
        ctx.bless = false;
        let settled = bless_if_requested(
            &fx,
            &ctx,
            blessable(
                Verdict::SnapshotDiff { diff: "d".into() },
                snapshot::Seen::Missing,
            ),
        );
        assert!(settled.bless_failure.is_none());
    }

    /// The size ceilings apply before the snapshot is compared, whether it
    /// exists or not: output past the hard ceiling is
    /// `SNAPSHOT_DIFF_TOO_LARGE` and never blessable — a missing snapshot
    /// used to be `SNAPSHOT_MISSING` and blessed from it — and past the
    /// soft ceiling the warning comes with a matching, differing, or
    /// missing snapshot alike (and stays when the snapshot is blessed).
    #[test]
    fn snapshot_size_ceilings_apply_to_missing_equal_and_different_snapshots() {
        let lines = |count: usize, tag: &str| -> String {
            (0..count).map(|i| format!("{tag} {i}\n")).collect()
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.bless = true;
        let huge = lines(crate::diff::HARD_LINE_CEILING + 1, "line");
        let large = lines(crate::diff::SOFT_LINE_CEILING + 1, "line");
        for (name, recorded, actual) in [
            ("huge_missing", None, &huge),
            ("huge_equal", Some(&huge), &huge),
            ("huge_different", Some(&large), &huge),
            ("huge_snapshot", Some(&huge), &large),
        ] {
            let fx = written_fixture(&tmp.path().join(name), name, FixtureKind::CompileFail);
            let snapshot = snapshot::snapshot_path(&fx.path);
            if let Some(bytes) = recorded {
                std::fs::write(&snapshot, bytes).unwrap();
            }
            let classification = compare_with_snapshot(&fx, actual.trim_end().to_string());
            assert!(
                matches!(classification.verdict, Verdict::SnapshotDiffTooLarge { .. }),
                "{name}: {:?}",
                classification.verdict.label()
            );
            assert!(classification.blessable.is_none(), "{name}");
            let settled = bless_if_requested(&fx, &ctx, classification);
            assert!(settled.bless_failure.is_none(), "{name}");
            match recorded {
                Some(bytes) => assert_eq!(&std::fs::read_to_string(&snapshot).unwrap(), bytes),
                None => assert!(!snapshot.exists(), "{name}: a snapshot was created"),
            }
        }

        let warned = |classification: &Classification| {
            matches!(
                classification.warning,
                Some(FixtureWarning::LargeSnapshot { actual_lines, .. })
                    if actual_lines == crate::diff::SOFT_LINE_CEILING + 1
            )
        };
        let different = lines(crate::diff::SOFT_LINE_CEILING + 1, "other");
        for (name, recorded, expect) in [
            ("large_missing", None, "SNAPSHOT_MISSING"),
            ("large_equal", Some(&large), "OK"),
            ("large_different", Some(&different), "SNAPSHOT_DIFF"),
        ] {
            let fx = written_fixture(&tmp.path().join(name), name, FixtureKind::CompileFail);
            if let Some(bytes) = recorded {
                std::fs::write(snapshot::snapshot_path(&fx.path), bytes).unwrap();
            }
            let classification = compare_with_snapshot(&fx, large.trim_end().to_string());
            assert_eq!(classification.verdict.label(), expect, "{name}");
            assert!(
                warned(&classification),
                "{name}: {:?}",
                classification.warning
            );
            let settled = bless_if_requested(&fx, &ctx, classification);
            if expect != "OK" {
                assert!(matches!(settled.verdict, Verdict::Blessed { .. }), "{name}");
            }
            assert!(
                settled.warning.is_some(),
                "{name}: the warning stays after blessing"
            );
        }
    }

    /// A snapshot that cannot be read is reported with the error that
    /// stopped the read, as `WORKER_CRASHED`, instead of a malformed
    /// snapshot at a made-up offset 0.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_snapshot_is_worker_crashed_with_the_error() {
        let tmp = tempfile::tempdir().unwrap();
        let fx = written_fixture(
            &tmp.path().join("compile_fail"),
            "x",
            FixtureKind::CompileFail,
        );
        // The fixture directory is replaced after discovery recorded it.
        let dir = tmp.path().join("compile_fail");
        std::fs::rename(&dir, tmp.path().join("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        match compare_with_snapshot(&fx, "error: x".into()).verdict {
            Verdict::WorkerCrashed { cause } => {
                assert!(
                    cause.starts_with("lihaaf could not read the snapshot: "),
                    "{cause}"
                );
                assert!(cause.contains("no longer the directory"), "{cause}");
            }
            other => panic!("expected WorkerCrashed, got {other:?}"),
        }
    }

    /// End to end through the real rustc: a managed dylib rustc cannot
    /// load stops dispatch with a crate-load failure, even under
    /// `--bless`, and neither rewrites an existing snapshot nor creates a
    /// missing one. Fixtures queued after the failing one never run.
    #[test]
    fn dispatch_stops_on_crate_load_failure_and_never_blesses() {
        let tmp = tempfile::tempdir().unwrap();
        // A file with the platform's dylib name that is not a dylib:
        // rustc accepts the name, then rejects the metadata (E0786).
        let managed = tmp.path().join(format!(
            "lihaaf/libconsumer.{}",
            crate::dylib::dylib_extensions()[0]
        ));
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, b"not a dylib").unwrap();
        let toolchain = crate::toolchain::capture().unwrap();
        let session_temp = tmp.path().join("session");
        std::fs::create_dir_all(&session_temp).unwrap();

        let mut ctx = unit_test_ctx();
        ctx.crate_root = tmp.path().to_path_buf();
        ctx.managed_dylib = managed.clone();
        ctx.sysroot_lib_dir = toolchain.sysroot.join("lib");
        ctx.bless = true;
        ctx.freshness_snapshot = FreshnessSnapshot::capture(&managed, false, &toolchain).unwrap();

        let write_fixture = |dir: &str, stem: &str, source: &str, kind: FixtureKind| {
            let fixture_dir = tmp.path().join("tests").join(dir);
            std::fs::create_dir_all(&fixture_dir).unwrap();
            let path = fixture_dir.join(format!("{stem}.rs"));
            std::fs::write(&path, source).unwrap();
            Fixture {
                snapshot: SnapshotHome::beside(&path, None),
                path,
                relative_path: format!("tests/{dir}/{stem}.rs"),
                stem: stem.into(),
                kind,
                dir_identity: None,
            }
        };
        let broken = |stem: &str| {
            write_fixture(
                "compile_fail",
                stem,
                "use consumer::Thing;\nfn main() {}\n",
                FixtureKind::CompileFail,
            )
        };
        let with_snapshot = broken("a_with_snapshot");
        let snapshot_path = snapshot::snapshot_path(&with_snapshot.path);
        std::fs::write(&snapshot_path, "error[E0786]: recorded while broken\n").unwrap();
        let without_snapshot = broken("b_without_snapshot");
        // Fixtures that never touch the broken crate and would pass.
        let unrelated: Vec<Fixture> = (0..12)
            .map(|i| {
                write_fixture(
                    "compile_pass",
                    &format!("unrelated_{i:02}"),
                    "fn main() {}\n",
                    FixtureKind::CompilePass,
                )
            })
            .collect();

        for (round, first) in [&with_snapshot, &without_snapshot].into_iter().enumerate() {
            // One work root per dispatch, as each suite gets in a session:
            // a run that ends in an environment failure leaves its work
            // directory for the session's cleanup.
            let work_root = session_temp.join(round.to_string());
            std::fs::create_dir_all(&work_root).unwrap();
            ctx.work_root = Arc::new(ManagedDir::open_root(&work_root).unwrap());
            let mut fixtures = vec![first.clone()];
            fixtures.extend(unrelated.iter().cloned());
            let outcome = dispatch_pool(&fixtures, &ctx, NonZeroUsize::MIN, |r| {
                panic!("unexpected verdict {r:?}")
            });
            assert!(outcome.results.is_empty());
            assert!(outcome.freshness_failure.is_none());
            assert_eq!(outcome.environment_failures.len(), 1);
            // Every other fixture is accounted for as not started.
            assert_eq!(outcome.unfinished.len(), unrelated.len());
            assert!(
                outcome
                    .unfinished
                    .iter()
                    .all(|run| run.reason == Unfinished::NotStarted)
            );
            let failure = outcome.environment_failures.into_iter().next().unwrap();
            assert_eq!(failure.fixture, first.relative_path);
            assert_eq!(failure.cause, CrateLoadCause::InvalidLibrary);
            assert!(
                failure.diagnostics.contains("E0786"),
                "{}",
                failure.diagnostics
            );
        }
        assert_eq!(
            std::fs::read_to_string(&snapshot_path).unwrap(),
            "error[E0786]: recorded while broken\n"
        );
        assert!(!snapshot::snapshot_path(&without_snapshot.path).exists());

        // The parallel pool stops the same way and drains the queue: the
        // broken fixture fails while the other worker is still on its
        // first unrelated fixture, so most of the queue never runs.
        let mut fixtures = vec![with_snapshot, without_snapshot.clone()];
        fixtures.extend(unrelated.iter().cloned());
        let outcome = dispatch_pool(&fixtures, &ctx, NonZeroUsize::new(2).unwrap(), |_| {});
        assert!(!outcome.environment_failures.is_empty());
        assert_eq!(
            outcome.results.len() + outcome.environment_failures.len() + outcome.unfinished.len(),
            fixtures.len(),
            "every fixture is accounted for once"
        );
        assert!(
            outcome.results.len() < unrelated.len(),
            "queued fixtures kept running after the failure: {} of {} ran",
            outcome.results.len(),
            fixtures.len()
        );
        assert!(
            outcome
                .results
                .iter()
                .all(|r| r.relative_path.contains("unrelated_")),
            "{:?}",
            outcome.results
        );
        assert!(!snapshot::snapshot_path(&without_snapshot.path).exists());
    }

    /// The fixture dependency directory is the only dependency search
    /// path a fixture's rustc receives — no Cargo directory is searched
    /// for crates — followed by the native search paths build scripts
    /// reported and the resolved externs.
    #[test]
    fn dependency_args_are_the_dependency_directory_native_paths_and_externs() {
        let deps = FixtureDependencies {
            dependency_dir: Some(PathBuf::from("/t/lihaaf/deps")),
            externs: vec![crate::dylib::ResolvedExtern {
                name: "leaf".into(),
                crate_name: "leaf".into(),
                path: PathBuf::from("/t/lihaaf/deps/libleaf-1.rlib"),
                selection: None,
            }],
            library_crates: vec!["leaf".into()],
            native_search_paths: vec!["native=/t/build/x/out".into()],
            loader_path: Default::default(),
        };
        let mut cmd = Command::new("rustc");
        apply_dependency_args(&mut cmd, &deps);
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-Ldependency=/t/lihaaf/deps",
                "-Lnative=/t/build/x/out",
                "--extern=leaf=/t/lihaaf/deps/libleaf-1.rlib",
            ]
        );

        let mut empty = Command::new("rustc");
        apply_dependency_args(&mut empty, &FixtureDependencies::default());
        assert_eq!(empty.get_args().count(), 0);
    }

    /// The loader searches the dependency directory (the managed dylib and
    /// every Rust dylib) and then the sysroot of the host triple rustc
    /// reported — not the triple lihaaf itself was compiled for: a
    /// toolchain for another host must still find its own `libstd`.
    #[test]
    fn the_resolved_loader_path_is_what_rustc_gets() {
        let mut ctx = unit_test_ctx();
        ctx.dependencies.loader_path = std::ffi::OsString::from("/t/lihaaf/deps:/r/lib");
        let mut cmd = Command::new("rustc");
        apply_rustc_env(&mut cmd, &ctx);
        let value = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "LD_LIBRARY_PATH").then_some(v))
            .flatten()
            .expect("LD_LIBRARY_PATH is set");
        assert_eq!(value, "/t/lihaaf/deps:/r/lib");
    }

    /// The supplied names are what each resolved `--extern` carries and
    /// the library's own crate name — never the entries' spellings: a
    /// package name (`realpkg` for the renamed `alias`), a dash spelling,
    /// or a version selector names nothing a fixture can import, so an
    /// E0463 for it is the fixture's own diagnostic.
    #[test]
    fn provided_crates_are_the_resolved_extern_names() {
        let mut suite = plumbing_suite(false);
        suite.extern_crates = vec!["consumer".into(), "consumer-macros".into()];
        suite.dev_deps = vec!["realpkg".into(), "serde_json@1".into()];
        let dependencies = FixtureDependencies {
            dependency_dir: Some(PathBuf::from("/p/target/lihaaf/deps")),
            externs: vec![
                crate::dylib::ResolvedExtern {
                    name: "consumer_macros".into(),
                    crate_name: "consumer_macros".into(),
                    path: PathBuf::from("/d/libconsumer_macros-1.so"),
                    selection: None,
                },
                crate::dylib::ResolvedExtern {
                    name: "alias".into(),
                    crate_name: "realpkg".into(),
                    path: PathBuf::from("/d/librealpkg-2.rlib"),
                    selection: None,
                },
                crate::dylib::ResolvedExtern {
                    name: "serde_json".into(),
                    crate_name: "serde_json".into(),
                    path: PathBuf::from("/d/libserde_json-3.rlib"),
                    selection: None,
                },
            ],
            ..FixtureDependencies::default()
        };
        let ctx = worker_ctx_with(&suite, dependencies, "consumer_lib");
        assert_eq!(
            ctx.provided_crates,
            provided(&[
                "alias",
                "consumer_lib",
                "consumer_macros",
                "realpkg",
                "serde_json"
            ])
        );
        assert!(
            !ctx.provided_crates.contains("consumer"),
            "the dylib is supplied under its library name only"
        );
    }

    /// A fixture importing the dylib crate by its package name, which
    /// fixtures do not receive when the library name differs, is flagged
    /// for the session's upgrade note — for each way rustc reports the
    /// missing crate, and only then.
    #[test]
    fn imports_of_the_dylib_by_its_package_name_are_flagged() {
        use crate::rustc_output::tests::{source_error, summary};
        let mut ctx = unit_test_ctx();
        ctx.dylib_package = "widget-tools".into();
        ctx.dylib_extern_name = "widget_core".into();
        let ctx = ctx;
        let flagged_with = |ctx: &WorkerContext, lines: &[String]| {
            let output = rustc_output::parse(lines.join("\n").as_bytes()).unwrap();
            library_name_import(&output, ctx)
        };
        let flagged = |lines: &[String]| flagged_with(&ctx, lines);
        for line in [
            source_error(Some("E0432"), "unresolved import `widget_tools`"),
            source_error(
                Some("E0433"),
                "failed to resolve: use of unresolved module or unlinked crate `widget_tools`",
            ),
            source_error(Some("E0463"), "can't find crate for `widget_tools`"),
        ] {
            assert_eq!(
                flagged(&[line.clone(), summary()]),
                Some(crate::verdict::LibraryNameImport {
                    package: "widget-tools".into(),
                    library: "widget_core".into(),
                }),
                "{line}"
            );
        }
        // Another crate, or another kind of error naming it, is not.
        assert_eq!(
            flagged(&[
                source_error(Some("E0432"), "unresolved import `serde`"),
                summary()
            ]),
            None
        );
        assert_eq!(
            flagged(&[
                source_error(Some("E0308"), "mismatched types: `widget_tools`"),
                summary()
            ]),
            None
        );
        // When the package and library names agree, there is nothing to say.
        let mut same = unit_test_ctx();
        same.dylib_package = "widget-tools".into();
        same.dylib_extern_name = "widget_tools".into();
        assert_eq!(
            flagged_with(
                &same,
                &[
                    source_error(Some("E0432"), "unresolved import `widget_tools`"),
                    summary()
                ]
            ),
            None
        );
    }

    /// A duplicate crate an entry's version selector supplied carries the
    /// selection; any other keeps none.
    #[test]
    fn duplicate_crates_carry_the_selection_of_the_entry_that_supplied_them() {
        let selection = crate::error::VersionSelection::new(
            "leaf@0.1".into(),
            "0.1.0".into(),
            vec!["0.2.0".into()],
            vec!["leaf@0.2".into()],
        );
        let externs = [crate::dylib::ResolvedExtern {
            name: "leaf".into(),
            crate_name: "leaf".into(),
            path: PathBuf::from("/d/libleaf-1.rlib"),
            selection: Some(selection.clone()),
        }];
        let mut cause = CrateLoadCause::DuplicateCrate {
            crate_name: "leaf".into(),
            selection: None,
        };
        attach_selection(&mut cause, &externs);
        assert_eq!(
            cause,
            CrateLoadCause::DuplicateCrate {
                crate_name: "leaf".into(),
                selection: Some(Box::new(selection)),
            }
        );
        let mut other = CrateLoadCause::DuplicateCrate {
            crate_name: "serde".into(),
            selection: None,
        };
        attach_selection(&mut other, &externs);
        assert_eq!(
            other,
            CrateLoadCause::DuplicateCrate {
                crate_name: "serde".into(),
                selection: None,
            }
        );
        let mut missing = CrateLoadCause::MissingCrate;
        attach_selection(&mut missing, &externs);
        assert_eq!(missing, CrateLoadCause::MissingCrate);
    }
}
