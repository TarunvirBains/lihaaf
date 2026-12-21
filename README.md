# lihaaf

`lihaaf` is a fast compile-fail and compile-pass test harness for Rust proc
macros — a faster `trybuild`-style workflow for proc-macro crates with many
compile-fail / compile-pass fixtures.

## Why lihaaf?

`lihaaf` ("quilt"; Urdu and Punjabi, also written ਲਿਹਾਫ਼ in Gurmukhi) was inspired by
[Trybuild](https://github.com/dtolnay/trybuild) but driven by a need for
quick iteration: the compile-fail/compile-pass fixture style `trybuild` made
practical, combined with a build model that keeps adding fixtures cheap.

`lihaaf` is a CLI proc-macro test harness for Rust. It builds the consumer
crate as a dynamic library once per session, then dispatches each fixture to
`rustc` individually, linking the prebuilt dylib via `--extern`. For larger
fixture suites this usually means seconds instead of minutes, because fixtures
share that one build.

There's a short companion document in [`docs/spec/lihaaf.md`](docs/spec/lihaaf.md).
Most of the code aims to stay readable first, not process-centric.

## lihaaf vs trybuild

`trybuild` is the mature default for compile-fail / compile-pass testing in
Rust. `lihaaf` is for proc-macro authors who want faster iteration when their
fixture corpus grows — it builds the macro crate into a dylib once and
dispatches per-fixture rustc invocations against it, so adding the N+1th
fixture stays cheap.

**Measured adopter result** — `djogi-macros`, 237 fixtures (99 compile_pass,
138 compile_fail), one validation pass:

| Run | Fixtures | Wall-clock | Compared with trybuild |
|---|---|---|---|
| trybuild, the main suite | the same source corpus | 1942.56 s (about 32 min) | — |
| `cargo lihaaf` (full sweep) | 237 OK | 31.8 s | about 61× faster |
| `cargo lihaaf --filter compile_pass` | 99 OK | 27.5 s | — |
| `cargo lihaaf --filter compile_fail` | 138 OK | 15.0 s | — |

These numbers were measured on 2026-05-11 with lihaaf's 0.1.0 alpha (first
published in the README of 0.1.0-alpha.2), on the 237 fixtures
`djogi-macros` had then; they are not measurements of this release. The
compile_fail run followed blessing lihaaf-owned snapshots, and the existing
trybuild fallback still passed on the same source corpus
(`trybuild_spatial_tests`: 1/1; `trybuild_tests`: 34/34). Exact timings
depend on hardware, target-dir state, and fixture shape; the important
result is that lihaaf preserves the compile-fail/compile-pass workflow while
making local iteration practical on large proc-macro suites.

> **Migrating an existing trybuild suite?** See [`docs/migrating-from-trybuild.md`](docs/migrating-from-trybuild.md) for the step-by-step playbook. To compare lihaaf with an existing trybuild suite first, [compat mode](#compat-mode) (`cargo lihaaf --compat`, experimental) runs both and reports where they differ.

## Compile-fail tests

Place fixtures in `tests/lihaaf/compile_fail/`. Each `.rs` file is a
standalone Rust snippet expected to fail compilation. lihaaf compares the
normalized stderr output against a `.stderr` snapshot file with the same
stem. Run `cargo lihaaf --bless` the first time to write the snapshots.

## Compile-pass tests

Place fixtures in `tests/lihaaf/compile_pass/`. Each `.rs` file must compile
successfully when linked against the consumer crate's dylib. lihaaf reports
`OK` for each one that does and `EXPECTED_PASS_BUT_FAILED` for any that does
not.

A fixture's file name need not be a crate name. rustc names each fixture's
crate after its file stem (a `-` read as `_`) and refuses a stem that is no
crate name, such as `a.b` or `with space`; for such a fixture lihaaf passes a
crate name of its own, the stem with every character other than a letter, a
digit, or `_` replaced by `_` (`a_b`), unless a `#![crate_name]` attribute at
the fixture's crate root names the crate. A mention of `crate_name` anywhere
else, in a comment or a string, names nothing.

## Proc macro test harness

lihaaf is purpose-built for proc-macro crates. The consumer crate is compiled
once as a `dylib` (`cargo rustc --crate-type=dylib`); every fixture
invocation then links that prebuilt dylib via `--extern`. This means:

- Proc-macro expansion runs against the real compiled macro implementation —
  no mocking, no simulation.
- Adding a new fixture does not re-invoke the macro-crate build.
- Multi-suite support lets you test the same macro with different Cargo
  feature subsets in a single session.

## Quick start

In the consumer crate's `Cargo.toml`:

```toml
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros"]
features = ["testing"]
dev_deps = ["serde", "serde_json"]
# Optional. Use when fixtures import crates from `dev_deps` directly and
# those crates must be built before the per-fixture rustc loop.
build_targets = ["tests"]
edition = "2021"
# Suppress rustc lints on each per-fixture invocation (forwarded as `-A<lint>`;
# each entry is a lint name, such as "dead_code" or "clippy::needless_collect").
# Common entries: unused_imports and dead_code, which fire under
# lihaaf's bare-rustc invocation when fixtures share scaffolding with the
# main crate. Other entries (e.g. unexpected_cfgs) become active when
# rustc is invoked with --check-cfg; today lihaaf does not pass --check-cfg.
allow_lints = ["unused_imports", "dead_code"]
# Note: allow_lints inherits from the default suite when omitted on a named suite.
# Optional — literal-substring substitutions applied after built-in path placeholders.
# extra_substitutions = [{ from = "/nix/store/...", to = "$NIX_STORE" }]
# Optional — drop full lines that exactly match any of these strings.
# strip_lines = ["For more information about this error, try `rustc --explain E0308`"]
# Optional — drop full lines that begin with any of these prefixes.
# strip_line_prefixes = ["note: this error originates from"]
```

`dylib_crate` (and `extern_crates[0]`) is the package's name, its
`[package] name`; fixtures import the crate under its library name — the
`[lib] name`, or the package name with `-` written `_` — exactly as a crate
depending on it would. A package `widget-tools` with
`[lib] name = "widget_core"` is configured as `dylib_crate = "widget-tools"`
and imported as `use widget_core::...`.

An `extern_crates` / `dev_deps` entry naming one of the crate's
declared dependencies receives exactly the build Cargo gave that
declaration, read from the suite build's `Cargo.lock`, or none: a
declaration the build does not compile — an optional dependency its
features leave off, one declared for another platform than the host — is
`CONFIG_INVALID` naming why, even when another dependency brings a
library of the same name into the build. A registry or git declaration
receives only a build from the source it names, or the build a `[patch]`
in the workspace root's `Cargo.toml` puts in its place: two declarations
of one package from different sources (crates.io and a git fork, two
repositories) never receive each other's builds. lihaaf reads `[patch]`
only from that manifest; a dependency that a `[patch]` in Cargo
configuration, or one keyed by an alternate registry's name, redirected
is `CONFIG_INVALID`.

Layout:

```
your-crate/
├── Cargo.toml
├── src/lib.rs
└── tests/
    └── lihaaf/
        ├── compile_fail/
        │   ├── bad_attr.rs
        │   └── bad_attr.stderr
        └── compile_pass/
            └── happy_path.rs
```

Run:

```bash
cargo lihaaf
```

The first invocation builds the dylib (~10–20 s). Subsequent
invocations reuse the dylib and dispatch fixtures in parallel
(typically a 200-fixture sweep finishes in 10–20 seconds, even on a
laptop).

## Common flags

| Flag | Purpose |
|---|---|
| `--bless` | Overwrite `.stderr` snapshots whose normalized output differs. Equivalent: `LIHAAF_OVERWRITE=1`. |
| `--filter <substr>` | Run only fixtures whose relative path contains the substring (multiple flags OR'd). |
| `-j <n>` / `--jobs <n>` | Override worker parallelism. The harness still applies the RAM cap on top. |
| `--suite <NAME>` | Limit the run to the named suite(s) (repeatable). Without `--suite`, every defined suite runs in declared metadata order. See "Multi-suite". |
| `--list` | Print the fixtures that would run and exit, without building the dylib. Composable with `--filter`; for CI sharding. |
| `--no-cache` | Force a fresh build: remove every suite's manifest, build directory (`target/lihaaf-build[-<suite>]`), and fixture dependency directory (`target/lihaaf/deps[-<suite>]`) first — each directory, with everything in it, only if it holds lihaaf's `.lihaaf-owned` file (see "Directories lihaaf manages"). |
| `--manifest-path <path>` | Override the consumer `Cargo.toml` location. |
| `--quiet` / `-q` | Suppress per-fixture progress; only show non-OK verdicts (`BLESSED` included), warnings, and the summary. |
| `--verbose` / `-v` | Print each fixture's `rustc` command — one line you can paste into a POSIX shell to rerun it — + captured stderr. |
| `--use-symlink` | Skip the lihaaf-managed dylib copy; symlink instead. Saves disk + time, but unsafe under concurrent cargo activity. |
| `--keep-output` | Preserve per-fixture work directories after verdict capture. Local-development debugging only — never set in CI. |
| `--package <NAME>` / `-p <NAME>` | Compat-mode workspace-member selector. Required when `--compat-root` points at a workspace root that declares `[workspace]` without `[package]`. Single package per invocation. |

## Filtering fixtures

You can use the `--filter` flag to select a subset of fixtures to run by path substring. The filter matches case-sensitively against the relative path of the fixtures. A filter that matches none of the selected suites' fixtures stops the run with `CONFIG_INVALID` (exit 64) instead of passing with nothing tested.

### Examples

- **Single filter:** Run only fixtures whose path contains `compile_fail`:
  ```bash
  cargo lihaaf --filter compile_fail
  ```
- **Multiple filters (OR behavior):** Run fixtures whose path contains either `pass` or `fail` (multiple `--filter` flags are OR'd together):
  ```bash
  cargo lihaaf --filter pass --filter fail
  ```
- **Filter and list:** Combine `--filter` with `--list` to print all matched fixtures without building the dylib or invoking rustc:
  ```bash
  cargo lihaaf --filter parse --list
  ```

## Directories lihaaf manages

lihaaf writes only in its own directories: `target/lihaaf/`, `target/lihaaf-build[-<suite>]/`, the session's `target/lihaaf-session-<random>/`, the `.stderr` snapshots beside your fixtures, and in compat mode the staged overlay. A `target` directory that is itself a symbolic link (to another disk, say) works as before.

lihaaf writes a `.lihaaf-owned` file, containing the line `lihaaf created this directory and may delete it, with everything in it.`, into each directory it keeps between runs or removes on its own: `target/lihaaf/` with its `cargo-probe/` and `deps[-<suite>]/`, each `target/lihaaf-build[-<suite>]/` with the staged suite workspace in it, each session directory with each fixture's work directory in it, and in compat mode the staged overlay and the staged fixture tree. The directories inside those, lihaaf's and Cargo's, hold no such file of their own: they go with the directory that holds them.

**What lihaaf guarantees.** It never deletes a directory with its contents, and never writes into one, at one of its names unless that directory holds the `.lihaaf-owned` file; it refuses instead. Anything else at such a name — a directory without the file (yours, say), a symbolic link at `target/lihaaf` or `target/lihaaf-build`, a file — stops the run with exit code 64 naming the entry, before anything is written into it or deleted; nothing in it or behind it changes, with `--no-cache` too. Remove or rename the entry and run again.

**What it does not guarantee.** A directory that holds the file is lihaaf's, the way the target directory is Cargo's to `cargo clean`: lihaaf deletes it with everything in it, including files and directories you or another program put there after lihaaf created it. lihaaf does not track where the contents of its directories came from. The file guards against accidents, not against a program that writes it into a directory of its own, or that renames or replaces directories while lihaaf runs. lihaaf also stops a run when one of your fixture directories, packages, or path dependencies lies inside its directories, but that check is a best-effort second safeguard: it covers what it can read, and when Cargo cannot load a path dependency (one in a sparse checkout of its workspace, say) lihaaf warns and reads that package's own manifest, so the path dependencies it inherits with `workspace = true` go unchecked. Keep your own files out of `target/lihaaf*`.

lihaaf creates each of these directories complete, with its `.lihaaf-owned` file, under a temporary name and renames it into place. Where the filesystem has an exclusive rename (Linux's `RENAME_NOREPLACE`, macOS's `RENAME_EXCL`), a taken name is refused. On a filesystem without one (NFS, for example) and on other platforms, lihaaf checks that the name is free and then renames, so an entry that another program creates at the name in between can be replaced; on Unix only an empty directory can be.

A deletion removes everything else in the directory first, then the `.lihaaf-owned` file, then the directory. If it fails before the file's turn, the file is still there; if it fails after, lihaaf puts the file back; either way the directory stays lihaaf's, and deleting it again finishes the job. When lihaaf cannot put the file back, the error says so, and the directory must then be deleted by hand. A run killed between the file's removal and the directory's leaves an empty directory without the file: a later run that reaches it stops, saying that it is empty and that an interrupted deletion leaves one; delete it by hand.

**Upgrading from an earlier release:** releases before 0.3.0 wrote no `.lihaaf-owned` file, so the first run stops at the directories they left. Delete `target/lihaaf/` and `target/lihaaf-build*/` (and, in a checkout compat mode ran in, `target/lihaaf-overlay/`) once. A CI cache that restores `target/` from an earlier run brings them back: change its key, and any restore-key prefix that still matches the old caches, once.

## Symlink execution and safety (`--use-symlink`)

By default, `lihaaf` copies the prebuilt dynamic library (dylib) of the consumer crate into the suite's fixture dependency directory (`target/lihaaf/deps`, or `target/lihaaf/deps-<suite>` for a named suite) before running the per-fixture test loop, next to hard links of every other library fixtures may load. This isolates test execution from concurrent modifications in your target directory.

Setting the `--use-symlink` flag replaces this copy operation with a symbolic link:

- **Disk/Performance Trade-off:** Saves approximately 30 MB of disk space per test session and shaves off a few hundred milliseconds of overhead.
- **Safety Requirement:** When enabled, the caller guarantees that **no concurrent Cargo activity** (e.g. background IDE compilation, automatic `cargo check` on save, concurrent CI jobs, or manual builds in other terminals) will modify or rebuild items in the `target/` directory.
- **What stays protected:** only the managed dylib becomes a link to Cargo's file; the other libraries fixtures load are still hard links (or copies) in the fixture dependency directory, and lihaaf still refuses links planted at its own directories. The freshness check compares the dylib's bytes before each fixture either way.

> [!WARNING]
> If Cargo modifies the dylib in `target/` while the test loop is actively running, the symbolic link will resolve to a half-compiled or missing library, causing link errors or undefined behavior in parallel worker threads. Do not use `--use-symlink` in environments with active file watchers or concurrent build processes.

## Preserving output for debugging (`--keep-output`)

By default, `lihaaf` removes all temporary compilation work directories and generated staging files as soon as a fixture is evaluated. This prevents cluttering the disk.

If you pass `--keep-output`, `lihaaf` disables this automatic cleanup:

- **What is preserved:**
  - **Standard Mode:** Each fixture's work directory is preserved in the session's temporary directory under the target directory, `target/lihaaf-session-<random>/<n>-<suite>/<NNNN>-<stem>/`, where `<n>` is the suite's position in the metadata, `<NNNN>` the fixture's position in its suite's run, and `<stem>` the fixture's file stem (characters other than ASCII letters, digits, `-`, and `_` become `_`). Every rustc run compiles into its own `attempt-1/` (and `attempt-2/` after an out-of-memory retry) as the file `fixture`. lihaaf prints the session directory's path when the run ends.
  - **Compat Mode:** The staged manifest overlay (under `target/lihaaf-overlay/`), sidecar files, and the staged copies of the fixtures and their snapshots (under `target/lihaaf-overlay/target/lihaaf-compat-converted/`) are preserved in the worktree.
- **Debugging Use Cases:** If a test fails in an unexpected way, you can navigate to the preserved directories, inspect the compiled outputs, check dependency configurations, or manually copy and execute the `rustc` command-line invocation to diagnose the issue.

> [!CAUTION]
> `--keep-output` is designed as a local-development escape hatch only. **Never enable `--keep-output` in CI systems or automated scripts**, as it prevents cleanup and will leak temporary files and build artifacts, eventually exhausting disk space.

## Blessing snapshots

When you intentionally change a procedural macro's error output—or when a new `rustc` toolchain version alters how compiler diagnostics are formatted—your snapshot tests will fail because your saved `.stderr` files no longer match.

To overwrite your existing snapshots with the current compiler output:

```bash
cargo lihaaf --bless
```

**Why "bless"?** The term traces back to the Rust compiler's own UI testing. When rustc developers change error formatting across thousands of test fixtures, they don't edit them by hand. They pass `--bless` to the compiler's build system (`./x test --bless`), which instructs the test harness to trust the new compiler output and overwrite the old snapshots. Snapshot-testing libraries in the ecosystem—like trybuild and insta—adopted this design philosophy. lihaaf explicitly exposes `--bless` to keep workflows idiomatic for Rust developers. When you pass the flag, you are acting as the authority—consecrating the current compiler output as the new golden master.

**Hygiene check**: Always run `git diff` after blessing. Ensure the changed text aligns with your macro edits, rather than masking an unintended compiler regression or panic.

**Concurrent runs**: lihaaf writes a snapshot only while it is still the file the run compared against. Two runs blessing the same fixtures (for example with different `CARGO_TARGET_DIR`s) take turns per fixture directory; when one finds that the other already rewrote a snapshot, it leaves that snapshot alone, keeps the fixture's `SNAPSHOT_DIFF` / `SNAPSHOT_MISSING` verdict, and prints `lihaaf: warning: <fixture>: the snapshot was not blessed: <why>`, so run again to compare against the current file. Output that is not an account of the fixture's source (see "Verdicts and exit codes") or that is past the 100,000-line ceiling is never blessed. Snapshots must be regular files: a `.stderr` entry that is a symbolic link, a directory, or a FIFO stops the run as `CONFIG_INVALID`.

## Compat mode

`cargo lihaaf --compat` is a migration and validation workflow for proc-macro crates that already have a [trybuild](https://github.com/dtolnay/trybuild) fixture corpus.

**Compat mode is experimental.** It, its report schema, and its gate and pilot tooling are outside lihaaf's stability guarantees (see [Stability](#stability)) until it is declared stable, and every compat run starts with `lihaaf: warning: compat mode is experimental` on stderr. Known open compat items are tracked in the issue tracker.

### What it does

Compat mode runs both halves of the comparison:
- **Baseline capture:** It runs the existing trybuild suite via `cargo test` and captures the outcome.
- **lihaaf execution:** It discovers the trybuild fixtures from the AST — resolving each registration as trybuild does — creates an overlay manifest under `target/` without touching your code or `Cargo.toml`, runs lihaaf on exactly those fixtures, and captures the verdicts. Each fixture compiles where it lives, so its relative `mod` and `include!` files resolve as they do under trybuild; the snapshots it is compared with, and the ones `--bless` writes, are copies staged under `target/lihaaf-overlay/target/lihaaf-compat-converted/`, never your `.stderr` files. `--compat-filter <substr>` selects fixtures by their path in the checkout (`tests/ui/`); the others are listed in the report's `excluded_fixtures`.
- **Parity comparison:** It joins the two results fixture by fixture and writes a byte-deterministic report (`compat-report.json`): one `fixtures` entry per recognized fixture with trybuild's result, lihaaf's verdict, and the outcome (`match`, `mismatch`, `excluded`, or `incomplete`), and the totals, `mismatch_examples`, `excluded_fixtures`, and `errors` derived from those entries. Two fixtures whose results swapped are two mismatches even when the totals agree. Any `errors` entry — a fixture without a result on either side, a run that only listed fixtures, a fixture compat cannot run one-to-one — means the comparison is incomplete.

### When to use it

- **Pre-migration validation:** Before modifying your codebase, use compat mode to check how closely lihaaf's diagnostic output matches trybuild.
- **Cross-toolchain validation:** Run the compat comparison across multiple Rust compiler versions (e.g. stable, nightly) to measure and verify diagnostic stability before fully converting.
- **CI Gating:** Run compat mode in a pull request or CI environment to guarantee that no behavioral or diagnostic changes are introduced during migration.

### Basic workflow

1. **Invoke the compat runner:** Run `cargo lihaaf` with the `--compat` flag, specifying the root of the target crate and the path where you want the JSON report written:
   ```bash
   cargo lihaaf \
     --compat \
     --compat-root <PATH-TO-CRATE-CHECKOUT> \
     --compat-report compat-report.json
   ```
   Give the report a path of its own. Compat mode regenerates `target/lihaaf-overlay/` on every run and replaces whatever is at the report's path when the comparison ends, so a fixture, snapshot, or manifest inside `target/lihaaf-overlay/`, or a `--compat-report` naming one of the checkout's fixtures, their snapshots (also one trybuild has yet to write), its manifests or `Cargo.lock`, or one of compat mode's own files, stops the run with exit 64 before anything is written.
2. **Handle workspace members:** If the target crate is a member of a virtual Cargo workspace, you must specify the workspace root as the root, and select the package via the `-p` / `--package` flag:
   ```bash
   cargo lihaaf \
     --compat \
     --compat-root /path/to/workspace-root \
     --package my-crate \
     --compat-report compat-report.json
   ```
3. **Inspect the comparison report:** Parse and inspect the generated `compat-report.json`. Check `errors` first: an entry there means the comparison is incomplete, whatever the totals say. Then `mismatch_examples` (or the `fixtures` entries) show which fixtures differ and how. `cargo lihaaf --compat` exits 0 whenever it writes the report — the report is the result — so a script should delete an earlier report before the run and read the one the run wrote.
4. **Iterate:** `--bless` with `--compat` writes the compiler's output into the staged snapshot copies, never your `.stderr` files, so you can compare the two:
   ```bash
   cargo lihaaf --compat --compat-root . --compat-report compat-report.json --bless
   diff -r tests/ui target/lihaaf-overlay/target/lihaaf-compat-converted/tests/ui
   ```
   A blessed fixture still counts as a `snapshot_mismatch` when trybuild passed it, so blessing cannot turn a difference into a match, and the next run stages fresh copies of your snapshots. The staged copies name each fixture's directory `$DIR`, as lihaaf's own snapshots do, where trybuild's name it relative to the package (`tests/ui/foo.rs`), so `diff -r` also shows that rename; the comparison treats the two as the same.

See `docs/compatibility-plan.md` for the full compat-mode design.

## Multi-suite

Some adopters need to compile a SUBSET of their fixtures against a
DIFFERENT Cargo-feature set than the rest of the corpus — e.g. a
handful of `#[cfg(feature = "spatial")]`-gated compile-pass fixtures
that need `--features spatial` enabled, while the other ~233 fixtures
must continue to compile against the default no-feature set so
unrelated diagnostics stay deterministic.

Lihaaf supports this with named suites. The top-level
`[package.metadata.lihaaf]` table is always the implicit "default"
suite. Adopters add additional suites with
`[[package.metadata.lihaaf.suite]]` entries:

```toml
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros"]
fixture_dirs = ["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pass"]
features = []  # default suite: no Cargo features

[[package.metadata.lihaaf.suite]]
name = "spatial"
features = ["spatial"]
fixture_dirs = ["tests/lihaaf/compile_pass_spatial"]
```

Each suite triggers an independent dylib build with its own feature
set. lihaaf checks and builds every selected suite before running any
suite's fixtures, so a configuration or build error in any suite stops
the run before a fixture runs or a snapshot is blessed. Per-suite manifest paths (`target/lihaaf/manifest-<name>.json`)
and per-suite cargo target dirs (`target/lihaaf-build-<name>/`) keep
incremental caches isolated. `cargo lihaaf` (no `--suite`) runs every
defined suite in declared order; `cargo lihaaf --suite spatial`
restricts to the named subset.

`build_targets = ["tests"]` is the opt-in path for fixtures that import
crates listed in `dev_deps` directly. For that suite, lihaaf synthesizes
a temporary isolated suite workspace: the staged dylib package points at
the real source with an absolute `[lib].path` and emits both `rlib` and
`dylib`, while a synthetic collector package depends on the explicit
`dev_deps`. This is one Cargo resolver graph per suite, built with the
feature resolver, profiles, and patches of the workspace it stages (for
a package outside any workspace, its own). A path dependency from another
workspace that inherits values from it (`workspace = true`) cannot be
staged faithfully and is rejected. Suites that omit `build_targets` keep
the default dylib-only build path.

Constraints (validated before anything is built):
- Suite names must be `[A-Za-z0-9_-]` and not equal to `default`, and
  must differ in more than letter case (each suite's build directory and
  manifest are named after it, and a case-insensitive filesystem would
  merge them).
- `fixture_dirs` must be disjoint across suites (no shared snapshot files),
  including directories that are one directory on disk through a symbolic
  link or `..`; every suite is checked, whichever suites `--suite` selects.
- `compile_fail_marker` must be a non-empty part of a directory name (no
  `/` or `\`). A fixture directory reached through a symbolic link must
  agree with its target on whether the name contains the marker.
- Fixture directories must not lie inside lihaaf's own directories in the
  target directory (`target/lihaaf/`, `target/lihaaf-build*/`,
  `target/lihaaf-session-*/`), which lihaaf removes and recreates
  (`--no-cache` every suite's), in any letter case. Every suite's
  directories are checked — selected or not, whatever `--filter` keeps,
  holding fixtures, only helper modules, or nothing — and so are the
  package's own directory, every member of its workspace, and every
  package directory outside it that a path dependency names (a member's,
  or in turn such a package's, in any dependency table — also one whose
  `Cargo.toml` is a link to another package's), by where they are rather
  than how they are spelled; a fixture directory or path dependency
  lihaaf cannot inspect is an error. Compat mode adds every trybuild
  fixture it discovers, those its filter leaves out too. This check is a
  best-effort second safeguard: lihaaf removes only directories that hold
  its `.lihaaf-owned` file, each with everything in it, and the check
  covers only what it can read (see "Directories lihaaf manages").
- `dylib_crate` is not per-suite — one consumer crate per session.
- `features` does not inherit (a named suite that omits `features`
  gets `[]`, not the default suite's features).
- Each `features` entry is one Cargo feature: `"testing"` (fixtures see
  `#[cfg(feature = "testing")]`), or `"serde/derive"` for a feature of a
  dependency, which gives fixtures no cfg. A list in one entry
  (`["a,b"]`) is rejected; write `["a", "b"]`.
- `build_targets` does not inherit. A named suite that omits it gets
  `[]`, even if the default suite opts into `["tests"]`.
- Other keys (`extern_crates`, `dev_deps`, `edition`,
  `compile_fail_marker`, `fixture_timeout_secs`,
  `per_fixture_memory_mb`, `allow_lints`) inherit from the top-level
  table when omitted on a named suite.

See `docs/spec/lihaaf.md` §3.6 for the full design.

The spec companion documents every flag's behavior.

## Verdicts and exit codes

Every fixture that runs produces exactly one verdict. The run exits with the
most severe code from the fixture verdicts and session-level outcomes.

| Verdict | Exit code |
|---|---|
| `OK` / `BLESSED` | 0 |
| `EXPECTED_FAIL_BUT_PASSED`, `EXPECTED_PASS_BUT_FAILED`, `SNAPSHOT_DIFF` | 1 |
| `SNAPSHOT_MISSING` | 2 |
| `TIMEOUT` | 3 |
| `MEMORY_EXHAUSTED` | 4 |
| `WORKER_CRASHED` | 5 |
| `SNAPSHOT_DIFF_TOO_LARGE` | 6 |
| `MALFORMED_DIAGNOSTIC` | 7 |
| `CLEANUP_RESIDUE` | 8 |
| `CONFIG_INVALID` | 64 |
| `DYLIB_BUILD_FAILED` | 65 |
| `DYLIB_NOT_FOUND` | 66 |
| `TOOLCHAIN_DRIFT` | 67 |
| `CRATE_LOAD_FAILED` | 68 |

A command line lihaaf cannot use — an unknown flag, a missing value, a
`--compat*` flag without `--compat`, `--package` naming no workspace member
— prints its error and exits 2 before anything runs, as clap's usage errors
do (`--help` and `--version` exit 0). 2 is also `SNAPSHOT_MISSING`; a usage
error runs no fixture and prints no summary.

`DYLIB_BUILD_FAILED` (65) also covers a failing `cargo metadata --no-deps`.
lihaaf runs it before the first build, to find the target directory Cargo
uses for the package (`CARGO_TARGET_DIR`, `build.target-dir`, or the
workspace root's `target/`, where lihaaf's `target/lihaaf*` directories
live), and after each suite build, to read dependency declarations. The
message says what lihaaf was reading, and names the failing invocation
and Cargo's stderr; no fixture runs. lihaaf also runs it to read the
packages outside the workspace that path dependencies name; one Cargo
cannot read on its own (a sparse checkout of its workspace, say, whose
`members` names a directory that is not there) does not stop the run:
lihaaf reads the path dependencies its own manifest declares instead and
prints a `lihaaf: warning:` line naming the package.

`CONFIG_INVALID` also stops a run that would test less than the
configuration says: a `fixture_dirs` entry that does not exist (only the
default directories, used when `fixture_dirs` is omitted, may be
absent), a symlinked fixture, a `.stderr` snapshot whose `.rs` fixture is
gone, a suite whose directories hold no fixture, or a `--filter` that
matches nothing. lihaaf names each offending path. Other files in a
fixture directory (a README, `.gitkeep`) and subdirectories are not
fixtures and are left alone.

`CRATE_LOAD_FAILED` means a fixture's rustc showed that the fixture
environment lihaaf built is unusable: it could not load a crate lihaaf supplies
(the dylib crate, an `extern_crates` / `dev_deps` entry, one of their
dependencies, or a standard-library crate), it saw two different builds of one
crate, its linker failed or was missing, it could not write the fixture's
output, it could not link one copy of a crate (`cannot satisfy dependencies so
`std` only shows up once`), or it exited with an error before reporting any
diagnostic besides its closing summary. lihaaf supplies every crate a fixture
can see, so that output describes the environment, not the fixture: lihaaf
stops dispatching, prints the cause with matching advice, and never compares
the output against a snapshot or blesses it.

When `TOOLCHAIN_DRIFT` or `CRATE_LOAD_FAILED` stops a run while fixtures run,
no further fixture starts, the runs already active finish with their
verdicts, and lihaaf prints how many selected fixtures have no verdict and
why: not started, an environment failure, or an out-of-memory retry that did
not run. If one run hits both at once, the exit code is 68 and the drift is
printed after it. Rust callers get the same list in `Report::unfinished`.

Nothing else that is not an account of the fixture's source is compared or
blessed either. A run rustc did not finish is `WORKER_CRASHED`: an internal
compiler error (also beside ordinary errors), rustc unable to read the fixture
or refusing the crate name of its invocation, a successful exit that also
reports an error (its closing `aborting due to` summary alone included) or that
wrote no fixture binary, output lihaaf could not read to the end (a process
rustc started kept its stderr open), or a compile_fail run whose errors
normalization removes entirely, which an empty snapshot would match. rustc
output that is not UTF-8, or a line of it that starts like a JSON diagnostic
but is not a complete one (one whose rendered text is blank, say), is
`MALFORMED_DIAGNOSTIC`.

## What lihaaf is not

- **A `cargo test` replacement.** lihaaf ships as a separate `cargo
  lihaaf` subcommand. There is no `#[test]` integration;
  the `cargo test` scheduler would compromise lihaaf's parallelism,
  OOM containment, and drift detection.
- **A sandbox.** lihaaf runs your build scripts, proc macros, and the
  compiler with your permissions. It keeps its own files and directories
  safe from planted links and races, but it does not confine what those
  programs do; run it only on code you would build.
- **Coverage / multi-target / IDE / watch.** Those are deferred on
  purpose. Each cut has a concrete reason and a future-trigger or
  explicit "never" classification.

## Tradeoffs and choices

A few implementation spots are intentionally open. The paths below
felt easiest to keep stable and debuggable in day-to-day use:

- **Cargo invocation for the dylib build**:
  `cargo rustc -p <crate> --lib --release --crate-type=dylib
  --target <host> --message-format=json-render-diagnostics
  --target-dir=<lihaaf-build>` with `-C prefer-dynamic` added to the
  compiler flags Cargo already uses and
  `CARGO_BUILD_BUILD_DIR=<lihaaf-build>/build` when `build_targets` is
  omitted. lihaaf learns the flags Cargo resolves — from `RUSTFLAGS`,
  `CARGO_ENCODED_RUSTFLAGS`, or any `rustflags` setting in
  `.cargo/config.toml` — from a small probe build whose build script
  reports them, and passes them plus `-C prefer-dynamic` as
  `CARGO_ENCODED_RUSTFLAGS`, so every configured flag keeps applying.
  With `build_targets = ["tests"]`, lihaaf instead runs
  `cargo build` against the staged suite workspace described above, with
  the same target and build directory. The explicit host `--target`
  makes Cargo compile the crates the dylib links apart from build-time
  crates (proc macros, build scripts, and their dependencies), so when
  one crate is compiled for both, fixtures receive the dylib's copy. It
  also means lihaaf's own builds ignore an adopter's `build.target` and
  `build.build-dir` settings, apply compiler flags — from the
  environment or from configuration — only to target crates (proc macros
  and build scripts are built without them; a session whose environment
  sets them says so once), and do not support `-Zbuild-std`. Fixtures
  themselves are compiled without the adopter's compiler flags.

- **One compiler, one Cargo**: lihaaf compiles fixtures with the
  compiler `RUSTC` names (else `CARGO_BUILD_RUSTC`, else `rustc` on
  `PATH`) and passes it to its Cargo builds as `RUSTC`, so the dylib and
  the fixtures always share a compiler; the Cargo it runs is the one
  `CARGO` names (set when Cargo runs `cargo lihaaf`), else `cargo` on
  `PATH`. A `build.rustc` in a Cargo configuration file does not apply
  to lihaaf's builds — set `RUSTC`; when it names a different compiler,
  lihaaf says so in a warning. `RUSTC_WRAPPER` (say, sccache)
  applies to the dylib build only; fixtures run the compiler directly.

- **One directory for every run**: every Cargo and compiler command of a
  session starts in the root of the configuration package's workspace,
  whatever directory `cargo lihaaf` is started in, so verdicts and
  snapshots are the same from the workspace root, a member's directory,
  or anywhere else (`--manifest-path` names the crate). Cargo
  configuration and `rust-toolchain.toml` files are read from there
  upward; one in a member's directory does not apply.

- **Standard-library spans need one `rust-src` state**: without the
  `rust-src` component rustc prints a standard-library path as
  `/rustc/<commit-hash>/library/...`; lihaaf rewrites it to the
  `$RUST/lib/rustlib/src/rust/library/...` form the installed component
  gives, so the hash never reaches a snapshot. rustc also lays such a
  diagnostic out differently without the source (no quoted body, other
  spans and labels, a narrower line-number gutter), and lihaaf does not
  normalize the layout: snapshots that point into the standard library match
  only where `rust-src` is installed the same way. Install it everywhere
  lihaaf runs. A run without it that compares or blesses such a snapshot
  prints a warning naming the fixtures; a run with it names the differing
  ones as possibly recorded without it.

- **File copy primitive**: the managed dylib is copied between open
  handles. lihaaf opens Cargo's file once, as a regular file (a symbolic
  link at its name is refused), creates the destination exclusively (the
  name must be free, and a link at it is not followed), streams the bytes
  across with `std::io::copy`, and gives the copy the source's
  permissions; a copy that fails is removed rather than left half
  written. The other libraries in the fixture dependency directory are
  hard links. On Unix each is checked, by device and inode, to be the
  very file lihaaf opened, so a file replaced between the open and the
  link is caught; elsewhere lihaaf has no file identities to compare, and
  a link is made from the file's path and checked only to be a regular
  file. Where the filesystem cannot link one (another device, no
  hard-link support, the link-count limit), it gets the same copy, and
  lihaaf warns once per suite. lihaaf does not ask for copy-on-write
  clones (reflinks). A hard
  link keeps the session's file when Cargo replaces its own (Cargo writes
  a new file); it is the same file, so a program that modified a library
  in place would change the session's too — Cargo does not.

- **Per-platform RSS sampling**:
  - Linux: `/proc/<pid>/statm` (2nd field × `sysconf(_SC_PAGESIZE)`).
    Verified against rustc child processes on `rustc 1.95.0` on Linux
    6.x x86_64.
  - macOS: `libc::proc_pidinfo(PROC_PIDTASKINFO)` — same semantics as
    the Linux path. It compiles, but no test runs it (see "Platform
    support").
  - Windows: `OpenProcess` + `GetProcessMemoryInfo` (via `windows-sys`).
    It compiles, but no test runs it.

- **Sampling interval**: 100 ms. Short enough to catch a
  runaway monomorphization before the OS OOMkiller fires; long enough
  that the sampler thread stays out of the worker's way. A spike shorter
  than the interval can go unseen, so `per_fixture_memory_mb` bounds
  sustained use rather than every peak; a compiler the OS kills first
  is `WORKER_CRASHED`.

- **Termination signal pair**: SIGTERM, then SIGKILL after a 2-second
  grace (on Unix; elsewhere the process is killed at once).

- **Diff algorithm**: hand-rolled Myers diff (Eugene W. Myers,
  1986). Worst-case O((N+M)·D) where D is the edit-script length; for
  proc-macro stderr (10s–100s of lines, low edit distance when
  something changed) this is microseconds.

## Platform support

lihaaf builds with Rust 1.88 or later (its `rust-version`), and CI runs its
Cargo-backed test suite, with the committed `Cargo.lock`, on every Rust
release from 1.88 through 1.100. It is developed and tested on Linux
(x86_64): its CI, its test suite, and the adopter runs above all use it. The macOS and Windows code paths
(RSS sampling, the session lock, dynamic-library names and search paths)
compile, but no test exercises them, so treat those platforms as
unverified.

## Dependencies

- `clap` 4 — CLI parsing.
- `toml` 1 — `[package.metadata.lihaaf]` parsing.
- `serde` + `serde_json` — manifest write/read.
- `sha2` — dylib SHA-256 for stale-state checks.
- `semver` 1 — matches the version requirements of declared dependencies
  against the versions Cargo built, with Cargo's own rules.
- `libc` 0.2 (Unix only) — `kill(2)` for worker termination,
  `sysconf(_SC_PAGESIZE)` for RSS unit conversion, and
  `proc_pidinfo(PROC_PIDTASKINFO)` for macOS RSS sampling. The canonical
  curated source for POSIX FFI signatures.
- `rustix` 1 (Unix only) — directory-handle filesystem calls (`openat`,
  `mkdirat`, `unlinkat`, `linkat`, ...): every write and removal in lihaaf's
  own directories names its target relative to an open directory, so a
  symbolic link swapped in beneath the target directory cannot redirect it.
- `windows-sys` 0.59 (Windows only) — `OpenProcess` + `GetProcessMemoryInfo`
  for RSS sampling; `LockFileEx` / `UnlockFileEx` for the session lock.
- `syn` 2 — compat-mode fixture discovery via AST analysis (spec §3.2.1).
- `proc-macro2` 1 — span-location support for compat-mode discovery
  (line-number citations in `discovery_unrecognized` entries).

## Stability

lihaaf follows [Cargo's semver rules](https://doc.rust-lang.org/cargo/reference/semver.html).
Before 1.0 the minor version is the compatibility boundary: every `0.3.x`
release is compatible with `0.3.0`, and a release that breaks compatibility
bumps the minor version (`0.3` → `0.4`) and lists the break under
**Breaking changes** in the [CHANGELOG](CHANGELOG.md).

The covered surface is:

- the `cargo lihaaf` command line — flags and their meanings;
- exit codes and the verdict and session-outcome names lihaaf prints;
- the `[package.metadata.lihaaf]` schema;
- the bytes of `.stderr` snapshots produced by the default normalization
  rules — a change that would alter them needs a re-bless, so it ships in a
  new minor version;
- the public Rust API: the crate-root re-exports (`run`, `Cli`, `Config`,
  `Report`, `Verdict`, `ExitCode`, `Error`, `Outcome`, `CrateLoadCause`,
  `VersionSelection`) and the `cli`, `config`, `exit`, and `verdict`
  modules. Items marked `#[doc(hidden)]` (compat-mode plumbing) are not
  covered.

Compat mode is experimental and outside this surface until it is declared
stable: `--compat` and the flags that only compat mode reads, the
`compat-report.json` schema and what it records, compat-mode messages and
exit statuses, and the compat gate and pilot tooling (the
`lihaaf-compat-gate` workflow, `compat/templates/`, and the scripts that
check them) may change in any release, a patch release included.

Releases within a minor series may add flags, configuration keys, verdicts,
exit codes, enum variants, struct fields, and fields of enum variants. The
public enums, their struct-like variants, and the public structs are
`#[non_exhaustive]`, so such additions do not break Rust callers: a `match` on
a lihaaf enum needs a wildcard arm, a pattern that names a variant's fields
needs `..`, and lihaaf's structs and variants come from `cli::parse_from`,
`config::parse` / `config::load`, deserialization, or `run` rather than from
struct literals. The one tuple variant, `Error::Session(Outcome)`, is frozen
as it is, so `Error::Session(outcome)` keeps matching; more about a
session-level failure goes into the `Outcome`. A Rust program that exits as
`cargo lihaaf` does uses `Report::exit_code` for a session that ran and
`Error::process_exit_status` for an error.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
at your option, the standard Rust ecosystem convention.
