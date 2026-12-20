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
//! This module's [`dispatch_serial`] is the reference path; the
//! parallel [`dispatch_pool`] uses `std::thread` with a bounded
//! channel.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::config::Suite;
use crate::discovery::{Fixture, FixtureKind};
use crate::dylib::FixtureDependencies;
use crate::error::CrateLoadCause;
use crate::freshness::{self, FreshnessFailure, FreshnessSnapshot};
use crate::managed_fs::ManagedDir;
use crate::normalize::{self, NormalizationContext};
use crate::snapshot;
use crate::toolchain::Toolchain;
use crate::verdict::{CleanupFailure, FixtureResult, FixtureWarning, MalformedSource, Verdict};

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
    /// [`environment_failure`].
    pub provided_crates: BTreeSet<String>,
    /// Every crate name a fixture's rustc can load: [`Self::provided_crates`],
    /// every library in the fixture dependency directory (the entries'
    /// dependencies), and the standard library's crates. Two builds of one
    /// of these meeting in a fixture is an environment failure.
    pub graph_crates: BTreeSet<String>,
    /// The dylib's library name in rustc's spelling: the name its
    /// `--extern` carries and fixtures write.
    pub dylib_extern_name: String,
    /// The host triple `rustc -vV` reported at session start. Fixtures
    /// compile for it, and its sysroot library directory holds the
    /// `libstd` the prefer-dynamic dylib loads.
    pub host_triple: String,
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
    /// Snapshot of the four freshness invariants captured at session
    /// startup. Re-checked before every per-fixture dispatch via
    /// [`crate::freshness::check`]; on drift, [`dispatch_pool`] /
    /// [`dispatch_serial`] short-circuit and bubble back a
    /// [`FreshnessFailure`] for [`crate::session::run`] to convert
    /// into an `Outcome::FreshnessDrift` exit.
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
            .chain(SYSROOT_CRATES.iter().map(|name| name.to_string()))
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
            host_triple: toolchain.host.clone(),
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
            freshness_snapshot,
        }
    }
}

/// Result of a worker-pool dispatch.
///
/// Carries the per-fixture results PLUS an optional freshness failure
/// — if any fixture's per-dispatch freshness check fails, the pool stops
/// dispatching new work, drains the in-flight fixtures, and bubbles
/// the failure back to [`crate::session::run`] for conversion to a
/// session-level `Outcome::FreshnessDrift` exit.
#[derive(Debug)]
pub struct DispatchOutcome {
    /// Per-fixture results in deterministic (lexicographic) order.
    /// Will be a partial set if `freshness_failure` or
    /// `crate_load_failure` is Some.
    pub results: Vec<FixtureResult>,
    /// `Some` if a per-dispatch freshness invariant drifted; `None` on a
    /// clean run.
    pub freshness_failure: Option<FreshnessFailure>,
    /// `Some` if a fixture's rustc could not load a crate lihaaf supplies
    /// (the first one observed); `None` on a clean run. Like a freshness
    /// failure, it stops new dispatches: every later fixture would see the
    /// same broken environment.
    pub crate_load_failure: Option<CrateLoadFailure>,
    /// Every fixture whose run ended in such an environment failure — the
    /// first is [`Self::crate_load_failure`]'s; with parallel workers, a
    /// fixture already running can hit the same failure. They have no
    /// verdict, so they are not in [`Self::results`]; every other fixture
    /// a worker dispatched is.
    pub without_verdict: Vec<String>,
}

/// A fixture whose rustc run showed that the fixture environment lihaaf
/// built is unusable: a crate lihaaf supplies could not be loaded, two
/// builds of one crate met, or rustc failed before reporting any
/// diagnostic (see [`CrateLoadCause`]).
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
    /// rustc's raw stderr when it reported no diagnostic.
    pub diagnostics: String,
}

/// Permit pool for the dynamic-parallelism rule (spec §5.4).
///
/// The specification: "If RSS exceeds `per_fixture_memory_mb`, the worker is
/// terminated … The fixture is marked needs-retry; parallelism is
/// dynamically reduced (floor: 1); the fixture re-dispatches
/// serially. If the serial retry also OOMs … the verdict is
/// `MEMORY_EXHAUSTED` and the run continues at the reduced
/// parallelism."
///
/// The gate is a counted semaphore. Workers acquire a permit before
/// pulling a fixture; release after running it. On a harness-initiated
/// OOM kill, the worker calls [`Self::reduce`] which permanently
/// removes one permit from the pool (down to a floor of 1). After the
/// reduction, peer workers that try to acquire find no permit
/// available and block on the condvar; once enough workers have
/// finished their current task, the pool runs at the new (lower) cap.
///
/// Why a gate rather than killing extra worker threads: live worker
/// threads holding permits can be in the middle of a fixture, and
/// killing the OS thread mid-rustc would orphan a child process.
/// Letting them complete naturally and re-blocking on permit
/// acquisition is cheap and correct.
#[derive(Debug)]
struct ParallelismGate {
    inner: Mutex<GateInner>,
    cv: Condvar,
}

#[derive(Debug)]
struct GateInner {
    /// Permits currently available for acquisition. Starts at `cap`,
    /// decreases on `acquire`, increases on `release`, and decreases
    /// permanently on `reduce` (which also drops `cap`).
    available: usize,
    /// Current parallelism cap. Permanently reduced by `reduce` on
    /// OOM, never increased. Floor: 1.
    cap: usize,
    /// True once the producer (dispatch loop) closes the gate, so
    /// blocked workers wake up and exit.
    closed: bool,
}

/// Lock `mutex`, recovering the data when a thread panicked while holding
/// the lock. Every structure lihaaf shares between workers stays valid
/// across such a panic (each update is a single assignment or push), and
/// propagating the poison would turn one failure into a crash of every
/// worker — losing their verdicts.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A permit from [`ParallelismGate::acquire`]. Dropping it releases the
/// permit — also while a panic unwinds, so a failing worker can never
/// strand a permit its peers are waiting for (after an OOM reduction the
/// pool may run on a single permit).
struct Permit<'a> {
    gate: &'a ParallelismGate,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.gate.release();
    }
}

impl ParallelismGate {
    /// Create a gate with `n` initial permits. `n.max(1)` enforces the
    /// floor at construction time.
    fn new(n: usize) -> Self {
        let n = n.max(1);
        Self {
            inner: Mutex::new(GateInner {
                available: n,
                cap: n,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Acquire a permit, blocking if none is available. Returns `None` if
    /// the gate has been closed (the dispatch loop is shutting down). The
    /// permit is released when the returned guard drops.
    fn acquire(&self) -> Option<Permit<'_>> {
        let mut g = lock(&self.inner);
        loop {
            if g.closed {
                return None;
            }
            if g.available > 0 {
                g.available -= 1;
                return Some(Permit { gate: self });
            }
            g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Release a permit. Wakes one waiting acquirer. Called by
    /// [`Permit`]'s `Drop`.
    fn release(&self) {
        let mut g = lock(&self.inner);
        // Only credit the release if it doesn't push `available` past
        // `cap`. A `reduce` between this acquire/release pair burns the
        // permit; it is not restored.
        if g.available < g.cap {
            g.available += 1;
            self.cv.notify_one();
        }
    }

    /// Permanently reduce the cap by 1 (floor: 1). The specification: "first
    /// OOM, parallelism drops by 1 (floor: 1) for ALL subsequent
    /// dispatches."
    ///
    /// Returns the new cap after the reduction. Idempotent at the
    /// floor — calling `reduce` on a gate already at cap=1 is a no-op
    /// and returns 1.
    fn reduce(&self) -> usize {
        let mut g = lock(&self.inner);
        if g.cap > 1 {
            g.cap -= 1;
            // The permit count tracks `available` independently of
            // `cap`; if there's an unreleased permit at the moment of
            // reduction (i.e., a worker is still running its fixture),
            // `available` is left alone — `release` will refuse to
            // credit it back if it would exceed `cap`.
            if g.available > g.cap {
                g.available = g.cap;
            }
            self.cv.notify_all();
        }
        g.cap
    }

    /// Close the gate. Wakes all blocked acquirers; subsequent
    /// `acquire` calls return `None` immediately.
    fn close(&self) {
        let mut g = lock(&self.inner);
        g.closed = true;
        self.cv.notify_all();
    }

    /// Snapshot current cap, for tests + diagnostics.
    #[cfg(test)]
    fn current_cap(&self) -> usize {
        lock(&self.inner).cap
    }

    /// Snapshot available permits, for tests.
    #[cfg(test)]
    fn available(&self) -> usize {
        lock(&self.inner).available
    }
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

/// Runs one fixture: [`run_one`] in a session; tests inject their own.
trait FixtureRunner: Fn(&Job, &WorkerContext) -> RunOneOutcome + Send + Sync {}

impl<F: Fn(&Job, &WorkerContext) -> RunOneOutcome + Send + Sync> FixtureRunner for F {}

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
fn run_guarded(runner: &impl FixtureRunner, job: &Job, ctx: &WorkerContext) -> RunOneOutcome {
    let started = Instant::now();
    match std::panic::catch_unwind(AssertUnwindSafe(|| runner(job, ctx))) {
        Ok(outcome) => outcome,
        Err(payload) => RunOneOutcome {
            completion: RunCompletion::Finished(crashed(
                &job.fixture.relative_path,
                format!("lihaaf worker panicked: {}", panic_message(&*payload)),
                started.elapsed().as_millis() as u64,
            )),
            harness_oom_observed: false,
        },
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
    FixtureResult {
        relative_path: relative_path.to_string(),
        verdict: Verdict::WorkerCrashed { cause },
        cleanup_failure: None,
        wall_ms,
        warning: None,
    }
}

/// Give every dispatched fixture without a result — other than those in
/// `without_verdict`, whose runs ended in an environment failure and have
/// no verdict by design — a `WORKER_CRASHED` result, reported through
/// `progress`. Fixtures are identified by their dispatch position (see
/// [`Job`]), and `fixtures[position]` supplies the report name of a
/// recovered verdict.
///
/// [`run_guarded`] turns a panicking run into a verdict, so this only
/// fires if a worker thread itself died outside a run; `thread_panics`
/// holds the messages of any that did. Afterwards every dispatched
/// fixture has exactly one result or an environment failure, so in a
/// stopped dispatch a fixture with neither was never dispatched — never a
/// lost verdict.
fn record_lost_verdicts(
    fixtures: &[Fixture],
    dispatched: &[usize],
    results: &mut Vec<(usize, FixtureResult)>,
    without_verdict: &[usize],
    thread_panics: &[String],
    progress: &impl Fn(&FixtureResult),
) {
    let cause = match thread_panics.first() {
        Some(message) => format!(
            "lihaaf lost this fixture's verdict: the worker thread running it panicked \
             ({message})"
        ),
        None => "lihaaf lost this fixture's verdict: the worker running it stopped without \
                 reporting one"
            .to_string(),
    };
    for &position in dispatched {
        if without_verdict.contains(&position)
            || results.iter().any(|(reported, _)| *reported == position)
        {
            continue;
        }
        let result = crashed(&fixtures[position].relative_path, cause.clone(), 0);
        progress(&result);
        results.push((position, result));
    }
}

/// Run all fixtures serially. Returns one [`FixtureResult`] per
/// fixture in the input order, plus an optional freshness failure if
/// the per-dispatch freshness check tripped on any fixture (in which
/// case the iteration short-circuits and the result vector is
/// partial).
///
/// Used both for `-j 1` and as the fallback when parallelism reduces
/// to 1 mid-session. Serial mode is already at the parallelism floor;
/// OOM events still observe the retry path inside `run_one` but the
/// "reduce parallelism by 1" rule is a no-op at the floor. A run that
/// panics becomes that fixture's `WORKER_CRASHED` verdict, and the
/// remaining fixtures still run. `runner` runs one fixture ([`run_one`]
/// in a session).
fn dispatch_serial(
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    progress: impl Fn(&FixtureResult),
    runner: &impl FixtureRunner,
) -> DispatchOutcome {
    let mut results: Vec<FixtureResult> = Vec::with_capacity(fixtures.len());
    for (position, fx) in fixtures.iter().enumerate() {
        // Re-check the four freshness invariants before each dispatch.
        if let Err(failure) = freshness::check(&ctx.freshness_snapshot) {
            return DispatchOutcome {
                results,
                freshness_failure: Some(failure),
                crate_load_failure: None,
                without_verdict: Vec::new(),
            };
        }
        let job = Job {
            position,
            fixture: fx.clone(),
        };
        match run_guarded(runner, &job, ctx).completion {
            RunCompletion::Finished(result) => {
                progress(&result);
                results.push(result);
            }
            RunCompletion::CrateLoadFailed(failure) => {
                return DispatchOutcome {
                    results,
                    freshness_failure: None,
                    without_verdict: vec![failure.fixture.clone()],
                    crate_load_failure: Some(failure),
                };
            }
        }
    }
    DispatchOutcome {
        results,
        freshness_failure: None,
        crate_load_failure: None,
        without_verdict: Vec::new(),
    }
}

/// Run all fixtures in a worker pool of up to `parallelism` threads.
/// Verdicts emit in completion order via `progress`; the returned vec
/// is in `fixtures` order (discovery sorts it lexicographically by
/// `relative_path`) for the deterministic final report.
///
/// Each worker thread re-checks the four freshness invariants
/// (existence / mtime / SHA-256 / rustc release) before pulling its
/// next fixture from the queue. On the first detected failure, the
/// failure is recorded into a shared `Mutex<Option<FreshnessFailure>>`
/// and the queue is drained — every worker observes the failure on
/// its next loop iteration and exits without dispatching new work.
/// In-flight rustc invocations are NOT cancelled (their results are
/// reported normally); the contract is "no NEW dispatches once the
/// drift is detected."
///
/// A [`CrateLoadFailure`] stops dispatch the same way: the first one
/// observed is recorded, the queue is drained, and in-flight fixtures
/// finish normally.
///
/// A run that panics becomes that fixture's `WORKER_CRASHED` verdict
/// (see [`run_guarded`]); the worker's permit is released on every path,
/// and every fixture a worker took from the queue ends with exactly one
/// result (see [`record_lost_verdicts`]), whether or not dispatch stopped
/// early.
///
/// Dynamic-parallelism reduction (spec §5.4): the pool is governed by an
/// internal permit gate. On every harness-attributed OOM kill (the
/// worker observes a harness-initiated kill on the initial attempt —
/// NOT external OS OOMkills, which surface as `WORKER_CRASHED` per
/// the OOM-attribution heuristic), the gate's cap drops by 1
/// permanently (floor: 1). Subsequent dispatches across all workers
/// run at the reduced cap. The reduction is on the FIRST OOM, not
/// the double-OOM `MEMORY_EXHAUSTED` case — this matches
/// "parallelism is dynamically reduced (floor: 1); the fixture
/// re-dispatches serially."
pub fn dispatch_pool(
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    parallelism: usize,
    progress: impl Fn(&FixtureResult) + Send + Sync + 'static,
) -> DispatchOutcome {
    dispatch_pool_with(fixtures, ctx, parallelism, progress, run_one)
}

/// [`dispatch_pool`] with an injectable fixture runner.
fn dispatch_pool_with(
    fixtures: &[Fixture],
    ctx: &WorkerContext,
    parallelism: usize,
    progress: impl Fn(&FixtureResult) + Send + Sync + 'static,
    runner: impl FixtureRunner + 'static,
) -> DispatchOutcome {
    if parallelism <= 1 {
        return dispatch_serial(fixtures, ctx, |r| progress(r), &runner);
    }
    let (tx, rx) = mpsc::channel::<(usize, FixtureResult)>();
    let queue: Arc<Mutex<std::collections::VecDeque<Job>>> = Arc::new(Mutex::new(
        fixtures
            .iter()
            .enumerate()
            .map(|(position, fixture)| Job {
                position,
                fixture: fixture.clone(),
            })
            .collect(),
    ));
    // The position of every fixture a worker took from the queue, so a
    // verdict that never arrives is noticed instead of silently missing,
    // and of every fixture whose run ended in an environment failure (no
    // verdict by design).
    let dispatched: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let without_verdict: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let freshness_failure: Arc<Mutex<Option<FreshnessFailure>>> = Arc::new(Mutex::new(None));
    let crate_load_failure: Arc<Mutex<Option<CrateLoadFailure>>> = Arc::new(Mutex::new(None));
    let gate = Arc::new(ParallelismGate::new(parallelism));
    let ctx = Arc::new(ctx.clone());
    let runner = Arc::new(runner);
    let mut handles = Vec::with_capacity(parallelism);
    for _ in 0..parallelism {
        let q = Arc::clone(&queue);
        let d = Arc::clone(&dispatched);
        let nv = Arc::clone(&without_verdict);
        let c = Arc::clone(&ctx);
        let t = tx.clone();
        let ff = Arc::clone(&freshness_failure);
        let clf = Arc::clone(&crate_load_failure);
        let g = Arc::clone(&gate);
        let r = Arc::clone(&runner);
        let h = thread::spawn(move || {
            loop {
                // Permit acquisition is the dynamic parallelism gate.
                // If the cap shrank below the number of running
                // workers, this acquire blocks until peers finish
                // their current task; if the gate closes (the
                // dispatch loop is shutting down), exit cleanly. The
                // permit is released when `_permit` drops, at the end
                // of the iteration or while a panic unwinds.
                let Some(_permit) = g.acquire() else {
                    break;
                };
                // Re-check before pulling. If a peer worker
                // already recorded a failure, exit promptly without
                // pulling more work.
                if lock(&ff).is_some() || lock(&clf).is_some() {
                    break;
                }
                if let Err(failure) = freshness::check(&c.freshness_snapshot) {
                    let mut slot = lock(&ff);
                    if slot.is_none() {
                        *slot = Some(failure);
                    }
                    // Drain the queue so other workers don't pull
                    // anything new after observing the failure.
                    lock(&q).clear();
                    break;
                }
                let Some(job) = lock(&q).pop_front() else {
                    break;
                };
                lock(&d).push(job.position);
                let outcome = run_guarded(&*r, &job, &c);
                // Every harness-attributed OOM
                // event reduces the cap by 1, on every
                // subsequent dispatch across all workers.
                if outcome.harness_oom_observed {
                    g.reduce();
                }
                match outcome.completion {
                    RunCompletion::Finished(result) => {
                        // The receiver outlives every worker; a failed
                        // send is caught by `record_lost_verdicts`.
                        if t.send((job.position, result)).is_err() {
                            break;
                        }
                    }
                    RunCompletion::CrateLoadFailed(failure) => {
                        lock(&nv).push(job.position);
                        let mut slot = lock(&clf);
                        if slot.is_none() {
                            *slot = Some(failure);
                        }
                        drop(slot);
                        // Same drain as a freshness failure: no
                        // fixture dispatched after this point
                        // could run in a working environment.
                        lock(&q).clear();
                        break;
                    }
                }
            }
        });
        handles.push(h);
    }
    drop(tx);

    let mut results: Vec<(usize, FixtureResult)> = Vec::with_capacity(fixtures.len());
    for (position, result) in rx {
        progress(&result);
        results.push((position, result));
    }
    // Wake any worker still blocked on permit acquisition (e.g., a
    // worker that observed `g.cap` shrink below the number of live
    // threads and was waiting for a permit that will never come).
    gate.close();
    let thread_panics: Vec<String> = handles
        .into_iter()
        .filter_map(|h| h.join().err())
        .map(|payload| panic_message(&*payload))
        .collect();
    let freshness_failure = lock(&freshness_failure).take();
    let crate_load_failure = lock(&crate_load_failure).take();
    let mut without_verdict = std::mem::take(&mut *lock(&without_verdict));
    without_verdict.sort_unstable();
    record_lost_verdicts(
        fixtures,
        &lock(&dispatched),
        &mut results,
        &without_verdict,
        &thread_panics,
        &progress,
    );
    // Dispatch order is the fixtures' order: lexicographic by path.
    results.sort_by_key(|(position, _)| *position);
    DispatchOutcome {
        results: results.into_iter().map(|(_, result)| result).collect(),
        freshness_failure,
        crate_load_failure,
        without_verdict: without_verdict
            .into_iter()
            .map(|position| fixtures[position].relative_path.clone())
            .collect(),
    }
}

/// Per-fixture run outcome — what the run produced plus an internal
/// `harness_oom_observed` flag the dispatch loop consumes to drive the
/// policy dynamic-parallelism reduction.
struct RunOneOutcome {
    completion: RunCompletion,
    /// True iff the harness initiated an OOM kill on this fixture (on
    /// either the initial attempt or the serial retry). The specification
    /// requires parallelism to drop by 1 (floor: 1) on EVERY OOM-
    /// attributed kill, not just on `MEMORY_EXHAUSTED` (the "double
    /// OOM" case). External kills (OS OOMkiller, signal from outside,
    /// etc.) do NOT set this flag — they surface as `WORKER_CRASHED`
    /// per the OOM-attribution heuristic (spec §5.4).
    harness_oom_observed: bool,
}

/// What one fixture run produced.
enum RunCompletion {
    /// A verdict — the normal case.
    Finished(FixtureResult),
    /// rustc could not load a crate lihaaf supplies; there is no verdict
    /// to report, and the dispatch loop stops.
    CrateLoadFailed(CrateLoadFailure),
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
}

impl Classification {
    fn plain(verdict: Verdict) -> Self {
        Self {
            verdict,
            warning: None,
            blessable: None,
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
/// unconditional unless `keep_output` is set.
///
/// The fixture's work directory, [`work_dir_name`] in the suite's work
/// root, is created exclusively, and each rustc run compiles into a new
/// attempt directory inside it (`attempt-1`, and `attempt-2` for the retry
/// after an OOM kill) as [`FIXTURE_OUTPUT`]. Nothing is reused from an
/// earlier run, and cleanup removes the work directory without following
/// any link inside it.
fn run_one(job: &Job, ctx: &WorkerContext) -> RunOneOutcome {
    let fx = &job.fixture;
    let started = Instant::now();
    let work_name = work_dir_name(job.position, fx);
    let crash = |cause: String, harness_oom_observed: bool| RunOneOutcome {
        completion: RunCompletion::Finished(crashed(
            &fx.relative_path,
            cause,
            started.elapsed().as_millis() as u64,
        )),
        harness_oom_observed,
    };
    let work_dir = match ctx.work_root.create_dir_new(&work_name) {
        Ok(dir) => dir,
        Err(e) => {
            return crash(
                format!(
                    "could not create the work directory {}: {e}",
                    ctx.work_root.path().join(&work_name).display()
                ),
                false,
            );
        }
    };
    let attempt_dir = |attempt: u8| {
        let name = OsString::from(format!("attempt-{attempt}"));
        work_dir
            .create_dir_new(&name)
            .map(|dir| dir.path().to_path_buf())
            .map_err(|e| {
                format!(
                    "could not create the attempt directory {}: {e}",
                    work_dir.path().join(&name).display()
                )
            })
    };
    let first = match attempt_dir(1) {
        Ok(path) => path,
        Err(cause) => return crash(cause, false),
    };

    let outcome = spawn_and_monitor(fx, ctx, &first, false);
    let (final_kind, harness_oom_observed) = match outcome.kind {
        MonitorKind::HarnessKilledMemory => {
            // First OOM. The OOM observation is reported
            // regardless of how the retry ends, so the dispatch loop
            // reduces parallelism whether the retry succeeds, fails, or
            // double-OOMs. The reduction is on the first OOM, not the
            // double-OOM case.
            //
            // Retry serially once before declaring MEMORY_EXHAUSTED, in an
            // attempt directory of its own: nothing the killed attempt left
            // behind reaches the retry.
            match attempt_dir(2) {
                Ok(retry) => (spawn_and_monitor(fx, ctx, &retry, true).kind, true),
                Err(cause) => (MonitorKind::ExternalKill { cause }, true),
            }
        }
        kind => (kind, false),
    };
    let work_path = work_dir.path().to_path_buf();
    drop(work_dir);
    let wall_ms = started.elapsed().as_millis() as u64;

    let (verdict, warning) = match classify_monitor(fx, ctx, final_kind) {
        Classified::Verdict(classification) => bless_if_requested(fx, ctx, classification),
        Classified::CrateLoadFailed(failure) => {
            // No verdict, no bless, no per-fixture cleanup record: the
            // session ends with CRATE_LOAD_FAILED, and the session-temp
            // directory holding this workdir is removed as the session
            // unwinds, as on every other session-level failure.
            return RunOneOutcome {
                completion: RunCompletion::CrateLoadFailed(CrateLoadFailure {
                    fixture: fx.relative_path.clone(),
                    cause: failure.cause,
                    diagnostics: failure.diagnostics,
                }),
                harness_oom_observed,
            };
        }
    };

    // Cleanup, with the cleanup-failure policy (spec §5.3).
    let cleanup_failure = if ctx.keep_output {
        None
    } else {
        match ctx.work_root.remove(&work_name) {
            Ok(()) => None,
            Err(e) => Some(CleanupFailure {
                path: work_path,
                message: e.to_string(),
            }),
        }
    };

    RunOneOutcome {
        completion: RunCompletion::Finished(FixtureResult {
            relative_path: fx.relative_path.clone(),
            verdict,
            cleanup_failure,
            wall_ms,
            warning,
        }),
        harness_oom_observed,
    }
}

/// Map a finished rustc spawn to a [`Classified`] result.
///
/// The environment check runs before [`classify_exit`] — and therefore
/// before any snapshot comparison — so an environment failure can never
/// be reported as `OK` because a snapshot happens to contain the same
/// broken output, nor reach the bless path. `HarnessKilledMemory` here is
/// the retry's second OOM (the first is handled by [`run_one`]).
fn classify_monitor(fx: &Fixture, ctx: &WorkerContext, kind: MonitorKind) -> Classified {
    match kind {
        MonitorKind::Exited { ok, stderr } => {
            if !ok
                && let Ok(text) = std::str::from_utf8(&stderr)
                && let Some(mut failure) =
                    environment_failure(text, &ctx.provided_crates, &ctx.graph_crates)
            {
                attach_selection(&mut failure.cause, &ctx.dependencies.externs);
                return Classified::CrateLoadFailed(failure);
            }
            Classified::Verdict(classify_exit(fx, ctx, ok, &stderr))
        }
        MonitorKind::HarnessKilledMemory => {
            Classified::Verdict(Classification::plain(Verdict::MemoryExhausted))
        }
        MonitorKind::Timeout => Classified::Verdict(Classification::plain(Verdict::Timeout)),
        MonitorKind::ExternalKill { cause } => {
            Classified::Verdict(Classification::plain(Verdict::WorkerCrashed { cause }))
        }
    }
}

/// Bless path: with `--bless`, a `SnapshotDiff` or `SnapshotMissing`
/// verdict writes the classified run's normalized stderr to the snapshot
/// and becomes `Blessed`. rustc is not run again: a second run could see
/// a different environment and would record output nobody classified.
/// The bless transition does not affect any LARGE_SNAPSHOT warning that
/// may already be attached — the warning is about the input shape, not
/// the verdict.
///
/// A snapshot that cannot be written leaves the verdict unchanged, so the
/// run still reports the difference instead of claiming it was blessed.
fn bless_if_requested(
    fx: &Fixture,
    ctx: &WorkerContext,
    classification: Classification,
) -> (Verdict, Option<FixtureWarning>) {
    let Classification {
        verdict,
        warning,
        blessable,
    } = classification;
    if !ctx.bless {
        return (verdict, warning);
    }
    let Some((actual, seen)) = blessable else {
        return (verdict, warning);
    };
    match (&verdict, snapshot::bless(fx, &actual, &seen)) {
        (Verdict::SnapshotDiff { .. }, Ok(snapshot_path)) => {
            (Verdict::Blessed { snapshot_path }, warning)
        }
        // SnapshotMissing carries no LARGE_SNAPSHOT signal, so any
        // incidental warning is dropped with the transition.
        (Verdict::SnapshotMissing { .. }, Ok(snapshot_path)) => {
            (Verdict::Blessed { snapshot_path }, None)
        }
        _ => (verdict, warning),
    }
}

/// rustc crate-locator errors other than E0463, with the cause each one
/// indicates. Each describes a search environment rustc cannot load from
/// — a stale, foreign, duplicated, or corrupt library — and fixture code
/// cannot provoke one: lihaaf adds no search path that a fixture's own
/// `extern crate` could reach (the `-L dependency=` paths are only
/// searched for dependencies of loaded crates).
const CRATE_LOADER_ERROR_CODES: &[(&str, CrateLoadCause)] = &[
    // found a possibly newer version of a dependency's dependency
    ("E0460", CrateLoadCause::CompilerMismatch),
    // found a crate compiled for a different target
    ("E0461", CrateLoadCause::TargetMismatch),
    // found a staticlib where an rlib or dylib was required
    ("E0462", CrateLoadCause::InvalidLibrary),
    // multiple candidates for one crate
    ("E0464", CrateLoadCause::InvalidLibrary),
    // found a crate compiled by an incompatible rustc
    ("E0514", CrateLoadCause::CompilerMismatch),
    // the fixture crate is indistinguishable from a dependency
    ("E0519", CrateLoadCause::InvalidLibrary),
    // two crates share a name and `-C metadata`
    ("E0523", CrateLoadCause::InvalidLibrary),
    // found invalid metadata files for a crate
    ("E0786", CrateLoadCause::InvalidLibrary),
];

/// Crates every fixture loads from the toolchain's sysroot. An E0463 for
/// one of them means the toolchain installation is incomplete.
const SYSROOT_CRATES: &[&str] = &["alloc", "core", "proc_macro", "std", "test"];

/// How rustc's note starts when two builds of one crate meet in a type or
/// trait error ("there are multiple different versions of crate `x` in the
/// dependency graph", in every supported release). The crate name follows
/// it.
const DUPLICATE_CRATE_PHRASE: &str = "there are multiple different versions of crate `";

/// The parts of one rustc `--error-format=json` diagnostic the
/// environment check reads.
#[derive(Debug, Deserialize)]
struct RustcDiagnostic {
    #[serde(default)]
    message: String,
    #[serde(default)]
    code: Option<RustcDiagnosticCode>,
    #[serde(default)]
    level: String,
    #[serde(default)]
    rendered: Option<String>,
    #[serde(default)]
    children: Vec<RustcDiagnostic>,
}

#[derive(Debug, Deserialize)]
struct RustcDiagnosticCode {
    code: String,
}

/// Decide whether a failed rustc run (`json_stderr` is its whole stderr)
/// shows an unusable fixture environment rather than ordinary fixture
/// diagnostics. Returns the cause of the first offending diagnostic and
/// the rendered text of every offending diagnostic, or `None`.
///
/// `provided` holds the crate names (rustc spelling) lihaaf passes to
/// every fixture: the dylib crate plus the `extern_crates` and
/// `dev_deps` externs. lihaaf supplies every crate a fixture can see, so
/// these are environment failures:
///
/// - E0463 ("can't find crate") naming a provided or standard-library
///   crate, or naming two crates. rustc reports a missing dependency of a
///   supplied crate either in the two-name form ("can't find crate for
///   `x` which `y` depends on") or — when the supplied crate is reached
///   through a `use` import — as E0463 naming the supplied crate itself
///   (both forms observed on rustc 1.96 and 1.100);
/// - any of [`CRATE_LOADER_ERROR_CODES`];
/// - rustc's code-less `extern location for <crate> ...` error, meaning an
///   `--extern` path lihaaf passed is missing or not a file;
/// - any error whose notes say that two different builds of one crate met
///   ([`DUPLICATE_CRATE_PHRASE`]): the fixture received one build while a
///   crate it uses was compiled against another, whatever the error code
///   (E0308 and E0277 both carry the note);
/// - no error-level diagnostic at all: rustc exited with an error status
///   before compiling anything (for example when it could not read an
///   argument), so its plain-text stderr describes the invocation, not
///   the fixture.
///
/// An E0463 naming only a crate lihaaf does not supply stays an ordinary
/// diagnostic: it is what a fixture's own `extern crate missing;`
/// produces, and a compile_fail fixture may assert exactly that.
fn environment_failure(
    json_stderr: &str,
    provided: &BTreeSet<String>,
    graph: &BTreeSet<String>,
) -> Option<EnvironmentFailure> {
    let mut first_cause = None;
    let mut rendered = String::new();
    let mut saw_error = false;
    for line in json_stderr.lines() {
        if !line.starts_with('{') {
            continue;
        }
        let Ok(diagnostic) = serde_json::from_str::<RustcDiagnostic>(line) else {
            continue;
        };
        // `error`, and `error: internal compiler error`.
        if !diagnostic.level.starts_with("error") {
            continue;
        }
        saw_error = true;
        let Some(cause) = diagnostic_environment_cause(&diagnostic, provided, graph) else {
            continue;
        };
        first_cause.get_or_insert(cause);
        match &diagnostic.rendered {
            Some(text) => rendered.push_str(text),
            None => rendered.push_str(&diagnostic.message),
        }
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    if let Some(cause) = first_cause {
        return Some(EnvironmentFailure {
            cause,
            diagnostics: rendered,
        });
    }
    (!saw_error).then(|| EnvironmentFailure {
        cause: CrateLoadCause::NoDiagnostic,
        diagnostics: json_stderr.to_string(),
    })
}

/// The per-diagnostic rule behind [`environment_failure`].
fn diagnostic_environment_cause(
    diagnostic: &RustcDiagnostic,
    provided: &BTreeSet<String>,
    graph: &BTreeSet<String>,
) -> Option<CrateLoadCause> {
    match diagnostic.code.as_ref().map(|code| code.code.as_str()) {
        Some("E0463") => {
            let named: Vec<&str> = backticked(&diagnostic.message).collect();
            if named.iter().any(|name| SYSROOT_CRATES.contains(name)) {
                return Some(CrateLoadCause::MissingStandardLibrary);
            }
            if named.len() > 1 || named.iter().any(|name| provided.contains(*name)) {
                return Some(CrateLoadCause::MissingCrate);
            }
        }
        Some(code) => {
            if let Some((_, cause)) = CRATE_LOADER_ERROR_CODES
                .iter()
                .find(|(listed, _)| *listed == code)
            {
                return Some(cause.clone());
            }
        }
        None => {
            if diagnostic.message.starts_with("extern location for ") {
                return Some(CrateLoadCause::MissingCrate);
            }
        }
    }
    duplicate_crate_note(&diagnostic.children, graph).map(|crate_name| {
        CrateLoadCause::DuplicateCrate {
            crate_name,
            selection: None,
        }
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

/// The crate named by the first note among `children` (searched
/// depth-first) that is rustc's duplicate-crate note — its message starts
/// with [`DUPLICATE_CRATE_PHRASE`] — and names a crate of `graph`, the
/// crates lihaaf supplies. A diagnostic that merely contains the phrase (a
/// fixture's own `compile_error!`, say) or names a crate lihaaf does not
/// supply stays the fixture's own.
fn duplicate_crate_note(children: &[RustcDiagnostic], graph: &BTreeSet<String>) -> Option<String> {
    children.iter().find_map(|child| {
        child
            .message
            .strip_prefix(DUPLICATE_CRATE_PHRASE)
            .and_then(|rest| rest.split_once('`'))
            .map(|(name, _)| name)
            .filter(|name| graph.contains(*name))
            .map(str::to_string)
            .or_else(|| duplicate_crate_note(&child.children, graph))
    })
}

/// The backtick-quoted spans of a rustc message, in order.
fn backticked(message: &str) -> impl Iterator<Item = &str> {
    message.split('`').skip(1).step_by(2)
}

/// Classify a worker's exit into a verdict plus an optional warning and,
/// for a compile_fail fixture whose snapshot differs or is missing, the
/// normalized output `--bless` would record.
///
/// The warning (currently only `LARGE_SNAPSHOT`) rides alongside the
/// verdict — it does not change the exit-code aggregation. See
/// the diff complexity ceiling (spec §7.2) for the soft / hard thresholds.
///
/// UTF-8 validation is performed here, exactly once, on the raw
/// rustc-emitted bytes. The specification ("Non-UTF-8 / binary-content
/// handling"): any byte sequence that fails UTF-8 validation surfaces
/// as `MALFORMED_DIAGNOSTIC` with the precise byte offset of the first
/// invalid byte (returned by [`std::str::Utf8Error::valid_up_to`]).
/// `from_utf8_lossy` is deliberately NOT used as a fallback — the
/// malformed signal IS the verdict, and nothing malformed is blessable.
fn classify_exit(
    fx: &Fixture,
    ctx: &WorkerContext,
    ok: bool,
    stderr_bytes: &[u8],
) -> Classification {
    // A non-UTF-8 byte in rustc's diagnostic stream IS the
    // verdict. Silently substituting replacement characters and
    // continuing is refused — that would erase the signal adopters
    // need to debug whatever produced the bad bytes.
    let stderr = match std::str::from_utf8(stderr_bytes) {
        Ok(s) => s,
        Err(e) => {
            return Classification::plain(Verdict::MalformedDiagnostic {
                byte_offset: e.valid_up_to(),
                source: MalformedSource::RustcRendered,
            });
        }
    };
    let normalized = normalize_stderr(stderr, fx, ctx);
    match (fx.kind, ok) {
        (FixtureKind::CompilePass, true) => Classification::plain(Verdict::Ok),
        (FixtureKind::CompilePass, false) => {
            Classification::plain(Verdict::ExpectedPassButFailed { stderr: normalized })
        }
        (FixtureKind::CompileFail, true) => Classification::plain(Verdict::ExpectedFailButPassed),
        (FixtureKind::CompileFail, false) => {
            // Diff against snapshot.
            match snapshot::try_read(fx) {
                Ok(snapshot::ReadOutcome::Found {
                    normalized: expected,
                    seen,
                }) => {
                    // Snapshot lines pre-normalized to LF on read; post-split
                    // lines are counted on the actual side too so both
                    // numbers match what the diff algorithm sees.
                    let expected_lines = expected.lines().count();
                    let actual_lines = normalized.lines().count();
                    let result = crate::diff::unified_diff(&expected, &normalized);
                    // Capture LARGE_SNAPSHOT before consuming the
                    // result via diff_to_verdict — the `warn` flag is
                    // the only place this condition surfaces.
                    let warning = match &result {
                        crate::diff::DiffResult::Diff { warn: true, .. } => {
                            Some(FixtureWarning::LargeSnapshot {
                                expected_lines,
                                actual_lines,
                            })
                        }
                        _ => None,
                    };
                    let verdict = match crate::diff::diff_to_verdict(result) {
                        Some(v) => v,
                        None => Verdict::Ok,
                    };
                    let blessable = matches!(verdict, Verdict::SnapshotDiff { .. })
                        .then_some((normalized, seen));
                    Classification {
                        verdict,
                        warning,
                        blessable,
                    }
                }
                Ok(snapshot::ReadOutcome::Missing) => Classification {
                    verdict: Verdict::SnapshotMissing {
                        actual: normalized.clone(),
                    },
                    warning: None,
                    blessable: Some((normalized, snapshot::Seen::Missing)),
                },
                Ok(snapshot::ReadOutcome::Malformed { byte_offset, .. }) => {
                    Classification::plain(Verdict::MalformedDiagnostic {
                        byte_offset,
                        source: MalformedSource::Snapshot,
                    })
                }
                Err(_) => Classification::plain(Verdict::MalformedDiagnostic {
                    byte_offset: 0,
                    source: MalformedSource::Snapshot,
                }),
            }
        }
    }
}

/// Render the rustc `--error-format=json` JSON stream as plain text by
/// concatenating each diagnostic's `rendered` field, then run the
/// stderr normalizer.
fn normalize_stderr(json_stderr: &str, fx: &Fixture, ctx: &WorkerContext) -> String {
    let rendered = render_json_diagnostics(json_stderr);
    let fixture_dir = fx.path.parent().unwrap_or(Path::new("."));
    normalize::normalize(&rendered, &ctx.norm_ctx, fixture_dir)
}

/// Pull the `rendered` field out of every JSON diagnostic on stderr,
/// concatenating in input order. Lines that aren't valid JSON pass
/// through verbatim (rustc occasionally interleaves plain text).
fn render_json_diagnostics(stderr: &str) -> String {
    let mut out = String::with_capacity(stderr.len());
    for line in stderr.lines() {
        if !line.starts_with('{') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some(rendered) = extract_rendered(line) {
            out.push_str(&rendered);
            // rustc's `rendered` typically ends in '\n' already; one
            // is added only if missing.
            if !rendered.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

/// Extract the value of the OUTERMOST `"rendered"` string field from a
/// JSON line. Returns `None` if the field is absent, `null`, or
/// non-string, or if the line is not valid JSON.
///
/// rustc emits each diagnostic as one JSON object. That object's
/// `message` contains a `children` array (help/note sub-diagnostics,
/// each carrying its own `rendered` field that is typically `null`)
/// AND a top-level `rendered` string. Both the rustc-direct shape
/// (`{"$message_type":"diagnostic","rendered":"…",…}`) and the
/// cargo-wrapped shape
/// (`{"reason":"compiler-message","message":{"rendered":"…",…}}`)
/// are accepted; the rustc direct form is what `cargo-lihaaf` itself
/// produces (see `spawn_and_monitor`) but adopters may pipe in either.
///
/// Implementation uses `serde_json` (already a hard dep via
/// `manifest.json`) rather than a hand-rolled substring scan — the
/// previous scan found the first `"rendered"` token textually and so
/// latched onto a `null` from `children[0]` whenever children were
/// serialized before the parent's own `rendered`, silently dropping
/// the parent diagnostic.
///
/// Spec §6.1's no-regex rule is preserved: `serde_json` is not a
/// regex engine.
fn extract_rendered(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    // Cargo `--message-format=json` wrap: the diagnostic object is
    // nested under `message`, and `message.rendered` is the parent
    // rendered text. Note that this branch never matches the bare
    // rustc shape because in that shape `message` is a string
    // ("error[E…]: …"), not an object — `Value::get` on a string
    // returns `None`.
    if let Some(s) = v
        .get("message")
        .and_then(|m| m.get("rendered"))
        .and_then(serde_json::Value::as_str)
    {
        return Some(s.to_owned());
    }
    // Bare rustc `--error-format=json` form (and the "single object
    // with `rendered` at the top level" shape that existing tests cover).
    v.get("rendered")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Outcome of a single rustc spawn + monitor pass.
struct MonitorOutcome {
    kind: MonitorKind,
}

enum MonitorKind {
    /// rustc finished. `stderr` is the raw bytes — UTF-8 validation is
    /// the caller's responsibility. Any
    /// non-UTF-8 sequence in the diagnostic stream surfaces as a
    /// `MALFORMED_DIAGNOSTIC` verdict with the precise byte offset of
    /// the first invalid byte; lossy decoding here would erase that
    /// signal.
    Exited {
        ok: bool,
        stderr: Vec<u8>,
    },
    HarnessKilledMemory,
    Timeout,
    ExternalKill {
        cause: String,
    },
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
///   `rustlib/<host>/lib` (for `libstd-<hash>.so`).
///   Pre-existing `LD_LIBRARY_PATH` entries are preserved at the back so
///   the parent process's env is not lost.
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
    // LD_LIBRARY_PATH so the dylib's `-C prefer-dynamic` link can find
    // libstd.so. The sysroot lib dir contains
    // `rustlib/<host>/lib/libstd-<hash>.so`, for the host triple rustc
    // itself reported.
    let host_lib = ctx
        .sysroot_lib_dir
        .join("rustlib")
        .join(&ctx.host_triple)
        .join("lib");
    let mut ld_paths = std::env::var_os("LD_LIBRARY_PATH")
        .map(|s| std::env::split_paths(&s).collect::<Vec<_>>())
        .unwrap_or_default();
    ld_paths.insert(0, host_lib);
    // The fixture dependency directory holds the managed dylib and every
    // Rust dylib it or a proc macro loads.
    let dependency_dir = ctx
        .dependencies
        .dependency_dir
        .clone()
        .or_else(|| ctx.managed_dylib.parent().map(Path::to_path_buf));
    // Native libraries build scripts produced inside the build: the
    // linker reads the managed dylib's dependencies on them, and rustc
    // loads proc macros that need them. After the dependency directory.
    for (index, dir) in ctx.dependencies.native_library_dirs.iter().enumerate() {
        ld_paths.insert(index, dir.clone());
    }
    if let Some(dir) = dependency_dir {
        ld_paths.insert(0, dir);
    }
    if let Ok(joined) = std::env::join_paths(ld_paths) {
        cmd.env("LD_LIBRARY_PATH", joined);
    }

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

/// The rustc invocation for `fx`, compiling into `attempt_dir` (see
/// [`run_one`]). Every flag and its value are one argument (see
/// [`attached`]), and every path reaches rustc as the operating system
/// spells it, never through a lossy display.
fn fixture_command(fx: &Fixture, ctx: &WorkerContext, attempt_dir: &Path) -> Command {
    let mut cmd = Command::new(&ctx.rustc);
    cmd.arg(attached("--edition=", &ctx.edition))
        .arg("--crate-type=bin")
        .arg("--error-format=json")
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

    // The source last. Discovery gives an absolute path; a relative one is
    // spelled `./<path>`, so the only argument without a flag cannot start
    // with `@` either.
    if fx.path.is_absolute() {
        cmd.arg(&fx.path);
    } else {
        cmd.arg(Path::new(".").join(&fx.path));
    }

    cmd.stderr(Stdio::piped());
    cmd.stdout(Stdio::null());

    apply_rustc_env(&mut cmd, ctx);
    cmd
}

fn spawn_and_monitor(
    fx: &Fixture,
    ctx: &WorkerContext,
    attempt_dir: &Path,
    _is_retry: bool,
) -> MonitorOutcome {
    let mut cmd = fixture_command(fx, ctx, attempt_dir);
    if ctx.verbose {
        eprintln!("lihaaf: rustc invocation:\n  {cmd:?}");
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return MonitorOutcome {
                kind: MonitorKind::ExternalKill {
                    cause: format!(
                        "could not spawn rustc ({}): {e}",
                        Path::new(&ctx.rustc).display()
                    ),
                },
            };
        }
    };
    let pid = child.id();
    let stderr_handle = child.stderr.take();

    // Spawn a stderr reader on its own thread so a slow draining child
    // doesn't deadlock the monitor.
    let stderr_join: thread::JoinHandle<Vec<u8>> = thread::spawn(move || {
        if let Some(mut h) = stderr_handle {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut h, &mut buf);
            buf
        } else {
            Vec::new()
        }
    });

    let timeout = Duration::from_secs(ctx.timeout_secs as u64);
    let ceiling_kib = (ctx.memory_mb_ceiling as u64) * 1024;
    let start = Instant::now();
    let mut harness_killed_memory = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stderr = stderr_join.join().unwrap_or_default();
                if harness_killed_memory {
                    return MonitorOutcome {
                        kind: MonitorKind::HarnessKilledMemory,
                    };
                }
                if status.success() {
                    return MonitorOutcome {
                        kind: MonitorKind::Exited { ok: true, stderr },
                    };
                }
                // rustc returns 1 for compilation errors, 101 for ICEs.
                // Everything except a signal-kill is treated as a normal
                // exit; a signal-kill (when not harness-initiated) is
                // crash territory (spec §5.5).
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let signal: Option<i32> = None;
                match (status.code(), signal) {
                    (Some(1), _) => {
                        return MonitorOutcome {
                            kind: MonitorKind::Exited { ok: false, stderr },
                        };
                    }
                    (Some(0), _) => {
                        return MonitorOutcome {
                            kind: MonitorKind::Exited { ok: true, stderr },
                        };
                    }
                    (Some(code), _) => {
                        return MonitorOutcome {
                            kind: MonitorKind::ExternalKill {
                                cause: format!("exit code: {code}"),
                            },
                        };
                    }
                    (None, Some(sig)) => {
                        return MonitorOutcome {
                            kind: MonitorKind::ExternalKill {
                                cause: format!("signal: {sig}"),
                            },
                        };
                    }
                    (None, None) => {
                        return MonitorOutcome {
                            kind: MonitorKind::ExternalKill {
                                cause: "process exited without code or signal".into(),
                            },
                        };
                    }
                }
            }
            Ok(None) => {
                // Still running.
                if start.elapsed() >= timeout {
                    terminate(&mut child);
                    let _ = stderr_join.join();
                    return MonitorOutcome {
                        kind: MonitorKind::Timeout,
                    };
                }
                if let Some(rss_kib) = sample_rss_kib(pid)
                    && rss_kib > ceiling_kib
                {
                    harness_killed_memory = true;
                    terminate(&mut child);
                    // Loop back; the next try_wait will pick up the
                    // exit; the next try_wait will classify HarnessKilledMemory.
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                return MonitorOutcome {
                    kind: MonitorKind::ExternalKill {
                        cause: format!("wait failed: {e}"),
                    },
                };
            }
        }
    }
}

/// Send SIGTERM, wait briefly, then SIGKILL.
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // SIGTERM (15).
        unsafe {
            libc_kill(pid, 15);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                _ => thread::sleep(Duration::from_millis(50)),
            }
        }
        // SIGKILL.
        let _ = child.kill();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

/// Send a signal to a Unix process via `libc::kill`.
///
/// Wrapper kept for call-site clarity — the signal numbers (SIGTERM=15
/// at the call site above) stay close to the termination
/// contract (spec §5.4) rather than scattering `libc::SIGTERM` across the module.
#[cfg(unix)]
unsafe fn libc_kill(pid: i32, sig: i32) {
    unsafe { libc::kill(pid, sig) };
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

    #[test]
    fn extract_rendered_basic_message() {
        let line = r#"{"reason":"compiler-message","message":{"rendered":"error: oops\n  --> foo.rs:1:1\n"}}"#;
        let r = extract_rendered(line).unwrap();
        assert!(r.starts_with("error: oops"));
    }

    #[test]
    fn extract_rendered_handles_escape_sequences() {
        let line = r#"{"rendered":"a\\nb\nc"}"#;
        let r = extract_rendered(line).unwrap();
        assert_eq!(r, "a\\nb\nc");
    }

    #[test]
    fn extract_rendered_returns_none_on_null() {
        let line = r#"{"rendered":null}"#;
        assert!(extract_rendered(line).is_none());
    }

    #[test]
    fn extract_rendered_returns_none_when_field_absent() {
        let line = r#"{"message":"no rendered key"}"#;
        assert!(extract_rendered(line).is_none());
    }

    #[test]
    fn extract_rendered_preserves_parent_when_child_rendered_is_null_bare_rustc() {
        // rustc `--error-format=json` emits one object per diagnostic;
        // `children` (help/note sub-diagnostics whose own `rendered` is
        // typically `null`) is serialized BEFORE the parent's `rendered`.
        // A naive "find the first `\"rendered\"` token" scan latches onto
        // the child's `null` and drops the entire parent diagnostic. The
        // fix must return the outermost (parent) `rendered`, not the first
        // one it sees textually.
        let line = concat!(
            r#"{"$message_type":"diagnostic",""#,
            r#"message":"not all trait items implemented","#,
            r#""code":{"code":"E0046","explanation":null},"#,
            r#""level":"error","#,
            r#""spans":[],"#,
            r#""children":[{"message":"`bar` from trait","code":null,"#,
            r#""level":"help","spans":[],"children":[],"rendered":null}],"#,
            r#""rendered":"error[E0046]: not all trait items implemented\n   --> a.rs:1:1\n"}"#,
        );
        let r = extract_rendered(line)
            .expect("parent rendered must survive a null child rendered field");
        assert!(
            r.contains("E0046"),
            "expected parent E0046 rendered text, got: {r:?}",
        );
        assert!(
            r.contains("not all trait items implemented"),
            "expected parent diagnostic body, got: {r:?}",
        );
    }

    #[test]
    fn extract_rendered_preserves_parent_when_child_rendered_is_null_cargo_wrap() {
        // Same regression, cargo `--message-format=json` wrapped form:
        // the diagnostic object is nested under `message`. Both shapes
        // are covered by `extract_rendered`'s existing tests, so both
        // shapes must survive the fix.
        let line = concat!(
            r#"{"reason":"compiler-message","message":{"#,
            r#""message":"no method named `foo` found","#,
            r#""children":[{"message":"consider using ...","level":"help","rendered":null}],"#,
            r#""rendered":"error[E0599]: no method named `foo` found\n"}}"#,
        );
        let r = extract_rendered(line)
            .expect("cargo-wrapped parent rendered must survive a null child rendered field");
        assert!(
            r.contains("E0599"),
            "expected parent E0599 rendered text, got: {r:?}",
        );
    }

    #[test]
    fn render_json_diagnostics_does_not_reduce_primary_to_abort_only_footer() {
        // End-to-end shape: rustc stream of a compile_fail fixture that
        // produces a primary diagnostic with a help child (whose
        // `rendered` is null), followed by the standard
        // "aborting due to N previous error" + `rustc --explain` footer
        // lines. Pre-fix, the primary was silently dropped and only the
        // footer survived; `--bless` would write a snapshot containing
        // ONLY the footer. Post-fix, the primary must survive in the
        // rendered output so that `.stderr` snapshots stay honest.
        let stderr = concat!(
            r#"{"$message_type":"diagnostic","message":"primary","#,
            r#""code":{"code":"E0046","explanation":null},"#,
            r#""level":"error","children":[{"#,
            r#""message":"help","code":null,"level":"help",""#,
            r#"spans":[],"children":[],"rendered":null}],"#,
            r#""rendered":"error[E0046]: not all trait items implemented\n   --> a.rs:1:1\n"}"#,
            "\n",
            r#"{"$message_type":"diagnostic","message":"aborting due to 1 previous error","#,
            r#""level":"error","rendered":"error: aborting due to 1 previous error\n"}"#,
            "\n",
            r#"{"$message_type":"diagnostic","message":"For more information about this error, try `rustc --explain E0046`.","#,
            r#""level":"failure-note","rendered":"For more information about this error, try `rustc --explain E0046`.\n"}"#,
            "\n",
        );
        let out = render_json_diagnostics(stderr);
        assert!(
            out.contains("E0046"),
            "primary E0046 diagnostic must be preserved, got: {out:?}",
        );
        assert!(
            out.contains("not all trait items implemented"),
            "primary rendered body must be preserved, got: {out:?}",
        );
        // Defensive: catch a regression where only the rustc footer
        // ("aborting due to" + `rustc --explain`) survives. Concretely,
        // if the primary is dropped the entire `out` reduces to those
        // two trailing lines.
        let abort_only_footer = "error: aborting due to 1 previous error\nFor more information about this error, try `rustc --explain E0046`.\n";
        assert_ne!(
            out, abort_only_footer,
            "rendered output must not be reduced to the abort+explain footer",
        );
    }

    #[test]
    fn render_json_diagnostics_concatenates_in_order() {
        let stderr = "\
{\"rendered\":\"error: alpha\\n\"}
{\"rendered\":\"error: beta\\n\"}
plain text line
";
        let out = render_json_diagnostics(stderr);
        assert!(out.contains("error: alpha"));
        assert!(out.contains("error: beta"));
        assert!(out.contains("plain text line"));
    }

    #[test]
    fn parallelism_gate_starts_at_cap() {
        let g = ParallelismGate::new(4);
        assert_eq!(g.current_cap(), 4);
    }

    #[test]
    fn parallelism_gate_reduce_drops_cap_with_floor_one() {
        let g = ParallelismGate::new(4);
        assert_eq!(g.reduce(), 3);
        assert_eq!(g.reduce(), 2);
        assert_eq!(g.reduce(), 1);
        // Floor: subsequent reduce calls are no-ops at cap=1.
        assert_eq!(g.reduce(), 1);
        assert_eq!(g.current_cap(), 1);
    }

    #[test]
    fn parallelism_gate_acquire_release_round_trips() {
        let g = ParallelismGate::new(2);
        let first = g.acquire().expect("a permit");
        let second = g.acquire().expect("a permit");
        // Cap is 2 — a third acquire would block. Dropping the permits
        // releases them.
        assert_eq!(g.available(), 0);
        drop(first);
        drop(second);
        assert_eq!(g.available(), 2);
        let _a = g.acquire().expect("a permit");
        let _b = g.acquire().expect("a permit");
    }

    #[test]
    fn parallelism_gate_close_unblocks_waiters() {
        let g = Arc::new(ParallelismGate::new(1));
        let _held = g.acquire().expect("the only permit");
        let g2 = Arc::clone(&g);
        let waiter = thread::spawn(move || g2.acquire().is_some());
        // Give the waiter a moment to block, then close the gate.
        thread::sleep(Duration::from_millis(50));
        g.close();
        // The waiter must have woken without a permit.
        assert!(!waiter.join().unwrap());
    }

    #[test]
    fn parallelism_gate_reduce_burns_in_flight_permit() {
        // Scenario: cap=2, both permits acquired; cap is then reduced.
        // Currently-acquired permits are not credited back beyond the
        // new cap, so after both releases only `cap=1` permit remains
        // available.
        let g = ParallelismGate::new(2);
        let a = g.acquire().expect("a permit");
        let b = g.acquire().expect("a permit");
        let new_cap = g.reduce();
        assert_eq!(new_cap, 1);
        drop(a);
        drop(b);
        assert_eq!(g.available(), 1);
        let _c = g.acquire().expect("a permit");
        assert_eq!(g.current_cap(), 1);
    }

    /// A worker that panics while holding a permit releases it as the
    /// panic unwinds. After an OOM reduction the pool can run on a single
    /// permit; stranding it would leave every peer waiting forever.
    #[test]
    fn a_permit_is_released_when_its_holder_panics() {
        let g = Arc::new(ParallelismGate::new(2));
        assert_eq!(g.reduce(), 1);
        let holder = {
            let g = Arc::clone(&g);
            thread::spawn(move || {
                let _permit = g.acquire().expect("the only permit");
                panic!("worker failure while holding the permit");
            })
        };
        assert!(holder.join().is_err());
        assert_eq!(g.available(), 1);
        let (tx, rx) = mpsc::channel();
        {
            let g = Arc::clone(&g);
            thread::spawn(move || {
                let acquired = g.acquire().is_some();
                let _ = tx.send(acquired);
            });
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)), Ok(true));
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

    /// A context whose freshness snapshot holds for a real file and the
    /// active toolchain, so dispatch runs every fixture it is given.
    fn dispatch_ctx(dir: &Path) -> WorkerContext {
        let dylib = dir.join("libconsumer.so");
        std::fs::write(&dylib, b"managed dylib").unwrap();
        let mut ctx = unit_test_ctx();
        let session = dir.join("session");
        std::fs::create_dir_all(&session).unwrap();
        ctx.work_root = Arc::new(ManagedDir::open_root(&session).unwrap());
        ctx.freshness_snapshot =
            FreshnessSnapshot::capture(&dylib, false, &crate::toolchain::capture().unwrap())
                .unwrap();
        ctx
    }

    /// compile_fail fixtures named `stems` under `dir` (never written:
    /// the injected runners below do not read them).
    fn named_fixtures(dir: &Path, stems: &[&str]) -> Vec<Fixture> {
        stems
            .iter()
            .map(|stem| Fixture {
                path: dir.join(format!("tests/compile_fail/{stem}.rs")),
                relative_path: format!("tests/compile_fail/{stem}.rs"),
                stem: (*stem).to_string(),
                kind: FixtureKind::CompileFail,
                dir_identity: None,
            })
            .collect()
    }

    /// An `OK` run of `fx`, optionally reporting a harness OOM kill.
    fn ok_run(fx: &Fixture, harness_oom_observed: bool) -> RunOneOutcome {
        RunOneOutcome {
            completion: RunCompletion::Finished(FixtureResult {
                relative_path: fx.relative_path.clone(),
                verdict: Verdict::Ok,
                cleanup_failure: None,
                wall_ms: 1,
                warning: None,
            }),
            harness_oom_observed,
        }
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

    /// One fixture's run panics among many: in serial and parallel
    /// dispatch alike it becomes that fixture's `WORKER_CRASHED` verdict
    /// with the panic message, every other fixture keeps its verdict,
    /// progress reports all of them, nothing is blessed for the crashed
    /// one, and the run's exit code is non-zero.
    #[test]
    fn a_panicking_run_becomes_worker_crashed_in_both_dispatch_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = dispatch_ctx(tmp.path());
        // `--bless` is on, so a snapshot for the crashed fixture would mean
        // the dispatcher blessed on its behalf. The injected runner never
        // writes one itself.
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
                        parallelism,
                        move |r: &FixtureResult| lock(&reported).push(r.relative_path.clone()),
                        |job: &Job, _: &WorkerContext| {
                            let fx = &job.fixture;
                            if fx.stem == "c_boom" {
                                panic!("injected failure in {}", fx.stem);
                            }
                            ok_run(fx, false)
                        },
                    )
                })
            };
            assert!(outcome.freshness_failure.is_none(), "-j {parallelism}");
            assert!(outcome.crate_load_failure.is_none(), "-j {parallelism}");
            assert_eq!(outcome.results.len(), stems.len(), "-j {parallelism}");
            assert_eq!(lock(&reported).len(), stems.len(), "-j {parallelism}");
            for result in &outcome.results {
                if result.relative_path.ends_with("/c_boom.rs") {
                    match &result.verdict {
                        Verdict::WorkerCrashed { cause } => {
                            assert_eq!(cause, "lihaaf worker panicked: injected failure in c_boom")
                        }
                        other => panic!("-j {parallelism}: expected WORKER_CRASHED, got {other:?}"),
                    }
                } else {
                    assert!(
                        matches!(result.verdict, Verdict::Ok),
                        "-j {parallelism}: {result:?}"
                    );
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

    /// After an OOM drops the pool to a single permit, a run that panics
    /// while holding it gives it back: the pool finishes, and every
    /// fixture has its verdict.
    #[test]
    fn a_panic_after_an_oom_reduction_does_not_stall_the_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = dispatch_ctx(tmp.path());
        let stems = ["a_oom", "b_boom", "c", "d", "e", "f"];
        let fixtures = named_fixtures(tmp.path(), &stems);
        let outcome = within_a_minute(move || {
            dispatch_pool_with(
                &fixtures,
                &ctx,
                2,
                |_: &FixtureResult| {},
                |job: &Job, _: &WorkerContext| match job.fixture.stem.as_str() {
                    "a_oom" => {
                        thread::sleep(Duration::from_millis(20));
                        ok_run(&job.fixture, true)
                    }
                    "b_boom" => {
                        thread::sleep(Duration::from_millis(60));
                        panic!("injected failure after the reduction");
                    }
                    _ => {
                        thread::sleep(Duration::from_millis(10));
                        ok_run(&job.fixture, false)
                    }
                },
            )
        });
        assert_eq!(outcome.results.len(), stems.len());
        let crashed: Vec<&str> = outcome
            .results
            .iter()
            .filter(|r| matches!(r.verdict, Verdict::WorkerCrashed { .. }))
            .map(|r| r.relative_path.as_str())
            .collect();
        assert_eq!(crashed, ["tests/compile_fail/b_boom.rs"]);
    }

    /// The backstop: a dispatched fixture whose verdict never arrived gets
    /// `WORKER_CRASHED`, reported through progress — except a fixture whose
    /// run ended in an environment failure, which has no verdict by
    /// design. Fixtures that were never dispatched stay absent.
    #[test]
    fn every_dispatched_fixture_without_a_result_is_worker_crashed() {
        let fixtures: Vec<Fixture> = ["t/a.rs", "t/b.rs", "t/c.rs", "t/d.rs"]
            .iter()
            .map(|path| fixture_at(path))
            .collect();
        let ok = |position: usize| {
            (
                position,
                FixtureResult {
                    relative_path: fixtures[position].relative_path.clone(),
                    verdict: Verdict::Ok,
                    cleanup_failure: None,
                    wall_ms: 1,
                    warning: None,
                },
            )
        };
        let mut results = vec![ok(0)];
        let reported = Mutex::new(Vec::new());
        record_lost_verdicts(
            &fixtures,
            &[0, 1, 2, 3],
            &mut results,
            &[2],
            &["worker exploded".to_string()],
            &|r: &FixtureResult| lock(&reported).push(r.relative_path.clone()),
        );
        let paths: Vec<&str> = results
            .iter()
            .map(|(_, r)| r.relative_path.as_str())
            .collect();
        assert_eq!(paths, ["t/a.rs", "t/b.rs", "t/d.rs"]);
        assert_eq!(*lock(&reported), ["t/b.rs", "t/d.rs"]);
        match &results[1].1.verdict {
            Verdict::WorkerCrashed { cause } => assert_eq!(
                cause,
                "lihaaf lost this fixture's verdict: the worker thread running it panicked \
                 (worker exploded)"
            ),
            other => panic!("expected WORKER_CRASHED, got {other:?}"),
        }

        let mut results = Vec::new();
        record_lost_verdicts(&fixtures, &[0], &mut results, &[], &[], &|_| {});
        match &results[0].1.verdict {
            Verdict::WorkerCrashed { cause } => {
                assert!(cause.contains("stopped without reporting one"), "{cause}")
            }
            other => panic!("expected WORKER_CRASHED, got {other:?}"),
        }
    }

    /// A verdict belongs to one dispatched fixture, not to a report name:
    /// when two fixtures carry the same name, the result of one does not
    /// hide the lost verdict of the other.
    #[test]
    fn a_shared_report_name_does_not_hide_a_lost_verdict() {
        let fixtures = vec![fixture_at("t/same.rs"), fixture_at("t/same.rs")];
        let mut results = vec![(
            0,
            FixtureResult {
                relative_path: "t/same.rs".into(),
                verdict: Verdict::Ok,
                cleanup_failure: None,
                wall_ms: 1,
                warning: None,
            },
        )];
        record_lost_verdicts(&fixtures, &[0, 1], &mut results, &[], &[], &|_| {});
        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[1].0, 1);
        assert!(matches!(
            results[1].1.verdict,
            Verdict::WorkerCrashed { .. }
        ));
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
            host_triple: "x86_64-unknown-linux-gnu".into(),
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
                },
                original_identity: None,
                follows_link: false,
            },
        }
    }

    #[test]
    fn classify_exit_emits_malformed_diagnostic_with_correct_offset() {
        // A non-UTF-8 byte in rustc's stderr surfaces as
        // MALFORMED_DIAGNOSTIC with the precise byte offset of the
        // first invalid byte. A minimal WorkerContext is constructed
        // (no rustc spawn — classify_exit is pure given its inputs)
        // and fed bytes containing `0xFE` after 3 valid prefix
        // bytes. Expected: byte_offset == 3.
        let ctx = unit_test_ctx();
        let fx = Fixture {
            path: PathBuf::from("/p/tests/lihaaf/compile_fail/foo.rs"),
            relative_path: "tests/lihaaf/compile_fail/foo.rs".into(),
            stem: "foo".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        let mut bytes: Vec<u8> = b"abc".to_vec();
        bytes.push(0xFE);
        bytes.extend_from_slice(b"def");
        let Classification {
            verdict,
            warning,
            blessable,
        } = classify_exit(&fx, &ctx, false, &bytes);
        assert!(warning.is_none(), "malformed input has no warning");
        assert!(blessable.is_none(), "malformed output is never blessable");
        match verdict {
            Verdict::MalformedDiagnostic {
                byte_offset,
                source,
            } => {
                assert_eq!(byte_offset, 3, "first invalid byte is at offset 3");
                assert!(matches!(source, MalformedSource::RustcRendered));
            }
            other => panic!("expected MalformedDiagnostic, got {other:?}"),
        }
    }

    #[test]
    fn classify_exit_malformed_at_offset_zero_when_first_byte_invalid() {
        let ctx = unit_test_ctx();
        let fx = Fixture {
            path: PathBuf::from("/p/tests/lihaaf/compile_fail/x.rs"),
            relative_path: "tests/lihaaf/compile_fail/x.rs".into(),
            stem: "x".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        let bytes = vec![0xFE];
        match classify_exit(&fx, &ctx, false, &bytes).verdict {
            Verdict::MalformedDiagnostic { byte_offset, .. } => assert_eq!(byte_offset, 0),
            other => panic!("expected MalformedDiagnostic, got {other:?}"),
        }
    }

    fn fixture_at(relative_path: &str) -> Fixture {
        let stem = relative_path
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".rs"))
            .unwrap_or(relative_path);
        Fixture {
            path: PathBuf::from("/p").join(relative_path),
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
        let cmd = fixture_command(&fx, &ctx, attempt);
        let output = cmd
            .get_args()
            .find_map(|arg| arg.to_str()?.strip_prefix("-o"))
            .unwrap();
        assert_eq!(Path::new(output), attempt.join(FIXTURE_OUTPUT));
    }

    /// A path reaches rustc byte for byte: the native search argument for
    /// the sysroot used to go through a lossy display.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_sysroot_reaches_the_native_search_argument() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let mut ctx = unit_test_ctx();
        ctx.sysroot_lib_dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/r\xff/lib"));
        let cmd = fixture_command(&fixture_at("t/x.rs"), &ctx, Path::new("/t/a"));
        let native: Vec<Vec<u8>> = cmd
            .get_args()
            .filter(|arg| arg.as_bytes().starts_with(b"-Lnative="))
            .map(|arg| arg.to_os_string().into_vec())
            .collect();
        assert_eq!(native, [b"-Lnative=/r\xff/lib".to_vec()]);
    }

    /// A run creates its work directory inside the suite's work root and
    /// removes only that: a fixture report name that climbs out of a
    /// directory (as `..\..` used to, read as separators) used to become
    /// the work directory, so its cleanup deleted a directory outside the
    /// session's tree. With `--keep-output` the attempt directory stays.
    #[cfg(unix)]
    #[test]
    fn a_run_stays_inside_its_work_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let work_root = tmp.path().join("session/0-default");
        std::fs::create_dir_all(&work_root).unwrap();
        // What the old mirrored work directory of `../../../outside/x.rs`
        // resolved to: a directory beside the session tree.
        let victim = tmp.path().join("outside/x.rs");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("sentinel"), b"precious").unwrap();

        let mut ctx = unit_test_ctx();
        // `true` ignores its arguments and exits 0: a compile-pass run.
        ctx.rustc = "true".into();
        ctx.work_root = Arc::new(ManagedDir::open_root(&work_root).unwrap());
        let mut fx = fixture_at("../../../outside/x.rs");
        fx.stem = "..".into();
        fx.kind = FixtureKind::CompilePass;
        let job = Job {
            position: 0,
            fixture: fx.clone(),
        };

        let outcome = run_one(&job, &ctx);
        let RunCompletion::Finished(result) = outcome.completion else {
            panic!("expected a verdict");
        };
        assert!(matches!(result.verdict, Verdict::Ok), "{result:?}");
        assert!(result.cleanup_failure.is_none(), "{result:?}");
        assert_eq!(std::fs::read(victim.join("sentinel")).unwrap(), b"precious");
        assert_eq!(std::fs::read_dir(&work_root).unwrap().count(), 0);

        ctx.keep_output = true;
        let kept = Job {
            position: 1,
            fixture: fx,
        };
        let RunCompletion::Finished(result) = run_one(&kept, &ctx).completion else {
            panic!("expected a verdict");
        };
        assert!(matches!(result.verdict, Verdict::Ok), "{result:?}");
        assert!(work_root.join("0001-__/attempt-1").is_dir());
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
        let cmd = fixture_command(&fx, &ctx, Path::new("@attempt"));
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
        ctx.host_triple = toolchain.host.clone();
        ctx.work_root = Arc::new(ManagedDir::open_root(&work_root).unwrap());
        ctx.allow_lints = vec![format!("@{}", args_file.display())];
        let job = Job {
            position: 0,
            fixture: Fixture {
                path,
                relative_path: "compile_pass/plain.rs".into(),
                stem: "plain".into(),
                kind: FixtureKind::CompilePass,
                dir_identity: None,
            },
        };
        let RunCompletion::Finished(result) = run_one(&job, &ctx).completion else {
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

    // -- environment-failure guard --

    /// One error-level diagnostic in rustc's `--error-format=json` shape.
    fn rustc_error(code: Option<&str>, message: &str) -> String {
        rustc_error_with_children(code, message, &[])
    }

    /// Like [`rustc_error`], with `(level, message)` child diagnostics —
    /// the notes and help lines rustc attaches to an error.
    fn rustc_error_with_children(
        code: Option<&str>,
        message: &str,
        children: &[(&str, &str)],
    ) -> String {
        let prefix = code.map_or_else(|| "error".to_string(), |c| format!("error[{c}]"));
        let children: Vec<serde_json::Value> = children
            .iter()
            .map(|(level, message)| {
                serde_json::json!({
                    "message": message, "code": null, "level": level,
                    "spans": [], "children": [], "rendered": null,
                })
            })
            .collect();
        serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": code.map(|c| serde_json::json!({"code": c, "explanation": null})),
            "level": "error",
            "spans": [],
            "children": children,
            "rendered": format!("{prefix}: {message}\n"),
        })
        .to_string()
    }

    /// rustc's closing summary line, an error-level diagnostic.
    fn aborting() -> String {
        rustc_error(None, "aborting due to 1 previous error")
    }

    fn provided(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn cause_of(stderr: &str, supplied: &BTreeSet<String>) -> Option<CrateLoadCause> {
        environment_failure(stderr, supplied, supplied).map(|failure| failure.cause)
    }

    #[test]
    fn environment_guard_classifies_crate_loader_errors_by_cause() {
        let supplied = provided(&["consumer", "serde"]);
        let cases = [
            // A missing dependency of a supplied crate, reported against
            // the supplied crate when it is reached through a `use`.
            (
                rustc_error(Some("E0463"), "can't find crate for `consumer`"),
                CrateLoadCause::MissingCrate,
            ),
            (
                rustc_error(Some("E0463"), "can't find crate for `serde`"),
                CrateLoadCause::MissingCrate,
            ),
            // The same missing dependency in rustc's two-name form.
            (
                rustc_error(
                    Some("E0463"),
                    "can't find crate for `leaf` which `consumer` depends on",
                ),
                CrateLoadCause::MissingCrate,
            ),
            (
                rustc_error(Some("E0463"), "can't find crate for `std`"),
                CrateLoadCause::MissingStandardLibrary,
            ),
            (
                rustc_error(
                    Some("E0463"),
                    "can't find crate for `core` which `consumer` depends on",
                ),
                CrateLoadCause::MissingStandardLibrary,
            ),
            (
                rustc_error(
                    Some("E0514"),
                    "found crate `consumer` compiled by an incompatible version of rustc",
                ),
                CrateLoadCause::CompilerMismatch,
            ),
            (
                rustc_error(
                    Some("E0460"),
                    "found possibly newer version of crate `leaf` which `consumer` depends on",
                ),
                CrateLoadCause::CompilerMismatch,
            ),
            (
                rustc_error(
                    Some("E0461"),
                    "couldn't find crate `consumer` with expected target triple x86_64",
                ),
                CrateLoadCause::TargetMismatch,
            ),
            (
                rustc_error(
                    Some("E0464"),
                    "multiple candidates for `rlib` dependency `leaf` found",
                ),
                CrateLoadCause::InvalidLibrary,
            ),
            (
                rustc_error(
                    Some("E0786"),
                    "found invalid metadata files for crate `consumer`",
                ),
                CrateLoadCause::InvalidLibrary,
            ),
            (
                rustc_error(
                    None,
                    "extern location for serde does not exist: /gone/libserde.rlib",
                ),
                CrateLoadCause::MissingCrate,
            ),
        ];
        for (line, expected) in cases {
            let stderr = [line.as_str(), &aborting()].join("\n");
            assert_eq!(
                cause_of(&stderr, &supplied),
                Some(expected),
                "must be an environment failure: {line}"
            );
        }
    }

    /// rustc's note when two builds of one crate meet, in the shapes
    /// observed on rustc 1.96 and 1.100 (E0308 and E0277). lihaaf supplies
    /// every crate a fixture can see — here `leaf` is a dependency of an
    /// entry, in the dependency directory but not an `--extern` — so such a
    /// mismatch means the environment handed out a wrong copy, whatever
    /// the error code.
    #[test]
    fn duplicate_crate_notes_are_environment_failures() {
        let direct = provided(&["consumer"]);
        let graph = provided(&["consumer", "leaf"]);
        let note = (
            "note",
            "there are multiple different versions of crate `leaf` in the dependency graph",
        );
        let help = (
            "help",
            "you can use `cargo tree` to explore your dependency tree",
        );
        let cases = [
            rustc_error_with_children(Some("E0308"), "mismatched types", &[note, help]),
            rustc_error_with_children(
                Some("E0277"),
                "the trait bound `consumer::Marker: leaf::Trait` is not satisfied",
                &[("note", "required by a bound in `need`"), note],
            ),
        ];
        for line in cases {
            let stderr = [line.as_str(), &aborting()].join("\n");
            let failure =
                environment_failure(&stderr, &direct, &graph).expect("environment failure");
            assert_eq!(
                failure.cause,
                CrateLoadCause::DuplicateCrate {
                    crate_name: "leaf".into(),
                    selection: None,
                }
            );
            assert!(failure.diagnostics.starts_with("error[E0"), "{failure:?}");
        }

        // Not rustc's note: the phrase inside another message (a fixture's
        // own `compile_error!` output, say), or a crate lihaaf does not
        // supply. Those stay the fixture's own diagnostics.
        for children in [
            [(
                "note",
                "the fixture says: there are multiple different versions of crate `leaf` here",
            )],
            [(
                "note",
                "there are multiple different versions of crate `elsewhere` in the dependency \
                 graph",
            )],
        ] {
            let stderr = [
                rustc_error_with_children(Some("E0308"), "mismatched types", &children).as_str(),
                &aborting(),
            ]
            .join("\n");
            assert_eq!(
                environment_failure(&stderr, &direct, &graph).map(|f| f.cause),
                None,
                "{children:?}"
            );
        }
    }

    /// rustc exiting with an error status but no error-level JSON
    /// diagnostic failed before compiling anything; its plain-text output
    /// describes the invocation, so it must not reach the snapshot.
    #[test]
    fn failure_without_an_error_diagnostic_is_an_environment_failure() {
        let supplied = provided(&["consumer"]);
        let plain = "error: Failed to load argument file: IO Error: \
                     /t/lihaaf/args: No such file or directory (os error 2)\n";
        let failure =
            environment_failure(plain, &supplied, &supplied).expect("environment failure");
        assert_eq!(failure.cause, CrateLoadCause::NoDiagnostic);
        assert_eq!(failure.diagnostics, plain, "the raw stderr is kept");

        let warning_only = rustc_error(Some("E0463"), "can't find crate for `consumer`")
            .replace("\"level\":\"error\"", "\"level\":\"warning\"");
        assert_eq!(
            cause_of(&warning_only, &supplied),
            Some(CrateLoadCause::NoDiagnostic)
        );
        assert_eq!(cause_of("", &supplied), Some(CrateLoadCause::NoDiagnostic));
    }

    #[test]
    fn internal_compiler_errors_count_as_error_diagnostics() {
        let ice = rustc_error(None, "internal compiler error: unexpected panic").replace(
            "\"level\":\"error\"",
            "\"level\":\"error: internal compiler error\"",
        );
        assert_eq!(cause_of(&ice, &provided(&["consumer"])), None);
    }

    #[test]
    fn environment_guard_leaves_fixture_diagnostics_alone() {
        let supplied = provided(&["consumer", "serde"]);
        let warning_e0463 = rustc_error(Some("E0463"), "can't find crate for `consumer`")
            .replace("\"level\":\"error\"", "\"level\":\"warning\"");
        let ordinary = [
            // A fixture's own `extern crate missing;` is a legitimate
            // compile_fail expectation.
            rustc_error(Some("E0463"), "can't find crate for `not_a_real_crate`"),
            rustc_error(
                Some("E0433"),
                "failed to resolve: use of unresolved module or unlinked crate `foo`",
            ),
            rustc_error(Some("E0308"), "mismatched types"),
            rustc_error_with_children(
                Some("E0308"),
                "mismatched types",
                &[("note", "expected struct `consumer::Marker`")],
            ),
            warning_e0463,
            "plain text rustc sometimes interleaves".to_string(),
            "{not json".to_string(),
        ];
        for line in ordinary {
            // Every failed run that reached compilation ends with rustc's
            // error-level summary.
            let stderr = [line.as_str(), &aborting()].join("\n");
            assert_eq!(
                cause_of(&stderr, &supplied),
                None,
                "must stay an ordinary diagnostic: {line}"
            );
        }
    }

    #[test]
    fn environment_guard_keeps_only_the_offending_rendered_text() {
        let supplied = provided(&["consumer"]);
        let stderr = [
            rustc_error(Some("E0463"), "can't find crate for `consumer`"),
            rustc_error(Some("E0308"), "mismatched types"),
            rustc_error(
                Some("E0786"),
                "found invalid metadata files for crate `consumer`",
            ),
            rustc_error(None, "aborting due to 3 previous errors"),
        ]
        .join("\n");
        let failure = environment_failure(&stderr, &supplied, &supplied).unwrap();
        assert_eq!(
            failure.cause,
            CrateLoadCause::MissingCrate,
            "the first offending diagnostic decides the cause"
        );
        assert_eq!(
            failure.diagnostics,
            "error[E0463]: can't find crate for `consumer`\n\
             error[E0786]: found invalid metadata files for crate `consumer`\n"
        );
    }

    #[test]
    fn crate_load_failure_wins_over_a_snapshot_that_recorded_it() {
        // The false-green this guard exists for: a compile_fail snapshot
        // blessed while the environment was broken matches the broken
        // output byte for byte, so snapshot comparison alone says OK.
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let fx = Fixture {
            path: tmp.path().join("compile_fail/uses_consumer.rs"),
            relative_path: "tests/compile_fail/uses_consumer.rs".into(),
            stem: "uses_consumer".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        std::fs::create_dir_all(fx.path.parent().unwrap()).unwrap();
        let stderr = [
            rustc_error(Some("E0463"), "can't find crate for `consumer`"),
            aborting(),
        ]
        .join("\n");
        std::fs::write(&fx.path, "").unwrap();
        snapshot::bless(
            &fx,
            &normalize_stderr(&stderr, &fx, &ctx),
            &snapshot::Seen::Missing,
        )
        .unwrap();

        let verdict = classify_exit(&fx, &ctx, false, stderr.as_bytes()).verdict;
        assert!(
            matches!(verdict, Verdict::Ok),
            "precondition: the poisoned snapshot matches, got {verdict:?}"
        );
        let kind = MonitorKind::Exited {
            ok: false,
            stderr: stderr.clone().into_bytes(),
        };
        match classify_monitor(&fx, &ctx, kind) {
            Classified::CrateLoadFailed(failure) => {
                assert_eq!(failure.cause, CrateLoadCause::MissingCrate);
                assert!(failure.diagnostics.contains("E0463"), "{failure:?}")
            }
            other => panic!("expected CrateLoadFailed, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_failures_still_reach_snapshot_comparison() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = unit_test_ctx();
        let fx = Fixture {
            path: tmp.path().join("bad_attr.rs"),
            relative_path: "tests/compile_fail/bad_attr.rs".into(),
            stem: "bad_attr".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        let kind = MonitorKind::Exited {
            ok: false,
            stderr: [
                rustc_error(Some("E0463"), "can't find crate for `not_a_real_crate`"),
                aborting(),
            ]
            .join("\n")
            .into_bytes(),
        };
        match classify_monitor(&fx, &ctx, kind) {
            Classified::Verdict(Classification {
                verdict: Verdict::SnapshotMissing { actual },
                ..
            }) => {
                assert!(actual.contains("not_a_real_crate"), "{actual}")
            }
            other => panic!("expected SnapshotMissing, got {other:?}"),
        }
    }

    #[test]
    fn successful_runs_are_never_crate_load_failures() {
        let ctx = unit_test_ctx();
        let fx = Fixture {
            path: PathBuf::from("/p/tests/compile_pass/ok.rs"),
            relative_path: "tests/compile_pass/ok.rs".into(),
            stem: "ok".into(),
            kind: FixtureKind::CompilePass,
            dir_identity: None,
        };
        for stderr in [
            rustc_error(Some("E0463"), "can't find crate for `consumer`"),
            String::new(),
        ] {
            let kind = MonitorKind::Exited {
                ok: true,
                stderr: stderr.into_bytes(),
            };
            assert!(matches!(
                classify_monitor(&fx, &ctx, kind),
                Classified::Verdict(Classification {
                    verdict: Verdict::Ok,
                    warning: None,
                    ..
                })
            ));
        }
    }

    /// The snapshot `--bless` writes is the normalized output of the run
    /// that was classified.
    #[test]
    fn bless_writes_the_classified_output() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.bless = true;
        let fx = Fixture {
            path: tmp.path().join("drifted.rs"),
            relative_path: "tests/compile_fail/drifted.rs".into(),
            stem: "drifted".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        std::fs::write(&fx.path, "").unwrap();
        std::fs::write(snapshot::snapshot_path(&fx.path), "error: old\n").unwrap();
        let classification = Classification {
            verdict: Verdict::SnapshotDiff {
                diff: "--- expected\n+++ actual\n".into(),
            },
            warning: None,
            blessable: Some((
                "error: new\n".into(),
                snapshot::Seen::Bytes(crate::util::sha256_bytes(b"error: old\n")),
            )),
        };
        let (verdict, _) = bless_if_requested(&fx, &ctx, classification);
        assert!(matches!(verdict, Verdict::Blessed { .. }), "{verdict:?}");
        assert_eq!(
            std::fs::read_to_string(snapshot::snapshot_path(&fx.path)).unwrap(),
            "error: new\n"
        );
    }

    /// A snapshot that cannot be written must not be reported as blessed.
    #[test]
    fn bless_keeps_the_verdict_when_the_snapshot_cannot_be_written() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = unit_test_ctx();
        ctx.bless = true;
        // The snapshot's parent is a regular file, so the write fails.
        let blocker = tmp.path().join("not_a_dir");
        std::fs::write(&blocker, "").unwrap();
        let fx = Fixture {
            path: blocker.join("x.rs"),
            relative_path: "tests/compile_fail/x.rs".into(),
            stem: "x".into(),
            kind: FixtureKind::CompileFail,
            dir_identity: None,
        };
        let diff = Classification {
            verdict: Verdict::SnapshotDiff { diff: "d".into() },
            warning: None,
            blessable: Some(("error: new\n".into(), snapshot::Seen::Missing)),
        };
        let (verdict, _) = bless_if_requested(&fx, &ctx, diff);
        assert!(
            matches!(verdict, Verdict::SnapshotDiff { .. }),
            "{verdict:?}"
        );
        let missing = Classification {
            verdict: Verdict::SnapshotMissing {
                actual: "error: new\n".into(),
            },
            warning: None,
            blessable: Some(("error: new\n".into(), snapshot::Seen::Missing)),
        };
        let (verdict, _) = bless_if_requested(&fx, &ctx, missing);
        assert!(
            matches!(verdict, Verdict::SnapshotMissing { .. }),
            "{verdict:?}"
        );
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
            let outcome = dispatch_serial(
                &fixtures,
                &ctx,
                |r| panic!("unexpected verdict {r:?}"),
                &run_one,
            );
            assert!(outcome.results.is_empty());
            assert!(outcome.freshness_failure.is_none());
            let failure = outcome.crate_load_failure.expect("crate-load failure");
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
        let outcome = dispatch_pool(&fixtures, &ctx, 2, |_| {});
        assert!(outcome.crate_load_failure.is_some());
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
            native_library_dirs: vec![PathBuf::from("/t/build/x/out")],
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
    fn loader_path_holds_the_dependency_dir_ahead_of_the_reported_hosts_sysroot() {
        let mut ctx = unit_test_ctx();
        ctx.host_triple = "riscv64gc-unknown-linux-gnu".into();
        ctx.dependencies.dependency_dir = Some(PathBuf::from("/t/lihaaf/deps"));
        let mut cmd = Command::new("rustc");
        apply_rustc_env(&mut cmd, &ctx);
        let value = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "LD_LIBRARY_PATH").then_some(v))
            .flatten()
            .expect("LD_LIBRARY_PATH is set");
        let entries: Vec<PathBuf> = std::env::split_paths(value).collect();
        assert_eq!(
            entries[..2],
            [
                PathBuf::from("/t/lihaaf/deps"),
                PathBuf::from("/r/lib/rustlib/riscv64gc-unknown-linux-gnu/lib"),
            ]
        );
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

    /// A duplicate crate an entry's version selector supplied carries the
    /// selection; any other keeps none.
    #[test]
    fn duplicate_crates_carry_the_selection_of_the_entry_that_supplied_them() {
        let selection = crate::error::VersionSelection::new(
            "leaf@0.1".into(),
            "0.1.0".into(),
            vec!["0.2.0".into()],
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
