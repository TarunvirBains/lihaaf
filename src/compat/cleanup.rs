//! Dirty-worktree-safe generated output policy for compat mode.
//!
//! The compat driver materializes a small set of artifacts inside the
//! adopter's target-crate checkout: the staged overlay
//! (`target/lihaaf-overlay/Cargo.toml`), the §3.3 envelope, and a
//! transient directory of converted fixtures under
//! `target/lihaaf-overlay/target/lihaaf-compat-converted/`. Per
//! `docs/compatibility-plan.md` §3.2.3:
//!
//! > Generated overlays, copied fixture trees, and generated Lihaaf
//! > snapshots must either live under an ignored compat output
//! > directory or be deliberately included in the PR payload. A compat
//! > run must not leave ambiguous untracked files in the fork.
//!
//! This module owns the lifecycle of those generated paths: every
//! component that produces an artifact calls [`CleanupGuard::track`] before
//! returning the path to the caller, and the driver consumes the guard
//! at the end of [`crate::compat::run`] via [`CleanupGuard::finalize`].
//! Drop is the safety-net for panic / early-return paths.
//!
//! ## Classification
//!
//! Each tracked path is bucketed into one of four states by
//! [`GeneratedPathClass`]:
//!
//! - [`Committed`](GeneratedPathClass::Committed) — `git ls-files
//!   --error-unmatch` returns 0. The path is checked into the target
//!   crate's repository; cleanup is a no-op (the user already
//!   authorized the artifact to live in the worktree).
//! - [`Ignored`](GeneratedPathClass::Ignored) — `git check-ignore --quiet`
//!   returns 0 (or the path lives under `<target_root>/target/`, which
//!   cargo treats as implicitly ignored even before any `.gitignore`
//!   covers it). The user already authorized the artifact via the
//!   `.gitignore` choice; cleanup is a no-op.
//! - [`Cleaned`](GeneratedPathClass::Cleaned) — neither tracked nor
//!   ignored. The driver MUST remove the artifact on every exit path,
//!   including panic and early-return, so the dirty-worktree rule
//!   holds even on failure.
//! - [`Kept`](GeneratedPathClass::Kept) — set on `--keep-output` runs.
//!   Every path that would have been [`Cleaned`](GeneratedPathClass::Cleaned)
//!   is preserved instead; the §3.3 envelope records the residue so
//!   the operator can clean up manually.
//!
//! ## Locked decisions
//!
//! 1. **`Drop` is a safety net, not the primary cleanup path.** The
//!    driver calls [`CleanupGuard::finalize`] at the end of
//!    [`crate::compat::run`]; Drop fires only on panic / early-return
//!    paths. Once `finalize` has run, Drop is a no-op (the consumed
//!    guard has nothing left to clean).
//! 2. **`git check-ignore` is the source of truth for the `Ignored`
//!    classification.** Re-implementing `.gitignore`'s pattern semantics
//!    (glob, negation, `**`, per-directory files) would be a sizable
//!    sub-project; outsourcing to `git` is correct and cheap. The
//!    classifier additionally treats `<target_root>/target/` as
//!    `Ignored` even when no `.gitignore` covers it, because cargo
//!    itself owns that directory.
//! 3. **Removal needs proof, and stays inside the root.** Outside a git
//!    work tree (no `.git` in `target_root` or above it) nothing can be
//!    committed, so a generated path is `Cleaned`. Inside one, a path is
//!    removed only when git answers that it is neither tracked nor
//!    ignored; when git cannot answer (it is missing, or fails), the path
//!    is `Kept` with the reason, never removed on a guess. A removal opens
//!    `target_root` and every directory below it without following a
//!    symbolic link, so it cannot reach outside the root, and removes a
//!    directory, with everything in it, only while it holds lihaaf's
//!    marker; a path it cannot reach that way, or a directory without the
//!    marker, is `Kept` with the reason too.
//! 4. **`--keep-output` overrides `Cleaned`, never `Ignored` /
//!    `Committed`.** A flag designed for local debugging does not
//!    override the user's explicit `.gitignore` or `git add` choice.
//! 5. **SIGINT / SIGTERM are out of scope.** Installing a
//!    signal handler would either pull in a new crate (`ctrlc` /
//!    `signal-hook`) or hand-roll cross-platform FFI; both expand the
//!    dependency surface for marginal gain. Drop covers the panic /
//!    early-return cases; `SIGKILL` and `SIGTERM` remain unrecoverable.
//! 6. **Panic hook is diagnostic, not cleanup.** Drop runs during stack
//!    unwinding on panic, so the cleanup itself is guaranteed by the
//!    Drop impl alone. The optional [`install_panic_hook`] adds a
//!    diagnostic line that names the partial path before the panic
//!    propagates, chaining to the previously-installed hook so
//!    `libtest`'s panic capture continues to work.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::Error;

/// Classification of a path the compat driver generated.
///
/// One bucket per generated artifact. Populated by
/// [`CleanupGuard::finalize`] from the raw `PendingPath` entries the
/// driver registered during the run.
///
/// `pub` (with the parent module pinned at `pub(crate)`) so the
/// crate root can `#[doc(hidden)]` re-export this for the test
/// crate. Not part of any stability contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedPathClass {
    /// Path is tracked by the target crate's git index. Compat does
    /// not clean it; the user already authorized the artifact to live
    /// in the worktree.
    Committed,
    /// Path is covered by the target crate's `.gitignore` (or lives
    /// under `<target_root>/target/`). Compat does not clean it; the
    /// user already authorized the artifact via the ignore rule.
    Ignored,
    /// Path is neither tracked nor ignored. Compat removed it on exit
    /// so the worktree stays clean.
    Cleaned,
    /// Path would have been [`Cleaned`](Self::Cleaned) but
    /// `--keep-output` was set. The §3.3 envelope records the residue
    /// so the operator can remove it manually.
    Kept,
}

/// One generated path the driver tracked, after classification has
/// run. The `path` is preserved verbatim from registration so the §3.3
/// envelope can render it directly.
///
/// `pub` (with the parent module pinned at `pub(crate)`) so the
/// crate root can `#[doc(hidden)]` re-export this for the test
/// crate. Not part of any stability contract.
#[derive(Debug, Clone)]
pub struct GeneratedPath {
    /// Absolute path the driver produced.
    pub path: PathBuf,
    /// Final classification, populated by
    /// [`CleanupGuard::finalize`].
    pub class: GeneratedPathClass,
    /// Why a path that would have been removed was kept instead: git could
    /// not say whether it tracks the path, or the path cannot be reached
    /// inside its root without following a symbolic link. `None` for every
    /// other outcome (including `--keep-output`).
    pub kept_because: Option<String>,
}

/// One un-classified registration entry. The cleanup classifier walks
/// these in [`CleanupGuard::finalize`] and produces the
/// [`GeneratedPath`] list the envelope writer consumes.
///
/// `target_root` is recorded per-entry rather than once per guard
/// because future multi-root scenarios may add multiple roots (e.g. an overlay
/// generated under one crate and a sidecar generated under another).
/// Today every entry shares the same root, but the per-entry shape
/// keeps the structure additive.
#[derive(Debug, Clone)]
struct PendingPath {
    /// Absolute path the driver produced.
    path: PathBuf,
    /// The target crate root the path was produced under. Used as the
    /// `git` working directory for `git check-ignore` / `git ls-files`.
    target_root: PathBuf,
}

/// Tracker for generated paths.
///
/// Wrapped by [`CleanupGuard`] for the public surface; the tracker
/// itself is internal because the lifecycle (Drop, finalize) belongs
/// to the guard.
#[derive(Debug, Default)]
struct CleanupTracker {
    /// Pending registrations. Populated by [`CleanupGuard::track`];
    /// drained by [`CleanupGuard::finalize`] or by the Drop safety net.
    pending: Vec<PendingPath>,
}

/// RAII handle for cleanup of compat-generated paths.
///
/// Construct one near the top of [`crate::compat::run`], call
/// [`CleanupGuard::track`] for every generated path, and call
/// [`CleanupGuard::finalize`] at every well-known exit. If `finalize`
/// is never called (panic, `?`-propagation, early `return`), the Drop
/// impl runs the cleanup as a safety net.
///
/// ## Once-only semantics
///
/// Cleanup runs at most once per guard. Both [`Self::finalize`] and
/// the Drop impl swap a shared [`AtomicBool`] before touching the
/// tracker state, so the second call is a no-op. `finalize` is the
/// explicit, well-known path and reports filesystem errors via
/// `Result`; Drop is the panic / early-return safety net and
/// best-effort-swallows filesystem errors so an unwinding panic is
/// never masked by a secondary cleanup error. The two paths share the
/// private `classify_entry` helper but otherwise differ in mutex
/// acquisition (Drop uses `try_lock`) and error handling.
///
/// ## Thread safety
///
/// The interior `Mutex<CleanupTracker>` makes the guard `Sync` so it
/// can be referenced from `&self` methods on multiple threads if
/// fixture conversion is parallelized. The `try_lock` path in
/// Drop avoids a secondary panic if another thread is still inside
/// `track` when an unwinding panic begins on this thread; the
/// original panic is more informative than a "poisoned mutex"
/// secondary panic.
/// `pub` (with the parent module pinned at `pub(crate)`) so the
/// crate root can `#[doc(hidden)]` re-export this for the test
/// crate. Not part of any stability contract.
#[derive(Debug)]
pub struct CleanupGuard {
    /// Tracker state. Behind a `Mutex` so `track` can be called from
    /// `&self` (overlay generation is single-threaded today,
    /// but fixture conversion is the natural place to
    /// parallelize and the guard surface should not need to change).
    inner: Mutex<CleanupTracker>,
    /// Mirrors `CompatArgs::inner_cli.keep_output`. When `true`, every
    /// `Cleaned` classification is promoted to `Kept` and the
    /// filesystem is not touched.
    keep_output: bool,
    /// Set once cleanup has run (via `finalize` or Drop). Prevents
    /// double-cleanup and lets Drop skip the lock entirely when the
    /// guard has already been consumed.
    cleaned: AtomicBool,
}

impl CleanupGuard {
    /// Construct a fresh guard. `keep_output` is typically
    /// [`crate::cli::Cli::keep_output`] — pass it through from the
    /// driver so a single source of truth governs cleanup and
    /// inner-session output-retention.
    ///
    /// `pub` to allow the test crate's `#[doc(hidden)]` re-export to
    /// reach this constructor. Adopters must drive compat mode through
    /// `cargo lihaaf --compat`, not the Rust API.
    pub fn new(keep_output: bool) -> Self {
        Self {
            inner: Mutex::new(CleanupTracker::default()),
            keep_output,
            cleaned: AtomicBool::new(false),
        }
    }

    /// Register a generated path for classification + cleanup.
    ///
    /// `path` may be absolute OR relative to `target_root`; the
    /// API boundary accepts both for caller convenience, but the
    /// tracker stores the path in absolute form internally. This
    /// matters because the classifier (`is_under_cargo_target`)
    /// does a `starts_with` check against `<target_root>/target` —
    /// a relative path would silently miss the prefix and be
    /// misclassified as `Cleaned` (then removed) when it actually
    /// lives under `target/`. `target_root` is the adopter's
    /// `--compat-root` — the working directory for the `git`
    /// invocations in [`CleanupGuard::finalize`].
    ///
    /// Registration is cheap: the entry is appended to a pending
    /// vector; classification + filesystem work is deferred to
    /// `finalize`. This keeps the hot path (overlay generation,
    /// fixture conversion) free of subprocess spawns.
    ///
    /// `pub` to allow the test crate's `#[doc(hidden)]` re-export to
    /// reach this method.
    pub fn track(&self, path: PathBuf, target_root: &Path) {
        // Resolve relative inputs against `target_root` eagerly. The
        // classifier's `starts_with` check and the `git` subprocess
        // both behave correctly on absolute paths; storing the
        // absolute form here means the rest of the cleanup pipeline
        // is invariant w.r.t. how the caller chose to express the
        // path. `PathBuf::join` is a no-op when `path` is already
        // absolute, so absolute inputs pass through unchanged.
        let absolute = if path.is_absolute() {
            path
        } else {
            target_root.join(&path)
        };
        // Acquire-only — if a previous panic poisoned the mutex, we
        // still want to record the new entry. The `into_inner` /
        // `get_mut` path used by Drop handles the poisoning
        // gracefully.
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.pending.push(PendingPath {
            path: absolute,
            target_root: target_root.to_path_buf(),
        });
    }

    /// Classify every registered path, remove what needs removing,
    /// and return the final list for the §3.3 envelope.
    ///
    /// The returned vector is sorted by `path` so the envelope is
    /// deterministic across runs. After `finalize` returns, the guard
    /// has been consumed; the Drop impl is a no-op.
    ///
    /// `pub` to allow the test crate's `#[doc(hidden)]` re-export to
    /// reach this method.
    pub fn finalize(self) -> Result<Vec<GeneratedPath>, Error> {
        self.run_cleanup_once()
    }

    /// Internal: run the cleanup pass at most once.
    ///
    /// Called by both [`Self::finalize`] (the explicit, well-known
    /// path) and [`Drop::drop`] (the safety net). The
    /// [`AtomicBool`] gate makes the second call a no-op so a
    /// finalize-then-Drop sequence does not classify or touch the
    /// filesystem twice.
    ///
    /// **Error policy:** every pending entry is processed even if a
    /// previous entry's removal failed. Failures are accumulated; the
    /// first failure's `Error::Io` is returned with a path-list suffix
    /// when more than one removal failed. This matters because the
    /// atomic-gate marks the guard cleaned at function entry — short-
    /// circuiting on the first error would silently leak every later
    /// entry (Drop sees the gate already tripped and no-ops). The
    /// classifications for every entry, whether removal succeeded or
    /// failed, are returned in the success case; on aggregate error the
    /// returned `Vec` is empty so the caller does not consume a stale
    /// list (the §3.3 envelope writer treats a failed cleanup as a
    /// session-level failure and does not emit residue records for it).
    fn run_cleanup_once(&self) -> Result<Vec<GeneratedPath>, Error> {
        // `swap` returns the previous value. If `true`, cleanup
        // already ran; bail with an empty list (the caller's first
        // call already received the canonical list).
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return Ok(Vec::new());
        }

        let pending = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut guard.pending)
        };

        let mut classified: Vec<GeneratedPath> = Vec::with_capacity(pending.len());
        let mut first_error: Option<Error> = None;
        let mut additional_failed_paths: Vec<PathBuf> = Vec::new();
        for entry in pending {
            let (mut final_class, mut kept_because) = classify_entry(&entry, self.keep_output);
            if final_class == GeneratedPathClass::Cleaned {
                match remove_generated(&entry) {
                    Ok(Removal::Removed) => {}
                    Ok(Removal::Refused(reason)) => {
                        final_class = GeneratedPathClass::Kept;
                        kept_because = Some(reason);
                    }
                    Err(err) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        } else {
                            additional_failed_paths.push(entry.path.clone());
                        }
                    }
                }
            }
            classified.push(GeneratedPath {
                path: entry.path,
                class: final_class,
                kept_because,
            });
        }

        if let Some(err) = first_error {
            return Err(aggregate_cleanup_error(err, additional_failed_paths));
        }

        // Determinism: sort by path so two runs from the same input
        // produce byte-identical envelopes (the §3.3 contract).
        classified.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(classified)
    }
}

/// Build the aggregate-failure `Error` returned by [`CleanupGuard::run_cleanup_once`].
///
/// `first_error` is preserved verbatim — the original `Error::Io`'s
/// `source`, `context`, and `path` fields all carry forward so callers
/// can still pattern-match on the underlying `io::ErrorKind`. When more
/// than one entry failed, the additional paths are appended to the
/// context line so the operator sees the full failure surface in one
/// message rather than chasing a series of suppressed errors.
fn aggregate_cleanup_error(first_error: Error, additional: Vec<PathBuf>) -> Error {
    if additional.is_empty() {
        return first_error;
    }
    match first_error {
        Error::Io {
            source,
            context,
            path,
        } => {
            let suffix = additional
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Error::Io {
                source,
                context: format!(
                    "{context} (and {} other compat-generated path(s) also failed to remove: {suffix})",
                    additional.len(),
                ),
                path,
            }
        }
        // `remove_generated` only returns `Error::Io`; any other
        // variant is a bug, but we surface it verbatim rather than
        // panic so the original diagnostic survives.
        other => other,
    }
}

/// Classify `entry` and apply the `--keep-output` promotion. Returns
/// the final class, and the reason for a `Kept` path git could not
/// classify, so the caller can decide whether to remove the path (only
/// [`GeneratedPathClass::Cleaned`] requires removal). The removal itself
/// is the caller's responsibility — `finalize` uses `?` propagation; Drop
/// swallows errors mid-unwind.
fn classify_entry(entry: &PendingPath, keep_output: bool) -> (GeneratedPathClass, Option<String>) {
    match classify_with_reason(&entry.target_root, &entry.path) {
        (GeneratedPathClass::Cleaned, _) if keep_output => (GeneratedPathClass::Kept, None),
        other => other,
    }
}

impl Drop for CleanupGuard {
    /// Safety-net cleanup for panic / early-return paths.
    ///
    /// Best-effort only: a filesystem error inside Drop is ignored
    /// rather than double-panicking — the original panic is the more
    /// informative signal. This path uses
    /// `try_lock` rather than `lock` so a contended mutex (e.g. a
    /// parallel fixture-conversion worker) cannot cause
    /// Drop to block or to panic on a poisoned lock.
    fn drop(&mut self) {
        // If `finalize` already ran, the atomic flag short-circuits
        // and this is a no-op without touching the mutex at all.
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return;
        }

        // `try_lock` avoids the two Drop-time hazards
        // out: blocking indefinitely when another thread holds the
        // lock, and an unwinding-Drop double-panic on a poisoned
        // mutex. If the lock is unavailable, we silently skip the
        // pending entries — they will leak rather than corrupt the
        // already-panicking process.
        //
        // In a poisoned-mutex case we still try to drain the pending
        // entries via `into_inner` (the `match` handles both arms),
        // because a panic that poisoned the mutex on another thread
        // is exactly the case the safety-net cleanup exists for.
        let pending = match self.inner.try_lock() {
            Ok(mut guard) => std::mem::take(&mut guard.pending),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                std::mem::take(&mut poisoned.into_inner().pending)
            }
            Err(std::sync::TryLockError::WouldBlock) => return,
        };

        for entry in pending {
            if classify_entry(&entry, self.keep_output).0 == GeneratedPathClass::Cleaned {
                // Best-effort: discard the error so Drop does not
                // double-panic on a filesystem failure mid-unwind.
                let _ = remove_generated(&entry);
            }
        }
    }
}

/// Classify one path against `target_root`'s git state (see
/// [`classify_with_reason`]).
#[cfg(test)]
fn classify(target_root: &Path, path: &Path) -> GeneratedPathClass {
    classify_with_reason(target_root, path).0
}

/// Classify one path against `target_root`'s git state, with the reason
/// when it is kept because git could not answer.
///
/// Order of checks:
///
/// 1. Path resolves under `<target_root>/target/` — treated as
///    [`Ignored`](GeneratedPathClass::Ignored) without invoking git.
///    Cargo owns `target/`; even fork checkouts that lack a
///    `.gitignore` rule for it still treat it as transient.
/// 2. Outside a git work tree (no `.git` entry in `target_root` or any
///    directory above it), nothing can be committed or ignored:
///    [`Cleaned`](GeneratedPathClass::Cleaned).
/// 3. `git ls-files --error-unmatch -- <path>` exits 0 — the path is
///    committed; it exits 1 — it is not.
/// 4. `git check-ignore --quiet -- <path>` exits 0 — the path is
///    ignored; it exits 1 — it is not.
/// 5. Neither committed nor ignored — `Cleaned` (the driver removes it on
///    exit).
///
/// Inside a work tree, any other answer from git — it is missing, or
/// exits with another status (a corrupt index, a repository git refuses
/// to read) — leaves the question open, and the path is
/// [`Kept`](GeneratedPathClass::Kept) with the reason: a committed file
/// must never be removed because git could not be asked.
///
/// `git` invocations use `<target_root>` as the working directory so
/// the right `.gitignore` rules apply (per-directory `.gitignore`
/// files compose in git's pattern resolution).
fn classify_with_reason(target_root: &Path, path: &Path) -> (GeneratedPathClass, Option<String>) {
    if is_under_cargo_target(target_root, path) {
        return (GeneratedPathClass::Ignored, None);
    }
    if !in_git_work_tree(target_root) {
        return (GeneratedPathClass::Cleaned, None);
    }
    let unanswered = |question: &str, answer: GitAnswer| match answer {
        GitAnswer::Unknown(why) => Some(format!(
            "git could not say whether it {question} the path ({why}), so lihaaf left it in \
             place"
        )),
        _ => None,
    };
    let tracked = git_status(target_root, &["ls-files", "--error-unmatch", "--"], path);
    if let Some(reason) = unanswered("tracks", tracked.clone()) {
        return (GeneratedPathClass::Kept, Some(reason));
    }
    if tracked == GitAnswer::Yes {
        return (GeneratedPathClass::Committed, None);
    }
    let ignored = git_status(target_root, &["check-ignore", "--quiet", "--"], path);
    if let Some(reason) = unanswered("ignores", ignored.clone()) {
        return (GeneratedPathClass::Kept, Some(reason));
    }
    if ignored == GitAnswer::Yes {
        return (GeneratedPathClass::Ignored, None);
    }
    (GeneratedPathClass::Cleaned, None)
}

/// Returns `true` when `path` lives under `<target_root>/target/`.
///
/// Implementation: canonicalize neither path (canonicalization fails
/// for paths that have just been removed, which is exactly the state
/// we may be classifying during cleanup). Instead, compare
/// `target_root.join("target")` against `path`'s `starts_with`. False
/// positives are not a concern: lihaaf does not generate artifacts
/// under any sibling directory named `target`.
fn is_under_cargo_target(target_root: &Path, path: &Path) -> bool {
    let target_dir = target_root.join("target");
    path.starts_with(&target_dir)
}

/// Whether `dir` lies in a git work tree: `dir` or a directory above it
/// holds a `.git` that git would use — a directory with a `HEAD` file, or
/// the `gitdir:` file of a worktree or submodule. (An empty `.git`
/// directory is not a repository, and git says so.)
fn in_git_work_tree(dir: &Path) -> bool {
    dir.ancestors().any(|ancestor| {
        let git = ancestor.join(".git");
        match git.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => git.join("HEAD").is_file(),
            Ok(metadata) if metadata.is_file() => {
                std::fs::read(&git).is_ok_and(|contents| contents.starts_with(b"gitdir:"))
            }
            _ => false,
        }
    })
}

/// git's answer to a yes/no question about a path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitAnswer {
    /// Exit status 0.
    Yes,
    /// Exit status 1.
    No,
    /// Anything else: git could not be run, or failed; the text says how.
    Unknown(String),
}

/// Run `git <args> <path>` with `<target_root>` as the working directory,
/// stdout / stderr discarded, and read its exit status as a
/// [`GitAnswer`]: both `ls-files --error-unmatch` and `check-ignore
/// --quiet` exit 0 for yes and 1 for no.
fn git_status(target_root: &Path, args: &[&str], path: &Path) -> GitAnswer {
    let status = Command::new("git")
        .args(args)
        .arg(path)
        .current_dir(target_root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(status) if status.code() == Some(0) => GitAnswer::Yes,
        Ok(status) if status.code() == Some(1) => GitAnswer::No,
        Ok(status) => GitAnswer::Unknown(format!("`git {}` {status}", args[0])),
        Err(error) => GitAnswer::Unknown(format!("`git` could not be run: {error}")),
    }
}

/// What [`remove_generated`] did.
enum Removal {
    /// The path is gone (or was already).
    Removed,
    /// The path was left in place; the text says why.
    Refused(String),
}

/// Remove the generated `entry.path` without leaving `entry.target_root`:
/// the root is opened (a symbolic link on the way to it is the adopter's
/// choice), every directory below it is opened without following a
/// symbolic link, and the last entry is removed as itself — a file, or a
/// symbolic link as a link; a directory only while it holds lihaaf's
/// marker, with its contents but nothing a link inside it points at (see
/// [`crate::managed_fs::ManagedDir::remove_owned_dir`]).
///
/// # Errors
///
/// [`Error::Io`] when the removal itself fails; a path that is not inside
/// the root, not reachable inside it without following a link, or a
/// directory without lihaaf's marker, is [`Removal::Refused`] instead.
fn remove_generated(entry: &PendingPath) -> Result<Removal, Error> {
    use crate::managed_fs::ManagedDir;

    let Ok(relative) = entry.path.strip_prefix(&entry.target_root) else {
        return Ok(Removal::Refused(format!(
            "the path is not inside the root `{}` lihaaf removes generated files from",
            entry.target_root.display()
        )));
    };
    let mut components: Vec<&std::ffi::OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(name) => components.push(name),
            _ => {
                return Ok(Removal::Refused(
                    "the path climbs out of its root, so lihaaf did not remove it".to_string(),
                ));
            }
        }
    }
    let Some(name) = components.pop() else {
        return Ok(Removal::Refused(
            "the path is the root itself, which lihaaf does not remove".to_string(),
        ));
    };
    let io = |e| {
        Error::io(
            e,
            "removing compat-generated path",
            Some(entry.path.clone()),
        )
    };
    let mut dir = match ManagedDir::open_root(&entry.target_root) {
        Ok(dir) => dir,
        // Nothing generated can remain under a root that is gone.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Removal::Removed),
        Err(e) => return Err(io(e)),
    };
    for component in components {
        dir = match dir.entry_kind(component).map_err(io)? {
            None => return Ok(Removal::Removed),
            Some(crate::managed_fs::EntryKind::Directory) => {
                dir.ensure_dir(component).map_err(io)?
            }
            Some(_) => {
                return Ok(Removal::Refused(format!(
                    "`{}` on the way to it is a symbolic link or a file, which lihaaf does not \
                     follow when it removes generated files",
                    dir.path().join(component).display()
                )));
            }
        };
    }
    match dir.entry_kind(name).map_err(io)? {
        None => {}
        Some(crate::managed_fs::EntryKind::Directory) => match dir.remove_owned_dir(name) {
            Ok(()) => {}
            Err(crate::managed_fs::OwnedDirError::NotOwned(entry)) => {
                return Ok(Removal::Refused(format!(
                    "{entry}, so lihaaf, which removes a directory only while it holds lihaaf's \
                     marker, did not remove it"
                )));
            }
            Err(crate::managed_fs::OwnedDirError::Io(e)) => return Err(io(e)),
        },
        Some(_) => dir.remove_file(name).map_err(io)?,
    }
    Ok(Removal::Removed)
}

/// Install a panic hook that names compat-generated paths in the
/// panic diagnostic. Optional sibling of the Drop guard: Drop runs
/// the actual cleanup, but the panic hook gives the operator a
/// pointer to the partial path so they can investigate or clean up
/// manually if the unwind itself is interrupted.
///
/// The previous hook is preserved and chained: `libtest`'s panic
/// capture (used by `cargo test`) continues to work, and any panic
/// hook installed by the binary's `main` runs after this one.
///
/// **Single-install semantics.** The hook is installed at most once
/// per process (gated by an internal [`AtomicBool`]). The compat
/// driver calls this once at the start of [`crate::compat::run`];
/// repeated calls (from re-entrant compat runs or from tests that
/// share a binary) are no-ops.
///
/// **Diagnostic, not cleanup.** This hook does NOT perform cleanup —
/// the Drop guard does. The hook exists to surface partial-path
/// information that would otherwise be lost in the panic noise. See
/// this module's header for the full rationale.
///
/// `pub` to allow the test crate's `#[doc(hidden)]` re-export to
/// reach this function.
pub fn install_panic_hook() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The hook fires on every panic in the process, not just
        // compat-mode panics — including one the session catches, such
        // as a worker panic it reports as a WORKER_CRASHED verdict — so
        // the message holds either way. We deliberately keep the
        // diagnostic minimal — adding context that depends on global
        // state (e.g. "the current compat run was tracking <paths>")
        // would require shared mutable state with its own poisoning
        // failure modes. The Drop guard owns the cleanup; this hook
        // just makes sure the panic surface stays informative.
        eprintln!(
            "lihaaf compat: a panic occurred during the compat run; if it ends the run, the \
             registered paths are cleaned up as it unwinds — see the envelope for any residue"
        );
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: classify a path against a directory that has no `git`
    /// metadata. The classifier should fall through to `Cleaned`, the
    /// safe default.
    #[test]
    fn classify_without_git_falls_through_to_cleaned() {
        let tmp = tempfile::tempdir().expect("tempdir for classify-no-git test");
        let path = tmp.path().join("artifact.txt");
        std::fs::write(&path, b"contents").expect("write artifact");

        let class = classify(tmp.path(), &path);
        assert_eq!(
            class,
            GeneratedPathClass::Cleaned,
            "non-git tempdir must classify as Cleaned"
        );
    }

    /// `is_under_cargo_target` correctly buckets `<root>/target/...`
    /// paths even when the directory does not exist yet (the classifier
    /// runs during cleanup, when the path may already be removed).
    #[test]
    fn cargo_target_is_classified_without_filesystem_lookup() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("target").join("lihaaf-compat-converted");
        // Deliberately do NOT create the directory; the classifier
        // must work on logical-path bookkeeping alone.
        let class = classify(tmp.path(), &target);
        assert_eq!(class, GeneratedPathClass::Ignored);
    }

    /// `is_under_cargo_target` returns `false` for sibling directories
    /// that happen to contain the word "target" but are not the
    /// `<root>/target/` cargo directory.
    #[test]
    fn sibling_target_directory_is_not_under_cargo_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sibling = tmp.path().join("targets").join("file.txt");
        assert!(!is_under_cargo_target(tmp.path(), &sibling));
    }

    /// An entry for `path`, generated under `root`.
    fn pending(root: &Path, path: &Path) -> PendingPath {
        PendingPath {
            path: path.to_path_buf(),
            target_root: root.to_path_buf(),
        }
    }

    fn removed(entry: &PendingPath) -> bool {
        matches!(remove_generated(entry), Ok(Removal::Removed))
    }

    /// Removing a path that is already gone succeeds: cleanup may run
    /// after an earlier attempt removed it.
    #[test]
    fn remove_nonexistent_path_is_ok() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("never-existed.txt");
        assert!(removed(&pending(tmp.path(), &path)));
        assert!(removed(&pending(
            tmp.path(),
            &tmp.path().join("gone/deeper")
        )));
    }

    /// A symbolic link to a directory is removed as a link: its target
    /// keeps its contents.
    #[cfg(unix)]
    #[test]
    fn remove_symlink_to_directory_unix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("real_dir");
        std::fs::create_dir_all(&target).expect("create target dir");
        std::fs::write(target.join("inside.txt"), b"keep me").expect("write into target");
        let link = tmp.path().join("link_to_dir");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink-to-dir");

        assert!(removed(&pending(tmp.path(), &link)));

        assert!(link.symlink_metadata().is_err(), "symlink must be removed");
        assert!(target.join("inside.txt").exists(), "target must survive");
    }

    /// A generated directory tree — one lihaaf created, holding its marker
    /// — is removed recursively.
    #[test]
    fn remove_directory_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        crate::managed_fs::ManagedDir::open_root(tmp.path())
            .unwrap()
            .create_owned_dir(std::ffi::OsStr::new("dir"))
            .unwrap();
        let nested = tmp.path().join("dir").join("nested");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        std::fs::write(nested.join("file.txt"), b"data").expect("write nested file");

        let dir = tmp.path().join("dir");
        assert!(removed(&pending(tmp.path(), &dir)));
        assert!(!dir.exists(), "directory tree must be gone after cleanup");
    }

    /// A directory at a generated path that lihaaf did not create — it holds
    /// no marker — is kept with the reason, and every file in it stays.
    #[test]
    fn a_directory_lihaaf_did_not_create_is_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("dir");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/file.txt"), b"precious").unwrap();
        match remove_generated(&pending(tmp.path(), &dir)) {
            Ok(Removal::Refused(reason)) => {
                assert!(
                    reason.contains("removes a directory only while it holds lihaaf's marker"),
                    "{reason}"
                )
            }
            _ => panic!("a directory without the marker must be kept"),
        }
        assert_eq!(
            std::fs::read(dir.join("nested/file.txt")).unwrap(),
            b"precious"
        );
    }

    /// A directory on the way to the path replaced by a symbolic link —
    /// here to a directory outside the root holding a file of the same
    /// name — is not followed: the path is kept, with the reason, and the
    /// file behind the link survives. A path outside the root is never
    /// removed either.
    #[cfg(unix)]
    #[test]
    fn removal_never_follows_a_link_or_leaves_the_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        std::fs::write(outside.path().join("generated.json"), b"precious").unwrap();
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("out")).unwrap();

        let through_link = pending(tmp.path(), &tmp.path().join("out/generated.json"));
        match remove_generated(&through_link) {
            Ok(Removal::Refused(reason)) => {
                assert!(reason.contains("symbolic link"), "{reason}")
            }
            _ => panic!("a path behind a link must be refused"),
        }
        let elsewhere = pending(tmp.path(), &outside.path().join("generated.json"));
        assert!(matches!(
            remove_generated(&elsewhere),
            Ok(Removal::Refused(_))
        ));
        assert_eq!(
            std::fs::read(outside.path().join("generated.json")).unwrap(),
            b"precious"
        );
    }

    /// Inside a git work tree, a path git cannot classify is kept — never
    /// removed on a guess that it is untracked. (Here git fails because
    /// the `.git` entry is not a repository.)
    #[test]
    fn a_path_git_cannot_classify_is_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join(".git"),
            b"gitdir: /nonexistent/repository\n",
        )
        .unwrap();
        let path = tmp.path().join("generated.json");
        std::fs::write(&path, b"maybe committed").unwrap();

        let guard = CleanupGuard::new(false);
        guard.track(path.clone(), tmp.path());
        let results = guard.finalize().expect("finalize must succeed");
        assert_eq!(results[0].class, GeneratedPathClass::Kept);
        let reason = results[0].kept_because.as_deref().unwrap_or_default();
        assert!(reason.contains("git could not say"), "{reason}");
        assert!(path.exists(), "the path must not be removed");
    }

    /// Unix EACCES while removing a file surfaces as the removal's error,
    /// so the operator sees the real cause.
    #[cfg(unix)]
    #[test]
    fn unix_permission_denied_surfaces_as_a_removal_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir for unix-eacces test");
        let blocked_parent = tmp.path().join("locked");
        std::fs::create_dir(&blocked_parent).expect("create blocked parent");
        let inside = blocked_parent.join("inside.txt");
        std::fs::write(&inside, b"contents").expect("create file inside locked");

        // Strip write permission from the parent so unlink(2) of
        // `inside` returns EACCES (PermissionDenied).
        let original_perms = std::fs::metadata(&blocked_parent)
            .expect("read parent perms")
            .permissions();
        std::fs::set_permissions(&blocked_parent, std::fs::Permissions::from_mode(0o555))
            .expect("strip parent write permission");

        let result = remove_generated(&pending(tmp.path(), &inside));

        // Restore perms BEFORE the asserts so a panicking test still
        // leaves the tempdir cleanable.
        std::fs::set_permissions(&blocked_parent, original_perms).expect("restore parent perms");

        match result {
            Err(Error::Io {
                context, source, ..
            }) => {
                assert_eq!(context, "removing compat-generated path");
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            }
            _ => panic!("EACCES on file unlink must surface as an error"),
        }
    }
}
