//! Compat mode driver. Activated by `cargo lihaaf --compat`.
//!
//! Implements `docs/compatibility-plan.md` §3 end-to-end. The driver
//! wires the supporting modules (`overlay`, `baseline`, `discovery`,
//! `fixture_convert`, `cleanup`, `report`, `rustup`, `gate`) into a
//! single end-to-end run: read upstream `Cargo.toml`, synthesize a
//! staged overlay at `<member_root>/target/lihaaf-overlay/Cargo.toml` (the
//! package's own `target/`; the compat root's without `--package`)
//! with an in-memory `[package.metadata.lihaaf]` block, discover
//! trybuild fixtures via syn AST walk (§3.2.1), build the conversion
//! manifest (every recognized fixture run or excluded with a reason,
//! each run fixture's snapshot staged), run the argv-only baseline,
//! run the inner session in-process in the compat root on exactly the
//! manifest's run fixtures, join both sides fixture by fixture
//! (`join`), capture the active toolchain (§3.4), and write the §3.3
//! envelope. The cleanup guard catches panic / early-return paths and
//! removes registered transient paths.
//!
//! Adopters opt in via `cargo lihaaf --compat --compat-root <DIR>
//! --compat-report <PATH>`. The Rust API is not part of the
//! stability contract; treat `pub fn run` as private.

pub(crate) mod baseline;
pub(crate) mod cleanup;
pub(crate) mod cli;
pub(crate) mod discovery;
pub(crate) mod fixture_convert;
pub(crate) mod gate;
pub(crate) mod inputs;
pub(crate) mod join;
pub(crate) mod overlay;
pub(crate) mod report;
pub(crate) mod rustup;

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::Error;

/// The line every compat run starts with on stderr.
const EXPERIMENTAL_WARNING: &str = "lihaaf: warning: compat mode is experimental";

/// Top-level compat-mode entry. Called from `cargo-lihaaf.rs` when
/// `cli.compat` is true.
///
/// End-to-end §3 sequence:
///
/// 1. Install the panic hook + construct the cleanup guard.
/// 2. Resolve the upstream `Cargo.toml` path (`--compat-manifest`
///    overrides `--compat-root/Cargo.toml`), and take the run locks.
/// 3. Run the syn AST discovery walk over the upstream `tests/*.rs`
///    files (§3.2.1), which reads only the checkout, and check what it
///    found against what the run writes (`compat::inputs::check`): no
///    fixture, snapshot, manifest, or lockfile may lie in the staged
///    overlay, nor may the report replace one of them or one of compat
///    mode's own files. Nothing is written before this check.
/// 4. Materialize the staged overlay at
///    `<member_root>/target/lihaaf-overlay/Cargo.toml` with a synthetic
///    `[package.metadata.lihaaf]` table; the builder closure reads
///    `[package].name` from the parsed manifest in a single pass.
///    Track the overlay path with the cleanup classifier.
/// 5. Build the conversion manifest: every recognized fixture is run or
///    excluded with a reason (unsupported, or not selected by
///    `--compat-filter`, which matches the fixture's path in the
///    checkout). A run fixture's snapshot is staged under
///    `<member_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`
///    at the fixture's report path; the staged tree is recreated on every
///    run so stale snapshots cannot leak across runs, and every staged
///    path is tracked with the cleanup guard.
/// 6. Run the argv-only baseline `cargo test` invocation; the
///    conservative parser reads both output streams once, searching for
///    every manifest fixture by the paths trybuild prints for it, so the
///    v2 sidecar's `pass` / `fail` / `unknown_count` fields and each
///    fixture's baseline evidence are populated.
/// 7. Run the inner session in-process with the overlay manifest path
///    so it reads the synthetic metadata block, and in the compat root
///    — the directory the baseline runs in — so Cargo reads the same
///    configuration and a rustup proxy picks the same toolchain. The
///    session is given exactly the manifest's run fixtures, each
///    compiled where it lives (its relative modules and `include!` files
///    resolve as under trybuild) and compared with, or blessed into, its
///    staged snapshot. The inner Cli sets `inner_compat_normalize: true`
///    so the §3.2.2 short-`$CARGO` rewrite fires for compat snapshots.
/// 8. Join the manifest's fixtures with the baseline's evidence and the
///    inner session's results (`join::join`): every count, mismatch,
///    exclusion, and per-fixture entry of the envelope comes from that
///    join, and a fixture without a result on either side is an
///    `errors[]` entry.
/// 9. Capture the active toolchain via `rustup show active-toolchain`
///    (§3.4) in the compat root, with the release line of the compiler
///    the inner session runs as the fallback. Failures
///    here are recorded in the envelope's `errors[]` rather than
///    short-circuiting the write — §3.3 requires the envelope to be
///    the single CI artifact.
/// 10. Run the explicit cleanup finalize; the guard's Drop is the
///     safety net for panic / early-return paths.
/// 11. Build the §3.3 envelope from every component above and write
///     it atomically via [`report::write_envelope`]. `Ok(())` means the
///     envelope was written, whatever it records; the binary exits 0
///     then, and non-zero for every error, so a consumer that checks the
///     exit status never reads a report an earlier run left behind.
///
/// This is `pub` so the crate's binary (`src/bin/cargo-lihaaf.rs`) and
/// out-of-tree integration tests can reach it through the re-export at
/// the crate root. It is `#[doc(hidden)]` at the re-export site —
/// adopters should drive compat mode through `cargo lihaaf --compat`,
/// not through the Rust API.
pub fn run(args: cli::CompatArgs) -> Result<(), Error> {
    let started = Instant::now();
    // Every compat run says so first, even under `--quiet` like every
    // `lihaaf: warning:` line: compat mode, its report, and its gate and
    // pilot tooling are outside lihaaf's stability guarantees. stderr
    // only, so the report's bytes do not change.
    eprintln!("{EXPERIMENTAL_WARNING}");
    cleanup::install_panic_hook();

    let compat_report = args.compat_report.clone();
    // `resolve_dual_root` returns the dual-root vocabulary
    // (workspace_root / member_root) and optional
    // `WorkspaceMemberContext`. Every downstream consumer reads the
    // explicit role from `DualRoot`; when the context is absent, the
    // two roots collapse and non-`--package` runs keep the single-root
    // path shape.
    //
    // Workspace-member entry via `--package`: the adopter
    // invokes from the workspace root + names a member explicitly; the
    // resolver maps the package name to the member manifest path. The
    // overlay materializer takes a WorkspaceMemberContext that carries
    // the workspace root through, so it can:
    //   1. Skip the over-broad implicit-ancestor REJECT (Branch 2 of
    //      override_workspace_inheritance) — the adopter opted in.
    //   2. Carry the workspace root's [workspace.*] / [patch] / [profile]
    //      tables down into the overlay (apply_workspace_member_inheritance)
    //      so the dependency graph + patch resolution match baseline cargo.
    // See docs/compatibility-plan.md §3.2.3 (workspace-member entry).
    let dual_root = resolve_dual_root(&args)?;
    // Held until the envelope is written — declared before the cleanup
    // guard so it is released after the guard's own cleanup on an early
    // return — so two compat runs never stage, convert, or clean up in one
    // checkout at the same time (see `acquire_run_locks`).
    let _run_locks = acquire_run_locks(&dual_root)?;
    // `compat_root` points at `workspace_root` per the dual-root
    // routing table. Consumers that need member-anchored paths route
    // through `member_root` explicitly below. In the non-`--package`
    // collapse case (`workspace_member_context.is_none()`) both paths
    // are identical and behavior stays single-root.
    let compat_root = dual_root.workspace_root.clone();
    let member_root = dual_root.member_root.clone();
    let upstream_manifest = dual_root.member_manifest.clone();
    // The inner session runs with synthetic metadata that does not carry
    // the adopter's own normalization keys: say so rather than ignore
    // them silently. Printed even under `--quiet`, like every warning.
    if let Some(warning) = ignored_normalization_keys_warning(&upstream_manifest) {
        eprintln!("lihaaf: warning: {warning}");
    }

    // Discovery walks `<member_root>/tests/*.rs`. The
    // workspace root has no `tests/` of its own in the virtual-
    // workspace shape, so anchoring on `compat_root` (= workspace_root)
    // would find zero fixtures. Anchor on `member_root` per the dual-root
    // routing table.
    // Registered paths resolve against the member root, where `cargo test`
    // runs trybuild; fixtures are named relative to the compat root, like
    // every other path in the report. It reads only the checkout, so it
    // runs before anything is written: what it finds is checked against
    // what the run writes.
    let discovery_output =
        discovery::discover_in(&member_root, &compat_root, &args.compat_trybuild_macro)?;
    // Baseline sidecar + baseline cargo cwd anchor on `workspace_root`
    // (per the dual-root routing). Cargo writes `Cargo.lock` at the
    // workspace root; the baseline `cargo test` invocation must run
    // from the workspace root for cargo to discover the lockfile +
    // workspace state. `compat_root` aliases `workspace_root` here.
    let baseline_sidecar = compat_root
        .join("target")
        .join("lihaaf-compat-baseline.json");
    let mut own_files = vec![("the baseline sidecar", baseline_sidecar.clone())];
    for root in lock_roots(&dual_root) {
        own_files.push(("a compat run lock", root.join("target").join(RUN_LOCK)));
    }
    // No input may be where the run writes, removes, or regenerates: the
    // staged overlay, the sidecar, the report.
    inputs::check(
        &dual_root,
        &discovery_output.fixtures,
        &compat_report,
        &own_files,
    )?;

    let guard = cleanup::CleanupGuard::new(args.inner_cli.keep_output);

    // The synthetic `[package.metadata.lihaaf]` block embedded in the
    // overlay needs the crate name BEFORE the overlay serializer runs.
    // We hand `materialize_overlay_with_synthetic_metadata_builder` a
    // closure that constructs the metadata once the overlay code has
    // parsed Cargo.toml and read `[package].name` — that way the file
    // is opened once and the synthetic block carries the right name on
    // the same write.
    //
    // The inner session is given its fixtures (the conversion manifest's
    // units), so `fixture_dirs` only records where their staged snapshots
    // live: the staged tree inside the staged overlay package
    // (`<member_root>/target/lihaaf-overlay/target/lihaaf-compat-converted/`,
    // see `fixture_convert::converted_fixtures_root`), under its `target/`,
    // which the overlay mirror never reconciles against the upstream tree
    // and no upstream entry can shadow.
    //
    // The paths are absolute: they flow into the OVERLAY MANIFEST, not the
    // envelope (`render_inner_command` shows the overlay manifest path but
    // never the synthesized `fixture_dirs`), so the envelope's
    // byte-determinism across machines is unaffected. Conversion and
    // discovery anchor on `member_root`, which equals the workspace root
    // when no `--package` is given.
    let converted_fixtures_root = fixture_convert::converted_fixtures_root(&member_root);
    overlay::require_utf8(&converted_fixtures_root)?;
    let staged_root = overlay::overlay_path_string(&converted_fixtures_root);
    let overlay_plan = overlay::materialize_overlay_with_workspace_member_context(
        &upstream_manifest,
        |upstream_name| {
            let name = upstream_name
                .map(str::to_string)
                .unwrap_or_else(|| basename_fallback(&member_root));
            overlay::compat_default_synthetic_metadata(&name, vec![staged_root.clone()])
        },
        dual_root.workspace_member_context.as_ref(),
    )?;
    let crate_name = overlay_plan
        .upstream_crate_name
        .clone()
        .unwrap_or_else(|| basename_fallback(&member_root));
    // The overlay lives in the member's `target/`, so it is tracked
    // against the member root: like the converted fixtures, cargo's
    // `target/` holds it, and cleanup never removes from there. The
    // envelope still reports it relative to `compat_root` (=
    // workspace_root, the dir the adopter passed), as
    // `<member-subdir>/target/lihaaf-overlay/Cargo.toml` for a member.
    guard.track(overlay_plan.sibling_manifest.clone(), &member_root);

    // The conversion manifest: which recognized fixtures run (selected by
    // `--compat-filter`, supported), staged under the overlay's `target/`.
    let converted = fixture_convert::convert_fixtures(
        &member_root,
        &discovery_output.fixtures,
        &args.compat_filter,
        &guard,
    )?;

    // Every recognized fixture's result is searched for in the baseline's
    // output by the paths trybuild prints for it, from the same manifest
    // the inner session runs.
    let baseline_result = baseline::run_baseline_with_recognized_fixtures(
        &args.compat_cargo_test_argv,
        &compat_root,
        &baseline_sidecar,
        &converted.baseline_ids(),
    )?;
    guard.track(baseline_sidecar.clone(), &compat_root);

    let lihaaf_started = Instant::now();
    let inner_cli = build_inner_cli(&args, &overlay_plan.sibling_manifest);
    // The inner session runs where the baseline runs: Cargo reads its
    // configuration (the compiler flags it resolves, `build.target-dir`),
    // and a rustup proxy its toolchain, from the directory it starts in,
    // so a session started from the caller's directory could build with
    // other flags or another compiler than the baseline it is compared
    // with.
    //
    // It runs exactly the manifest's units: each fixture compiled where it
    // lives, its snapshot staged. With none to run, there is no session:
    // the comparison has nothing to compare.
    let units = converted.units();
    let started_session = !units.is_empty();
    let inner_result = if started_session {
        crate::session::run_with(
            inner_cli,
            crate::session::SessionInputs {
                start_dir: compat_root.clone(),
                session_dir: Some(compat_root.clone()),
                fixtures: Some(units),
                protected: protected_inputs(&discovery_output.fixtures, &member_root, &compat_root),
            },
        )
    } else {
        Err(nothing_to_run(&converted))
    };
    let lihaaf_dur_ms = u64::try_from(lihaaf_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    // The session's own exit code (the one `cargo lihaaf` would exit
    // with), and its error for the envelope's `errors[]`.
    let lihaaf_exit_code = inner_exit_code(&inner_result);
    let inner_session_error = inner_result.as_ref().err().map(|e| format!("{e}"));
    let inner_run = if !started_session {
        join::InnerRun::NotStarted
    } else if args.inner_cli.list && inner_result.is_ok() {
        join::InnerRun::Listed
    } else {
        join::InnerRun::Ran(&inner_result)
    };
    // Every count, mismatch, exclusion, and per-fixture entry comes from
    // one join of the manifest's fixtures with both sides' results.
    let joined = join::join(
        &converted,
        &baseline_result,
        &inner_run,
        &member_root,
        &compat_root,
    );

    // Active-toolchain capture (§3.4). A failure here must NOT
    // short-circuit the envelope write — §3.3 requires the envelope to
    // be the single CI artifact, so an IO/spawn failure that hides every
    // other captured signal violates the contract. Capture into an
    // `Option<String>`; on Err, record a `toolchain_capture_failed`
    // entry in `envelope_errors` and proceed with an empty
    // `toolchain` field. The fallback release-line path inside
    // `capture_active_toolchain` already absorbs ordinary rustup-absent
    // / non-zero-exit cases — this Err branch only fires when BOTH
    // rustup AND rustc subprocesses fail, which is a degenerate
    // environment but not a reason to lose the rest of the run's signal.
    let (toolchain, toolchain_capture_error) = match rustup::capture_active_toolchain(&compat_root)
    {
        Ok(s) => (s, None),
        Err(e) => (String::new(), Some(format!("{e}"))),
    };

    let mismatch_count = u32::try_from(joined.mismatch_examples.len()).unwrap_or(u32::MAX);

    let mut envelope_errors = assemble_diagnostic_errors(
        toolchain_capture_error,
        &discovery_output.unrecognized,
        inner_session_error,
        &compat_root,
    );
    envelope_errors.extend(joined.errors);
    if let Some(error) = baseline_termination_error(&baseline_result) {
        envelope_errors.push(error);
    }
    for fixture in &discovery_output.fixtures {
        // An unsupported fixture the adopter's filter selected leaves the
        // comparison incomplete; one outside the selection is only excluded.
        if let Some(reason) = &fixture.unsupported
            && fixture_convert::selected(&fixture.relative_path, &args.compat_filter)
        {
            envelope_errors.push(report::EnvelopeError {
                error_type: "fixture_unsupported".into(),
                fixture: Some(fixture.relative_path.clone()),
                file: crate::util::relative_to(&fixture.call_site.file, &compat_root)
                    .unwrap_or_else(|err| err.non_absolute_path()),
                line: u32::try_from(fixture.call_site.line).unwrap_or(u32::MAX),
                detail: reason.clone(),
            });
        }
    }

    let generated_paths_envelope = match guard.finalize() {
        Ok(entries) => {
            // A path cleanup left in place because it could not prove the
            // removal safe is residue the operator must see.
            for entry in &entries {
                if let Some(reason) = &entry.kept_because {
                    envelope_errors.push(report::EnvelopeError {
                        error_type: "cleanup_kept".into(),
                        fixture: None,
                        file: report::generated_path_from_cleanup(entry, &compat_root).path,
                        line: 0,
                        detail: reason.clone(),
                    });
                }
            }
            entries
                .iter()
                .map(|e| report::generated_path_from_cleanup(e, &compat_root))
                .collect::<Vec<_>>()
        }
        Err(e) => {
            // Cleanup failure is recorded in the envelope's `errors`
            // list rather than aborting the run — the §3.3 contract is
            // that the envelope is the single CI artifact; surfacing
            // the cleanup failure in `errors` keeps the operator
            // notified without losing the rest of the captured signal.
            envelope_errors.push(report::EnvelopeError {
                error_type: "cleanup_failed".into(),
                fixture: None,
                file: String::new(),
                line: 0,
                detail: format!("{e}"),
            });
            Vec::new()
        }
    };

    let baseline_dur_ms = baseline_result.dur_ms;

    let mut envelope = report::CompatEnvelope {
        schema_version: 1,
        mode: "compat".into(),
        crate_name,
        commit: args.compat_commit.clone().unwrap_or_default(),
        commands: report::Commands {
            baseline: render_argv(&baseline_result.argv),
            lihaaf: render_inner_command(&args, &overlay_plan.sibling_manifest, &compat_root)?,
        },
        results: report::Results {
            baseline: report::BaselineCounts {
                pass: joined.baseline_pass,
                fail: joined.baseline_fail,
                unknown_count: baseline_result.unknown_count,
                exit_code: baseline_result.exit_code,
                dur_ms: baseline_dur_ms,
            },
            lihaaf: report::LihaafCounts {
                pass: joined.lihaaf_pass,
                fail: joined.lihaaf_fail,
                exit_code: lihaaf_exit_code,
                dur_ms: lihaaf_dur_ms,
                toolchain: toolchain.clone(),
            },
            mismatch_count,
        },
        mismatch_examples: joined.mismatch_examples,
        errors: envelope_errors,
        excluded_fixtures: joined.excluded_fixtures,
        generated_paths: generated_paths_envelope,
        overlay: report::OverlayMetadata {
            generated: true,
            dropped_comments: overlay_plan.dropped_comments,
            upstream_already_has_dylib: overlay_plan.upstream_already_has_dylib,
        },
        toolchain,
        fixtures: joined.fixtures,
    };

    // Normalize absolute `compat_root` prefixes in `errors[].detail`
    // before writing the envelope. Infrastructure errors (e.g.
    // `DylibBuildFailed`) embed the cargo invocation, which contains
    // runner-specific absolute paths. Without this step, two CI runners
    // at different checkout roots produce non-identical envelope bytes
    // on failure, violating the §3.3 determinism rule. The `Display`
    // impl is intentionally left unchanged — absolute paths remain
    // useful for local terminal output; this is the single
    // normalization boundary.
    report::normalize_error_detail_paths(&mut envelope, &compat_root);

    report::write_envelope(&mut envelope, &compat_report)?;
    let _ = started;
    Ok(())
}

/// Resolve the dual-root vocabulary from `CompatArgs`.
///
/// Decision tree:
///
/// 1. **`--compat-manifest` wins.** When the adopter passes
///    `--compat-manifest`, both roots collapse to the manifest's
///    parent dir. This is the escape hatch — bypasses workspace
///    resolution entirely. (`--package` and `--compat-manifest` are
///    mutually exclusive per `Cli::validate_mode_consistency`.)
///
/// 2. **No `--package`: single-root collapse.** When `--package` is
///    absent, the four paths collapse: `workspace_root == member_root`
///    and `workspace_root_manifest == member_manifest`. The overlay
///    materializer's existing single-root logic runs unchanged.
///
/// 3. **`--package` supplied: dual-root resolver.** The default
///    manifest at `<compat_root>/Cargo.toml` MUST be a virtual
///    workspace root (declares `[workspace]` without `[package]` per
///    the supported shape). The resolver
///    [`overlay::resolve_workspace_member_manifest`] verifies the
///    shape and walks `[workspace.members]` to find the member whose
///    `[package].name == args.compat_package`. The resolver returns
///    `(member_manifest, workspace_root_value)`; this function wraps
///    them into a `DualRoot` with `workspace_member_context: Some(_)`.
///
/// # Returns
///
/// `Ok(DualRoot)` on a successful resolution (single-root or dual-
/// root). `Err(Error::Cli)` on resolver failures (no-match,
/// multiple-match, package+workspace shape, etc.); `Err(Error::Io)`
/// or `Err(Error::TomlParse)` propagating from the resolver.
fn resolve_dual_root(args: &cli::CompatArgs) -> Result<overlay::DualRoot, Error> {
    // Every root is canonical: the overlay, the converted fixtures, the
    // envelope's relative paths, and the run locks all derive from these,
    // so another spelling of one checkout (a symbolic link, `..`) names
    // the same directories and the same locks.
    let workspace_root = canonical_dir(&args.compat_root, "--compat-root")?;

    // 1. `--compat-manifest` overrides everything else. Collapse both
    //    roots to the manifest's parent dir.
    if let Some(m) = &args.compat_manifest {
        let parent = m
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let member_root = canonical_dir(parent, "--compat-manifest's directory")?;
        let manifest = match m.file_name() {
            Some(name) => member_root.join(name),
            None => m.clone(),
        };
        return Ok(overlay::DualRoot {
            workspace_root: member_root.clone(),
            workspace_root_manifest: manifest.clone(),
            member_root,
            member_manifest: manifest,
            workspace_member_context: None,
        });
    }

    // 2. Default manifest. `<compat_root>/Cargo.toml`.
    let default_manifest = workspace_root.join("Cargo.toml");

    // 3. `--package` absent → single-root collapse. The overlay
    //    materializer's existing workspace-root-rejection branch at
    //    `is_workspace_root_manifest` REJECT
    //    fires here if `compat_root` is a workspace root — the
    //    augmented diagnostic suggests `--package`.
    let Some(pkg) = &args.compat_package else {
        return Ok(overlay::DualRoot {
            workspace_root: workspace_root.clone(),
            workspace_root_manifest: default_manifest.clone(),
            member_root: workspace_root,
            member_manifest: default_manifest,
            workspace_member_context: None,
        });
    };

    // 4. `--package` supplied → dual-root resolver. The resolver
    //    verifies the workspace-root shape (rejects package+workspace
    //    + non-workspace-root manifests)
    //    and returns `(member_manifest, workspace_root_value)`.
    let (member_manifest, workspace_root_value) =
        overlay::resolve_workspace_member_manifest(&default_manifest, pkg)?;
    let member_root = canonical_dir(
        member_manifest.parent().unwrap_or_else(|| Path::new(".")),
        "the workspace member's directory",
    )?;
    let member_manifest = member_root.join("Cargo.toml");
    Ok(overlay::DualRoot {
        workspace_root,
        workspace_root_manifest: default_manifest.clone(),
        member_root,
        member_manifest,
        workspace_member_context: Some(overlay::WorkspaceMemberContext {
            workspace_root_manifest: default_manifest,
            workspace_root_value,
        }),
    })
}

/// `dir`, canonicalized (what `--compat-root` and the manifest paths
/// resolve to); `what` names it in the error.
fn canonical_dir(dir: &Path, what: &str) -> Result<PathBuf, Error> {
    std::fs::canonicalize(dir)
        .map_err(|e| Error::io(e, format!("resolving {what}"), Some(dir.to_path_buf())))
}

/// The run locks of a compat run: `.lihaaf-compat.lock` in the workspace
/// root's `target/` directory, then — when it is another directory — in
/// the member root's. Both orders of acquisition are the same for every
/// run, and the inner session's own lock (in its target directory) is
/// always taken after them, so runs never wait on each other in a cycle.
///
/// The workspace root's lock covers the baseline sidecar every member of
/// the workspace writes there; the member root's covers its staged overlay
/// and converted fixtures, which `--compat-manifest` can also reach without
/// naming the workspace. A run waiting for either says so.
fn acquire_run_locks(
    dual_root: &overlay::DualRoot,
) -> Result<Vec<crate::lock::SessionLock>, Error> {
    lock_roots(dual_root)
        .into_iter()
        .map(|root| {
            let target = root.join("target");
            std::fs::create_dir_all(&target).map_err(|e| {
                Error::io(
                    e,
                    "creating the compat target directory",
                    Some(target.clone()),
                )
            })?;
            let dir = crate::managed_fs::ManagedDir::open_root(&target).map_err(|e| {
                Error::io(
                    e,
                    "opening the compat target directory",
                    Some(target.clone()),
                )
            })?;
            crate::lock::SessionLock::acquire_file(&dir, RUN_LOCK, "lihaaf compat run")
        })
        .collect()
}

/// The compat run lock's file name, in `<root>/target/`.
const RUN_LOCK: &str = ".lihaaf-compat.lock";

/// The roots whose `target/` holds a run lock (see [`acquire_run_locks`]):
/// the workspace root, then the member root when it is another directory.
fn lock_roots(dual_root: &overlay::DualRoot) -> Vec<&PathBuf> {
    let mut roots = vec![&dual_root.workspace_root];
    if dual_root.member_root != dual_root.workspace_root {
        roots.push(&dual_root.member_root);
    }
    roots
}

fn basename_fallback(compat_root: &Path) -> String {
    compat_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Build the [`crate::cli::Cli`] passed into the in-process
/// `lihaaf::run` invocation. The manifest path is overridden to the
/// sibling overlay so `config::load` reads the synthetic
/// `[package.metadata.lihaaf]` block; pass-through flags
/// (`--bless`, `--no-cache`, `--jobs`, `--verbose`, `--use-symlink`,
/// `--keep-output`, `--quiet`) forward verbatim.
///
/// `--filter` and `--manifest-path` are NOT carried from the outer Cli
/// (compat mode rejects them at parse time); `--compat-filter` is
/// translated into `--filter` here so the inner session sees the
/// adopter's fixture-substring choice.
///
/// `inner_compat_normalize` is set to `true` so the inner session's
/// [`crate::normalize::NormalizationContext`] picks up the §3.2.2
/// short-form `$CARGO/<crate>-<ver>/...` rewrite. Without this, compat
/// snapshots expecting the trybuild short form would mismatch as
/// non-compat `$CARGO/registry/...` strings. The field is hidden from
/// the public CLI surface (see `Cli::inner_compat_normalize`).
/// The normalization keys of `[package.metadata.lihaaf]` that compat mode
/// does not apply.
const COMPAT_IGNORED_KEYS: [&str; 4] = [
    "extra_substitutions",
    "strip_lines",
    "strip_line_prefixes",
    "keep_foreign_span_bodies",
];

/// The warning compat mode prints when `manifest`'s
/// `[package.metadata.lihaaf]` sets a normalization key compat mode does
/// not apply ([`COMPAT_IGNORED_KEYS`], in the top-level table or in a
/// `[[package.metadata.lihaaf.suite]]`), or `None`.
///
/// Compat mode runs the inner session with a synthetic metadata table of
/// its own, so these keys have no effect on the comparison. A manifest
/// that cannot be read or parsed yields `None`: the overlay step reports
/// that failure itself, with its own message.
fn ignored_normalization_keys_warning(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let metadata = value.get("package")?.get("metadata")?.get("lihaaf")?;
    let mut found: Vec<String> = COMPAT_IGNORED_KEYS
        .iter()
        .filter(|key| metadata.get(**key).is_some())
        .map(|key| format!("`{key}`"))
        .collect();
    for suite in metadata
        .get("suite")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = suite
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or("<unnamed>");
        for key in COMPAT_IGNORED_KEYS {
            if suite.get(key).is_some() {
                found.push(format!("suite \"{name}\" `{key}`"));
            }
        }
    }
    (!found.is_empty()).then(|| {
        format!(
            "--compat does not apply {} from `{}`: compat mode runs lihaaf with metadata of its \
             own, so the comparison uses only lihaaf's built-in normalization.",
            found.join(", "),
            manifest.display()
        )
    })
}

/// What the inner session must protect besides the fixtures it runs (see
/// [`crate::session::SessionInputs::protected`]): every trybuild fixture
/// discovery found — also those `--compat-filter` or an unsupported shape
/// leaves out of the run, which are files of the checkout all the same —
/// and the package directories compat mode compares (`member_root`, and
/// the `compat_root` it lies in). A fixture under the session's own
/// directories (`target/lihaaf-build/`, with the checkout's target
/// directory given) used to be removed by `--no-cache` when the filter
/// left it out.
fn protected_inputs(
    fixtures: &[discovery::DiscoveredFixture],
    member_root: &Path,
    compat_root: &Path,
) -> Vec<(String, PathBuf)> {
    let mut protected: Vec<(String, PathBuf)> = fixtures
        .iter()
        .map(|fixture| {
            (
                format!("the trybuild fixture {}", fixture.relative_path),
                fixture.fixture_path.clone(),
            )
        })
        .collect();
    protected.push((
        "the package compat mode compares".to_string(),
        member_root.to_path_buf(),
    ));
    protected.push(("the compat root".to_string(), compat_root.to_path_buf()));
    protected
}

fn build_inner_cli(args: &cli::CompatArgs, overlay_manifest: &Path) -> crate::cli::Cli {
    crate::cli::Cli {
        bless: args.inner_cli.bless,
        compat: false,
        compat_cargo_test_argv: None,
        compat_commit: None,
        compat_filter: Vec::new(),
        compat_manifest: None,
        // `--package` is a compat-mode-only outer flag (per #53); the
        // inner session sees the normal surface and the field is always
        // `None` here. The compat driver has already used the field to
        // resolve the member manifest; the inner session does not
        // re-consume it.
        compat_package: None,
        compat_report: None,
        compat_root: None,
        compat_trybuild_macro: Vec::new(),
        // Compat applies `--compat-filter` itself, to the fixtures' paths in
        // the checkout, and gives the session only the selected fixtures.
        filter: Vec::new(),
        jobs: args.inner_cli.jobs,
        suite: args.inner_cli.suite.clone(),
        no_cache: args.inner_cli.no_cache,
        manifest_path: Some(overlay_manifest.to_path_buf()),
        list: args.inner_cli.list,
        quiet: args.inner_cli.quiet,
        verbose: args.inner_cli.verbose,
        use_symlink: args.inner_cli.use_symlink,
        keep_output: args.inner_cli.keep_output,
        inner_compat_normalize: true,
    }
}

/// Describe the inner session as a `cargo lihaaf` command line, each
/// word quoted for a POSIX shell, for the §3.3 envelope's
/// `commands.lihaaf` field. It is a description, not a command to
/// replay: the inner session runs in-process with the fixtures compat
/// discovered, their staged snapshots, and compat normalization, which
/// no command line selects, and its `--filter` words stand for the
/// `--compat-filter` selection.
///
/// `overlay_manifest` is always under `compat_root` (it is staged at
/// `<compat_root>/target/lihaaf-overlay/Cargo.toml`); the manifest
/// path is relativized against `compat_root` before serialization so
/// the envelope's `commands.lihaaf` field never contains runner-specific
/// absolute paths. This satisfies the §3.3 determinism rule
/// (`docs/compatibility-plan.md §3.3`): different CI runners produce
/// byte-identical envelopes from the same crate checkout.
///
/// # Errors
///
/// [`Error::Io`] when `overlay_manifest` is not under `compat_root`. Both
/// derive from the canonical roots [`resolve_dual_root`] returns, and the
/// overlay is always staged under the member root, which lies inside the
/// workspace root, so this does not happen; it is reported rather than
/// assumed.
fn render_inner_command(
    args: &cli::CompatArgs,
    overlay_manifest: &Path,
    compat_root: &Path,
) -> Result<String, Error> {
    // Strip the compat_root prefix and convert to forward-slash form so the
    // envelope field is the same on every runner regardless of its absolute
    // checkout path (e.g. `/home/runner/work/...` vs `/workspace/local/...`).
    let rel_manifest = overlay_manifest.strip_prefix(compat_root).map_err(|_| {
        Error::io(
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "the staged overlay is not under the compat root `{}`",
                    compat_root.display()
                ),
            ),
            "rendering the inner lihaaf command",
            Some(overlay_manifest.to_path_buf()),
        )
    })?;
    let rel_manifest_str = crate::util::to_forward_slash(&rel_manifest.to_string_lossy());

    let mut parts: Vec<String> = vec![
        "cargo".into(),
        "lihaaf".into(),
        "--manifest-path".into(),
        rel_manifest_str,
    ];
    if args.inner_cli.bless {
        parts.push("--bless".into());
    }
    if args.inner_cli.no_cache {
        parts.push("--no-cache".into());
    }
    if args.inner_cli.list {
        parts.push("--list".into());
    }
    if args.inner_cli.quiet {
        parts.push("--quiet".into());
    }
    if args.inner_cli.verbose {
        parts.push("--verbose".into());
    }
    if args.inner_cli.use_symlink {
        parts.push("--use-symlink".into());
    }
    if args.inner_cli.keep_output {
        parts.push("--keep-output".into());
    }
    if let Some(j) = args.inner_cli.jobs {
        parts.push("--jobs".into());
        parts.push(j.to_string());
    }
    for s in &args.inner_cli.suite {
        parts.push("--suite".into());
        parts.push(s.clone());
    }
    for f in &args.compat_filter {
        parts.push("--filter".into());
        parts.push(f.clone());
    }
    Ok(shell_words(&parts))
}

/// Render the baseline argv for the §3.3 envelope: each word quoted for a
/// POSIX shell (see [`crate::command_line::quote`]), so a word holding a
/// space or quote stays one word, and the line, run in the compat root
/// without `TRYBUILD` in the environment, is the command that ran. The
/// baseline itself spawns the argv with no shell, and without `TRYBUILD`
/// (§3.1); tooling that re-executes it should read the structured argv
/// the baseline sidecar records, not parse this string.
fn render_argv(argv: &[String]) -> String {
    shell_words(argv)
}

/// `words` as one line, each quoted for a POSIX shell.
fn shell_words(words: &[String]) -> String {
    words
        .iter()
        .map(|word| crate::command_line::quote(std::ffi::OsStr::new(word)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The inner session's error when the manifest leaves it nothing to run:
/// `CONFIG_INVALID`, as a session that selects no fixture ends, naming
/// what was recognized and why none of it runs.
fn nothing_to_run(converted: &fixture_convert::ConversionManifest) -> Error {
    let recognized = converted.fixtures.len();
    let unsupported = converted
        .fixtures
        .iter()
        .filter(|f| matches!(f.excluded, Some(fixture_convert::Exclusion::Unsupported(_))))
        .count();
    let problem = if recognized == 0 {
        "compat mode recognized no trybuild fixture to run.".to_string()
    } else {
        format!(
            "none of the {recognized} trybuild fixture{} compat mode recognized runs: {unsupported} \
             unsupported, {} not selected by --compat-filter.",
            if recognized == 1 { "" } else { "s" },
            recognized - unsupported
        )
    };
    crate::error::ConfigDiagnostic::new(
        problem,
        "a comparison that runs no fixture would look like one that found no difference.",
        "check the report's `errors` (unrecognized registrations, unsupported fixtures) and \
         `excluded_fixtures`, and adjust `--compat-filter`.",
    )
    .into_error()
}

/// The exit code the inner session ends with, as `cargo lihaaf` would
/// exit: a report's most severe verdict or outcome
/// ([`crate::session::Report::exit_code`] — an unfinished fixture is
/// `WORKER_CRASHED`, cleanup residue `CLEANUP_RESIDUE`), or the error's
/// ([`Error::exit_code`] — an interrupted session's outcome, a session
/// that stopped before any fixture its outcome's, any other error
/// `CONFIG_INVALID`).
fn inner_exit_code(result: &Result<crate::session::Report, Error>) -> i32 {
    let code = match result {
        Ok(report) => report.exit_code(),
        Err(error) => error.exit_code(),
    };
    i32::from(code as u8)
}

/// The `errors[]` entry for a baseline that did not exit with a status of
/// its own (see [`baseline::BaselineResult::termination`]), or `None`.
///
/// Such a baseline may have stopped before trybuild printed every result
/// — killed after it printed a failing fixture, say — so what it printed
/// is no comparison: its exit code (`-1` for a signal) is no failure
/// status either side's results explain.
fn baseline_termination_error(
    baseline: &baseline::BaselineResult,
) -> Option<report::EnvelopeError> {
    let how = baseline.termination.as_deref()?;
    Some(report::EnvelopeError {
        error_type: "baseline_terminated".into(),
        fixture: None,
        file: String::new(),
        line: 0,
        detail: format!(
            "the baseline did not finish ({how}), so trybuild may not have printed every result \
             and the comparison cannot score"
        ),
    })
}

/// Assemble the “diagnostic side-channel” entries for the §3.3 envelope's
/// `errors[]` field — toolchain-capture failure, discovery-unrecognized
/// items, and the inner-session error (if any).
///
/// Deliberately does NOT take `baseline_result.unknown_count`. That
/// counter (`results.baseline.unknown_count`) includes every libtest
/// result line — the `#[test]` wrapper's, present on every trybuild run —
/// so an error per unknown line would make every run unscoreable. A
/// recognized fixture without a baseline result is reported per fixture
/// by the join instead (`baseline_fixture_unknown`), with the reason.
///
/// Cleanup-finalize errors are appended by the caller — `finalize`
/// consumes the [`cleanup::CleanupGuard`] and its result is bound up
/// with the envelope's `generated_paths` vector, which is built in the
/// same expression.
fn assemble_diagnostic_errors(
    toolchain_capture_error: Option<String>,
    discovery_unrecognized: &[discovery::DiscoveryUnrecognized],
    inner_session_error: Option<String>,
    compat_root: &Path,
) -> Vec<report::EnvelopeError> {
    let mut errors: Vec<report::EnvelopeError> = Vec::new();
    if let Some(detail) = toolchain_capture_error {
        errors.push(report::EnvelopeError {
            error_type: "toolchain_capture_failed".into(),
            fixture: None,
            file: String::new(),
            line: 0,
            detail,
        });
    }
    for unrecog in discovery_unrecognized {
        errors.push(report::EnvelopeError {
            error_type: "discovery_unrecognized".into(),
            fixture: None,
            file: crate::util::relative_to(&unrecog.file, compat_root)
                .unwrap_or_else(|err| err.non_absolute_path()),
            line: u32::try_from(unrecog.line).unwrap_or(u32::MAX),
            detail: unrecog.detail.clone(),
        });
    }
    if let Some(detail) = inner_session_error {
        errors.push(report::EnvelopeError {
            error_type: "lihaaf_session_failed".into(),
            fixture: None,
            file: String::new(),
            line: 0,
            detail,
        });
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;

    fn result_with(verdict: crate::verdict::Verdict) -> crate::verdict::FixtureResult {
        crate::verdict::FixtureResult::new("tests/ui/x.rs", verdict, 0)
    }

    fn report_with(results: Vec<crate::verdict::FixtureResult>) -> crate::session::Report {
        crate::session::Report {
            results,
            cleanup_residue: false,
            wall_ms: 0,
            suites_run: vec!["default".to_string()],
            unfinished: Vec::new(),
        }
    }

    /// The inner exit code is the one `cargo lihaaf` would exit with —
    /// the most severe verdict or outcome — not a 0/1 summary: the driver
    /// reported a crashed or timed-out fixture as 1, a blessed one as a
    /// failure (1), and a report with cleanup residue as 0.
    #[test]
    fn the_inner_exit_code_keeps_the_report_severity() {
        use crate::exit::ExitCode;
        let code = |verdicts: Vec<crate::verdict::Verdict>, residue: bool| {
            let mut report = report_with(verdicts.into_iter().map(result_with).collect());
            report.cleanup_residue = residue;
            inner_exit_code(&Ok(report))
        };
        let blessed = crate::verdict::Verdict::Blessed {
            snapshot_path: "/staged/x.stderr".into(),
        };
        assert_eq!(code(vec![blessed], false), 0);
        assert_eq!(
            code(
                vec![
                    crate::verdict::Verdict::Ok,
                    crate::verdict::Verdict::WorkerCrashed {
                        cause: "signal: 9".into()
                    }
                ],
                false
            ),
            i32::from(ExitCode::WorkerCrashed as u8)
        );
        assert_eq!(
            code(vec![crate::verdict::Verdict::Timeout], false),
            i32::from(ExitCode::Timeout as u8)
        );
        assert_eq!(
            code(vec![crate::verdict::Verdict::Ok], true),
            i32::from(ExitCode::CleanupResidue as u8)
        );
        let mut unfinished = report_with(Vec::new());
        unfinished
            .unfinished
            .push(crate::verdict::UnfinishedFixture {
                suite: "default".into(),
                relative_path: "tests/ui/x.rs".into(),
                reason: crate::verdict::Unfinished::NotStarted,
                cleanup_failure: None,
            });
        assert_eq!(
            inner_exit_code(&Ok(unfinished)),
            i32::from(ExitCode::WorkerCrashed as u8)
        );
    }

    /// An interrupted session's exit code is its outcome's; a session that
    /// never ran a fixture exits with its outcome's code, or
    /// `CONFIG_INVALID` for any other error.
    #[test]
    fn the_inner_exit_code_of_a_failed_session_is_its_error_code() {
        use crate::exit::ExitCode;
        let outcome = crate::error::Outcome::CrateLoadFailed {
            suite: "default".to_string(),
            fixture: "tests/ui/y.rs".to_string(),
            cause: crate::error::CrateLoadCause::MissingCrate,
            diagnostics: "error[E0463]: can't find crate for `consumer`".to_string(),
        };
        let interrupted = Error::Interrupted {
            outcome,
            report: Box::new(report_with(vec![result_with(crate::verdict::Verdict::Ok)])),
            concurrent: None,
        };
        assert_eq!(
            inner_exit_code(&Err(interrupted)),
            i32::from(ExitCode::CrateLoadFailed as u8)
        );
        let drift = Error::Session(crate::error::Outcome::ToolchainDrift {
            original: "a".into(),
            current: "b".into(),
        });
        assert_eq!(
            inner_exit_code(&Err(drift)),
            i32::from(ExitCode::ToolchainDrift as u8)
        );
        let io = Error::io(std::io::Error::other("gone"), "reading", None);
        assert_eq!(
            inner_exit_code(&Err(io)),
            i32::from(ExitCode::ConfigInvalid as u8)
        );
    }

    /// Build a minimal `CompatArgs` with the inner Cli `compat` flag set
    /// so the contract precondition for `build_inner_cli` is satisfied.
    /// Every field on `CompatArgs` and the inner `Cli` is set to the
    /// posture an empty `cargo lihaaf --compat --compat-root /tmp --compat-report /tmp/r.json`
    /// invocation would produce.
    /// A dual root for `workspace` and `member` (equal for a single
    /// crate), as `resolve_dual_root` returns one.
    fn dual_root(workspace: &Path, member: &Path) -> overlay::DualRoot {
        overlay::DualRoot {
            workspace_root: workspace.to_path_buf(),
            workspace_root_manifest: workspace.join("Cargo.toml"),
            member_root: member.to_path_buf(),
            member_manifest: member.join("Cargo.toml"),
            workspace_member_context: None,
        }
    }

    /// Whether acquiring `root`'s run locks has to wait for `held` to be
    /// released: it is attempted on another thread while `held` lives.
    fn waits_for(held: Vec<crate::lock::SessionLock>, root: overlay::DualRoot) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let contender = std::thread::spawn(move || {
            let locks = acquire_run_locks(&root).unwrap();
            tx.send(()).unwrap();
            drop(locks);
        });
        let waited = rx
            .recv_timeout(std::time::Duration::from_millis(300))
            .is_err();
        drop(held);
        contender.join().unwrap();
        waited
    }

    /// Two compat runs on one checkout take turns: the overlay, converted
    /// fixtures, and baseline sidecar have fixed locations, and a run used
    /// to replace them while another compiled from them. Another spelling
    /// of the root (through a symbolic link) resolves to the same lock.
    #[cfg(unix)]
    #[test]
    fn compat_runs_on_one_checkout_take_turns_through_any_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("crate");
        std::fs::create_dir_all(&root).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let canonical = |path: &Path| canonical_dir(path, "a test root").unwrap();

        let held = acquire_run_locks(&dual_root(&canonical(&root), &canonical(&root))).unwrap();
        assert!(waits_for(
            held,
            dual_root(&canonical(&alias), &canonical(&alias))
        ));
        assert!(root.join("target/.lihaaf-compat.lock").is_file());
    }

    /// Runs for two members of one workspace share its baseline sidecar,
    /// so they take turns on the workspace root's lock; runs on unrelated
    /// checkouts do not wait for each other.
    #[test]
    fn compat_runs_sharing_a_workspace_root_take_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        for member in ["a", "b"] {
            std::fs::create_dir_all(workspace.join(member)).unwrap();
        }
        let held = acquire_run_locks(&dual_root(&workspace, &workspace.join("a"))).unwrap();
        assert!(waits_for(held, dual_root(&workspace, &workspace.join("b"))));

        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let held = acquire_run_locks(&dual_root(&workspace, &workspace.join("a"))).unwrap();
        assert!(!waits_for(held, dual_root(&other, &other)));
    }

    /// A `--compat-root` spelled through a symbolic link and `..` used to
    /// stay lexical while the overlay path was canonical, so rendering the
    /// envelope's inner command panicked. Every root is now canonical.
    #[cfg(unix)]
    #[test]
    fn compat_roots_are_canonical_whatever_the_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("crate");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&root, tmp.path().join("alias")).unwrap();
        let mut args = neutral_compat_args();
        args.compat_root = tmp.path().join("alias/sub/..");
        let dual = resolve_dual_root(&args).unwrap();
        let canonical = root.canonicalize().unwrap();
        assert_eq!(dual.workspace_root, canonical);
        assert_eq!(dual.member_root, canonical);
        assert_eq!(dual.member_manifest, canonical.join("Cargo.toml"));

        let overlay_manifest = overlay::staged_overlay_dir(&canonical).join("Cargo.toml");
        let command = render_inner_command(&args, &overlay_manifest, &dual.workspace_root).unwrap();
        assert!(
            command.contains("--manifest-path target/lihaaf-overlay/Cargo.toml"),
            "{command}"
        );
        // A path outside the root is reported, not a panic.
        render_inner_command(&args, Path::new("/elsewhere/Cargo.toml"), &canonical).unwrap_err();
    }

    fn neutral_compat_args() -> cli::CompatArgs {
        cli::CompatArgs {
            compat_root: PathBuf::from("/tmp/lihaaf-build-inner-cli-test-root"),
            compat_report: PathBuf::from("/tmp/lihaaf-build-inner-cli-test-report.json"),
            compat_cargo_test_argv: vec!["cargo".to_string(), "test".to_string()],
            compat_manifest: None,
            compat_package: None,
            compat_commit: None,
            compat_filter: Vec::new(),
            compat_trybuild_macro: Vec::new(),
            inner_cli: Cli {
                bless: false,
                compat: true,
                compat_cargo_test_argv: None,
                compat_commit: None,
                compat_filter: Vec::new(),
                compat_manifest: None,
                compat_package: None,
                compat_report: Some(PathBuf::from(
                    "/tmp/lihaaf-build-inner-cli-test-report.json",
                )),
                compat_root: Some(PathBuf::from("/tmp/lihaaf-build-inner-cli-test-root")),
                compat_trybuild_macro: Vec::new(),
                filter: Vec::new(),
                jobs: None,
                suite: Vec::new(),
                no_cache: false,
                manifest_path: None,
                list: false,
                quiet: false,
                verbose: false,
                use_symlink: false,
                keep_output: false,
                inner_compat_normalize: false,
            },
        }
    }

    #[test]
    fn compat_warns_about_the_normalization_keys_it_does_not_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname = \"x\"\n\n[package.metadata.lihaaf]\n\
             strip_lines = [\"note: banner\"]\n\n[[package.metadata.lihaaf.suite]]\n\
             name = \"spatial\"\nextra_substitutions = []\n",
        )
        .unwrap();
        let warning = ignored_normalization_keys_warning(&manifest).unwrap();
        assert!(
            warning.starts_with(
                "--compat does not apply `strip_lines`, suite \"spatial\" `extra_substitutions` \
                 from"
            ),
            "{warning}"
        );

        std::fs::write(
            &manifest,
            "[package]\nname = \"x\"\n\n[package.metadata.lihaaf]\ndylib_crate = \"x\"\n",
        )
        .unwrap();
        assert_eq!(ignored_normalization_keys_warning(&manifest), None);
        assert_eq!(
            ignored_normalization_keys_warning(&tmp.path().join("missing.toml")),
            None
        );
    }

    #[test]
    fn build_inner_cli_sets_inner_compat_normalize_true() {
        // The compat driver's inner session needs the §3.2.2 short-$CARGO
        // rewrite. `build_inner_cli` is the single seam responsible for
        // setting the hidden `inner_compat_normalize` flag on the inner
        // Cli; `session::run` then reads that flag and constructs the
        // `NormalizationContext` with `compat_short_cargo = true`. If
        // this assertion regresses, compat snapshots expecting
        // `$CARGO/<crate>-<ver>/...` will mismatch as
        // `$CARGO/registry/...` strings without any other diagnostic.
        let args = neutral_compat_args();
        let overlay_manifest =
            PathBuf::from("/tmp/lihaaf-build-inner-cli-test/target/lihaaf-overlay/Cargo.toml");
        let inner = build_inner_cli(&args, &overlay_manifest);
        assert!(
            inner.inner_compat_normalize,
            "compat driver must set inner_compat_normalize=true so the inner session's \
             NormalizationContext.compat_short_cargo is true",
        );
        // And the outer compat flag must be cleared on the inner Cli —
        // the inner session is a regular run that happens to have
        // the compat normalizer flag set.
        assert!(
            !inner.compat,
            "inner Cli must have `compat: false` so the inner session does NOT recurse into \
             the compat driver",
        );
    }

    #[test]
    fn normalization_context_reads_inner_compat_normalize() {
        // The session-construction path is
        // `NormalizationContext::new(...).with_compat_short_cargo(cli.inner_compat_normalize)`.
        // This test asserts the builder produces the expected flag
        // value for both inputs so the plumbing seam in `session::run`
        // cannot regress silently. A renamed flag, a typo'd `true`/`false`,
        // or an inverted builder argument bites here.
        //
        // The three adopter-defined normalizer override keys
        // (`extra_substitutions`, `strip_lines`, `strip_line_prefixes`)
        // are intentionally NOT chained here. The compat driver
        // synthesizes `[package.metadata.lihaaf]` entirely and does not
        // surface adopter TOML into the inner session, so there is no
        // Suite-level value to forward.
        let ctx_compat =
            crate::normalize::NormalizationContext::new(PathBuf::from("/p"), PathBuf::from("/r"))
                .with_compat_short_cargo(true);
        assert!(
            ctx_compat.compat_short_cargo,
            "with_compat_short_cargo(true) must set the flag",
        );
        let ctx_non_compat =
            crate::normalize::NormalizationContext::new(PathBuf::from("/p"), PathBuf::from("/r"))
                .with_compat_short_cargo(false);
        assert!(
            !ctx_non_compat.compat_short_cargo,
            "with_compat_short_cargo(false) must clear the flag (mirrors the default)",
        );
    }

    /// **Diagnostic-errors do NOT couple to `baseline.unknown_count`.**
    /// A positive `unknown_count` must not push a `baseline_unknown`
    /// entry into `envelope.errors[]`. Every
    /// trybuild adopter run produces `unknown_count >= 1` (the libtest
    /// wrapper line), so any gate that keys off `errors.is_empty()`
    /// would always block. This test pins the invariant in the function
    /// signature: `assemble_diagnostic_errors` does not take a
    /// `unknown_count` input, so the only way to regress this is a
    /// deliberate refactor that re-introduces the parameter. The
    /// `unknown_count` value still flows into the envelope at
    /// `results.baseline.unknown_count` for operator visibility.
    #[test]
    fn assemble_diagnostic_errors_ignores_baseline_unknown_count() {
        let errors = assemble_diagnostic_errors(
            None,                          // toolchain capture clean
            &[],                           // no discovery_unrecognized
            None,                          // inner session clean
            Path::new("/tmp/compat-root"), // path used only for forward-slash mapping
        );
        assert!(
            errors.is_empty(),
            "with no toolchain / discovery / session errors, errors[] must be \
             empty regardless of how many baseline `unknown_count` lines the \
             libtest parser saw; got {errors:?}",
        );
        // Belt-and-braces: no entry of type `baseline_unknown` may ever
        // appear in the assembled vec. A future refactor that wires
        // unknown_count back into the assembler would fail this even if
        // the call above somehow stayed empty.
        assert!(
            !errors.iter().any(|e| e.error_type == "baseline_unknown"),
            "no `baseline_unknown` entry may appear in errors[]; the field \
             lives in results.baseline.unknown_count as a diagnostic counter"
        );
    }

    /// The baseline line quotes each argv word, so one holding a space,
    /// a quote, or `$` stays one word, and plain words stay as written.
    #[test]
    fn render_argv_quotes_each_word() {
        let argv = ["cargo", "test", "--test", "ui tests", "it's", "$HOME"].map(String::from);
        assert_eq!(
            render_argv(&argv),
            "cargo test --test 'ui tests' 'it'\\''s' '$HOME'"
        );
        assert_eq!(render_argv(&["cargo".into(), "test".into()]), "cargo test");
    }

    /// **`render_inner_command` produces a repo-relative `--manifest-path`.**
    ///
    /// This pins the §3.3 determinism rule: the envelope's `commands.lihaaf`
    /// field must not contain runner-specific absolute paths.  Two calls with
    /// the same repo layout but different `compat_root` absolute prefixes must
    /// produce byte-identical `--manifest-path` values.
    ///
    /// Without the relativization fix, `overlay_manifest.to_string_lossy()` is
    /// used directly — producing runner-specific
    /// `/.../target/lihaaf-overlay/Cargo.toml` paths. This test would
    /// fail without the repo-relative rendering.
    #[test]
    fn render_inner_command_manifest_path_is_repo_relative() {
        // Two hypothetical compat_root values with the same repo layout but
        // different absolute prefixes — simulates two different CI runners
        // that checked out at different absolute paths.
        let compat_root_a = PathBuf::from("/home/runner/work/my-crate");
        let compat_root_b = PathBuf::from("/workspace/local/my-crate");

        // The overlay is staged at `<compat_root>/target/lihaaf-overlay/Cargo.toml`
        // on both runners.
        let overlay_a = compat_root_a
            .join("target")
            .join("lihaaf-overlay")
            .join("Cargo.toml");
        let overlay_b = compat_root_b
            .join("target")
            .join("lihaaf-overlay")
            .join("Cargo.toml");

        let args = neutral_compat_args();

        let cmd_a = render_inner_command(&args, &overlay_a, &compat_root_a).unwrap();
        let cmd_b = render_inner_command(&args, &overlay_b, &compat_root_b).unwrap();

        // The two strings must be identical (byte-for-byte) — no runner-specific
        // prefix leaks into the envelope.
        assert_eq!(
            cmd_a, cmd_b,
            "commands.lihaaf must be runner-independent; \
             runner A: `{cmd_a}`\nrunner B: `{cmd_b}`"
        );

        // The `--manifest-path` value must not be an absolute path.
        assert!(
            !cmd_a.contains("/home/"),
            "commands.lihaaf must not contain an absolute path; got `{cmd_a}`"
        );

        // The `--manifest-path` value must be the canonical repo-relative form.
        assert!(
            cmd_a.contains("target/lihaaf-overlay/Cargo.toml"),
            "commands.lihaaf must contain the repo-relative manifest path; got `{cmd_a}`"
        );
    }

    /// **`assemble_diagnostic_errors` preserves the historical ordering**
    /// across the three live entry kinds: `toolchain_capture_failed`,
    /// `discovery_unrecognized`, `lihaaf_session_failed`. Cleanup-failed
    /// is appended by the caller after `guard.finalize()` and lives
    /// outside this helper. The §3.3 schema sorts `errors[]` by
    /// `(file, line, error_type)` at the writer, so this ordering only
    /// matters for in-memory traversal — but pinning it makes the
    /// helper's contract obvious to future readers.
    #[test]
    fn assemble_diagnostic_errors_orders_kinds_by_source_seam() {
        let unrec = discovery::DiscoveryUnrecognized {
            file: PathBuf::from("/tmp/compat-root/tests/ui.rs"),
            line: 7,
            detail: "non-literal arg".into(),
        };
        let errors = assemble_diagnostic_errors(
            Some("rustup spawn failed".into()),
            std::slice::from_ref(&unrec),
            Some("inner panicked".into()),
            Path::new("/tmp/compat-root"),
        );
        let types: Vec<&str> = errors.iter().map(|e| e.error_type.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "toolchain_capture_failed",
                "discovery_unrecognized",
                "lihaaf_session_failed",
            ],
            "in-memory order is toolchain → discovery → session; got {types:?}"
        );
    }
}
