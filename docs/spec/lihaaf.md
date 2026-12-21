# lihaaf — design specification

> **lihaaf** ("quilt", Urdu) — a Rust test harness purpose-built for fast,
> parallel, non-flaky compile-fail and compile-pass testing of proc-macros
> and macro-emitted code. Named after Ismat Chughtai's 1942 short story.

Status: the design specification of the current release line, shipped
as a single-binary `cargo lihaaf` subcommand on crates.io; the changelog
records what changed in each release. lihaaf builds with Rust 1.88 or
later (its `rust-version`), and its Cargo-backed tests run on every Rust
release from 1.88 through 1.100. It is developed and tested on Linux
(x86_64); its macOS and Windows code paths are not exercised by its
tests.

This document stands alone. It does not require any prior conversation or
internal note to be understood, and it is the authoritative design source
for the implementation.

---

## 1. Goal and lens

### 1.1 Three adjectives

The harness exists to be **fast**, **parallel**, and **non-flaky** for one
specific workload: validating proc-macros by compiling small fixtures
against a real consumer crate and asserting either compile-time success
or a specific compile-time error.

**Bounded scope of "generic."** Lihaaf is generic *for proc-macro
testing* — it knows nothing about its consumers and can serve any
consumer crate that ships proc-macros and trybuild-shaped fixture
files. It is NOT generic for arbitrary test types. Specifically out of
scope (with anchored deferrals in Section 11):

- Runtime-behavior testing of compiled fixtures (Section 11.6 — lihaaf
  asserts compile outcome, not runtime behavior)
- Non-Rust fixture languages (Section 11.6 — `.rhai`, `.lua`, etc.
  belong to consumer-specific harnesses)
- Doc-test extraction
- Coverage instrumentation (Section 11.2)
- Multi-target / cross-compilation (Section 11.1)

The architecture and CLI defaults are tuned for the proc-macro
fixture shape (small files, one main, snapshot-based assertion).
Adopters needing other test types should compose lihaaf with the
right tool for that workload, not stretch lihaaf to fit.

- **Fast** — a 200-fixture run finishes in seconds on a developer laptop,
  not minutes. The architectural lever (Section 2) is what makes this
  possible; nothing else does.
- **Parallel** — fixtures are mutually isolated and the harness
  saturates available cores up to a RAM-derived cap (Section 5).
- **Non-flaky** — silent wrong results are worse than loud failures.
  Mid-session toolchain drift, OOM, and any other ambiguity hard-fail
  with a clear verdict (Section 10). No retry loops that mask
  intermittent issues. The "non-flaky" claim is bounded by what the
  harness controls: deterministic verdict assignment for a fixture
  that runs to completion. KR-1 acknowledges that scheduler-sensitive
  edge cases (rapid OOM where the OS kills before lihaaf's RSS
  sampling fires, OOMkiller targeting a sibling process) can produce
  environment-dependent verdicts that lihaaf cannot eliminate without
  cgroups-level enforcement, which lihaaf does not implement. The
  promise is "no flake from
  lihaaf's own machinery"; OS-level resource pressure remains an
  honest external variable.

### 1.2 Decision lens

When tradeoffs surface, the harness chooses in this order:

1. **Scalability** — the architecture must handle 1000+ fixtures, allow
   parallelism limited only by available RAM, and stay fast as adopter
   crates grow.
2. **Production stability** — never produce a silent wrong result;
   hard-fail on ambiguity; CI failures must be reproducible byte-for-byte
   on a developer laptop with the same toolchain.
3. **Idiomatic Rust** — prefer stdlib primitives, hand-roll over heavy
   deps when the algorithm is well-understood and ~200 LOC, keep the
   dep tree small.
4. **Simple to use** — ergonomics matter, but never drive an
   architectural decision. Ergonomics is the residual after 1–3 are
   satisfied.

If the lens points one way and convenience the other, the lens wins.
Where this happens the spec calls it out.

### 1.3 Design assumptions

#### Concurrent cargo activity is the default environment

Lihaaf assumes that concurrent cargo activity in the same `target/`
directory is the **default operating environment**, not an edge case.

Parallel cargo activity is common: worktree builds, IDE `cargo check`
loops, manual `cargo build` in a second terminal, and CI jobs sharing a
warm `target/` cache can all write under the same target tree. Tools
that live in `target/` and assume single-writer semantics are broken in
this environment.

Worktrees mitigate the problem (each worktree gets its own `target/`),
but not all setups use them, and even within a single worktree an IDE
check loop runs independently of the test harness. Lihaaf makes
architectural choices (Section 4.3, Section 5.3) that hold correctness
regardless of what cargo does to shared artifacts between fixture
dispatches.

Every decision in this spec that touches the dylib path, the manifest,
or per-fixture output directories is made with the "concurrent cargo is
normal" assumption active. When the spec creates a stable managed copy
and cleans up per-fixture artifacts, it is doing so because those are
the only choices consistent with this assumption. Symlink-default and
keep-output-default would be the wrong defaults for the same reason.

### 1.4 Non-goals

The harness does NOT try to:

- Replace `cargo test` for unit/integration tests on the consumer.
- Provide a workshop/REPL/watch loop (Section 11.4).
- Integrate with `#[test]` (Section 11.5).
- Cross-compile or test multiple targets in one invocation
  (Section 11.1).
- Produce HTML/JSON test reports (Section 11.3).
- Carry a regex-engine dependency (Section 6.1).

These cuts are explicit, anchored, and enable the architectural
simplifications the rest of the spec leans on.

---

## 2. Architecture overview

### 2.1 The single architectural choice

The dominant prior art (`dtolnay/trybuild`) treats each fixture as an
independent cargo project. cargo's per-project rebuild machinery
dominates wall-clock; the per-fixture rustc invocation pays full cost
for resolving the consumer crate's metadata; cache reuse with the parent
workspace is defeated because trybuild adds `--cfg trybuild` to
rustflags, which perturbs cargo's fingerprint hash. Per-fixture
parallelism is limited because each rustc rebuilds the consumer crate.
For a 200+ fixture corpus this routinely costs 5–15 minutes wall-clock
with high RAM pressure and lock-contention flake.

lihaaf's win comes from one architectural choice:

**The consumer crate is built ONCE as a Rust dynamic library at
session-startup. Each fixture is then compiled by invoking rustc directly
with `--extern <crate>=path/to/lib<crate>.so`, bypassing cargo entirely
for the fixture path.**

Fixtures don't rebuild the consumer; they link to it. Per-fixture cost
drops to seconds because the fixture is tiny (typically 5–30 lines) and
the consumer's full type/trait surface is already materialized in the
dylib. The bulk cost moves out of the per-fixture inner loop and into a
single up-front build cargo already knows how to do well.

### 2.2 Dataflow

```
user → cargo lihaaf
        │
        v
   ┌──────────────────────────────────────────────────────┐
   │ Session startup                                      │
   │  1. Read [package.metadata.lihaaf]                   │
   │  2. Capture rustc --version, sysroot, host triple    │
   │  3. Build suite dylib (and collector if opted in)    │
   │     Parse Cargo's JSON messages → dylib path         │
   │  4. Copy dylib + link libraries → target/lihaaf/deps │
   │     (--use-symlink: symlink instead; see §4.3)       │
   │  5. Refresh target/lihaaf/manifest.json              │
   │  6. Enumerate fixture .rs files                      │
   └──────────────────────────┬───────────────────────────┘
                              v
   ┌──────────────────────────────────────────────────────┐
   │ Worker pool                                          │
   │  parallelism = min(--j, RAM/per_fixture_memory_mb)   │
   │  per worker:                                         │
   │    rustc --edition <ed> --crate-type bin             │
   │          --error-format=json -L <deps>               │
   │          --extern <crate>=<managed_dylib> [--cfg …]  │
   │          fixture.rs                                  │
   │  capture stderr → parse JSON → normalize → diff      │
   │  per worker: RSS sampling, OOM containment           │
   │  after verdict: delete per-fixture workdir           │
   │  (--keep-output: skip deletion; see §5.3)            │
   └──────────────────────────┬───────────────────────────┘
                              v
   ┌──────────────────────────────────────────────────────┐
   │ Reporter                                             │
   │  per-fixture verdict line; aggregate counts;         │
   │  exit code per Section 10                            │
   └──────────────────────────────────────────────────────┘
```

### 2.3 Why a dylib (and not an `.rlib` with `--extern`)

`rustc` accepts `--extern <crate>=<path>` for both `.rlib` (static) and
`.so`/`.dylib`/`.dll` (dynamic). Dynamic wins on three grounds:

- **Linker-step cost.** With an rlib, each fixture re-links the
  consumer's monomorphized code. With a dylib, fixtures reference the
  consumer by symbol; the consumer's code lives in one place on disk
  and one place in RAM. For fixtures that touch a small slice of the
  consumer's surface (the common case), this is a measurable
  per-fixture win and a large RAM win across the worker pool.
- **Inventory propagation.** `inventory::submit!` and similar
  registration patterns rely on linker section attributes the dynamic
  linker collects at `dlopen` time. With per-fixture rlib linking
  every fixture re-links the consumer's full registration set; with a
  dylib it's authored once. This matches the property the parallel
  Rhai-shell consumer also depends on (Section 2.4).
- **Cache locality across fixtures.** A single `.so` is warm-cached
  after the first fixture; subsequent fixtures pay only the
  fixture-side rustc cost. Per-fixture rlib linking fights the OS
  page cache for the consumer's bytes on every link.

The cost of going dynamic is a build-time `crate-type = "dylib"` flip
and the registration property described next; Section 13 lists every
prerequisite the design relies on.

### 2.4 The two-consumer dylib model

lihaaf is one of two known consumers of the "consumer crate as dylib"
pattern. The other is a Rhai-based interactive shell (a separate
project, not in scope here). Both depend on the same property: when the
consumer crate is built as a dynamic library, runtime registration
mechanisms (`inventory::submit!` and similar `dlopen`-friendly patterns)
must propagate items registered inside the dylib to consumers that link
the dylib.

`cargo rustc --crate-type=dylib` builds that dylib without a
consumer-side `Cargo.toml` change, and registration propagates across
the dylib boundary. Section 13 states these prerequisites, the linking
rule that comes with them, and the platforms where they hold.

### 2.5 Disk footprint: lihaaf vs trybuild

The disk arithmetic motivates several design decisions — copy-default
for the dylib (Section 4.3), and per-fixture artifact cleanup regardless
of outcome (Section 5.3).

**Trybuild model.** Each fixture is compiled as a standalone cargo
project that statically links the consumer crate. On a typical ORM or
framework consumer, each fixture binary is roughly 50–100 MB. For a
237-fixture corpus this totals approximately 12–24 GB of persistent
disk from a single trybuild run. That is large enough to exhaust GitHub
Actions' default runner disk in one CI job — hence the "Free disk space"
step that large-corpus projects add to their GHA workflows.

**Lihaaf with copy-default.** The lihaaf-managed dylib copy is
approximately the size of one such binary (~30 MB for a typical consumer
crate). Cargo retains its own copy of the same artifact in
`target/release/deps/` (~30 MB). Together: ~60 MB of persistent disk,
across all fixtures, for the entire session. Per-fixture binaries are
deleted immediately after the verdict is captured (Section 5.3), so
the transient disk high-water mark during a 237-fixture run with
parallelism 8 is approximately 8 × a few MB for the tiny fixture
binaries — well under 100 MB total.

Net: roughly a 200–400x reduction in persistent disk versus trybuild's
static-link model. The GHA "Free disk space" step becomes unnecessary.

### 2.6 What the harness explicitly doesn't own

- A query/diff/snapshot-mgmt UI beyond the CLI (Section 8 + Section 7).
- Any opinion on the consumer's domain (the harness knows nothing about
  ORMs, web frameworks, parsers, or any other category).
- Any cross-process coordination — the harness is one process per
  invocation; workers are short-lived child rustc processes.
- The consumer's `Cargo.toml` content beyond the
  `[package.metadata.lihaaf]` table (Section 3) and the dylib build
  profile (Section 4).

---

## 3. Configuration surface

### 3.1 Where configuration lives

Adopters declare lihaaf configuration in the consumer crate's
`Cargo.toml` under `[package.metadata.lihaaf]`. There is no
`lihaaf.toml`, no `.lihaaf.json`, no env-only configuration path, no
auto-discovery from heuristics. If the table is missing, lihaaf
hard-errors:

```
lihaaf: configuration invalid:
lihaaf needs `[package.metadata.lihaaf]` to know what to build.
Why this matters: the table names the crate lihaaf builds (`dylib_crate`) and the crates fixtures receive (`extern_crates`).
Fix: add the table to your Cargo.toml; the lihaaf README lists the minimum required keys.
```

This is deliberate. Auto-discovery hides build-graph decisions in
non-obvious places and produces "works on my machine" pathologies the
moment two adopters have slightly different layouts. Explicit
configuration is the cost of the architectural simplifications elsewhere.

### 3.2 Schema

```toml
[package.metadata.lihaaf]

# REQUIRED. Workspace member crate to build as the dylib, by its
# package name. Fixtures import it under its library name (`[lib] name`,
# or the package name with `-` written `_`), as a dependent crate would.
dylib_crate = "consumer"

# REQUIRED. Crate names fixtures may `use ...::*` from. One
# `--extern <name>=<path>` flag is emitted per entry.
# extern_crates[0] MUST equal dylib_crate.
extern_crates = ["consumer", "consumer-macros"]

# DEFAULT: ["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pass"].
# Directories scanned for *.rs fixtures (non-recursive within each).
# Every listed directory must exist inside the crate root; only the
# default directories, used when the key is omitted, may be absent.
fixture_dirs = ["tests/lihaaf/compile_fail", "tests/lihaaf/compile_pass"]

# DEFAULT: []. Cargo features enabled for both dylib build and per-
# fixture rustc invocation. Unifies the test-helper-behind-feature
# pattern (Section 3.5). One feature per entry: a feature of the dylib
# package ("testing", or "<dylib_crate>/testing"), which fixtures see as
# `--cfg feature="testing"`, or a feature of one of its dependencies
# ("serde/derive", or the weak "serde?/derive"), which configures that
# dependency and gives fixtures no cfg.
features = ["testing"]

# DEFAULT: "2021". Edition passed as `--edition <value>` to fixture
# rustc. One of "2015", "2018", "2021", "2024".
edition = "2021"

# DEFAULT: []. Extra crates beyond extern_crates that fixtures import
# directly (e.g., serde, serde_json): a dependency the suite build
# compiles, named by its key in Cargo.toml (or a renamed dependency's
# package name), or any other crate of the build graph, named by
# library or package name. Resolved against the dependency graph Cargo
# reports for the suite build (Section 5.3) and forwarded as `--extern`
# flags. An entry the graph does not contain, or an undeclared crate
# that matches several versions, is CONFIG_INVALID; `name@version` (for
# example "rand_core@0.6") picks one of several versions.
dev_deps = ["serde", "serde_json"]

# DEFAULT: []. The only supported value is ["tests"]. Opts the suite into a
# staged suite workspace that prebuilds explicit dev_deps in the same
# Cargo resolver graph as the dylib package. Named suites that omit
# this key get [], even if the default suite opts in.
build_targets = ["tests"]

# DEFAULT: "compile_fail". A fixture is compile_fail if its enclosing
# directory name (relative to crate root) contains this string;
# otherwise compile_pass. Directory-based to force one expectation
# per file via filesystem layout, not per-line annotations.
compile_fail_marker = "compile_fail"

# DEFAULT: 90. Per-fixture rustc wall-clock timeout in seconds.
# Exceeded → TIMEOUT verdict (Section 10), no retry.
fixture_timeout_secs = 90

# DEFAULT: 1024 (Section 5.4). Max RSS in MB any single
# rustc worker may consume before being killed.
per_fixture_memory_mb = 1024

# DEFAULT: []. rustc lints to forward as `-A<lint>` on every per-
# fixture invocation. Each entry becomes one `-A<lint>` argument.
# Each entry must be a lint name: ASCII letters, digits, `_`, and `-`,
# with `::` between a tool and its lint (`clippy::needless_collect`).
# Unknown lint names are NOT pre-validated — rustc surfaces
# `warning: unknown lint: X` on the per-fixture stderr.
allow_lints = ["unexpected_cfgs", "dead_code"]

# DEFAULT: []. Adopter-defined literal-substring substitutions applied
# to normalized stderr AFTER built-in path placeholders and BEFORE
# TypeId collapse. Each entry's `from` must be path-shaped (contain
# `/`, `\`, or be a bare `$X` placeholder where `X` is an ASCII
# uppercase letter); `to` must not contain a newline. See §6.6 for
# the full validation rules and worked examples.
extra_substitutions = [
    { from = "/nix/store/abc123-rust-1.95.0/lib/rustlib", to = "$RUST/lib/rustlib" },
]

# DEFAULT: []. Adopter-defined full-line exact-match drops applied to
# normalized stderr after per-line trim-trailing-whitespace and before
# blank-line collapse. Each entry must be path-shaped OR banner-shaped
# (see §6.6).
strip_lines = [
    "/build/sandbox/internal/wrappers/cc-wrapper-1.0",
    "error: aborting due to 1 previous error",
]

# DEFAULT: []. Adopter-defined prefix-match drops applied after the
# same trim, before the same collapse. Same shape constraints as
# strip_lines.
strip_line_prefixes = [
    "$WORKSPACE/.cargo-cache/",
    "For more information about this error",
]

# DEFAULT: false. When false (the default), lihaaf normalizes the
# source body of any foreign secondary/primary span — a `-->`/`:::`
# pointer resolving to `$RUST`, `$CARGO`, or `$WORKSPACE` — collapsing
# the quoted source text + caret to a single `$RUST_SRC` / `$CARGO_SRC`
# / `$WORKSPACE_SRC` placeholder line. Set true to PRESERVE those
# bodies (upstream-regression detection — "fail when stdlib source
# changes"). The pointer's `:LINE:COL` tail is stripped regardless of
# this key (it is always volatile). Per-suite; a named suite that omits
# it gets false, not an inherited value. See §6.6.
keep_foreign_span_bodies = false
```

### 3.3 Worked example

For an ORM crate `consumer` with a sibling `consumer-macros` proc-macro
crate, fixtures live under `tests/lihaaf/compile_{fail,pass}/`, and a
test-only feature exposes private constructors:

```toml
[package.metadata.lihaaf]
dylib_crate = "consumer"
extern_crates = ["consumer", "consumer-macros"]
features = ["testing"]
dev_deps = ["serde", "serde_json"]
edition = "2021"
```

Adopter then runs:

```
cargo lihaaf
```

Output (success path):

```
lihaaf: building consumer dylib (cargo build --release)…  done in 4.2s
lihaaf: 237 fixtures discovered (compile_fail: 138, compile_pass: 99)
lihaaf: parallelism = 4 (RAM cap)
lihaaf: ........................................[40]
lihaaf: ........................................[80]
lihaaf: ........................................[120]
lihaaf: ........................................[160]
lihaaf: ........................................[200]
lihaaf: .....................................[237]
lihaaf: 237 ok, 0 failed, 0 timeout, 0 memory_exhausted
lihaaf: total wall-clock: 12.7s
```

### 3.4 Validation rules

The harness validates `[package.metadata.lihaaf]` at startup before
doing any work. Any of these conditions hard-error with a non-zero exit:

- `dylib_crate` missing or empty, or not one package name (ASCII
  letters, digits, `-`, `_`, starting with a letter or `_`; no
  `@<version>`).
- `dylib_crate` does not name a workspace member or the current crate:
  a member of the workspace `cargo metadata` reports for the
  configuration package. This is checked before anything is built.
- `extern_crates` missing, empty, or `extern_crates[0] != dylib_crate`.
- An entry of `extern_crates[1..]` or `dev_deps` is not a crate name
  (ASCII letters, digits, `-`, `_`, starting with a letter or `_`)
  optionally followed by `@` and a partial version (`MAJOR`,
  `MAJOR.MINOR`, `MAJOR.MINOR.PATCH`, or `MAJOR.MINOR.PATCH-PRE`).
- `fixture_dirs` resolves to zero existing directories.
- A `fixture_dirs` entry does not exist, is not a directory, resolves
  outside the crate root (through a symlink, `..`, or an absolute
  path), or names a directory another entry of the suite already names.
  The default directories, used when the default suite omits
  `fixture_dirs`, may be absent as long as one of them exists; a
  directory the configuration names must exist. Each offending entry is
  named.
- A fixture directory holds a `.rs` entry that is not a regular file (a
  symlink, a directory) or whose name is not UTF-8, or a `.stderr`
  snapshot with no `.rs` fixture of the same stem beside it — a fixture
  renamed away from its snapshot, deleted, or given a mistyped
  extension. Other files (a README, a `.gitkeep`) and subdirectories
  (helper modules) are not fixtures and are left alone.
- `compile_fail_marker` is empty or contains a path separator: an empty
  marker is part of every directory name (every fixture would be
  compile_fail) and one with a separator is part of none (every fixture
  would be compile_pass).
- Suite names that differ only in letter case (see Section 3.6).
- A fixture directory reached through a symbolic link whose own name and
  whose target's name disagree on containing `compile_fail_marker`, or a
  `fixture_dirs` entry (also a default one) that is a symbolic link
  whose target does not exist.
- Two suites' fixture directories that are one directory on disk
  (Section 3.6), or an input of the run inside one of the directories
  lihaaf manages in the target directory (`target/lihaaf/`,
  `target/lihaaf-build*/`, `target/lihaaf-session-*/`), which lihaaf
  removes and recreates (`--no-cache` every suite's). The inputs are
  every suite's existing fixture directories — selected or not, whatever
  `--filter` keeps, holding fixtures, only helper modules, or nothing —
  the directory of each selected fixture and of its snapshot, the
  configuration package's directory, the package directory of every
  member of its workspace (the dylib package among them), the directory
  of every package outside the workspace that a path dependency names —
  a member's, or in turn such a package's, in any dependency table
  (`[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and
  their `[target.<platform>.*]` forms), optional or not, each read with
  `cargo metadata --no-deps` on its manifest (one run per workspace
  reached, never the full resolve graph, so no network is needed) —
  and in compat mode every trybuild fixture discovery found — those
  `--compat-filter` or an unsupported shape leaves out of the run too —
  and the checkout's package directories. A package is its directory, as
  Cargo builds it: two directories whose `Cargo.toml` is one file (one a
  symbolic link to the other) are two packages, each read, with path
  dependencies relative to its own directory, and each an input. lihaaf
  removes and writes into only directories that hold its marker (Section
  4.8), each with everything in it; this check is a best-effort second
  safeguard against an input inside one of them, and covers what it can
  read (below). It runs before lihaaf creates or removes anything,
  and again under the session lock, and compares
  where directories are rather than how they are spelled: by canonical
  path, a name of lihaaf's in any letter case counting as lihaaf's
  (lihaaf cannot tell whether the target directory's filesystem folds
  case, where `LIHAAF-BUILD` is the directory it removes as
  `lihaaf-build`), and where the platform reports identities, by the
  identity of every directory on the way against lihaaf's directories as
  they exist — each name lihaaf removes or recreates opened as lihaaf
  spells it — so a mount or another letter case on a filesystem that
  folds case is the same directory. A symbolic link at
  one of lihaaf's names is no directory of lihaaf's (it is refused; see
  Section 4.8). A missing fixture directory of a suite the run does
  not select is no input; one lihaaf cannot inspect (a directory on its
  way cannot be searched) is an error rather than a directory that is not
  there, and so is a path dependency's manifest lihaaf cannot inspect. A
  package `cargo metadata` cannot load on its own — Cargo loads its whole
  workspace to read it, and a build reaching it as a dependency accepts
  packages that fails for: one in a sparse checkout of its workspace,
  whose `members` names a directory that is not there, or one inside
  another workspace's directory that the workspace neither lists nor
  excludes — does not stop the session. It is an input like any other,
  lihaaf reads the path dependencies its own manifest declares (in every
  dependency table and `[target.<platform>.*]` table, joined to its
  directory as Cargo joins them) and walks on from them, and a
  `lihaaf: warning:` line names the package, Cargo's error, and that the
  dependencies it inherits from its workspace (`workspace = true`) — or,
  for a manifest lihaaf cannot parse either, all it names — go
  unchecked. A path dependency whose manifest is missing names nothing
  further.
- A `.stderr` entry in a fixture directory is not a regular file (a
  symbolic link, a directory, a FIFO): lihaaf reads and blesses only
  regular snapshot files, so a link could not redirect a comparison or a
  write, and a FIFO could not stall the run.
- A fixture's path from the crate root has a component that is not
  UTF-8 or, on Unix, contains a backslash. Reports, `--filter`, and the
  session identify a fixture by that path with `/` separators; a
  component lihaaf could show only lossily, or a backslash it would read
  as a separator, could give two fixtures one name (`a\b` and `a/b`), or
  make a name look like a path that climbs out of its directory.
- A selected suite's fixture directories hold no fixture.
- `--filter` matches none of the selected suites' fixtures (a filter
  that matches only some suites' fixtures is fine; the other suites run
  none).
- An entry of `features` is not one Cargo feature: empty, a list in one
  string (`"a,b"` or `"a b"` — Cargo splits `--features` at commas and
  whitespace and would enable both, while fixtures would get one cfg
  matching neither; the message lists the entries to write instead), a
  `dep:` name, or anything but a feature name (a letter, digit, or `_`,
  then letters, digits, `_`, `-`, `+`, `.`) optionally preceded by a
  dependency name and `/` (or `?/`). Deserializing a `Suite` applies the
  same rule.
- `edition` not in the allowed set.
- `fixture_timeout_secs` not a positive integer.
- `per_fixture_memory_mb` (if set) not a positive integer.
- `build_targets` contains anything other than `"tests"`, or repeats a
  target name.
- A suite's final `build_targets` is non-empty but its final
  `dev_deps` is empty.
- An entry in `allow_lints` is an empty string.
- An entry in `allow_lints` starts with `-` (caller must not supply the
  `-A` prefix; lihaaf supplies it).
- An entry in `allow_lints` contains whitespace, double quotes, single
  quotes, or backslashes (would break argv tokenization).
- An entry in that list starts with `@`: rustc reads an argument that
  starts with `@` as a file of further compiler arguments.
- An entry in that list is otherwise not a lint name: each entry is
  ASCII letters, digits, `_`, and `-`, with `::` between a tool and its
  lint (`clippy::needless_collect`).
- An entry in `extra_substitutions` has a `from` value that is not
  path-shaped (must contain `/`, `\`, or be a bare `$X` placeholder
  token where `X` is an ASCII uppercase letter — see §6.6 for the
  `is_path_like` definition).
- An entry in `extra_substitutions` has a `to` value containing a
  newline (replacements must be single-line).
- An entry in `strip_lines` or `strip_line_prefixes` is neither
  path-shaped nor banner-shaped (see §6.6 for the
  `is_path_like || is_banner_shape` disjunction).
- `keep_foreign_span_bodies` is present but not a boolean (`true` /
  `false`). A non-boolean value (`"yes"`, `1`, `[]`) fails typed
  deserialization and hard-errors as `CONFIG_INVALID`, the same path the
  typed integer/string keys use — there is no separate hand-rolled
  validator; serde's typed decode is the contract.

Unknown lint names are NOT pre-validated — rustc surfaces
`warning: unknown lint: X` on the per-fixture stderr.

Every `CONFIG_INVALID` message names what is wrong (the offending key
and the shape it must have, for a configuration value), then a
`Why this matters:` line and a `Fix:` line saying what to change, in that
order; a `Note:` line may follow. A `Config` or `Suite` built by
deserialization goes through the same checks: every rule above that
concerns one suite, a valid `dylib_crate`, the default suite first, each
suite's `extern_crates` starting with the dylib crate, and distinct suite
names.

### 3.5 The `#[cfg(test)]` access pattern

cargo sets `cfg(test)` only for the crate-under-test, not its
dependents. Fixtures link the dylib as a regular dependency, so
`cfg(test)`-gated items in the consumer are unreachable from fixtures.

The convention: adopters gate test-only helpers behind a Cargo feature
(commonly `feature = "testing"`), list it in `features`. lihaaf builds
the dylib with the feature enabled and propagates the same `--cfg`
fragment to each fixture's rustc invocation.

lihaaf does NOT auto-detect a `testing` feature. Adopters must opt in
explicitly. Auto-enabling would split the dylib into two cache lines
(with and without the feature) and double build time the moment a
lihaaf run interleaves with a normal `cargo test` run.

### 3.6 Suites — fixture subsets with different feature sets

Some adopters need to compile a subset of their fixtures against a
DIFFERENT Cargo-feature set than the rest of the corpus. The canonical
case is a feature like `spatial` that gates a few compile-pass
fixtures: those fixtures contain `#[cfg(feature = "spatial")]`-gated
bodies that exercise the macro's spatial path, while the other ~233
fixtures must continue to compile against the default (no-spatial)
feature set so unrelated diagnostics stay deterministic.

The mechanism is **named suites**. A suite is a self-contained bundle
of `(features, fixture_dirs, …)` and triggers an independent dylib
build with that suite's feature set propagated to per-fixture rustc.
The top-level `[package.metadata.lihaaf]` table is always the implicit
**default suite**; adopters declare additional suites with the
`[[package.metadata.lihaaf.suite]]` array-of-tables shape:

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
# extern_crates, dev_deps, edition, compile_fail_marker,
# fixture_timeout_secs, per_fixture_memory_mb, allow_lints all
# inherit from the top-level table when omitted on a named suite.
# build_targets does NOT inherit; omitted named suites get [].
```

**Per-suite resources.** The default suite uses the default paths
`target/lihaaf/manifest.json` and `target/lihaaf-build/`; named suites
get suite-namespaced paths `target/lihaaf/manifest-<name>.json` and
`target/lihaaf-build-<name>/`. Different feature sets therefore have
their own cargo target dirs (no incremental-cache thrashing) and their
own freshness-tracked manifest snapshots.

**CLI selection.** `cargo lihaaf` (no `--suite`) runs every defined
suite in declared metadata order — the implicit default suite first,
then each `[[suite]]` entry in source order. `cargo lihaaf --suite NAME`
(repeatable) limits the run to the named subset. `--suite default`
selects the implicit default suite by name. Unknown names are rejected
at session startup with the list of valid names.

**Inheritance rules.**

- `name` and `fixture_dirs` are required on every named suite.
- `dylib_crate` is NOT a per-suite key. lihaaf builds one consumer
  crate per session; suites vary the FEATURE SET passed to that crate,
  not the crate identity. Setting `dylib_crate` on a `[[suite]]` entry
  is rejected at parse time.
- `features` does NOT inherit. A named suite that omits `features`
  gets `[]`, not the default suite's features. The explicit-replacement
  rule keeps a "spatial only" suite from accidentally pulling in a
  sibling `testing` feature.
- `build_targets` does NOT inherit. A named suite that omits
  `build_targets` gets `[]`, even when the default suite opts into
  `["tests"]`. This keeps a suite that only changes fixture layout from
  accidentally changing its Cargo graph.
- `extra_substitutions`, `strip_lines`, and `strip_line_prefixes` DO
  NOT inherit. Per-suite REPLACE semantics match the `features`
  precedent: a named suite that omits these keys gets `[]`, not the
  default suite's value. See §6.6 for the rationale.
- `keep_foreign_span_bodies` does NOT inherit. A named suite that omits
  it gets the default `false` (= suppress), NOT the default suite's
  value — the same REPLACE scope as the substitution keys above. This
  keeps a suite that only varies fixture layout from silently inheriting
  an upstream-watch suite's body-preservation. See §6.6.
- `extern_crates`, `dev_deps`, `edition`, `compile_fail_marker`,
  `fixture_timeout_secs`, `per_fixture_memory_mb`, and `allow_lints`
  DO inherit from the default suite when omitted. Because `features`
  does not, an inherited `extern_crates` / `dev_deps` entry can name a
  crate the named suite's build never compiles (typically an optional
  dependency the top-level features enable). That is `CONFIG_INVALID`
  naming the inheritance, the enabling feature, and the two fixes —
  give the suite its own list, or enable the feature — rather than a
  silently skipped entry. The suggested list is one the configuration
  accepts: `extern_crates = ["<dylib_crate>"]` for extern_crates (it
  must start with the dylib crate), `dev_deps = []` for a plain suite's
  dev_deps, and for a `build_targets = ["tests"]` suite the
  `[dev-dependencies]` its fixtures use (at least one) or no
  `build_targets` at all. Skipping
  would hand that suite's fixtures an unresolved crate whose errors
  `--bless` could record, and explicit per-suite lists keep what each
  suite's fixtures see visible in the configuration.
- The reserved name `default` cannot be claimed by a `[[suite]]` entry.
- Suite names must contain only `[A-Za-z0-9_-]` (used in filesystem
  paths and on the CLI).

**Compat-mode default `allow_lints = ["unexpected_cfgs"]`.** In
compat mode (`cargo lihaaf --compat`), the compat driver synthesizes
the `[package.metadata.lihaaf]` block entirely; adopter TOML does not
survive into the inner session. The synthesized block sets
`allow_lints = ["unexpected_cfgs"]` as **forward-only insurance**: the
`unexpected_cfgs` lint is `--check-cfg`-gated and lihaaf does not
currently pass `--check-cfg` (verified at `src/worker.rs:916-919,
929-972`), so this default has no effect yet. It will
start suppressing noise on the day lihaaf or rustc enables
check-cfg-driven diagnostics. Adopters who want to surface
`unexpected_cfgs` (e.g. to test diagnostic output of macros that emit
`#[cfg]`) must drop out of compat mode and use the TOML-driven
path with `allow_lints = []`.

**Cross-suite invariants.** Fixture directories must be **disjoint**
across suites. Configuration parsing compares the configured spellings
(with `.` components and absolute paths resolved against the crate
root, but `..` kept as written, since after a symbolic link it climbs
from the link's target); before anything is built, the session also
compares what every suite's directories resolve to on disk — canonical
paths and, where the platform reports them, directory identities — so a
symbolic link or `..` cannot make two suites share a directory. Every
suite is compared, selected or not. Two suites sharing a fixture
directory would write conflicting `.stderr` snapshots from different
feature sets, breaking determinism. Adopters who want to run the same
fixture under two different feature sets must use two distinct
directories. Suite names must also differ in more than letter case: each
suite's build directory, manifest, and fixture dependency directory are
named after it, and on a case-insensitive filesystem `lihaaf-build-Spatial`
and `lihaaf-build-spatial` are one directory.

**Reporter shape.** Single-suite runs (adopters who never declare a
`[[suite]]` entry) keep their default-suite output byte-identical: no header,
no per-suite line, just the existing `lihaaf: <n> ok, <n> failed, <n>
timeout, <n> memory_exhausted` final aggregate. Multi-suite runs add a
`lihaaf: === suite "<name>" ===` header before each suite's verdict
block and a `lihaaf: suite "<name>": <n> ok, …` aggregate after each
suite's block; the cross-suite final aggregate retains the same shape
as the single-suite case so CI greps keep working.

**Self-test.** lihaaf consumes itself as a multi-suite adopter — see
the `[[package.metadata.lihaaf.suite]] name = "suite_demo"` entry in
this crate's own `Cargo.toml` plus the `tests/lihaaf/compile_pass_suite_demo/`
fixture, which references a const exposed only when lihaaf is built
with `--features suite_demo`. CI runs `cargo lihaaf` against the full
two-suite corpus on every push; any regression that drops feature
propagation between the dylib build and the per-fixture rustc fails
to link.

---

## 4. Session lifecycle

### 4.1 Stages

A `cargo lihaaf` invocation runs these stages in order. Any stage's
failure is terminal — lihaaf does not skip ahead. With several selected
suites, the checks that need no build (fixture discovery, the staged
suite workspace, the normalization root) run for every suite first, then
stages 3–5 run for every suite, and only then does any suite's stage 7
dispatch start, suite by suite in declared order. A configuration,
build, or resolution error in any selected suite therefore stops the
session before a single fixture runs or snapshot is blessed. Fixture
discovery (stage 6) and `--filter` run before anything touches the
target directory, so a run that would select no fixture stops first.

1. **Configuration load** — read and validate
   `[package.metadata.lihaaf]` (Section 3).
2. **Toolchain capture** — capture `rustc --version --verbose`:
   release string, host triple, sysroot path, commit hash. Persist
   for cross-stage equality checks. The capture, and every later Cargo
   and compiler run, starts in the root of the workspace Cargo reports
   for the configuration package (a `cargo metadata --no-deps` run in
   the package's own directory finds it), whatever directory lihaaf was
   started in (see Section 4.2). Before the first build, lihaaf runs
   `cargo metadata --no-deps` for the configuration package there (and
   for each other workspace holding a package that path dependencies
   name, Section 3.4) and builds under the `target_directory` Cargo
   reports (`CARGO_TARGET_DIR`, `build.target-dir`, or the workspace
   root's `target/`); every `target/` path in this specification is
   relative to that directory. A failure for the configuration package
   stops the session with `DYLIB_BUILD_FAILED` (exit 65) before any
   build; one for a path dependency's package is a warning, and lihaaf
   reads that package's own manifest instead (Section 3.4). `--list` stops
   after fixture discovery (stage 6), before any of this: it runs no
   Cargo or compiler command.
3. **Suite Cargo build** — build the consumer crate as a release-mode
   Rust dynamic library. Suites with empty `build_targets` use the
   default dylib-only Cargo path. Suites with
   `build_targets = ["tests"]` synthesize an isolated suite workspace
   and build the staged dylib package plus the synthetic dev-deps
   collector in one Cargo resolver graph. Both paths emit cargo's JSON
   message stream so `compiler-artifact` messages can be parsed to
   recover the dylib path and the library files of every unit in the
   graph. lihaaf then resolves `extern_crates[1..]` and `dev_deps`
   against that record (Section 5.3); an entry that resolves to no
   library, or to several, is `CONFIG_INVALID`. Section 4.2 gives the
   invocation and its behavioral requirements; Section 13 explains why
   a dylib works.
4. **Dylib copy and fixture dependency directory** — recreate the
   suite's fixture dependency directory `target/lihaaf/deps` (named
   suites: `deps-<suite>`), hard-link into it every library a fixture
   may load, and copy the cargo-emitted dylib (the path its
   `compiler-artifact` message names) into it. See Section 4.3 for the
   full rationale and behavioral requirements. All subsequent fixture
   workers reference the COPY and the links, never Cargo's own
   directories.
5. **Manifest refresh** — write `target/lihaaf/manifest.json`
   atomically (an exclusively created temporary file renamed into
   place; see Section 7.4) capturing both the cargo dylib
   path and the lihaaf-managed copy path, SHA-256, mtime, rustc
   release, host triple, features, and a verbatim snapshot of
   `[package.metadata.lihaaf]`.
6. **Fixture discovery** — walk `fixture_dirs` non-recursively,
   collect `*.rs`, classify via `compile_fail_marker`, sort
   lexicographically for deterministic output, then apply `--filter`.
   Nothing is skipped silently: the fixture-directory and selection
   rules of Section 3.4 make a mistyped directory, a snapshot without
   its fixture, an empty suite, or an empty selection `CONFIG_INVALID`.
7. **Worker pool dispatch** — spawn per Section 5. Right before a
   suite's fixtures dispatch, each must still be a regular file in the
   directory discovery read (still that directory); a fixture deleted or
   replaced during the builds stops the session with `CONFIG_INVALID`
   (returned as an interrupted session when earlier suites ran) instead
   of reaching rustc as a missing file.
8. **Result aggregation** — collect verdicts, render the report.
9. **Exit** — Section 10 dictates the code.

### 4.2 Cargo invocation for the suite build

The suite build must satisfy these behavioral requirements:

- The consumer crate is built in release profile as a Rust dynamic
  library (`.so` on Linux, `.dylib` on macOS, `.dll` on Windows),
  without requiring any edit to the consumer's `Cargo.toml`.
- Cargo's JSON message stream (`--message-format=json-render-diagnostics`:
  JSON messages on stdout, compiler diagnostics rendered to stderr) is
  captured so that `compiler-artifact` messages are available for
  artifact-path recovery.
- The build is a cross-compilation-shaped build for the host: lihaaf
  passes `--target <host>` (the host triple `rustc -vV` reports) and
  sets Cargo's build directory to `<suite target dir>/build`
  (`CARGO_BUILD_BUILD_DIR`). Cargo then compiles every unit the dylib
  links below `<dir>/<host>/` (for `<dir>` the suite target directory
  or its build directory) and every build-time unit — proc macros,
  build scripts, and their dependencies — below `<dir>/` but outside
  `<host>/`. A crate both sides need is compiled twice, and the two
  copies are told apart by path alone. This shape is why lihaaf
  overrides an adopter's `build.target` and `build.build-dir` settings
  for its own builds (the adopter's builds are unaffected), and why
  compiler flags — `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` and the
  configured `build.rustflags` / `target.*` `rustflags` alike, which
  Cargo applies only to target units when `--target` is given — do not
  reach proc macros or build scripts; a session whose environment sets
  either variable prints one `lihaaf: warning:` line saying so (and that
  configured flags are then ignored). Builds of the standard library
  (`-Zbuild-std`) are not supported: fixtures always link the
  toolchain's prebuilt standard library.
- One compiler and one Cargo serve the whole session. lihaaf runs the
  compiler `RUSTC` names — else `CARGO_BUILD_RUSTC`, else `rustc` on
  `PATH`, the order Cargo uses — for toolchain capture, the drift
  checks, and every fixture, and passes it to every Cargo run it starts
  as `RUSTC`. It runs the Cargo `CARGO` names (Cargo sets it when it
  runs `cargo lihaaf`), else `cargo` on `PATH`. A `build.rustc` in a
  Cargo configuration file is therefore overridden for lihaaf's builds;
  set `RUSTC` instead. Cargo applies `RUSTC_WRAPPER` and
  `RUSTC_WORKSPACE_WRAPPER` to the suite build as usual, but lihaaf's
  own compiler runs never go through a wrapper: a caching wrapper gains
  nothing on one-off fixture compiles, and a wrapper that changed the
  compiler's output would change snapshots. Cargo ignores a `RUSTC` that
  is not valid Unicode and reads `CARGO_BUILD_RUSTC` only as Unicode, so
  such a value is `CONFIG_INVALID` rather than a build on one compiler and
  fixtures on another. The sysroot `rustc --print sysroot` reports is
  read byte for byte.
- Every Cargo and compiler run of a session starts in one directory: the
  root of the workspace Cargo reports for the configuration package,
  whatever directory lihaaf was started in (that directory only resolves
  a relative `--manifest-path`, or the search for a `Cargo.toml` without
  one). Cargo finds its configuration files from the directory it starts
  in (the flags it resolves, its target directory), a rustup proxy the
  toolchain it runs (`rust-toolchain.toml`), and a fixture's rustc the
  sources of the crates it links, which Cargo records relative to the
  workspace root and which rustc quotes in a diagnostic only when they
  resolve from its own directory. So toolchain capture, the probe
  described next, `cargo metadata`, the suite builds, the drift checks,
  and every fixture's rustc all run there, and a session's verdicts and
  snapshot bytes are the same from any starting directory. Configuration
  files and toolchain files below the workspace root (in a member's
  directory, say) therefore do not apply, and a relative
  `CARGO_TARGET_DIR` is relative to the workspace root. The one Cargo run
  before that directory is known — the `cargo metadata --no-deps` that
  names it — starts in the configuration package's own directory.
- `-C prefer-dynamic` joins the flags Cargo resolves for the target,
  from whichever single source Cargo reads them: `CARGO_ENCODED_RUSTFLAGS`
  (flags separated by `\x1f`) whenever it is set, then `RUSTFLAGS`, then
  the matching `target.<triple>` / `target.<cfg>` `rustflags` (joined),
  then `build.rustflags` — each configuration key an array or a
  space-separated string. Stable Cargo has no command that prints the
  result, but it tells every build script the flags it resolved
  (`CARGO_ENCODED_RUSTFLAGS`) and the compiler it runs (`RUSTC`). So
  once per session, from the directory the suite builds run from and for
  the same `--target <host>`, lihaaf builds a dependency-free probe
  package under `target/lihaaf/cargo-probe/` (an empty `[workspace]`, a
  documented library, the 2018 edition, and only long-stable
  standard-library APIs, so any toolchain that can build a suite builds
  it) whose build script reports both, hex-encoded, as
  `cargo:rustc-env` values, and reads them from Cargo's
  `build-script-executed` message — also when the probe's library then
  fails under those flags. No report from both builds described next is
  `DYLIB_BUILD_FAILED` with the second build's invocation and both
  builds' stderr. Every suite build (default and staged)
  then sets `CARGO_ENCODED_RUSTFLAGS` to those flags plus
  `-C prefer-dynamic` and removes `RUSTFLAGS` from its environment.
  Configured flags reach the suite build only; fixtures are compiled
  without the adopter's compiler flags.
- The probe runs without the `RUSTC` lihaaf passes to its suite builds,
  so the compiler it reports is the one plain `cargo` resolves there.
  lihaaf compares it with its own by `rustc --version --verbose` identity
  (release, host, commit hash — not path). Comparing the compilers and
  choosing the flags are separate steps: the flags Cargo resolves can
  depend on the compiler (a `target.'cfg(...)'.rustflags` table matches
  the compiler's target configuration), and every suite build runs
  lihaaf's compiler, so the flags come from a probe build with lihaaf's
  compiler. When the two compilers are the same, the first build's flags
  are those; otherwise lihaaf builds the probe once more with its own
  compiler as `RUSTC`, as every suite build runs, and takes the flags
  from that build. It prints one `lihaaf: warning:` line: naming both
  compilers and saying to set `RUSTC` when they differ; saying the
  compilers were not compared when Cargo named none; or, when the first
  build reports nothing (the compiler Cargo resolves on its own cannot
  build the probe — a broken `build.rustc`, say), saying so with the first
  build's output.
- Only the probe's own report counts: a `build-script-executed` message of
  the package `lihaaf-cargo-probe` whose package id names the probe's own
  directory (a package whose name merely contains the probe's, or a probe
  elsewhere, is not it). A report that is there but malformed — a value
  that is not hex, a missing or repeated value, flags that are not
  Unicode, or two reports — is `DYLIB_BUILD_FAILED` naming the problem,
  never taken for a build that reported nothing.
- The crates lihaaf writes compile under the lints the adopter's target
  flags deny. The probe's library and a staged suite's dev-dependency
  collector each carry a crate doc; the collector, which names its
  dependencies and never uses them, turns `unused_crate_dependencies`
  off with a crate attribute; the probe has no dependencies, and its
  build script is a host build, which target flags do not reach. A
  forbid (`-F`) cannot be lifted by a crate attribute:
  `-F unused-crate-dependencies` fails a staged suite's build (E0453 at
  the collector's attribute). Deny that lint with `-D` instead.
- lihaaf finds the `compiler-artifact` message for a target-side unit
  whose package name (parsed from Cargo's `package_id`) equals
  `dylib_crate` exactly, whose `target.crate_types` includes `"dylib"`,
  and whose `filenames` entry has the platform's dynamic-library
  extension. If Cargo omits `package_id`, lihaaf falls back to
  `target.name` for default/synthetic message streams only. The
  message's `target.name` is the library name fixtures write and the
  name of the dylib's `--extern`.

If more than one message matches, lihaaf reports `DYLIB_NOT_FOUND`
listing every match instead of guessing. If none match, lihaaf
hard-errors, printing the cargo invocation used so the adopter can
reproduce the failure.

Every other `compiler-artifact` message in the same stream — Cargo
emits one per unit, including units that were already fresh — is
recorded as part of the suite's dependency graph: the `.rlib` of each
`lib`/`rlib` unit and the platform dynamic library of each `proc-macro`
or `dylib` unit, together with the unit's package id and its side
(target or host, from its path). Fixture search paths and `--extern`
files come only from this record (Section 5.3), never from scanning a
directory. Cargo's on-disk layout is not a stable interface —
toolchains before Rust 1.100 share one `<profile>/deps/` directory per
side, and Cargo 1.100's build-dir layout gives each unit its own
`<profile>/build/<package>/<hash>/out/` directory — while the messages
describe every unit under any layout. A reported library file that is
not a regular file (for example a symbolic link), or that lies outside
the suite's target and build directories, is not recorded, nor is a unit
whose files lie on both sides; the session prints a warning naming it. A
line of the stream lihaaf cannot read — not JSON, or a
`compiler-artifact` / `build-script-executed` message that does not have
its expected shape — stops the session rather than being skipped, since
it could be a unit or search path fixtures need.

When `suite.build_targets` is empty, lihaaf uses the default
`cargo rustc -p <dylib_crate> --lib --release --crate-type=dylib
--message-format=json-render-diagnostics --target <host>` shape with the
suite's feature set and `-C prefer-dynamic` (see above); Section 13.1
shows it in full.

When `suite.build_targets == ["tests"]`, lihaaf synthesizes a temporary
suite workspace under the suite target dir:

- the staged dylib package has the same package name as `dylib_crate`,
  points `[lib].path` at the real source with an absolute path, emits
  both `rlib` and `dylib`, and does not receive promoted `dev_deps`;
- a synthetic collector package depends on the explicit metadata-side
  `dev_deps`, so their rlibs are present for per-fixture `--extern`
  resolution. Each `dev_deps` entry names a top-level
  `[dev-dependencies]` entry by its key or, for renamed entries, by their
  package name — read from `cargo metadata`, so a `{ workspace = true }`
  entry that `[workspace.dependencies]` renames is known by its package;
  the collector copies each entry an entry names, with its spec (renames
  included): every alias of a package listed by its package name, since
  the entry's `@<version>` can only choose among them once Cargo has
  resolved their versions, by the rules of any declared dependency. A
  package listed by name without a version, renamed under several keys,
  is `CONFIG_INVALID` listing the keys. Fixtures import the crate under
  the name Cargo would give it — the key of a renamed entry (however the entry spells it),
  the library name otherwise (so `pkg-a` with `[lib] name = "liba"` is
  listed as `pkg-a` and imported as `liba`). An entry naming no
  `[dev-dependencies]` entry is `CONFIG_INVALID` before Cargo runs, and
  an `@<version>` that the collected build does not have is
  `CONFIG_INVALID` after it;
- path dependencies and selected `{ workspace = true }` dependencies
  on the dylib package itself — its manifest, not merely its name — are
  rewritten to the staged dylib member, preserving one `dylib_crate`
  identity in the graph; each `[workspace.dependencies]` entry is
  rewritten once, from the workspace root's own entry, however many
  staged manifests refer to it;
- every other path dependency is staged as a member in
  `staged-path-deps/<name>-<hash>`, the hash taken from its manifest's
  path, so no two packages share a directory, even on a filesystem that
  folds letter case; staged packages keep no `[dev-dependencies]`, top
  level or platform-specific;
- a staged path dependency that is a member of the configuration
  package's workspace inherits (`workspace = true`) from the tables the
  staged root carries; one that is not belongs to another workspace, or
  to none, and its inherited values — a `[package]` field, `[lints]`, or
  a dependency of a table staging keeps — would resolve against the
  wrong workspace's tables, so such a path dependency is
  `CONFIG_INVALID`;
- shapes the staged workspace cannot build as the adopter's graph are
  `CONFIG_INVALID` with a fix, before Cargo runs: a staged package with
  a build script, two path dependencies that are packages of one name, a
  path dependency that is another package named like `dylib_crate`, a
  registry or git dependency on the dylib package, and a package named
  like the collector (`__lihaaf_dev_deps_collector`), whose own library is
  left out by its manifest;
- the build is one Cargo resolver graph per suite, never per fixture.

The staged workspace starts from the workspace Cargo reports for the
configuration package (`cargo metadata --no-deps`): its root's
`Cargo.lock`, when one exists, is copied into the temp workspace (it
must be a regular file; a symbolic link to one is followed, since the
lockfile is the adopter's), and a `dylib_crate` other than the
configuration package is found among its members. The temp workspace is
`target/lihaaf-build-<suite>/lihaaf-suite-workspace/`: it is removed and
recreated, and every staged file written, through the suite's build
directory without following a symbolic link, and removed only as a
directory holding lihaaf's marker (Section 4.8). Paths written
into the staged manifests must be valid UTF-8 — Cargo reads manifest
paths as UTF-8 strings — so a project or path dependency at a path that
is not is `CONFIG_INVALID` rather than written lossily. lihaaf does not force `--offline`, `--frozen`, or `--locked`;
ambient Cargo configuration remains the source of truth. Member-local
`[patch.*]` and `[replace]` tables are rejected. The staged root
replaces the root manifest of that workspace — for a package outside any
workspace, the package's own manifest, which is then its own root — and
carries down `[workspace.dependencies]`, `[workspace.package]`,
`[workspace.lints]`, `[workspace.metadata]`, `[replace]`,
`[profile.*]`, and root `[patch.*]` tables with path fields absolutized.
The staged root is a virtual workspace, whose default resolver would be
`1`, so it names the resolver the workspace builds with: `[workspace]
resolver`, else for a root that is a package its `[package] resolver`
or its edition's (`1` for 2015 and 2018, `2` for 2021, `3` for 2024),
else `1`; an edition whose resolver lihaaf does not know, with none
named, is `CONFIG_INVALID`. A root patch whose key or package names
`dylib_crate` is rejected rather than rewritten through compat-mode
self-patch policy.

Release profile is non-negotiable. Debug-mode dylibs are
faster on first build but slower on every steady-state run because of
larger size, longer initial linker step, and worse per-fixture rustc
time. lihaaf optimizes steady-state.

### 4.3 The dylib copy — rationale and mechanics

At session startup, immediately after cargo emits the dylib (stage 3),
lihaaf copies it to a lihaaf-managed path before any fixture dispatches.

**Why copy, not symlink.** Concurrent cargo activity in the same
`target/` directory is the default operating environment (Section 1.3).
A developer's IDE runs `cargo check` in a loop; a second terminal runs
`cargo build`; a parallel CI job shares the target directory. Any of
these can replace, delete, or partially overwrite the cargo-managed
dylib in the suite target dir between the moment lihaaf builds it and
the moment a fixture worker links it. A symlink exposes every fixture in
the session to this race — a fixture mid-link when cargo replaces the
original gets a torn read or a load-time error. A copy isolates the
session completely: lihaaf's fixture workers all reference the same
stable bytes regardless of what cargo does to its own artifacts.

**Copy mechanics.** The copy destination is the suite's fixture
dependency directory — `target/lihaaf/deps/` for the default suite,
`target/lihaaf/deps-<suite>/` for a named suite — under the file name
Cargo gave the dylib (for example `libconsumer.so`). Each suite has its
own directory, so suites never overwrite each other's copy. The
directory is recreated and the copy made unconditionally on every
session start — lihaaf does not check whether the file at the
destination is already identical. The managed dylib is placed before
anything else: Cargo's file is opened once — it must be a regular file,
and a symbolic link at its name is refused rather than followed — and
copied from that open file into a new file in the freshly created
directory. Its name is then taken in the filesystem's own terms, so a
library that would need the same name, or (on a case-insensitive
filesystem) one that differs only in letter case, is reported as a clash
with it.

**The fixture dependency directory.** Besides the managed dylib, the
directory holds a hard link to every other library a fixture's rustc may
load: every unit the dylib links (compiled for the target), every proc
macro, and every Rust `dylib` without an rlib that a proc macro needs
when rustc loads it. A build-time unit that has an rlib is left out: a
proc macro or build script links such a dependency statically (lihaaf's
host units never get `-C prefer-dynamic`), so no fixture loads it, and
its dynamic library — when it also has the `dylib` crate type — would
take the file name of the target-side build fixtures need. Where the
filesystem cannot hard-link (another device, no hard-link support, the
link-count limit), the file is copied instead and the session warns
once; any other link failure stops the session. Each library file is
opened once as a regular file before it is placed: on Unix a hard link
is checked, by device and inode, to be that very file (a file replaced
between the check and the link is caught, and the link removed), while
elsewhere, where the platform reports no file identities, the link is
made from the file's path and checked only to be a regular file; a copy
is read from the open file into a new file, which is removed again when
the copy fails — a failed copy never leaves a partial library behind.
Nothing of Cargo's own
builds of the dylib crate is linked in — neither the dylib build itself
nor a build of the dylib package for a proc macro that depends on it —
and neither is the staged workspace's dev-dependency collector. The
directory is the fixtures' only dependency search path (Section 5.3), so
every library rustc can find — including the dylib crate, when another
library depends on it and rustc loads it as that library's dependency —
is lihaaf's. Hard links also keep the session's files when Cargo
replaces its own: a later Cargo build that writes a new file under the
same name in its own directories (Cargo's normal way of updating an
artifact) cannot change what the session links. A hard link is the same
file, though, so a program that modified one of Cargo's files in place
would change the session's copy too; Cargo does not do that, and a
filesystem that cannot link gets a copy instead. A file name is never overwritten: two different libraries (or a
library and the managed dylib) that would need the same file name in
the directory stop the session with `CONFIG_INVALID`, naming both
packages and the fix — an `rlib` crate type when one package is built
twice, distinct library names otherwise.

**Cost.** For a typical release dylib, the copy cost is on the order
of a few hundred milliseconds on a laptop with a warm page cache, and
disk usage roughly doubles the single-dylib footprint (cargo-managed
copy plus lihaaf-managed copy). These are characteristic calibration
anchors, not behavioral commitments; actual numbers depend on the
platform, filesystem, and dylib size. The safety win is accepted as
worth this cost; the disk math comparison in Section 2.5 shows why
absolute disk usage remains well below the trybuild baseline
regardless.

**`--use-symlink` opt-in.** When the caller can assert that no
concurrent cargo activity will modify `target/` during the session
(typical on single-process CI runners with dedicated build directories),
`--use-symlink` skips the copy and creates a symbolic link instead.
This saves the copy cost and the disk doubling. The safety contract is
on the caller: lihaaf will NOT detect concurrent cargo activity when
`--use-symlink` is set, and mid-session dylib replacement will produce
`WORKER_CRASHED` or wrong verdicts. The flag documents this constraint
explicitly. Never set in CI unless you can guarantee serial cargo access.

**Copy-on-write clones (not used).** CoW platforms (Linux on btrfs or
XFS with reflink support, macOS APFS, Windows ReFS) support clone
operations via `ioctl(FICLONE)` / `clonefile()` /
`FSCTL_DUPLICATE_EXTENTS_TO_FILE` that give copy semantics at symlink
cost — the kernel deduplicates physical pages until one side is
modified. lihaaf uses a plain file copy for simplicity and broad
platform support; detecting CoW support and cloning where it is
available is an optimization it does not implement.

**What lihaaf does NOT do.** It does not acquire an exclusive flock on
the cargo-managed dylib, because cargo does not honor advisory flock
for its output files on Linux. The copy-default architecture makes the
lock approach unnecessary — the session's fixture workers never touch
the cargo-managed original after the copy completes: the fixture
dependency directory is their only search path, so even a library that
depends on the dylib crate resolves to the managed copy. (`--use-symlink`
opts out: the managed entry is then a link to the original.)

### 4.4 Manifest schema

`target/lihaaf/manifest.json`:

```json
{
  "lihaaf_version": "0.1.0",
  "rustc_release": "rustc 1.85.0 (0123456789 2026-01-15)",
  "rustc_commit_hash": "0123456789",
  "host_triple": "x86_64-unknown-linux-gnu",
  "sysroot": "/home/u/.rustup/toolchains/1.85.0-x86_64-unknown-linux-gnu",
  "dylib_crate": "consumer",
  "cargo_dylib_path": "/path/to/target/release/deps/libconsumer-abc123.so",
  "managed_dylib_path": "/path/to/target/lihaaf/deps/libconsumer.so",
  "dylib_sha256": "abc123...",
  "dylib_mtime_unix_secs": 1746883200,
  "use_symlink": false,
  "features": ["testing"],
  "extern_crates": ["consumer", "consumer-macros"],
  "edition": "2021",
  "metadata_snapshot": {
    "...": "verbatim copy of [package.metadata.lihaaf] for drift detection"
  }
}
```

`cargo_dylib_path` is the cargo-emitted original. `managed_dylib_path`
is the lihaaf-managed copy (or symlink when `--use-symlink` is active).
Fixture workers always receive `managed_dylib_path`.

### 4.5 Freshness validation

Before each fixture worker dispatches, the harness re-checks four
invariants against the in-memory manifest captured at startup:

- The lihaaf-managed dylib file at `managed_dylib_path` exists and, by
  default (a copy), is still the very file lihaaf placed there: a regular
  file with the same identity (device and inode, where the platform
  reports them), not another file — even one with the same bytes — and
  not a symbolic link. The mtime and SHA-256 below are read from that
  same open file. (With `--use-symlink` the entry is a link to Cargo's
  file and is followed.) A replaced copy is reported under the
  `managed_dylib_path` invariant.
- Its mtime has not moved backward (a backward jump implies clock
  skew or external file replacement of the managed copy itself).
- Its SHA-256 still matches `dylib_sha256` (defensive against
  accidental modification of the managed copy).
- `rustc --version --verbose` still produces the same release line.

Re-validation is cheap (stat + SHA-256 over a page-cache-warm artifact
+ a short subprocess) — the blast radius of a stale dylib (silent ABI
mismatch producing wrong test results) makes paying that cost on every
dispatch the right call. For a typical 10–50 MB dylib the SHA-256
takes ~30 ms on a laptop because the bytes saturate memory bandwidth.

Note: the freshness check covers the MANAGED copy, not the
cargo-managed original. Cargo may freely replace its own artifact
between fixture dispatches — that is the whole point of the copy.

**Behavior on divergence: hard-fail.** Any of the four invariants
failing terminates the session with `TOOLCHAIN_DRIFT` (exit code 67,
Section 10.3). The dispatch loop drains in-flight workers, refuses new
work, and the diagnostic names which invariant fired and what the
observed-vs-expected values were. This unifies all four §4.5
invariants under the same hard-fail policy that §4.6 already applies
to rustc-version drift specifically.

The hard-fail policy is the right default for two reasons. First,
the four invariants cover the same blast radius as the rustc-drift
case in §4.6: a stale or replaced dylib means the linked fixture
binaries no longer reflect the consumer code under test, and "try
anyway" is the failure mode that produces silently wrong test
results. Second, a rebuild path is non-trivial: in-flight workers
already hold path references to the OLD managed dylib, and recovering
without orphaning their child rustc processes requires either a
coordinated drain-and-restart (suspends progress without telling the
operator why) or a per-worker re-bind step (re-resolves the dylib
path mid-session — significant new state machine in
`worker::dispatch_pool`). lihaaf takes the conservative answer; an
operator who hits drift re-runs the session and gets a clean rebuild
through the normal stage 3 path.

**Future: in-session rebuild.** A future revision will reclaim
partial-session progress on benign drift (e.g., an editor saved the
consumer crate mid-session and cargo replaced the dylib) by rebuilding
from stage 3 in-place, re-validating the four invariants, and
resuming dispatch with the new manifest. The exit code will remain 67 —
adopters' CI scripts that key on `TOOLCHAIN_DRIFT` to "blow the cache
and re-run" will continue to behave correctly under both the current
hard-fail and the eventual in-session rebuild.

### 4.6 Hard-fail on rustc drift

If `rustc --version --verbose` — run with the session's compiler
(Section 4.2), whatever the environment says by then — at
fixture-dispatch time differs from
the version captured during dylib build (Section 4.1 stage 2), lihaaf
MUST refuse to run any further fixtures and exit with the
`TOOLCHAIN_DRIFT` failure mode (Section 10). The exit message names
both versions and recommends a fresh `cargo lihaaf` invocation.

Rustc does not promise ABI stability across versions. A fixture binary
linking a dylib built by a different rustc has two failure modes:
load-time crash (loud, survivable) or silent miscompilation (quiet,
catastrophic). Hard-fail is the only correct policy; the JVM and
CPython landed on the same answer for `dlopen` ABI mismatch decades
ago for the same reason.

### 4.7 What lihaaf does NOT cache

lihaaf does not cache:

- Per-fixture results across runs. Every invocation runs every
  selected fixture from scratch. (Future work, anchored: see
  Section 11.)
- Diagnostic JSON parses across runs.
- Normalized stderr across runs (the dylib could change; normalization
  is cheap anyway).

The single thing lihaaf caches across runs is the dylib (cargo's
caching, not lihaaf's).

### 4.8 Directories lihaaf manages

lihaaf creates, writes, and removes entries only in directories it owns:
`target/lihaaf/` (the session lock, the manifests, `cargo-probe/`, and the
fixture dependency directories), `target/lihaaf-build[-<suite>]/`, the
session temp dir `target/lihaaf-session-<random>/`, the snapshots beside
each fixture (Section 7.3), and in compat mode its staged overlay. The
target directory is the root: lihaaf opens it once — a symbolic link on
the way to it, such as a `target` that points to another disk, is the
adopter's choice and is followed — and reaches every directory it manages
inside it by name from that open directory, without following a symbolic
link.

**Ownership marker.** Every directory lihaaf keeps between runs or
removes on its own — `target/lihaaf/` and its `cargo-probe/` and
`deps[-<suite>]/`, each `target/lihaaf-build[-<suite>]/` and the staged
suite workspace in it, each session temp dir and each fixture's work
directory in it, and in compat mode the staged overlay and the staged
fixture tree — holds the file `.lihaaf-owned`, containing exactly the
line

```text
lihaaf created this directory and may delete it, with everything in it.
```

The directories inside those — lihaaf's own, such as a session's
per-suite directories and a fixture's `attempt-<n>/`, and whatever Cargo,
rustc, or anything else creates there — hold no marker of their own: they
belong to the marked directory that holds them and are removed with it.

**The contract.** lihaaf never removes a directory with its contents,
and never writes into one, at one of its names unless that directory
holds the marker as a regular file with exactly that line, read through
the directory as opened without following a link (on a filesystem that
folds letter case, the check is on whichever directory the name opens);
it refuses instead (below). That is all the marker establishes: whose a
directory is, not where its contents came from. A marked directory is
lihaaf's the way a target directory is Cargo's to `cargo clean`:
everything inside it is removed with it, including files and directories
someone placed there after lihaaf created it, and lihaaf does not record
or check where the entries of its directories came from. The marker
guards against accidents — a directory of the adopter's, or one an
earlier release left, at one of lihaaf's names — not against a program
that writes the marker into a directory of its own, or that renames or
replaces directories at lihaaf's names while lihaaf works on them.

**Creation.** lihaaf writes the marker into a new directory before the
directory appears at its name: the directory is created under a temporary
name, the marker written and flushed to the device, and the directory
renamed into place, so a directory of lihaaf's is never seen without its
marker, also by a session running at the same time. Where the platform
and the filesystem have an exclusive rename (Linux's `RENAME_NOREPLACE`,
macOS's `RENAME_EXCL`), the rename fails when anything is at the name. On
a filesystem without one (NFS, for example) and on other platforms,
lihaaf looks the name up first and then renames, so an entry that
another program creates at the name between the two steps can be
replaced. On Unix only an empty directory can be — renaming a directory
never replaces a file, a symbolic link, or a directory that holds
anything — and since a directory of lihaaf's is never empty, two lihaaf
sessions never replace each other's; on other platforms it is up to the
platform's rename. lihaaf keeps this fallback rather than refuse to run
on such filesystems.

**Removal.** A removal deletes every entry but the marker first (a name
that spells the marker's in another letter case counts as the marker,
which it is on a filesystem that folds case), then the marker, then the
directory, after checking that the name still names the directory lihaaf
opened. That check and the removal of the directory are two steps, so an
empty directory swapped in at the name between them would be removed
instead; nothing in it is lost. A removal that fails before the marker's
turn leaves the marker in place; one that fails after it puts the marker
back. Either way the directory stays lihaaf's, and the next removal
finishes it. When the marker can be neither found nor written back, the
error says so as well, since lihaaf refuses the directory from then on,
and, while the directory is still at its name, that it must be deleted by
hand; when looking the name up fails, so that lihaaf cannot tell whether
the directory is still there, the error says that it could not verify
that instead. A removal interrupted between the marker's
removal and the directory's (the process killed) leaves an empty
directory without the marker; a later session that reaches it refuses it
like any directory without the marker, describing it as empty and as
what an interrupted removal leaves, to be deleted by hand.

- Anything else at the name of one of lihaaf's directories — a directory
  without the marker (or whose marker is a link, a directory, or other
  bytes), a symbolic link, a file — is never written into, followed, or
  removed: the session stops with `CONFIG_INVALID` (exit 64) before it
  writes into or removes any of them, naming every such entry at
  `target/lihaaf`, at `target/lihaaf-build[-<suite>]` for every configured
  suite, and at `target/lihaaf/{cargo-probe,deps[-<suite>]}`, and saying
  that it is not marked as lihaaf's own; nothing in it or behind it
  changes. `--no-cache` is no exception. `target/lihaaf/` is checked
  before the session lock inside it is taken; the other names under the
  lock, where no other session is halfway through removing one of its own
  directories. Remove or rename the entry (keeping what you need from it)
  and run again; lihaaf then creates its own directory there.
- **Upgrading.** Releases before 0.3.0 wrote no marker, so the directories
  one of them left — `target/lihaaf/`, `target/lihaaf-build*/`, and compat
  mode's `target/lihaaf-overlay/` — stop the first run of 0.3.0 this way:
  delete them once by hand. A CI cache that restores the target directory
  from an earlier run restores them too: change the cache key, and any
  restore-key prefix that still matches the old caches, once.
- The inputs of a run (Section 3.4) are still checked first: an input
  inside one of lihaaf's names is refused as such, whoever created the
  directory, since removing that directory would remove the input. That
  check is a best-effort second safeguard, not the contract: it covers
  what it can read, and Section 3.4 says what it cannot.
- The session lock file is created without following a link at its name
  and is never truncated; a link there is refused.
- Removal of a managed directory deletes its entries one by one, relative
  to the directory itself, and removes a symbolic link inside it as a
  link: nothing outside the directory is deleted.
- Files are written through exclusively created temporary files
  (Section 7.4).

On Unix these operations act on directory handles, so a link swapped in
after lihaaf opened a directory cannot redirect them either; elsewhere the
same checks run on paths, so such a swap between a check and the
operation is not detected. Cargo and rustc open the paths lihaaf passes
them (`--target-dir`, `-o`) themselves: lihaaf checks those directories
before it starts the program, and trusts the compilers and build scripts
it runs (it does not sandbox them).

---

## 5. Worker dispatch

### 5.1 Model

Each fixture is one worker. A worker is one rustc child process invoked
by lihaaf, plus the harness-side bookkeeping needed to capture stderr,
parse the JSON diagnostic stream, sample RSS, enforce the timeout, and
emit the verdict. Workers do not share any in-process mutable state
with the harness or with each other.

### 5.2 Parallelism

The default parallelism cap is the smaller of two values:

- **CPU cap** — `std::thread::available_parallelism()`.
- **RAM cap** — `total_ram / per_fixture_memory_mb`, with `total_ram`
  read from `/proc/meminfo` on Linux, `sysctl hw.memsize` on macOS,
  and `GlobalMemoryStatusEx` on Windows.

Defaults are deliberately conservative. A runaway worker cohort
triggering OOMkiller (Linux) or jetsam (macOS) produces cross-fixture
flake — fixtures that "should pass" are killed for being adjacent to
a fixture with a runaway template instantiation, taking hours to
diagnose. The CPU cap protects RAM-rich machines; the RAM cap
protects RAM-poor machines.

Adopters override with `-j <n>` on the CLI. `-j 0` is rejected (no
implicit "cargo-style" "use all cores" semantics; explicit is better),
and so is a `Cli` a Rust caller builds or changes with `jobs` set to 0:
`run` returns a usage error before anything runs. The worker count is
never 0.

### 5.3 Per-fixture invocation and artifact cleanup

The rustc invocation must include the following flags, each pinned to
a behavioral requirement:

```
rustc
    --edition=<edition>
    --crate-type=bin
    [--crate-name=<name>]
    --error-format=json
    -Cprefer-dynamic
    -o<attempt_dir>/fixture
    -Lnative=<sysroot_lib_dir>
    --extern=<crate1>=<managed_dylib_path>
    -Ldependency=<fixture_dependency_dir>
    [-Lnative=<build_script_search_path>]
    --extern=<crate2>=<rlib_or_dylib_path>
    [--cfg=feature="<feat1>"]
    [--cfg=feature="<feat2>"]
    [-A<lint1>]
    [-A<lint2>]
    <fixture.rs>
```

Every flag and its value form one argument, and the fixture's path is
absolute. rustc reads an argument that starts with `@` as a file of
further compiler arguments — also when it is the value following a flag,
as in `-A @flags` — so no argument lihaaf passes may start with `@`:
whatever a value holds (a lint name, a search path a build script
reported, a feature cfg), it reaches rustc as that value, never as more
flags.

Each flag carries a specific behavioral requirement that makes it
non-negotiable: `--edition` matches the consumer's declared edition;
`--crate-type bin` compiles the fixture as an executable so rustc
performs full type-checking (not just syntax); `--error-format=json`
is required so lihaaf receives structured diagnostics rather than
plain text (see the "Where:" bullets below for the others). The
invocation lihaaf builds follows these requirements; the listing above
shows its shape, not its exact argument vector.

Where:

- `--crate-name=<name>` is passed only for a fixture whose file stem is
  no crate name. Without it, rustc names the fixture's crate after the
  stem (a `-` read as `_`) unless the source sets `#![crate_name]`, and
  refuses a stem that is no crate name — one with a character other than
  a letter or digit (of any script), `_`, or `-`, or that starts with
  `-` (`a.b.rs`, `with space.rs`, `-x.rs`) — before it compiles a line,
  so its error would describe the file name rather than the fixture.
  `<name>` is the stem with every character other than a letter, a
  digit, or `_` replaced by `_` (`a_b`, `with_space`, `_x`), the same on
  every run. A stem rustc takes keeps rustc's choice, so such a fixture's
  diagnostics are unchanged, and so does a source whose crate-root inner
  attributes — the `#![...]` before its first item, after a shebang line,
  comments, and inner doc comments — include `crate_name`, directly or in
  a `cfg_attr`: that attribute names the crate, which a differing
  `--crate-name` would contradict. lihaaf reads the source as Rust tokens
  to tell, so a mention of `crate_name` in a comment, a string, or an
  identifier, a module's inner attribute, or an attribute after an item
  names nothing, and such a fixture gets a crate name of lihaaf's like
  any other. A source that is not UTF-8 or does not lex is passed a name
  too: rustc reports that first either way.
- `<managed_dylib_path>` is the lihaaf-managed copy from Section 4.3,
  NOT the cargo-managed original. All fixture workers use the same
  stable copy; cargo can freely touch its own artifact without
  affecting any in-progress fixture.
- `<attempt_dir>` is a new directory inside the fixture's work
  directory, created before the rustc spawn: `attempt-1`, and
  `attempt-2` for the retry after an OOM kill (Section 5.4). The work
  directory is `<session temp>/<n>-<suite>/<NNNN>-<stem>`: the session's
  temporary directory is `target/lihaaf-session-<random>`, `<n>` is the
  suite's position in the metadata, `<NNNN>` the fixture's position in
  the suite's dispatch, and `<stem>` the fixture's file stem with every
  character other than an ASCII letter, digit, `-`, or `_` replaced by
  `_` (cut to 48 characters; it only helps a reader). Each directory is
  created exclusively, never reused, and the output file is always named
  `fixture`, so no fixture name or path becomes part of a path lihaaf
  creates or removes.
- `-C prefer-dynamic` links the fixture against the toolchain's shared
  standard library, as the dylib is (Section 13.3), and
  `<sysroot_lib_dir>` is the sysroot's library directory for the host
  triple `rustc -vV` reported, where that shared library lives.
- `<fixture_dependency_dir>` is the suite's fixture dependency
  directory (Section 4.3), the only `-L dependency=` search path. rustc
  searches it for the transitive dependencies of the crates passed with
  `--extern`; because it holds only lihaaf's copies, no Cargo directory —
  and no Cargo-built copy of the dylib crate — is ever searched. One
  directory also keeps the command line short however large the
  dependency graph is. On `build_targets = ["tests"]`, the staged suite
  workspace build also compiles the collector package into the same
  graph, so explicit `dev_deps` have libraries before fixture dispatch.
- Each `<build_script_search_path>` comes from a
  `cargo:rustc-link-search` value (`[KIND=]PATH`) that the build script of
  a crate the dylib links reported in its `build-script-executed`
  message: Cargo passes these to every crate that links such a crate, and
  a fixture links the dylib and its `--extern` crates, whose native
  libraries (a `-sys` crate's `dylib=` library, say) the linker must find.
  The fixture dependency directory stays the only place rustc searches
  for Rust crates, so a path reaches fixtures native-only: `native=` and
  `framework=` as reported, `all=` or an unqualified path (which rustc
  would also search for crates) as `native=` — plus `framework=` on an
  Apple host. A Rust-only kind (`dependency=`, `crate=`), a relative path
  (relative to a directory lihaaf cannot know), and a path from a build
  script whose output directory lies outside the build (lihaaf cannot
  tell which side it is on) are not passed, and the session prints a
  `lihaaf: warning:` line for each. Paths from build scripts of host-side
  packages (proc-macro and build-script dependencies) are not passed.
  They are deduplicated and ordered by package, each build script's own
  order kept, so the command line is deterministic.
- Each `--extern` after the first resolves one entry of
  `extern_crates[1..] ++ dev_deps` (duplicates and the dylib crate
  skipped) against the recorded graph, deterministically and never by
  file timestamp. An entry is a crate name, optionally followed by
  `@<version>` (`MAJOR`, `MAJOR.MINOR`, `MAJOR.MINOR.PATCH`, or
  `MAJOR.MINOR.PATCH-PRE`, matched like a partial version in a Cargo
  package id spec); `-` and `_` are interchangeable. The candidates
  are the recorded libraries fixtures can use: proc macros, and
  libraries compiled for the target. A library compiled only for the
  host is a build-time dependency the dylib does not link, so it is
  never a candidate; when a crate is compiled for both sides (one
  package built for the dylib and for a proc macro), the target-side
  copy is therefore the only candidate — the copy the dylib links, so
  values crossing into the dylib keep their types. The name is tried,
  in order, as:
  1. a dependency the suite build compiles — a `[dependencies]` entry
     of the dylib package, or for a `build_targets = ["tests"]` suite a
     collected `[dev-dependencies]` entry — named by its key or, for a
     renamed dependency, by its package name. The declarations come from
     `cargo metadata --no-deps` (never the full resolve graph, which
     needs the sources of every dependency, dev-dependencies included,
     and so fails offline for a build that never compiles them); for a
     staged suite they are read from the staged workspace, whose path
     dependencies point at what Cargo built. A staged suite's `dev_deps`
     entry looks at the collected entries first, every other entry at
     the dylib's. A declaration is first checked to be one the build
     compiles: an optional dependency must be turned on by the features
     Cargo reports it enabled for the dylib package's build (`dep:<key>`,
     `<key>`, `<key>/<feature>`, or a requested `<key>/<feature>`; a weak
     `<key>?/<feature>` turns nothing on), and a
     `[target.<platform>.*]` declaration's platform must match the target
     — the host triple, for a triple name, or for `cfg(...)` the target
     configuration `rustc --print cfg --target <host>` prints with the
     suite builds' compiler flags, as Cargo matches it. A declaration the
     build does not compile is an error naming why, whatever libraries of
     its package the graph holds for other reasons. The candidates are
     then the declaration's own build: for a path dependency, the package
     built from its directory; for a registry or git dependency, the
     package the suite build's `Cargo.lock` lists as that dependency of
     the package declaring it (the staged dylib package or the
     dev-dependency collector, for a staged suite). The lockfile lists a
     package's dependencies merged over all of its declarations — every
     table and platform, optional ones too — so the declaration's own is
     told apart from what the package's other declarations of the same
     package resolved to: each declaration resolved to exactly one listed
     dependency of that package, a path declaration to a path package and
     any other to a package its requirement accepts under Cargo's rules
     (`*` accepts pre-releases too) from the source it names — its
     registry, or its git repository and branch, tag, or revision,
     compared as Cargo compares sources (a lockfile's pinned commit, a
     trailing `/` or `.git`, and the percent-encoding of a reference do not
     tell two apart) — or to the package a `[patch]` of that source in
     the build's workspace root `Cargo.toml` builds instead (a path patch
     names its directory, so its package must be built from there), and
     each listed one came from a declaration. A listed dependency is the
     declaration's when some such assignment of every declaration gives
     it to it — the only one, unless two declarations of one source whose
     requirements accept the same listed versions leave several
     possible. The lockfile is Cargo's record of the resolution —
     written by the build lihaaf just ran, readable offline — so a
     `[patch]` or `[replace]` that builds the dependency from another
     source gives fixtures the patched package or the replacement, and a
     build of the crate that something else depends on, or another
     declaration of the package resolved to — from another source, too —
     is never taken for it. A declared dependency is therefore never
     confused with another version of the same crate elsewhere in the
     graph, or with another package of the same name and version, and
     needs no version. Cargo reads `[patch]` from the root manifest and
     from its configuration; lihaaf follows the root manifest's tables,
     keyed `crates-io` or by a source's URL, and nothing else, so a
     dependency a `[patch]` in Cargo configuration (or one keyed by an
     alternate registry's name, which only configuration maps to a URL)
     redirected matches no declaration. When lihaaf cannot tell whether
     the build compiles a declaration — a platform it cannot read, a
     target configuration rustc did not print — or which package it
     resolved to — no lockfile, one whose dependencies no assignment
     accounts for, a listed package from a source no declaration names
     that no `[patch]` lihaaf follows redirects to, or two path packages
     of one name and version in the graph — the entry is
     `CONFIG_INVALID` rather than resolved by a guess. Fixtures receive it under the
     name Cargo passes it to the declaring crate: a renamed dependency
     (`alias = { package = "realpkg" }`) becomes
     `--extern alias=<librealpkg>` whether the entry says `alias` or
     `realpkg`; any other under its library name. An `@<version>` must
     agree with the declaration's build — one that does not is
     `CONFIG_INVALID` naming the declaration (and the declaration that
     has that version, when there is one); only a declaration for which
     the lockfile leaves several packages possible needs one, and it
     chooses among those packages alone. A declaration the build compiles
     without a library a fixture can link (a `cdylib` / `staticlib` only)
     is an error naming that, rather than a match on some other library
     of that name, and so is the key of a renamed dependency
     the suite build does not compile (a `[dev-dependencies]` or
     `[build-dependencies]` entry, or a dependency of a configuration
     package other than the dylib's): a library called like that key
     is a different crate;
  2. otherwise a library name (`md5`);
  3. otherwise a package name (`md-5`), passed under the library's
     name.

  For a crate the suite build does not declare, the version, when
  given, keeps only matching packages. Exactly one library must remain:
  none, several (for example two semver-incompatible versions — the
  message lists them in version order and suggests `name@version`
  entries), or a version no library has, are all `CONFIG_INVALID`, and
  so are two entries passing different libraries under one name. Passing nothing, or a guess,
  would leave fixtures failing on crate-resolution or type errors that
  `--bless` could record. An entry that matches nothing is explained
  from the declarations: a crate built only for the host, a
  `[dev-dependencies]` or `[build-dependencies]` entry the suite build
  does not link, a dependency of the configuration's package rather
  than the dylib's, or no declaration at all — and when the entry came
  to a named suite by inheritance (Section 3.6), the message says so
  and how to give the suite its own list. Every fix a message suggests
  validates when followed literally: an optional-dependency fix names
  only features of the dylib package that enable the dependency (not a
  weak `dep?/feature`), a dependency of a configuration package other
  than the dylib gets the collection fix rather than a feature, and the
  advice to set `build_targets = ["tests"]` also names the other
  `dev_deps` entries that are dependencies of the dylib, which move to
  `extern_crates`. When several undeclared builds match, the one a
  declaration of the suite build names is marked and its version
  suggested first; builds sharing a version, which no version can tell
  apart, are explained instead of offered: each selector a message
  offers is first resolved like the entry it would replace, and offered
  only when it gives exactly the build it names (with two builds of
  `1.0.0` and one of `1.1.0`, `x@1.1`, never `x@1`). The dylib crate itself always
  uses `<managed_dylib_path>` so fixture workers never link the
  cargo-managed original, and its name in fixtures — its library name —
  is taken before any entry resolves: an entry naming the dylib crate
  (by package or library name) passes nothing, but one whose
  `@<version>` is not the dylib's, one that also names a dependency of
  the suite build, and one that would pass another library under the
  dylib's name are `CONFIG_INVALID`.
- The dynamic-linker search path (`LD_LIBRARY_PATH`) holds the fixture
  dependency directory (the managed dylib and every Rust `dylib`
  dependency), then the build-script search directories that lie inside
  the suite's target and build directories — on either side, as Cargo
  adds them for its own rustc runs: the linker reads the managed dylib's
  dependencies on those native libraries, and rustc loads proc macros
  that need them — then the sysroot's library directory for the host
  triple `rustc -vV` reported, then the entries the session started
  with. It is joined once, when the suite resolves, and always set; a
  directory that cannot be part of a search path (one holding `:` on
  Unix) is `CONFIG_INVALID` rather than dropped, or replaced by the
  inherited value.
- **rustc's output is read completely, once.** lihaaf reads everything
  rustc writes to stderr before it decides anything, and every step —
  the verdict, the normalized text, the comparison, and `--bless` — uses
  that one reading. A read that fails, or a pipe that a process rustc
  started still holds open a few seconds after rustc exited, leaves no
  complete account of the run: the verdict is `WORKER_CRASHED`. Each line
  that starts with `{` must be one complete JSON diagnostic of rustc's: a
  level and rendered text that are not blank (a diagnostic whose rendered
  text is blank would add nothing to what a snapshot is compared with), a
  code, when it has one, that is not blank, and for an error a message or
  a span (only `compile_error!("")` has an empty message, and it points
  at the macro call). Any other such line, or bytes that are not UTF-8,
  make the verdict `MALFORMED_DIAGNOSTIC` with the byte offset (rather
  than dropping a line a snapshot would then lack). Other lines — a proc
  macro's own output — are kept as text.
- **Runs rustc did not finish are `WORKER_CRASHED`.** An internal
  compiler error (whatever the exit status, also beside ordinary
  errors), an exit status other than 0 or 1, rustc refusing the crate
  name of the invocation (an error with neither a code nor a span about a
  crate name, or a `--crate-name` lihaaf passed that contradicts the
  fixture's `#![crate_name]`), rustc reporting that it cannot read the
  fixture (a fixture removed during the run — lihaaf also checks that
  each fixture is still there right before its rustc starts), and a
  successful exit that rustc contradicts (it also reported an error, its
  closing "aborting due to" summary alone included) are never compared or
  blessed. A successful exit counts only with the fixture binary it must
  have written: a regular, non-empty `<attempt_dir>/fixture` in the
  attempt directory lihaaf created empty for that run. A compile_fail
  run whose errors normalization removes entirely (the suite's
  `strip_lines` / `strip_line_prefixes` took every line) is
  `WORKER_CRASHED` too: an empty snapshot would match every such failure.
- **Environment failures are not fixture diagnostics.** lihaaf supplies
  every crate a fixture can see. When a failed rustc run shows that
  this environment is unusable, the fixture's output describes the
  environment rather than the code under test: lihaaf never compares
  that output with a snapshot or blesses it, stops dispatching new
  fixtures, and ends the session with `CRATE_LOAD_FAILED` (Section 10.2).
  The cases, each with its own cause and advice in the message:
  - rustc cannot load a crate lihaaf supplies: E0463 naming the dylib
    crate, a crate an `extern_crates` / `dev_deps` entry resolved to
    (under the name its `--extern` carries, or its library name — not
    the entry's spelling), or a standard-library crate, or naming two
    crates (rustc's form for a missing dependency
    of a supplied crate; reached through a `use` import, the same
    missing dependency is reported against the supplied crate itself);
    any other crate-locator error (E0460, E0461, E0462, E0464, E0514,
    E0519, E0523, E0786); or rustc's `extern location for <crate> does
    not exist: <path>` (or `is not a file`) for exactly a crate and path
    lihaaf passed — the same words in a fixture's `compile_error!` name
    no such pair;
  - an error carries, directly, rustc's note that two different builds
    of one crate met — exactly "there are multiple different versions
    of crate `x` in the dependency graph", pointing at the two builds —
    for an `x` lihaaf supplies (an entry, a library in the fixture
    dependency directory, the dylib, or a standard-library crate),
    whatever its error code. The phrase inside another message, in a
    note that points at nothing (a fixture's own
    `#[diagnostic::on_unimplemented]` note), or naming a crate lihaaf
    does not supply, stays the fixture's own diagnostic. When an entry's
    `@<version>` chose the build of `x` fixtures received among several,
    the advice names that entry, the version it chose, and the other
    versions to choose instead; otherwise it suggests a fresh build;
  - an error about rustc's own invocation — one with neither a code nor
    a span — that depends on the toolchain, the filesystem, or the
    libraries lihaaf assembled: the linker failing, missing, or not
    starting (also for a compile_pass fixture); an output rustc cannot
    write into the fixture's work directory; or a crate available only
    in a form rustc cannot link with the others (`cannot satisfy
    dependencies so `std` only shows up once`, `crate `x` required to be
    available in rlib format`);
  - rustc exits with an error status without reporting any error-level
    diagnostic besides its closing "aborting due to" summary: it failed
    before compiling the fixture.

  An E0463 for a crate lihaaf does not supply stays an ordinary
  diagnostic: that is what a fixture's own `extern crate missing;`
  produces. So do a codeless `compile_error!` (it points at the fixture)
  and an error without a span that fixture code provokes on purpose
  (`#![no_std]` without a `#[panic_handler]`).
- **`--bless` writes the classified run.** The snapshot written for a
  `SNAPSHOT_DIFF` or `SNAPSHOT_MISSING` fixture is the normalized output
  of the run that produced the verdict; rustc is not run a second time.
- `-A<lint>`: one argument per lint the suite configures for `-A`
  (Section 3.2); omitted when the list is empty; forwarded verbatim to
  rustc with no shell expansion (lihaaf uses `Command::arg`, not a shell
  string).
- `--cfg=feature="<name>"`: one argument per entry of the suite's
  `features` that names a feature of the dylib package (Section 3.2); a
  dependency's feature gives fixtures no cfg.
- `--error-format=json` is non-negotiable. It gives lihaaf structured
  diagnostics with stable spans, allowing normalization without text
  parsing. The plain-text rendering (which is what the snapshot stores)
  is reconstructed from the JSON `rendered` field per diagnostic.

**Artifact cleanup is immediate and unconditional.** After each
fixture's verdict is captured — regardless of whether the fixture
passed, failed, timed out, or crashed — lihaaf immediately removes the
per-fixture work directory, including the fixture binary, intermediate
object files, the fixture's `.fingerprint` data, and any other
rustc-emitted files. This is not a best-effort cleanup at session exit;
it happens per-fixture, right after the verdict is emitted.

The reason cleanup is unconditional and immediate is that the failure
cases are when disk pressure matters most. A CI run with 50 failing
fixtures that retains their binaries leaves behind the same disk
footprint as the trybuild model lihaaf exists to avoid. The verdict
printed to stdout (and captured in any future `--report` output) is
the persistent output. The binary is throwaway.

Cleanup removes the work directory — created with lihaaf's ownership
marker, and removed only while it holds it (Section 4.8) — entry by entry
relative to its open parent, without following any symbolic link inside
it.

**Cleanup-failure policy.** When the per-fixture removal returns an
error (permission denied, filesystem error, foreign
process holding a file open, transient I/O failure), lihaaf:

1. Records the cleanup error against that fixture's verdict slot — the
   fixture's pass/fail outcome is unchanged, but a `CLEANUP_FAILED`
   diagnostic is appended (path of the workdir + the OS error).
2. Continues the run. A cleanup failure on one fixture does NOT abort
   the session.
3. At session end, if any cleanup errors accumulated, lihaaf prints
   the surviving paths and exits with a distinct exit code
   (`CLEANUP_RESIDUE` — Section 10) so CI can flag the residue without
   confusing it with a fixture-verdict failure. The fixture verdicts
   themselves still determine pass/fail; the cleanup-residue exit
   code is OR'd in.
4. The session-temp parent directory is NOT removed at session end if
   it contains residue from a `CLEANUP_FAILED` fixture — leaving the
   residue visible is more useful than silently retrying a removal
   that already failed once.

This policy makes a leaky filesystem visible without distorting the
verdict signal that adopters consume.

**`--keep-output` opt-in.** When `--keep-output` is set, lihaaf
preserves all per-fixture work directories for the duration of the run.
This is a local-development escape hatch for when an engineer needs to
inspect a binary or re-invoke rustc with different flags on a specific
fixture. Never set in CI — it defeats the disk footprint guarantee.
The preserved directories live under the per-session temporary
directory, `target/lihaaf-session-<random>/`, laid out as the start of
this section describes; its path is printed to stderr at session end so the engineer
knows where to look.

The per-session temporary directory (parent of all per-fixture work
directories) is removed when dispatch ends, however it ends (a session
stopped by a drift or an environment failure included), EXCEPT when
`--keep-output` is set or a fixture's work directory could not be
removed: that residue stays visible as `CLEANUP_RESIDUE` (Section
10.2). A failure to remove the session directory itself is
`CLEANUP_RESIDUE` as well, reported with the path and the error.

### 5.4 OOM containment

OOM containment is required because leaving it out would cause exactly
the cross-fixture flake Section 5.2 warns about, on the very runs
where adopters set `-j` aggressively for throughput.

Mechanism:

- After spawn, lihaaf samples each worker's per-process resident set
  size at a short interval suited to catching runaway allocation before
  the OS OOMkiller fires. The interval must be short enough to be
  meaningful relative to Section 5.2's cross-fixture-flake threshold:
  lihaaf samples every 100 ms, reading per-process RSS with each
  platform's own API. Per-platform API selection requires care — for example, an API that returns only cumulative
  statistics for already-terminated children rather than live per-child
  RSS would silently fail to enforce the ceiling (see KR-5). The
  Linux reader is verified against live rustc children; the macOS and
  Windows readers compile, but no test runs them (KR-5).
- If RSS exceeds `per_fixture_memory_mb`, the worker is terminated via
  the platform's graceful-then-forceful pair (on Unix, `SIGTERM`, then
  `SIGKILL` after a 2-second grace; elsewhere, an immediate kill). At the moment the termination
  signal is sent, lihaaf records a per-worker `harness_initiated_kill =
  true` flag — this flag is the load-bearing piece of attribution data
  for the verdict classification below.
- The fixture is marked needs-retry, and the session's parallelism
  drops by one at once (floor: 1), before the retry is admitted. While
  a retry waits, no new fixture starts: the runs already active finish,
  and the retry then runs alone, in an attempt directory of its own
  (Section 5.3). Afterwards dispatch continues at the reduced
  parallelism. Two fixtures killed at about the same time retry one
  after the other.
- A retry is a new run: the freshness invariants (Section 4.5) are
  checked right before it. A dispatch that stops while a retry waits
  (Section 10.2), or a drift found right before it, gives the retry up:
  the fixture has no verdict, is reported as an out-of-memory retry not
  run, and its work directory is removed. A retry whose attempt
  directory cannot be created is `WORKER_CRASHED`, naming the directory.
- If the serial retry also OOMs (i.e., the harness sent a kill signal
  again), the verdict is `MEMORY_EXHAUSTED` (Section 10) and the run
  continues at the reduced parallelism.

**OOM attribution heuristic.** The kill-retry path fires only when
lihaaf's own RSS-ceiling check triggered the kill
(`harness_initiated_kill == true` on the worker that exited). When a
worker exits with a kill signal that lihaaf did NOT initiate — external
`SIGKILL` from the OS OOMkiller (Linux), `jetsam` (macOS), parent shell
`kill -9`, scheduler-OOM targeting a sibling process, or any other
source — the verdict is `WORKER_CRASHED` (Section 5.5), NOT
`MEMORY_EXHAUSTED`, and the kill-retry path does NOT fire. This is the
honest classification: lihaaf knows it killed the worker only when it
sent the signal itself; everything else is crash territory whose root
cause lihaaf cannot reliably attribute to memory pressure. KR-1
documents the resulting gap (rapid OOM where the OS kills before
lihaaf's 100 ms sampling can fire surfaces as `WORKER_CRASHED` with no
lihaaf-side ceiling event); cgroups-based memory limits on Linux
would close it, and lihaaf does not implement them.

Default `per_fixture_memory_mb` is 1024 MB, enough for typical
proc-macro fixtures (see Section 3.2); the parallelism cap of Section
5.2 divides the machine's RAM by it. Adopters override the
config key when their fixtures legitimately need more (generic-heavy
fixtures whose monomorphization expands hugely).

### 5.5 Non-OOM crash isolation

If a worker process exits with a signal (SIGSEGV, SIGABRT) or a
non-rustc exit code, the fixture is marked with a `WORKER_CRASHED`
verdict naming the signal/code. Other workers continue uninterrupted —
the harness explicitly does NOT abort the run on a single worker
crash. This is the same posture as `cargo test` and avoids one buggy
fixture poisoning a 200-fixture run.

### 5.6 Timeout

`fixture_timeout_secs` (default 90) bounds wall-clock time for the
worker process. On exceedance, lihaaf sends `SIGTERM` then `SIGKILL`
exactly as the OOM path does. Verdict: `TIMEOUT`. No retry — timeouts
are usually load-bearing signals about a fixture's structure (e.g.,
infinite trait recursion), not noise to be papered over.

### 5.7 Determinism

Within a single invocation, with `-j 1`, fixture verdicts are emitted
in lexicographic relative-path order. With `-j > 1`, verdicts are
emitted in completion order, but the final aggregate report sorts them
back to lexicographic order. Adopters who need wall-clock-deterministic
ordering (e.g., for CI-side log diffing) use `-j 1`.

---

## 6. Stderr normalization

### 6.1 The no-regex constraint

The harness MUST NOT depend on any Rust regex engine — `regex`,
`regex-lite`, `fancy-regex`, `regex-automata`, or any wrapper. Adopter
projects routinely carry no-regex policies that extend through dev-dep
trees, and lihaaf is intended to land in dev-deps; the constraint
preserves that compatibility from the start.

The constraint also stands on its own merits independent of any
adopter policy. Compile-fail testing is a tight inner loop and the
normalization step runs on every fixture's stderr; pulling in a regex
engine for what amounts to fixed-string substitution and a handful of
well-shaped scans bloats the binary, the build time, and the audit
surface for negligible gain.

### 6.2 What gets normalized

rustc stderr contains environment-dependent text that would otherwise
make snapshots non-portable across machines, toolchain versions, and
working directories. The normalizer rewrites these to placeholders.
The categories the harness normalizes:

- **Absolute paths to the fixture's directory** → `$DIR`. Any path
  prefix matching the fixture directory (the directory holding the
  fixture `.rs` file) becomes `$DIR/`.
- **Workspace-root paths** → `$WORKSPACE`. Any path prefix matching
  the root the suite normalizes against: the directory of the package
  that holds `[package.metadata.lihaaf]`, or for a staged suite
  (`build_targets = ["tests"]`) the root of the workspace Cargo reports
  for that package (`cargo metadata --no-deps`, `workspace_root`) —
  which honors `package.workspace`, `[workspace] exclude`, and a package
  that is its own workspace inside another, where the first ancestor
  manifest with a `[workspace]` table would not.
- **rustc sysroot paths** → `$RUST`. Any path prefix matching the
  captured sysroot (Section 4.1 stage 2).
- **Standard-library sources rustc cannot read** →
  `$RUST/lib/rustlib/src/rust/`. Official toolchains record their
  standard library's source paths under the virtual prefix
  `/rustc/<commit-hash>/`; rustc maps it to
  `<sysroot>/lib/rustlib/src/rust/` only when the `rust-src` component is
  installed. The virtual prefix — with exactly the commit hash
  `rustc -vV` reports, so another toolchain's paths are left alone — is
  rewritten to the form the installed path takes under the `$RUST` rule,
  so a pointer into the standard library reads the same either way and
  the commit hash, which changes with every toolchain, never reaches a
  snapshot. A toolchain without a commit hash gets no such rule.
- **Cargo registry paths** → `$CARGO/registry/`. Any path prefix
  matching `<CARGO_HOME>/registry/`. The volatile registry index hash
  segment (`<host>-<16hex>`) that follows the prefix is collapsed to the
  stable placeholder token `$CARGO_HASH` so registry-path snapshots are
  portable across machines, for the two cargo-used registry hosts
  `index.crates.io` and `github.com` — e.g.
  `$CARGO/registry/src/index.crates.io-<16hex>/serde-1.0.0/src/lib.rs`
  normalizes to `$CARGO/registry/src/$CARGO_HASH/serde-1.0.0/src/lib.rs`.
- **Foreign span source bodies** (both primary `-->` and secondary `:::`
  spans) → replaced with a kind-matched placeholder (`$RUST_SRC` / `$CARGO_SRC`
  / `$WORKSPACE_SRC`). When a `-->` or `:::` span pointer resolves to a
  non-fixture placeholder (`$RUST`, `$CARGO`, `$WORKSPACE`), the pointer's
  trailing `:LINE:COL` is ALWAYS stripped (even if no body follows), and any
  quoted source content beneath it — the gutter line number, the source text,
  and the caret/underline — collapses to a SINGLE placeholder line matching the
  pointer's tree, so stdlib/registry/workspace source drift across rustc
  versions and platforms does not break snapshots. This applies equally to a
  primary `-->` span (e.g. an error whose primary location lands in a dependency
  macro) and a secondary `:::` span — both are normalized the same way. The
  fixture's OWN spans (`$DIR/...`) are NOT affected — their line/column numbers
  remain pinned by fixture content (§6.3). Default-on; opt out per suite with
  `keep_foreign_span_bodies` (§6.6).
- **Backslashes in paths** → forward slashes. Windows path output is
  rewritten to POSIX form so snapshots are byte-identical across OS.
- **Line endings** — `\r\n` → `\n` everywhere.
- **TypeId hashes** in error messages (the `#0`-suffixed hash that
  rustc emits in some `expected … found …` messages) → the literal
  `$TYPEID`.
- **Trailing whitespace** on each line → stripped.
- **Multiple blank lines** → collapsed to one.
- **Adopter-defined `extra_substitutions`** (see §6.6) — applied AFTER
  the built-in placeholders above and BEFORE TypeId collapse. Empty
  by default; opt-in only.
- **Adopter-defined `strip_lines` / `strip_line_prefixes`** (see §6.6)
  — full-line exact-match and prefix-match drops applied after
  per-line trim-trailing-whitespace and before blank-line collapse.
  Empty by default; opt-in only.

### 6.3 What does NOT get normalized

- **Diagnostic text outside foreign span source bodies** — error codes,
  message text, help text, and the span pointers (`^^^`) of the fixture's
  OWN (`$DIR`) spans. Preserved byte-for-byte; a change in rustc's
  wording IS a snapshot change and adopters use `--bless` to accept
  it. Hiding wording drift would weaken the snapshot signal. (Exception:
  span pointers and caret/underline lines WITHIN a foreign span source body —
  a `-->`/`:::` block whose pointer resolves to `$RUST` / `$CARGO` /
  `$WORKSPACE` — are NOT preserved; they are normalized under §6.2 as part of
  the body suppression: the source-text gutter line collapses to a single
  `$RUST_SRC` / `$CARGO_SRC` / `$WORKSPACE_SRC` placeholder line and the
  caret/underline line is dropped, because foreign source content drifts across
  rustc versions and platforms.)
- **Line and column numbers in the fixture's own spans** (`--> $DIR/...`)
  — pinned by fixture content. Editing a fixture shifts its line numbers
  and the snapshot legitimately needs re-blessing. (Line and column numbers
  in FOREIGN spans — `$RUST` / `$CARGO` / `$WORKSPACE` — are normalized away
  with the foreign-span source body; see §6.2.)
- **Suggestion text** ("help: there is a method `foo` with a similar
  name") — preserved. Part of a fixture's observable behavior;
  adopters often pin the suggestion shape.
- Note: a bare `see issue #NNN` reference collapses to `$TYPEID` via the
  TypeId rule (§6.2); the unstable-attribute form (`#[unstable(... issue =
  "NNN")]`) inside a foreign source body is removed by foreign-span-body
  normalization (§6.2).

### 6.4 The byte-level approach

The normalizer is a behavioral contract over the categories in §6.2
and §6.3. The implementation must:

- Use stdlib primitives only — no regex engine of any kind (see §6.1).
- Enforce a **longest-prefix-wins** rule: when multiple path-prefix
  matchers could fire on the same substring, the longest matching
  prefix takes priority. For example, a substring beginning with
  `$WORKSPACE/target/release/deps/` must resolve to its own
  placeholder before the shorter `$WORKSPACE/` matcher would. This
  rule is behavioral — it determines which placeholder appears in the
  output when prefix matchers overlap.
- §6.2 and §6.3 are the contract for which substrings are rewritten
  and which are not. Data structures, iteration order, and matching
  strategy are implementation details within these contracts.

The TypeId rewrite must replace every occurrence of `#` followed by
one or more ASCII digits on a given line with the literal `$TYPEID`.
The traversal is an implementation detail.

### 6.5 Determinism contract

For a `(fixture, dylib SHA-256, rustc release, OS, extra_substitutions,
strip_lines, strip_line_prefixes, keep_foreign_span_bodies)` tuple, the
normalized stderr is byte-deterministic. The normalizer has no hidden state, no
env-dependent paths it doesn't capture, and no wall-clock dependency.
Snapshots survive cross-machine reruns when the toolchain matches and
the adopter-defined override vectors are stable. The three adopter
override vectors — plus the boolean `keep_foreign_span_bodies` opt-out —
enter the determinism tuple as the validated, typed contents of the
resolved `Suite` (per-suite REPLACE semantics — see §3.6 and §6.6); two
adopters with identical override TOML (and the same `keep_foreign_span_bodies`
setting) produce identical normalized output for the same fixture, dylib,
and toolchain.

The `rust-src` component is part of the toolchain in this tuple. rustc
lays out a diagnostic that points into the standard library differently
when it cannot read that source: it quotes no source for the span, may
choose another span or omit a label (a "doesn't satisfy" note on a
standard-library type disappears), and sizes the line-number gutter —
and so the indentation of the whole diagnostic, the fixture's own lines
included — without that file. Section 6.2 makes the path agree;
lihaaf does not normalize the layout, which would mean rewriting what
existing snapshots record. Snapshots of such diagnostics therefore match
only between runs with the same `rust-src` state; install the component
everywhere lihaaf runs (or nowhere). When a run without `rust-src`
compares or blesses a snapshot that points into the standard library,
lihaaf prints one `lihaaf: warning:` line naming those fixtures. When a
run with `rust-src` finds such snapshots differing, the line names them
as possibly recorded without the component and says to re-bless them
with it.

The OS qualifier is honest: rustc messages can mention `\\` inside
strings (a fixture containing `\\` in source) and the normalizer
does NOT rewrite those — only path-shaped substrings on `--> ` /
`::: ` lines. This is a documented limit: per-platform snapshot files
(`.stderr.linux`, `.stderr.macos`, `.stderr.windows`) would give
fixtures that lean on paths inside strings true cross-OS portability,
and lihaaf does not implement them.

### 6.6 Adopter-extensible normalization

The §6.2 categories cover environment-independent substring rewriting
that lihaaf can derive from session-startup state (workspace root,
sysroot, cargo registry, fixture directory). Some adopter environments
have additional environment-specific noise that lihaaf cannot capture
generically: NixOS sysroot layouts, Bazel sandboxes, vendored
toolchains with non-standard prefixes, CI runner banners, rustc
trailer lines that adopters in some environments want stripped for
toolchain-agnostic snapshots.

The opt-in vector keys — `extra_substitutions`, `strip_lines`,
`strip_line_prefixes` — extend the normalizer with adopter-defined
substitution and line-drop rules. A fourth opt-in key, the boolean
`keep_foreign_span_bodies` (described below), opts a suite OUT of the
default foreign-span body suppression rather than adding rules.

**Composition order.** The normalizer applies categories in this order
per line: (1) line endings unified to `\n`; (2) backslash→slash on
path-marker lines; (3) `$LONGTYPE_FILE` placeholder; (4) built-in
path substitutions (`$DIR`, `$WORKSPACE`, `$RUST`, `$CARGO/registry`)
length-sorted longest-first — in NON-COMPAT mode the `$CARGO/registry`
prefix substitution ALSO collapses the volatile registry index hash that
follows it (the `<host>-<16hex>` segment, for the `index.crates.io` and
`github.com` hosts) to the stable placeholder token `$CARGO_HASH`.
In compat mode step (4) does NOT push the `$CARGO/registry`
prefix at all (it is gated off), so the raw `<cargo_registry>/src/<host>-<hash>/`
segment survives step (4) untouched and is collapsed instead by the
short-CARGO post-pass in step (5); (5) compat-mode short-CARGO post-pass
(when compat mode is on) — strips the whole raw
`<cargo_registry>/src/<host>-<hash>/` segment to `$CARGO/<crate>-<ver>/...`,
which is why `$CARGO_HASH` never appears in compat output (the
retained-shell `$CARGO/registry/src/$CARGO_HASH/...` form is the NON-COMPAT
shape); (6) `extra_substitutions` in declared
order; (7) foreign-span source-body suppression (default-on; on a
`-->`/`:::` pointer that resolved to `$RUST` / `$CARGO` / `$WORKSPACE`,
strips the pointer's `:LINE:COL` tail UNCONDITIONALLY and, when a body
block follows, collapses it to a single
kind-matched placeholder line
`$RUST_SRC` / `$CARGO_SRC` / `$WORKSPACE_SRC` — runs AFTER
`extra_substitutions` so adopter rewrites cannot fire inside a body that
is about to be suppressed, and so an adopter rule mapping a custom sysroot
to `$RUST` is itself detected; the pointer `:LINE:COL` tail strip is
UNCONDITIONAL and always fires, while only the body-content collapse is
skipped for suites with `keep_foreign_span_bodies = true`. In compat mode
no adopter suite config is carried, so this stage always runs — see the
compat-mode-boundary paragraph); (8) TypeId collapse; (9) trim trailing
whitespace. After the per-line loop: (10) line-drop by `strip_lines` exact
match OR `strip_line_prefixes` prefix match; (11) collapse runs of blank
lines; (12) trim trailing blank lines. Extras run AFTER built-ins so
adopter rules can refer to the placeholders (e.g.,
`from = "$RUST/lib/rust-1.95.0"` operates on the already-substituted
`$RUST` prefix). Foreign-span body suppression runs AFTER extras so an
adopter `extra_substitutions` rule cannot rewrite bytes inside a body that
is about to be normalized away, and so an adopter rule that maps a custom
sysroot onto `$RUST` is itself detected as a foreign pointer; it runs
BEFORE TypeId and the strip/blank-collapse stages. Extras run BEFORE
TypeId so an extras-introduced `#<digits>` sequence collapses to `$TYPEID`. Line-drop runs after
per-line trim so strip patterns match logical content, and BEFORE
blank-line collapse so a stripped line participates in the collapse.

**Per-suite REPLACE.** The three vector keys do NOT inherit on named
suites — a named suite that omits any of them gets `[]`, NOT the
default suite's value. The boolean `keep_foreign_span_bodies` takes the
same REPLACE scope: a named suite that omits it gets the default `false`,
NOT the default suite's value. This matches the `features` precedent
(§3.6). The sharp edge: a named suite that adds even one entry to
`extra_substitutions` must list every adopter substitution it
wants (no merge). The default-on-omit rule keeps "feature-isolated"
suites from accidentally pulling in unrelated overrides.

**Default invariant.** An adopter who does not set any of the four §6.6
opt-in keys (`extra_substitutions`, `strip_lines`, `strip_line_prefixes`,
`keep_foreign_span_bodies`) observes byte-identical output to a run with no
adopter overrides. The three vector keys are additive (empty by default);
`keep_foreign_span_bodies` defaults to `false` (= the default suppression is
on), so leaving it unset is the no-override behavior.

**Foreign-span body suppression and `keep_foreign_span_bodies`.** By default
(no adopter config), lihaaf normalizes the source body of any `-->`/`:::`
span block whose pointer resolves to a
non-fixture placeholder (`$RUST`,
`$CARGO`, `$WORKSPACE`): the gutter line number, the quoted source text, and
the caret/underline collapse to a single kind-matched placeholder line
(`$RUST_SRC`, `$CARGO_SRC`, or `$WORKSPACE_SRC`), and the pointer's trailing
`:LINE:COL` is stripped (even on a foreign pointer with no body following).
This keeps snapshots stable when stdlib / registry / workspace source drifts
across rustc versions and platforms — the situation an adopter cannot otherwise
predict, because which fixture types trigger a foreign secondary span depends
on rustc internals. The fixture's own `$DIR` spans are never touched.

Adopters whose purpose is to DETECT upstream source changes (e.g. "fail the
suite when `Vec`'s signature changes between toolchains") can disable BODY
suppression per suite with the boolean key `keep_foreign_span_bodies`, which
defaults to `false` (= suppress). It follows the same per-suite REPLACE
semantics as the substitution keys — a named suite that omits it gets
the default `false`, NOT an inherited value (§3.6).

**Scope: this key controls body CONTENT suppression only, not the pointer tail
and not the rest of the normalization pipeline.** Setting
`keep_foreign_span_bodies = true` keeps the foreign body's source text, caret
lines, and frame lines in the output instead of collapsing them to a single
`$RUST_SRC` / `$CARGO_SRC` / `$WORKSPACE_SRC` placeholder. It disables the
foreign-span body-suppression stage ONLY — it is NOT a raw byte bypass: the
surviving body lines still flow through the normalization stages that run after
suppression (TypeId collapse, trailing-whitespace trim, and blank-line
collapse — see the composition order in this section), so for example a
`#<digit>` sequence inside a kept body line is still rewritten to `$TYPEID`.
The key also does NOT preserve the `:LINE:COL` tail on the pointer line — that
volatile line/column is ALWAYS normalized away on a foreign (`$RUST` / `$CARGO`
/ `$WORKSPACE`) pointer, even with the key set. The reason: a per-release
stdlib/registry line number would break the snapshot on the next toolchain bump
even for an adopter who wants to watch the body for drift, so the metadata strip
is unconditional while the body content is kept. With the key `true`, snapshots
are expected to require re-blessing whenever the upstream source body changes;
that is the point. The key joins the determinism tuple (§6.5).

**Interaction with `extra_substitutions` (custom-sysroot / NixOS).** Because
body suppression runs AFTER `extra_substitutions`, a suite that uses
`extra_substitutions` to remap a custom sysroot, registry, or workspace path
onto `$RUST` / `$CARGO` / `$WORKSPACE` (e.g. a NixOS
`/nix/store/...-rust-*/...` sysroot mapped to `$RUST`) will ALSO have those
remapped spans' bodies suppressed — the remapped span is detected as foreign.
If you remap a custom sysroot for upstream-regression detection and need to
PRESERVE its bodies, set BOTH the `extra_substitutions` remap AND
`keep_foreign_span_bodies = true` in the same suite.

```toml
# Default suite: foreign stdlib/registry bodies are normalized away.
# (No key needed — suppression is the default.)

# A suite that pins upstream source for regression detection:
[[package.metadata.lihaaf.suite]]
name = "upstream-watch"
keep_foreign_span_bodies = true

# A suite that remaps a NixOS sysroot AND keeps its bodies for
# upstream-drift detection — BOTH keys are required:
[[package.metadata.lihaaf.suite]]
name = "nixos-upstream-watch"
keep_foreign_span_bodies = true
extra_substitutions = [
  { from = "/nix/store/abc123-rust-1.95.0/lib/rustlib", to = "$RUST/lib/rustlib" },
]
```

**`extra_substitutions` validation — `is_path_like` predicate.**
Each entry's `from` field must satisfy `is_path_like`:

1. `from.len() >= 2`.
2. `from` contains no `\n` byte.
3. **Leading-`$` guard.** If the first byte is `$`, the second byte
   must be ASCII uppercase. This rule fires BEFORE the disjunction
   below and is unconditional: `$lowercase/path` is REJECTED even
   though it contains `/`.
4. At least one of:
   - (a) contains `/`,
   - (b) contains `\`,
   - (c) matches `^\$[A-Z][A-Za-z0-9_]*$` (full-string anchored — the
     ENTIRE string is a bare placeholder token, no trailing characters
     after the placeholder tail).

The `to` field must not contain a newline; otherwise it is
unconstrained (adopters legitimately need `to = ""` for
strip-via-substitute, `to = "$RUST"`, and compound replacements).

**Why `is_path_like` is a positive allowlist.** Earlier drafts used a
substring blocklist on diagnostic markers (`error`, `warning`, `note`,
…) but the blocklist could not be closed: every closed marker list
admitted some path-bearing diagnostic or rustc trailer the allowlist
catches structurally. Positive shape gating means strip and substitute
patterns target paths and placeholders, not diagnostic text.

**Adopter `$X` placeholder convention — uppercase-only.** When an
adopter pattern's FIRST byte is `$`, lihaaf expects the next byte to
be an ASCII uppercase letter (the recognized placeholder shape is
`$[A-Z][A-Za-z0-9_]*`), e.g., `$NIX_STORE`, `$SANDBOX_ROOT`. Patterns
with leading `$lowercase` (`$nix`, `$sandbox`) are rejected at config
parse time. The leading-`$` uppercase requirement applies even when
the pattern also contains a path separator: `$nix/path` is REJECTED
(the `is_path_like` predicate's leading-`$` guard fires before the
path-separator disjunction). Interior `$lowercase` substrings WITHIN
paths (e.g., `/path/$nix/sub`, `/some/$cache/dir`) are path text, not
placeholder references, and are ACCEPTED via the path-separator
branch — the recognized-placeholder convention governs LEADING
placeholder tokens, not arbitrary `$` occurrences inside path text.
This convention matches lihaaf's built-in placeholders (`$DIR`,
`$WORKSPACE`, `$RUST`, `$CARGO`, `$TYPEID`, `$LONGTYPE_FILE`,
`$CARGO_HASH`, `$RUST_SRC`, `$CARGO_SRC`, `$WORKSPACE_SRC`) and
keeps placeholder tokens visually distinct from environment variable
expansions or shell variable references in surrounding documentation.
The last four are the registry-index-hash collapse (`$CARGO_HASH`) and
the kind-matched foreign span source-body placeholders (`$RUST_SRC` /
`$CARGO_SRC` / `$WORKSPACE_SRC`, used for both primary `-->` and secondary
`:::` foreign spans); see §6.2 for the normalization behavior each
represents.

**Bare placeholder patterns are full-string anchored.** A pattern
like `$DIR` is accepted because the entire string matches the
recognized placeholder shape — `$` + ASCII uppercase letter + zero
or more `[A-Za-z0-9_]` characters, with NO additional characters
after the tail. Patterns with trailing non-placeholder characters —
`$DIR-`, `$DIR.`, `$A!`, `$RUST extra`, `$WORKSPACE,` — are REJECTED
by the `is_path_like` predicate even though they start with a valid
placeholder prefix. Adopters who want a placeholder followed by
additional path content (e.g., `$DIR/x`, `$RUST/lib/rustlib`) must
use the path-separator branch: the pattern is accepted because it
contains `/` (or `\` on Windows), not because it starts with a
valid placeholder prefix. If you need to substitute a value that
follows a placeholder without a path separator, write the full
string in `from`: `from = "$VENDOR-extra-suffix"` is REJECTED at
config parse time because no separator is present and the bare-
placeholder branch is full-string anchored.

**`strip_lines` / `strip_line_prefixes` validation —
`is_path_like || is_banner_shape`.** Strip patterns may also target
known banner shapes. The `is_banner_shape` predicate accepts (case-
sensitive):

- The enumerated rustc trailers and tool-version banner prefixes:
  - `For more information about this error...`
  - `error: aborting due to ...`
  - `note: this error originates from ...`
  - `info: ...`
  - `linker version: ...`
- Structural banner shape — uppercase-leading lines that are 40+
  bytes long, contain a space, and include one of: `deprecated`,
  `deprecation`, `Please update`, `actions to use`, `EOL`,
  `end-of-life`.

`is_banner_shape` rejects (regardless of length): whitespace-leading
or span-context-first-byte lines (rustc span context `  |`, `^^^^^`,
`= note:`, `| trait bound`); diagnostic-body anti-prefixes
(`expected `, `found `, `the trait `, `the type `, `cannot find `,
`mismatched types`, `consider `, `help: `, `warning: `, `error[`);
and any line shorter than 20 bytes (`error`, `note`, `: ` — too
short to be a banner). Together these rules ensure span context,
diagnostic message bodies WITHOUT a path-shaped substring, and
diagnostic-keyword bare patterns are unreachable as strip patterns.

**Structural-banner-shape use cases.** The (C.2) structural-banner
alternative admits any uppercase-leading, 40+ byte, deprecation-
marker-bearing line — covering more than just CI-runner banners.
Worked examples in each subfamily:

- CI-runner deprecation: `Node.js 16 actions are deprecated. Please
  update the following actions to use Node.js 20: ...`,
  `GitHub Actions deprecation: please migrate by end-of-life date
  2026-06-01`.
- Proc-macro / code-gen deprecation: `Deprecated generator output:
  Please update the generated API before release`.
- Build-system migration: `Vendored toolchain deprecated: Please
  update to the supported version`.

The uppercase-first-byte requirement is a deliberate carve-out from
rustc's lowercase-first-byte convention (`error`, `warning`, `note`,
`help`) — that boundary, not "produced by a CI runner," is what
makes (C.2) safe to add to the strip allowlist. The enumerated
banner-prefix list (the rustc trailers + `info:` + `linker version:`
above) is closed; a future lihaaf release may extend it.

**Path-bearing diagnostic stripping caveat.** Strip patterns are
validated for SHAPE (path-shaped or banner-shaped), not for whether
the line they will match contains rustc diagnostic content. A
path-shaped strip pattern that overlaps with a path-bearing
diagnostic line (e.g.,
`strip_line_prefixes = ["error: couldn't read /build/"]` matching
`error: couldn't read /build/generated.rs`) WILL drop that line.
This is by design — the adopter has explicitly opted into dropping
lines matching the pattern. Adopters who want to preserve all
rustc-emitted error diagnostics should not write strip patterns
whose path component appears in rustc's `error: couldn't read`,
`error: linking with`, or similar path-bearing error families. The
two-key split (`strip_lines` exact-match vs `strip_line_prefixes`
prefix-match) gives adopters precise targeting: exact match for
single-instance line targeting, prefix match for line-family
targeting.

**Built-in placeholders are not reserved.** Adopters may write
`from` patterns containing `$DIR`, `$WORKSPACE`, `$RUST`,
`$CARGO/registry`, `$TYPEID` — the built-in substitution pass runs
first, so the adopter rule sees the placeholder literal in the
intermediate output and can rewrite it further (e.g.,
`{ from = "$RUST/lib/rust-1.95.0", to = "$RUST" }` collapses an
inner version-stamped sub-tree to bare `$RUST`).

**Compat-mode boundary.** The four per-suite keys (`extra_substitutions`,
`strip_lines`, `strip_line_prefixes`, `keep_foreign_span_bodies`) are
unsupported in compat mode. The compat driver (`cargo lihaaf --compat`)
synthesizes `[package.metadata.lihaaf]` and does not carry adopter TOML into
the inner session, so all four keys have no effect there; when the upstream
manifest sets any of them (top-level or in a suite), compat mode prints one
`lihaaf: warning:` line naming them rather than ignoring them silently.
Adopters who need extra-substitution or strip behavior must run the direct
lihaaf path without `--compat`. Note that foreign-span source-body suppression IS active in compat
mode as a core normalization behavior; because `keep_foreign_span_bodies` is
stripped along with the other three keys, compat-mode foreign-span suppression
is non-optional (it cannot be disabled from inside a `--compat` run). This is
intentional — compat mode normalizes foreign span bodies (both primary `-->`
and secondary `:::` spans) for the same cross-version/cross-platform stability
reason as the direct path, and the resulting trybuild-vs-lihaaf diff is
surfaced honestly in the compat envelope (§3.2.2, §9.2).

---

## 7. Snapshot diff and bless

### 7.1 The snapshot file

Each compile_fail fixture has a sibling `.stderr` file with the
expected normalized stderr. Compile_pass fixtures have no `.stderr`
sibling; the assertion is "rustc exits 0" and the rendered diagnostics
(if any — warnings) are not compared against a snapshot. Compile_pass
fixtures with warnings still pass; warning-aware compile_pass is not
implemented (Section 7.5).

A missing `.stderr` for a compile_fail fixture is treated as
"snapshot empty"; the diff will produce a full insertion and the
adopter is expected to bless. The harness does NOT auto-create a
`.stderr` from the first run without `--bless`; that would silently
codify whatever rustc happened to emit on the first invocation.

### 7.2 The diff algorithm

When normalized stderr diverges from the snapshot, the harness prints
a unified diff and exits non-zero (Section 10).

The diff algorithm must satisfy these behavioral requirements:

- **Line granularity only** — never word- or character-granularity.
- **GNU-compatible unified diff output** — headers in the form
  `--- expected\n+++ actual\n@@ -<a>,<b> +<c>,<d> @@\n`, with `-`
  /`+`/` ` line prefixes. Adopters pipe through their normal diff
  pretty-printers; this header format is the contract for the
  diff-rendering pipeline adopters consume.
- **No regex dependency.** No transitive dependency on a heavy diff
  crate; the behavioral motivation is keeping the dep tree small and
  build times low.
- **Worst-case runtime bounded** per the §7.2 complexity ceiling
  (10K soft / 100K hard line ceilings, specified below).

lihaaf uses a hand-rolled Myers diff (Eugene W. Myers, 1986), which
suits the line counts of typical proc-macro stderr; any algorithm that
meets the contracts above would do.

**Complexity ceiling.** Myers diff worst-case time is O(N·D) where N
is the total line count and D is the edit distance. For typical
proc-macro stderr (10s to low hundreds of lines, low edit distance
when something changed), this is microseconds. To prevent a
pathological fixture (a multi-thousand-line stderr from a deeply
recursive macro expansion or a generated-code dump) from holding the
worker pool, lihaaf enforces a soft input ceiling of 10,000 lines per
side and a hard ceiling of 100,000 lines:

- At or below the soft ceiling: full Myers diff runs normally.
- Between soft and hard ceiling: the diff still runs, but the harness
  emits a `LARGE_SNAPSHOT` warning naming the fixture and the line
  count.
- Above the hard ceiling: the diff is skipped; the verdict is
  `SNAPSHOT_DIFF_TOO_LARGE` (Section 10) and the harness emits the
  first 100 lines of each side plus the line counts. Adopters with
  legitimate use for snapshots that large should split the fixture
  rather than tune lihaaf to handle them.

The ceilings apply to the fixture's normalized output and its snapshot
before anything else is decided, so they hold equally when the snapshot
matches, differs, or is missing: output past the hard ceiling is never
blessed into a missing snapshot, and output between the ceilings carries
the warning whatever the comparison finds.

The diff's memory is bounded as well as its input. The search for the
shortest edit script stops after 2,000 edits and keeps only the positions
each round of the search can reach; two sides further apart than that are
reported with every line between their common first and last lines
replaced, which is still a correct unified diff, just not a minimal one.

**Non-UTF-8 / binary-content handling.** Rustc's `--error-format=json`
emits well-formed UTF-8 strings for the `rendered` field; the
upstream invariant is that diagnostic text is UTF-8 with the BOM
stripped. Lihaaf treats any byte sequence in rustc's output that fails
UTF-8 validation, and any line that starts like a JSON diagnostic but
is not a complete one (Section 5.3), as an anomaly: the verdict is
`MALFORMED_DIAGNOSTIC` (Section 10), the diff step is skipped, and
the raw byte count + the offset of the first invalid byte (or of the
line) are included in the diagnostic. The same policy applies to the snapshot file — if it
fails to parse as UTF-8 (e.g., a stray control byte was committed),
lihaaf rejects the comparison rather than silently doing a byte-wise
diff that would produce nonsense output. Mixed line endings
(`CRLF` / `LF` / `CR`) are normalized to `LF` before line-splitting,
matching the snapshot byte-determinism rule in Section 7.4.

### 7.3 `--bless` semantics

With `--bless`, the harness:

1. Runs every selected fixture normally.
2. For each compile_fail fixture whose normalized stderr differs from
   the snapshot, OVERWRITES the snapshot.
3. For each compile_pass fixture that now fails compilation, DOES NOT
   bless — there is no snapshot to overwrite, and silently flipping
   "pass" to "fail" is wrong. The verdict is the normal compile_pass
   failure.
4. Reports each blessed file by relative path on stderr.

`LIHAAF_OVERWRITE=1` is exactly equivalent to `--bless`. Both
accepted; both have the same effect. The env-var form exists for
CI-side scripts that prefer injecting env to rewriting invocations.

`--bless` is destructive — it overwrites checked-in `.stderr` files
without confirmation. The harness assumes adopters have version
control and review diffs before committing.

A snapshot lihaaf does not write despite `--bless` is reported on its own
line, `lihaaf: warning: <fixture>: the snapshot was not blessed: <why>
(<snapshot>)`, whatever `--quiet` says, and the fixture keeps its
`SNAPSHOT_DIFF` or `SNAPSHOT_MISSING` verdict; a Rust caller finds the
reason in the result's `bless_failure`. Output that is no account of the
fixture's source (Section 5.3) or past the hard ceiling (Section 7.2) is
never blessable in the first place.

A snapshot is written only into the fixture's own directory, and only
while that is still the directory discovery read (a directory replaced
during the run, for example by a symbolic link to another place, is
never written into). The write holds an exclusive advisory lock on the
fixture directory, so lihaaf sessions blessing in the same directory —
also sessions that use different target directories — take turns. Under
that lock lihaaf checks that the fixture is still a regular file there
(a snapshot never outlives its fixture) and that the snapshot is still
what the comparison read: a snapshot that another writer changed or
created after the comparison is left as it is, and the fixture keeps its
`SNAPSHOT_DIFF` or `SNAPSHOT_MISSING` verdict, to be compared again on
the next run. A missing snapshot is then created only if nothing exists
at its path; an existing one is replaced through a temporary file
(Section 7.4).

### 7.4 Snapshot byte-determinism

Snapshots are written with LF line endings on every platform and a
final newline. They are rewritten in full (no append; no in-place
edit). This guarantees adopter `.stderr` files are byte-identical
across reruns and across OS, making them safe to commit and review in
PRs without git's CRLF normalization fighting back.

Every file lihaaf writes — snapshots, `manifest.json`, generated
manifests, compat reports — is written to a new temporary file in the
destination's directory and renamed onto the destination. The temporary
is created exclusively under a random, hidden name without an extension
(`.lihaaf-tmp-<16 hex digits>`, which fixture discovery never reads), so a
file, symbolic link, or hard link that already exists in that directory is
never opened for writing or truncated. A symbolic link or hard link at the
destination itself is replaced as a directory entry: the file it points
at, or the file's other names, keep their bytes.

### 7.5 What about compile_pass diagnostics?

Compile_pass fixtures may emit warnings. lihaaf ignores these — the
verdict is purely "rustc exited 0". lihaaf omits warning-aware
compile_pass because the dominant macro-testing workload is "macro
emits valid Rust that type-checks," and adopters who want to pin
warning text today can write a compile_fail fixture with
`#![deny(...)]` at the top.

If demand surfaces, a `compile_pass_warnings_*` directory convention
parallel to compile_fail, with the same snapshot-and-bless flow, is the
natural extension.

---

## 8. CLI

### 8.1 Invocation

The harness ships one binary, `cargo-lihaaf`, conforming to the cargo
subcommand convention (the binary is invoked as `cargo lihaaf` and
cargo passes `lihaaf` as the first argument; the binary strips it).

```
cargo lihaaf [OPTIONS]
```

There are no subcommands. Every operation is a flag on the single
top-level invocation. This keeps the surface small and the semver story
simple (Section 8.5): a flag may be added in any release, and removing a
flag or changing its meaning requires a minor-version bump before 1.0.

### 8.2 Flags

Each flag below is part of the semver-covered surface (Section 8.5).

#### `--bless`

Overwrite `.stderr` snapshots whose normalized output differs from
disk. See Section 7.3. Equivalent env: `LIHAAF_OVERWRITE=1`.

#### `--filter <substr>`

Run only fixtures whose relative path (from crate root) contains the
literal substring. Multiple `--filter` flags are OR'd. Substring
match (not glob, not regex), case-sensitive. The match is against the
full relative path, not just the file stem — `--filter derive/`
selects a directory, `--filter derive_enum` the fixtures whose names
contain it.
A filter that matches none of the selected suites' fixtures is
`CONFIG_INVALID` (exit 64): a run that tests nothing must not pass.

#### `-j <n>`, `--jobs <n>`

Override the worker parallelism cap. `<n>` must be a positive
integer. The harness uses `min(n, RAM_cap)` — the explicit override
does NOT bypass the RAM cap (Section 5.2). Adopters with genuine RAM
headroom should raise `per_fixture_memory_mb`, which lifts the cap.

#### `--no-cache`

Force a fresh build of every suite. Before any build, lihaaf removes, for
every suite in the configuration (not only the selected ones), the
manifest (`target/lihaaf/manifest[-<suite>].json`), the lihaaf build
directory (`target/lihaaf-build[-<suite>]`, which holds Cargo's
incremental state for the suite), and the fixture dependency directory
(`target/lihaaf/deps[-<suite>]`). Each directory is removed, with
everything in it, only when it holds lihaaf's marker (Section 4.8);
anything else at its name stops the session first.

#### `-p <package>`, `--package <package>` (compat mode only)

Workspace-member package selector. When `--compat` is set and
`--compat-root` points at a workspace ROOT manifest (declares
`[workspace]` without `[package]`), `--package <pkg>` resolves the
upstream manifest to the workspace member whose `[package].name`
equals `<pkg>`. The member is located by expanding the
`[workspace.members]` array against the workspace-root directory and
matching candidate manifests by their declared package name (cargo's
`[package].name` is not workspace-inheritable, so the match is on the
member's own field).

The workspace's `[workspace.dependencies]`, `[workspace.package]`,
`[workspace.lints]`, `[workspace.metadata]`, `[workspace.resolver]`,
`[replace]`, and `[profile.*]` tables are carried down into the staged
overlay, along with ALL `[patch.<registry>]` subtables from the workspace
root (crates-io, vendored aliases, named alt registries), so the member's
`{ workspace = true }` references and patch resolution match baseline
cargo's behavior at the workspace-root level. The Option H 4-rule
self-patch policy applies only to `[patch.crates-io]` specifically (the
upstream's self-entry is keyed under crates-io by convention; alt-registry
entries do not pose the trait-collision problem the policy addresses);
non-crates-io registry tables are carried verbatim under standard
key-collision discipline.

Required when `--compat-root` points at a workspace root; rejected
otherwise (the resolver verifies the shape and surfaces a directed
diagnostic). Mutually exclusive with `--compat-manifest` (which
supplies an explicit manifest path, bypassing the resolver). Mirrors
cargo's `-p` convention; multi-valued is rejected at parse time
(single package per invocation).

**Supported shape.** Only virtual workspaces are supported (workspace
root declares `[workspace]` WITHOUT `[package]`). The package+workspace
shape (root declares both `[package]` and `[workspace]`, treating the
root as both a workspace coordinator AND a publishable package) is
not supported; the resolver REJECTs that shape with a directed
diagnostic.

Example invocation for axum-macros:

```bash
cargo lihaaf --compat \
  --compat-root /path/to/tokio-rs/axum \
  --package axum-macros \
  --compat-report /tmp/report.json
```

The baseline runner argv must also include `-p <pkg>` so cargo runs
only the target member's tests; pass it via
`--compat-cargo-test-argv '["cargo","test","-p","axum-macros"]'`.

#### `--manifest-path <path>`

Override the consumer `Cargo.toml` location. Default is cargo's
normal "current directory + parent walk" lookup. Useful in CI.

#### `--list`

Print the fixtures the harness would run, one relative path per line,
and exit 0. Does not build the dylib or compile a fixture. Composable
with `--filter`. For CI-side sharding. The fixture-directory and
selection checks of Section 3.4 apply, so a mistyped directory or a
filter that matches nothing exits 64 here too.

#### `--quiet`, `-q`

Suppress per-fixture progress. Only the aggregate report, non-`OK`
verdict lines (`BLESSED` included, naming each snapshot `--bless`
rewrote), and warnings (`LARGE_SNAPSHOT` and `lihaaf: warning:`
lines, each describing a snapshot or dependency condition the adopter
cannot otherwise see) print.

#### `--verbose`, `-v`

Print each fixture's rustc command before running it, plus captured
stderr regardless of normalization outcome. The command is one line for
a POSIX shell, rendered from the command lihaaf runs: `cd` to the
directory it runs in, the environment it sets (`LD_LIBRARY_PATH`,
`CARGO_MANIFEST_DIR`), the compiler, and every argument, each word quoted
so that pasting the line reruns that compile while the session's
directories exist. Words that are not Unicode or hold a control character
use ANSI-C quoting (`$'...'`), which `bash`, `zsh`, and `ksh` read. The
`invocation:` lines of Cargo failures are rendered the same way.

#### `--use-symlink`

Skip the lihaaf-managed dylib copy (Section 4.3) and create a symbolic
link instead. This saves the copy cost (~few hundred ms, ~30 MB disk)
at the cost of safety: lihaaf will NOT detect concurrent cargo activity
when this flag is set. If a sibling cargo invocation replaces the
cargo-managed dylib between fixture dispatches, workers may receive a
torn read, a different ABI version, or an absent file, producing
`WORKER_CRASHED` or wrong verdicts with no clear diagnostic.

Safety contract: the caller asserts that no concurrent cargo build will
modify `target/` for the duration of the lihaaf session. Typical safe
context: a single-process CI runner with a dedicated `target/` directory
that has no concurrent jobs. Never set when an IDE `cargo check` loop or
a second terminal `cargo build` might be active.

#### `--keep-output`

Preserve per-fixture work directories after verdict capture, for the
duration of the run. Default is immediate cleanup after each verdict
(Section 5.3). Use this to inspect a fixture binary, re-invoke rustc
with different flags, or diagnose a `WORKER_CRASHED` verdict by
examining the partial output.

Work directories are printed to stderr at session end so the engineer
can find them. The per-session temporary parent directory is also kept
when `--keep-output` is set.

Local-development escape hatch only. Never set in CI — it defeats the
disk footprint guarantee that is lihaaf's reason for existing.

#### `--help`, `-h`, `--version`, `-V`

Standard.

### 8.3 Exit codes

See Section 10. The CLI's exit code is the maximum (most severe) of
all per-fixture verdicts plus the session-level outcomes.

### 8.4 What the CLI does NOT do

These are conscious omissions, not oversights:

- **No `--watch` mode.** Section 11.4.
- **No `--coverage` flag.** Section 11.2.
- **No `--report html|json|junit` flag.** Section 11.3. lihaaf emits
  text only.
- **No interactive bless.** Section 7.3.
- **No `--target <triple>` flag.** Section 11.1. lihaaf always builds
  and compiles fixtures for the host triple `rustc -vV` reports.
- **No `--profile <name>` flag.** lihaaf always uses release. The
  decision (Section 4.2) is conscious.

### 8.5 Semver commitment

lihaaf follows Cargo's semver rules. Before 1.0 the minor version is the
compatibility boundary: every `0.N.x` release is compatible with `0.N.0`,
and a release that breaks compatibility bumps the minor version and lists
the break in the changelog. Within a minor series lihaaf commits to:

- **Flag stability.** No flag listed in 8.2 disappears or changes
  semantics.
- **Exit-code stability.** The codes in Section 10 keep their meaning.
  Adding a new failure mode produces a new code.
- **Configuration stability.** Every accepted `[package.metadata.lihaaf]`
  key keeps its meaning; new keys may appear.
- **Snapshot format stability.** Normalized `.stderr` snapshot bytes
  produced by lihaaf `0.N.x` are also produced by lihaaf `0.N.y` for any
  `y ≥ x`, modulo normalization rules an adopter explicitly opts into.
  A change to the default normalization set changes snapshot bytes, so it
  ships in a new minor version.
- **Rust API stability.** The crate-root re-exports and the `cli`,
  `config`, `exit`, and `verdict` modules follow the same rules.
  `#[doc(hidden)]` items are excluded. Public enums, their struct-like
  variants, and public structs are `#[non_exhaustive]`, so added
  variants and fields are compatible changes (a pattern naming a
  variant's fields needs `..`). The one tuple variant,
  `Error::Session(Outcome)`, is frozen: it holds exactly one `Outcome`,
  and more about a session-level failure goes into the `Outcome`.
  `Error::process_exit_status` is the status the binary exits with for
  an error (Section 10.3).

A minor-version bump may remove or change any of the above; the changelog
entry for that release lists each such change with upgrade guidance.

Compat mode (`cargo lihaaf --compat`, see `docs/compatibility-plan.md`) is
experimental and outside these commitments until it is declared stable:
`--compat` and the flags only compat mode reads, its report schema and
contents, its messages and exit statuses, and its gate and pilot tooling
may change in any release. Every compat run starts with the line
`lihaaf: warning: compat mode is experimental` on stderr, outside the
report.

---

## 9. Validation strategy

### 9.1 Side-by-side parity with the prior art

Before a release ships, the harness MUST be validated against the
canonical adopter's existing trybuild corpus by running the two
side-by-side and diffing outputs. The "canonical adopter" here is the
framework crate that drove lihaaf's design: a Rust ORM/framework with
~237 trybuild-style fixtures. lihaaf is NOT coupled to that adopter;
the generic harness happens to have a richly populated reference
corpus available.

The validation procedure:

1. Pin the toolchain to a single rustc release (the adopter's
   `rust-toolchain.toml`).
2. Run `cargo test --test trybuild_tests` in the adopter. Capture
   per-fixture pass/fail and total wall-clock.
3. Run `cargo lihaaf` in the same adopter against the same source
   files. Capture per-fixture pass/fail and total wall-clock.
4. For each fixture, compare verdicts. Each disagreement resolves to
   one of:
   - lihaaf is wrong → fix lihaaf before the release ships.
   - trybuild is wrong → record, file the trybuild issue, document.
   - Fixture is ambiguous (relies on undocumented diagnostic wording)
     → fix the fixture.
5. Compare wall-clock and parallelism. Success criterion: lihaaf
   full-sweep wall-clock ≤ 25% of trybuild full-sweep on the same
   hardware.

### 9.2 What "agreement" means

For a fixture, agreement requires:

- Both harnesses produce the same pass/fail verdict.
- For compile_fail fixtures, the normalized stderr matches the
  snapshot in BOTH harnesses (i.e., neither harness flags a snapshot
  diff). lihaaf and trybuild use different normalization
  implementations; the spec's success criterion is that both
  implementations agree on the canonical adopter's checked-in
  snapshots after Section 6.2's normalization rules are applied.
  Foreign span source bodies — for BOTH primary `-->` and secondary `:::`
  spans whose pointer resolves to `$RUST` / `$CARGO` / `$WORKSPACE`, and
  the `:LINE:COL` tail on those pointer lines — are an intentional
  lihaaf-only normalization (§6.2): trybuild does not suppress them, so any
  fixture that triggers a foreign span (primary or secondary) will show a
  lihaaf-side difference in the compat comparison. That is correct behavior,
  not a disagreement — the adopter re-blesses once under lihaaf and the
  verdict (pass/fail) is what agreement requires (§9.2 "Scope and bounds").

If lihaaf normalizes more aggressively than trybuild and produces a
shorter normalized output, the snapshot would need re-blessing under
lihaaf. That is expected and acceptable — it's a one-time migration
step adopters take when switching. The validation just needs to
confirm the verdict (pass/fail) agrees.

**Scope and bounds of this criterion.** The criterion above is a
release-gate signal for the canonical adopter's corpus. It is NOT a
cross-project fidelity proof, and lihaaf does NOT claim equivalence
to trybuild for arbitrary consumer crates. Specifically, the
"agreement" definition can pass in the presence of:

- **Diagnostic-quality drift** that preserves pass/fail outcome —
  changed column numbers, reordered notes, altered help-text wording,
  added/removed `note:` lines that the snapshot didn't capture.
- **Semantic regressions in error reporting** that don't flip the
  pass/fail verdict — for instance, a fixture that expected error
  E0277 emitting E0599 instead would pass agreement if both harnesses
  see the new error and the snapshot is re-blessed for both.
- **Noise differences from environmental factors** that lihaaf's
  normalizer handles differently from trybuild — temp paths, line
  endings, concurrent-process artifacts.

Adopters using lihaaf on consumer crates other than the canonical
adopter should expect to do their own validation pass before relying
on lihaaf for release gating. The validation strategy here is sized to
catch gross divergence on one well-characterized corpus, not to prove
fidelity across the long tail of possible proc-macro patterns.

### 9.3 Wall-clock and parallelism observations to record

For the validation report:

- Total wall-clock (each harness, full sweep).
- Wall-clock per phase bucket (the canonical adopter's trybuild driver
  is split into ~22 per-phase `#[test]` functions; lihaaf has no such
  split, so this is approximated by `--filter <phase>_`).
- Peak RSS (sum across worker pool, sampled at 100 ms intervals).
- Number of cargo invocations (trybuild: one per per-phase test fn ×
  one per fixture; lihaaf: one per session).

The numbers are reported in release notes, not in the spec
itself (the spec describes the validation procedure, not the
results).

### 9.4 Why this validation matters

A new test harness producing different verdicts from the prior art is
a footgun. Adopters won't catch a subtle difference until later, when
it surfaces as a regression escape that "the old harness would have
caught." The side-by-side run flushes those out before they become
production lore.

---

## 10. Failure modes

### 10.1 Per-fixture verdicts

Every fixture produces exactly one verdict. The verdict is the
authoritative result for that fixture in the run.

| Verdict | Meaning |
|---|---|
| `OK` | Fixture matched expectation (compile_pass: rustc exited 0; compile_fail: normalized stderr equals snapshot). |
| `EXPECTED_FAIL_BUT_PASSED` | compile_fail fixture, but rustc exited 0. |
| `EXPECTED_PASS_BUT_FAILED` | compile_pass fixture, but rustc exited non-zero. |
| `SNAPSHOT_DIFF` | compile_fail fixture, rustc failed as expected, normalized stderr differs from snapshot. |
| `SNAPSHOT_MISSING` | compile_fail fixture, rustc failed as expected, no `.stderr` file on disk. |
| `BLESSED` | `--bless` was set and the snapshot was overwritten. (Treated as OK for exit-code purposes.) |
| `TIMEOUT` | Worker exceeded `fixture_timeout_secs`. |
| `MEMORY_EXHAUSTED` | Worker exceeded `per_fixture_memory_mb` on both initial and serial retry. |
| `WORKER_CRASHED` | Worker exited via signal or non-rustc exit code (e.g., SIGSEGV in rustc, ICE) without lihaaf-initiated kill, rustc did not finish the fixture (an internal compiler error with any exit status, a fixture it could not read, a successful exit with errors or without the fixture binary), lihaaf could not read rustc's whole output, or lihaaf's own handling of the fixture panicked (Section 5.3). The verdict line names the signal/code, the cause, or the panic message. A panic never aborts the session or loses a fixture: the other fixtures run, and the panicking worker gives back its place. A fixture whose verdict lihaaf lost (its worker failed outside the run, before handing the verdict on), or that no worker reached while dispatch went on, is `WORKER_CRASHED` too, saying so. Every selected fixture ends exactly once: with a verdict, or in the list of fixtures without one (Section 10.2). |
| `SNAPSHOT_DIFF_TOO_LARGE` | compile_fail fixture, normalized stderr or snapshot exceeds the 100,000-line hard ceiling (Section 7.2). Diff is skipped; the verdict line includes both line counts and the first 100 lines of each side. |
| `MALFORMED_DIAGNOSTIC` | Non-UTF-8 bytes in rustc's `--error-format=json` output or in the snapshot file, or a line of rustc's output that starts like a JSON diagnostic but is not a complete one. Diff is skipped; the verdict carries the byte offset where validation failed and the byte count (Section 7.2). |
| `CLEANUP_FAILED` | The fixture's pass/fail outcome is captured normally, but the per-fixture work directory could not be removed (filesystem error, permission denied, foreign process holding a file open). Appended to the fixture's verdict slot rather than replacing it; surfaces at session end as the `CLEANUP_RESIDUE` session outcome. |

### 10.2 Session-level outcomes

Independent of per-fixture verdicts, the session itself can fail.
`CONFIG_INVALID`, `DYLIB_BUILD_FAILED`, and `DYLIB_NOT_FOUND` happen
before any fixture runs (Section 4.1): no verdict exists and no snapshot
was written. `TOOLCHAIN_DRIFT` and `CRATE_LOAD_FAILED` can happen while
fixtures run. Dispatch then starts no further fixture (none of a later
suite either) and gives up any out-of-memory retry still waiting; the
runs already active finish with their verdicts. lihaaf prints the
aggregate of the verdicts reached plus a line naming the interrupted
suite, the suites that finished, how many snapshots were blessed before
the failure, and how many selected fixtures have no verdict, by reason:
not started, an environment failure, or an out-of-memory retry not run.
A Rust caller receives the same partial report in the error; its
`unfinished` list names each fixture without a verdict with the reason,
so the verdicts and that list account for every selected fixture
exactly once. The outcome's exit code applies either way.

When one dispatch sees both — a run that shows an environment failure
and a freshness check that finds a drift — the outcome is the more
severe `CRATE_LOAD_FAILED` (exit 68), naming the first fixture in
dispatch order that hit it, and the message continues with the drift: a
changed dylib is often why crates stopped loading, so neither is
dropped. A Rust caller finds the drift as the error's `concurrent`
outcome.

| Outcome | Meaning |
|---|---|
| `CONFIG_INVALID` | `[package.metadata.lihaaf]` missing or invalid, or the run would test less than configured: a fixture directory that does not exist, a snapshot without its fixture, an empty suite, or a `--filter` that matches nothing (Section 3.4). |
| `DYLIB_BUILD_FAILED` | The dylib build (Section 4.2) returned non-zero, or a `cargo metadata --no-deps` run failed: the one before the first build that finds the package's workspace and target directory (Section 4.1), one that reads a package outside the workspace that a path dependency names (Section 3.4), or the one that reads the suite's dependency declarations (Section 5.3). lihaaf prints what it was reading, the cargo invocation, and the captured stderr verbatim. |
| `DYLIB_NOT_FOUND` | cargo succeeded but no `compiler-artifact` message named the dylib, or several did (lihaaf lists them instead of guessing). |
| `TOOLCHAIN_DRIFT` | rustc version at fixture-dispatch differs from the version at dylib-build, or the managed dylib copy changed (Section 4.6). Can stop a session while fixtures run. |
| `CRATE_LOAD_FAILED` | A fixture's rustc showed that the fixture environment is unusable: it could not load a crate lihaaf supplies (the dylib crate, an `extern_crates` / `dev_deps` entry, one of their dependencies, or a standard-library crate), saw two different builds of one crate, could not link the fixture or write its output, could not link one copy of a crate, or failed without reporting any diagnostic (Section 5.3). Dispatch stops at the first occurrence (runs already active finish), and the output is never compared against a snapshot or blessed, so an environment failure cannot pass as `OK` even when a snapshot recorded it. lihaaf prints the suite, the fixture, the cause with matching advice, and the rustc output. |
| `MANIFEST_CORRUPT` | `target/lihaaf/manifest.json` is unreadable or schema-invalid. lihaaf treats this as a stale-cache event and rebuilds the dylib without further error. |
| `CLEANUP_RESIDUE` | One or more fixtures had `CLEANUP_FAILED` diagnostics. The session's per-fixture verdicts still determine pass/fail; this outcome is OR'd into the exit code so CI can flag the residue without confusing it with a fixture-verdict failure. The session-temp parent directory is NOT removed at session end if `CLEANUP_FAILED` residue exists — leaving it visible is more useful than silently retrying a removal that already failed. A session-temp directory lihaaf cannot remove at the end is `CLEANUP_RESIDUE` too; lihaaf prints its path and the error. |

### 10.3 Exit codes

```
0   all fixtures OK (or BLESSED)
1   one or more EXPECTED_FAIL_BUT_PASSED, EXPECTED_PASS_BUT_FAILED, or SNAPSHOT_DIFF
2   one or more SNAPSHOT_MISSING (without --bless)
3   one or more TIMEOUT
4   one or more MEMORY_EXHAUSTED
5   one or more WORKER_CRASHED
6   one or more SNAPSHOT_DIFF_TOO_LARGE
7   one or more MALFORMED_DIAGNOSTIC
8   CLEANUP_RESIDUE (one or more CLEANUP_FAILED diagnostics; OR'd with above)
64  CONFIG_INVALID
65  DYLIB_BUILD_FAILED
66  DYLIB_NOT_FOUND
67  TOOLCHAIN_DRIFT
68  CRATE_LOAD_FAILED
```

When multiple verdicts are present in a single run, the exit code is
the maximum (most severe) one (1 < 2 < 3 < 4 < 5 < 6 < 7 < 8 < 64 <
65 < 66 < 67 < 68). `CLEANUP_RESIDUE` (8) sits between fixture failures
and session-level "couldn't even start" outcomes — disk hygiene is
worse than a normal fixture failure but doesn't invalidate the
verdict signal. The exact ordering is part of the stable surface
(Section 8.5).

The 64+ block uses `<sysexits.h>` numbering for session-level "couldn't
even start" failures, by analogy with the convention. The 1–5 block is
ad-hoc but stable.

A command line lihaaf cannot use exits before anything runs with clap's
usage status, 2, after printing its error: an unknown flag or a missing
value, a combination Section 8.2 rejects (a `--compat*` flag without
`--compat`), or a compat-mode value lihaaf finds unusable later
(`--package` naming no workspace member, an empty
`--compat-cargo-test-argv`). `--help` and `--version` exit 0. The 2
overlaps `SNAPSHOT_MISSING`; a usage error runs no fixture and prints no
summary. A Rust caller gets such an error as `Error::Cli`, whose
`Error::exit_code` stays `CONFIG_INVALID` (nothing ran) while
`Error::process_exit_status` is the status the binary exits with, for
this error and every other (`Error::exit_code` for those).

### 10.4 What lihaaf does NOT do on failure

- **No retry of failed fixtures across runs.** Each invocation runs
  the selected fixtures once; failures stick.
- **No partial commit on `--bless` after some fixtures fail.** The
  bless action is independent per fixture: if fixture A's snapshot
  was blessed but fixture B's verdict is `WORKER_CRASHED`, fixture A's
  `.stderr` is still updated. Bless is per-fixture, not all-or-nothing.
- **No automatic `--bless` on snapshot-missing.** A missing snapshot is
  always a `SNAPSHOT_MISSING` verdict unless the adopter explicitly
  passes `--bless`.

### 10.5 Reproducibility floor

For a fixed `(toolchain release, dylib SHA-256, fixture content,
snapshot content, OS)` tuple, lihaaf's verdict for a given fixture is
deterministic. The harness has no nondeterminism in the verdict path —
no env-dependent normalization, no wall-clock-dependent decisions.

The wall-clock determinism floor is necessarily weaker because the
worker pool's RSS sampling and OS scheduler decisions affect
TIMEOUT/MEMORY_EXHAUSTED outcomes. Adopters whose CI is on the edge of
the timeout should raise it explicitly rather than rely on best-case
scheduling.

---

## 11. Anchored deferrals

Every cut feature below has a specific anchor — a concrete reason and
a specific future-trigger or "never" classification. None of these are
"eventually" promises; each is either truly never, or
truly waiting for a concrete signal.

### 11.1 Multi-target / cross-compilation

**Status:** not supported.

**Anchor:** The set of adopter targets driving the design is
host-Linux + host-macOS. Cross-compiling proc-macros for testing has
the additional complication that the target dylib must be loadable on
the host (proc-macro resolution happens on the host, not the target).

**Future trigger:** an adopter requests Windows-target or
embedded-target proc-macro testing AND has a host capable of running
those binaries. At that point, lihaaf adds a `--target <triple>` flag
and gates dylib linking through cargo's existing target-triple
machinery.

### 11.2 Coverage instrumentation

**Status:** not supported.

**Anchor:** `cargo-llvm-cov` drives cargo invocations end-to-end;
lihaaf bypasses cargo for the fixture path. Integration would require
forwarding `-C instrument-coverage` to per-fixture rustc and
collecting per-process profiles. Demand signal is currently zero
because fixtures mostly type-check rather than run code.

**Future trigger:** an adopter requests coverage data for fixture-side
code execution. At that point, lihaaf adds `--coverage` that sets
per-fixture RUSTFLAGS and emits profiles into `target/lihaaf/coverage/`.

### 11.3 HTML / JSON / JUnit reporters

**Status:** not supported.

**Anchor:** lihaaf emits text + exit codes. CI parses text logs fine
for compile-fail/compile-pass; JUnit XML is over-spec'd for
"fixture passed/failed" granularity.

**Future trigger:** an adopter has a structured-output pipeline
(Allure, custom dashboards). At that point, lihaaf adds `--report
json` (schema in the docs) and possibly `--report junit`. HTML never —
`cargo lihaaf | aha > out.html` is a one-liner.

### 11.4 Workshop / watch mode

**Status:** **NEVER**.

**Anchor:** The audience for a watch-mode REPL is fixture authors, and
their iteration loop is already sub-second: `cargo lihaaf --filter
<name>` with the dylib warm in cache. End-users of the adopter crate
iterate on queries via the parallel Rhai-shell consumer (Section 2.4),
not on `.rs` fixtures.

A watch mode would also undermine the "session is one process" model
that Sections 4 and 5 lean on for determinism, OOM containment, and
freshness validation. A long-running daemon with mutable cached
state is a different architecture.

If the use case ever materializes, a separate `lihaaf-watch` tool
wrapping `cargo lihaaf` with `notify`-based filesystem watching is the
right shape — not a flag on the core harness.

### 11.5 Custom test runners (`#[test]` integration)

**Status:** **NEVER**.

**Anchor:** Integrating with `#[test]` (the trybuild
`TestCases::new()` pattern) would hand parallelism control to cargo's
test scheduler (defeating Section 5.2's RAM cap), tie lihaaf's
process lifecycle to a test-binary lifecycle (complicating Section
5.4's OOM containment and Section 4.6's drift detection), and
produce two competing CLI shapes for the same workload.

Adopters who must run lihaaf via `cargo test` for organizational
reasons can write a small wrapper:

```rust
#[test]
fn lihaaf() {
    let status = std::process::Command::new("cargo")
        .arg("lihaaf")
        .status()
        .expect("cargo lihaaf");
    assert!(status.success(), "cargo lihaaf failed");
}
```

That snippet is not part of lihaaf. The harness itself ships only as a
cargo subcommand.

### 11.6 `.rhai` fixture support

**Status:** not supported, with a strong "probably never" lean.

**Anchor:** A different consumer (the Rhai-based interactive shell
mentioned in Section 2.4) has its own thin test harness for `.rhai`
content. Extending lihaaf to drive `.rhai` would couple the harness
to the Rhai consumer's domain, contradicting "lihaaf is generic."

**Future trigger:** sustained demand from multiple adopters for
non-Rust fixture types AND a clean abstraction for "compile language
X via tool Y, capture output, snapshot." If that ever surfaces, a
separate harness (possibly reusing lihaaf's worker-pool primitives)
is the right shape, not a flag on this one.

### 11.7 Workspace-scope invocation

**Status:** not supported.

**Anchor:** lihaaf is per-crate (`cargo lihaaf` from inside the consumer
crate, or `--manifest-path` pointing to it). Workspaces with multiple
crates each carrying `[package.metadata.lihaaf]` would need traversal.

**Future trigger:** an adopter has multiple workspace members with
fixture corpora and wants to drive them all in one invocation. At
that point, lihaaf adds `--workspace`, `--exclude <pkg>`, and
`--package <pkg>` matching cargo's selectors.

### 11.8 IDE integration

**Status:** not supported.

**Anchor:** IDEs hook into `cargo test` and rust-analyzer's test
discovery. lihaaf-as-subcommand doesn't fit that machinery. The CLI
surface (Section 8) needs to stabilize before IDE-plugin work.

**Future trigger:** real adopters use the CLI, and an
IDE-integration request lands with a concrete protocol (LSP
diagnostics, Test Explorer adapter). The hook gets designed with
knowledge of which IDE and which protocol — not speculatively.

### 11.9 Per-fixture result caching across runs

**Status:** not supported.

**Anchor:** lihaaf re-runs every selected fixture on every invocation.
With the dylib cached, a 200-fixture sweep finishes in seconds.
Caching requires fingerprinting `(fixture content, dylib SHA-256,
rustc release)` and the bookkeeping is not free.

**Future trigger:** an adopter's corpus grows past ~2000 fixtures and
per-fixture rustc cost dominates wall-clock. At that point, lihaaf
adds a fingerprint-keyed verdict cache under
`target/lihaaf/verdicts/` and a `--no-verdict-cache` opt-out.

### 11.10 Built-in shard splitter

**Status:** not supported.

**Anchor:** lihaaf supports CI-side sharding via `--list` + external
`split` + `--filter`. A native `--shard <i>/<n>` is convenient, not
load-bearing.

**Future trigger:** adopters report enough boilerplate around the
`--list`+`split`+`--filter` pattern. At that point, lihaaf adds
`--shard` with deterministic hashing of paths into `n` buckets.

---

## 12. Counter-arguments

The lens demands honesty about what gives the design pause. The
following are the strongest cases against the choices in this spec,
phrased as if a thoughtful skeptic were challenging it. Each is met
with the reasoning that nonetheless drove the decision in.

### 12.1 "The dylib model is fragile and hard to debug"

**The challenge.** Dynamic linking introduces failure modes absent
from the rlib world: linker version skew, `dlopen`-time symbol-
resolution failures with inscrutable messages, ABI surprises when
monomorphizations diverge between dylib build and fixture build, and
a long history of `LD_LIBRARY_PATH` pain on Linux + glibc. Trybuild's
"each fixture is a standalone cargo project" model trades wall-clock
to avoid all of this — a defensible engineering call.

**The response.** The fragility is narrower in this design and the
remaining failure modes are loud:

- ABI skew between dylib and fixture is impossible because BOTH are
  built by the SAME rustc invocation — the build captures the
  rustc release at stage 2 and any drift hard-fails before fixtures
  dispatch (Section 4.6).
- Symbol-resolution failures at fixture link time produce rustc
  diagnostics ("undefined reference to ...") that are themselves the
  test signal: either the fixture is wrong or the dylib is wrong, and
  both are observable.
- `LD_LIBRARY_PATH` is not on the runtime path — the fixture binary
  is produced but never executed. lihaaf only cares about rustc's
  exit code and stderr. This sidesteps the largest dylib pain class
  entirely.

The design accepts the narrower fragility surface in exchange for
substantial performance and parallelism wins.

### 12.2 "Hard-fail on rustc drift is too aggressive"

**The challenge.** A developer running `cargo lihaaf`, then `rustup
update`, then re-running `cargo lihaaf` hits TOOLCHAIN_DRIFT and has to
wait through a full dylib rebuild. A permissive design could detect
the drift and rebuild transparently. The spec optimizes for a rare bug
(silent ABI miscompile) at the cost of common workflow friction.

**The response.** The fail-vs-rebuild distinction lands on fail for
two reasons:

- TOOLCHAIN_DRIFT is rare in practice; the friction cost is paid
  rarely while the safety gain (a clear error pointing at what
  changed, versus a transparent rebuild that hides the toolchain
  transition from CI logs) is paid every time.
- A transparent rebuild changes the dylib SHA-256 and can flip
  verdicts for fixtures sensitive to rustc-version-specific diagnostic
  wording (suggestion text, similarly-named-method hints). An adopter
  seeing "PASSED" then "SNAPSHOT_DIFF" without a "your toolchain
  changed" signal would file a bug against lihaaf for what is
  actually a toolchain transition.

The friction is real. An opt-in `--rebuild-on-drift` that rebuilds
loudly could soften it; the default stays hard-fail.

### 12.3 "RAM-aware parallelism with OOM containment is over-engineered"

**The challenge.** Per-rustc RSS sampling, OOM containment, back-off,
and serial-retry logic add code volume and edge-case surface.
A simpler harness (no sampling, fixed `-j num_cpus / 4`) would ship
faster and stress-test the architecture sooner.

**The response.** The over-engineering charge is fair on volume, but
the inclusion is justified by the failure mode prevented:

- Without OOM containment, a single fixture with runaway template
  instantiation (an easy-to-write proc-macro bug) gets the entire
  worker cohort killed by OOMkiller, producing flaky verdicts on
  unrelated fixtures. The diagnostic burden lands on adopters as
  "lihaaf killed my CI" and damages the harness's reputation hard
  before there's any production track record to lean on.
- The RAM cap (Section 5.2) is the cheapest possible defense — read
  total RAM once, set `-j` so OOM cannot happen. OOM containment
  catches the residual case of one bad fixture exceeding its share.
  Both features are small relative to the rest of the harness.

If validation (Section 9) shows the OOM path never triggers on real
adopters, it can be simplified. The default ships the defense and
observes.

### 12.4 "Refusing to support `#[test]` integration locks out real adopters"

**The challenge.** A nontrivial fraction of teams have a CI policy
like "the only command CI runs is `cargo test`." Refusing `#[test]`
integration means lihaaf is either skipped or wrapped via Section
11.5's snippet — a small barrier the prior art doesn't have.

**The response.** The barrier is accepted. Section 11.5's reasoning
(tying lihaaf's process model to cargo's test scheduler would
compromise parallelism, OOM containment, and drift detection) is
load-bearing on the architectural commitments. The lens prioritizes
scalability + stability over adopter ergonomics here.

If the wrapper snippet turns out to be unacceptable in practice, a
`lihaaf-test` shim crate whose sole purpose is a `#[test]`-friendly
entry point that subprocess-spawns `cargo lihaaf` is the smallest
possible footprint that does not compromise the architecture.

### 12.5 "No regex is purist; it'll cost you a clean implementation"

**The challenge.** Normalization and diff are easier with a regex
engine. Hand-rolling forces a slower, audit-heavier byte-level
implementation with its own bug surface (off-by-one in `split_once`
logic, missed Unicode edge cases).

**The response.** The constraint is partly inherited from adopter
policies (Section 6.1), but also good design:

- The normalizer's substitutions (Section 6.2) are all fixed-string
  replacements with known prefixes — no backtracking, alternation, or
  character classes needed.
- The Myers diff (Section 7.2) does not need regex at all.
- The `regex` crate adds ~500 KB to the binary and ~10 seconds to
  clean-build time. For a tool run many times a day, that compounds.

The hand-rolled normalizer's bug surface is bounded — each
substitution maps to a fixture, and the Section 9 validation runs a
diverse real-world corpus through it.

### 12.6 "Building the dylib on every invocation is too much overhead"

**The challenge.** Stage 3 (Section 4.1) runs `cargo build` every
invocation. Even with cargo's incremental cache hot, that's a
multi-second cost. A smarter design would skip stage 3 when
`dylib_sha256` matches the on-disk artifact.

**The response.** Fair optimization opportunity, not taken. lihaaf's
posture is:

- Always run cargo. cargo itself decides whether anything needs
  rebuilding; if nothing does, the invocation is fast (a few hundred
  ms in steady state) because cargo just walks its fingerprint DB.
- The freshness check (Section 4.5) re-checks SHA-256 cheaply.

Skipping cargo entirely requires verifying lihaaf's freshness model
is strictly conservative versus cargo's. lihaaf errs toward "let cargo
handle it" to avoid shipping a stale-cache bug. The overhead is real;
the time budget accepts it.

---

## 13. Why a dylib: prerequisites

The dylib-per-session design (Section 2.3) relies on two properties of
the toolchain, one linking rule that follows from them, and the host's
dynamic loader. This section states each and where it holds.

### 13.1 Cargo builds a dylib without a manifest change

`cargo rustc --crate-type=dylib` overrides the `crate-type` of the
package's `[lib]` for that one build, so an adopter's `Cargo.toml`
stays as it is. A suite without `build_targets` builds its dylib with

```text
CARGO_ENCODED_RUSTFLAGS=$'<resolved flags>\x1f-C\x1fprefer-dynamic' \
CARGO_BUILD_BUILD_DIR=<suite target dir>/build \
RUSTC=<compiler> cargo rustc -p <dylib_crate> --lib --release \
    --crate-type=dylib --message-format=json-render-diagnostics \
    --manifest-path <manifest> --target-dir <suite target dir> \
    --target <host> [--features <suite features>]
```

which is also the line lihaaf prints when the build fails. Section 4.2
gives the requirement behind each part: the resolved flags and the
compiler come from Cargo's own resolution, `--target <host>` and the
build directory fix where Cargo places every unit, and the JSON
messages name the artifacts lihaaf copies. A `build_targets = ["tests"]`
suite builds a synthesized workspace with `cargo build` instead; the
staged copy of the dylib package declares the `dylib` crate type itself
(Section 4.2).

### 13.2 Registrations cross the dylib boundary

Registration patterns built on linker sections — `inventory::submit!`
and its kin — register their items when the dylib that defines them is
loaded, so code that loads the dylib sees every item registered inside
it, with no consumer-side workaround. lihaaf itself never runs a
fixture binary (Section 12.1); this is the property a runtime consumer
of the same dylib relies on (Section 2.4), and the reason one dylib
form serves both consumers.

### 13.3 One standard library: `-C prefer-dynamic`

A crate that links the dylib must link the standard library the way the
dylib does. A dylib built without `-C prefer-dynamic` carries its own
copy of `std`, and rustc rejects any crate that links it together with
another copy ("cannot satisfy dependencies so `std` only shows up
once"), whatever that crate's own flags. lihaaf therefore builds the
dylib with `-C prefer-dynamic`, so it links the toolchain's shared
`libstd-<hash>`, and compiles every fixture with `-C prefer-dynamic`
against the same library (Section 5.3). A dylib with the standard
library inside it is not an option for a compile-time consumer such as
a fixture. The flag joins the compiler flags Cargo resolves for the
target, so the adopter's own flags still apply (Section 4.2).

### 13.4 Platform status

On Linux x86_64 the dylib builds, loads, and runs its initializers, and
registrations made inside it are visible to the code that loads it;
lihaaf's CI and test suite run there.
macOS and Windows differ in how their loaders run initializers (module
initializers, `DllMain`), in dynamic-library names, and in search-path
variables. lihaaf has code paths for them, but neither is validated;
issue #101 tracks that work. Until then, treat lihaaf on those hosts as
unverified, as the README says.

### 13.5 Alternatives considered

- **Linking the consumer as an rlib into every fixture**, as trybuild
  does: every fixture re-links the consumer and its dependency graph,
  which costs time, RAM, and disk on every fixture (Sections 2.3 and
  2.5).
- **Asking adopters to declare `crate-type = ["lib", "dylib"]`**: it
  works, but costs every adopter a manifest edit that `cargo rustc
  --crate-type=dylib` makes unnecessary.
- **A dylib with the standard library inside it**: rustc rejects a
  fixture that links it (Section 13.3).

---

## Known risks

A handful of design choices in this spec carry residual risk. They are
documented here for implementation and QA follow-up.

### KR-1 — RSS sampling resolution on Linux

Section 5.4's 100 ms RSS sampling interval may be too coarse to catch
a fixture whose memory footprint balloons in the milliseconds between
spawn and OOM. The mitigation is the OS-level OOMkiller (which still
exists as a backstop), but lihaaf's verdict in that case will be
`WORKER_CRASHED`, not `MEMORY_EXHAUSTED`. Adopters reading the report
may mis-classify the cause. `cgroups`-based memory limits on Linux
would enforce the ceiling accurately; lihaaf documents this gap
instead.

### KR-2 — Atomicity of the manifest rewrite

Section 4.1 stage 5 writes `manifest.json` atomically (write-temp +
rename). On non-POSIX filesystems (some Windows configurations), the
rename may not be atomic, leaving a window in which a concurrent
lihaaf invocation could read a half-written manifest. The mitigation
is Section 10.2's `MANIFEST_CORRUPT` outcome, which treats unreadable
manifests as stale-cache events and rebuilds. Two concurrent lihaaf
invocations against the same target dir will produce extra cargo work
but not wrong verdicts.

### KR-3 — Workspace-shared `target/` with concurrent cargo activity

The design assumption (Section 1.3) is that concurrent cargo activity
is normal. The copy-default architecture (Section 4.3) directly
addresses this: fixture workers reference lihaaf's stable managed copy
of the dylib, not the cargo-managed original. A concurrent `cargo
build` that replaces or deletes the original mid-session has no effect
on the in-progress fixture workers.

The residual risk is narrow: the managed copy could itself be modified
externally (e.g., a script that cleans `target/lihaaf/`), which the
freshness check (Section 4.5) catches before the next fixture
dispatches. This is a low-likelihood administrative accident, not a
normal concurrent-cargo scenario.

When `--use-symlink` is active, the original concurrent-cargo race
returns in full: the symlink points at the cargo-managed artifact, and
a concurrent `cargo build` can replace it mid-session. This is the
documented tradeoff of `--use-symlink`; callers who set it accept the
race. flock-based mitigation is not viable here — cargo does not honor
advisory flock for its output files on Linux.

### KR-4 — `--bless` racing with editor save loops

Section 7.3's `--bless` overwrites `.stderr` files in the working
copy. If an adopter has the `.stderr` open in an editor that auto-saves
(VS Code's autosave, vim's `autowriteall`, etc.), a `--bless` mid-edit
can produce conflicting writes. lihaaf does not coordinate with editors;
the convention is "bless is destructive; close editors first." lihaaf
could write to a sibling `.stderr.new` and require the user to confirm,
but this is a workflow issue rather than a correctness issue and lihaaf
opts for the simpler "overwrite, trust git" path.

### KR-5 — Per-platform RSS sampling API selection

Section 5.4 requires sampling per-process resident set size on each
target platform, but the correct API varies per OS and some candidates
that appear suitable are not. The correctness risk is silent failure to
enforce the memory ceiling: an implementation that picks the wrong API
can report no ceiling exceedance on a fixture that is actually running
out of memory, causing `WORKER_CRASHED` verdicts (from the OS
OOMkiller) rather than the expected `MEMORY_EXHAUSTED` verdict and
back-off behavior.

The canonical example is `getrusage(RUSAGE_CHILDREN)` on macOS: this
call returns cumulative statistics accumulated from already-terminated
children, not the live resident set size of a currently running child
process. An implementation that chose this API would silently fail to
enforce the Section 5.4 ceiling on macOS — the sampler would report
the wrong value for live workers and the ceiling check would never
fire.

**Mitigation and status.** Each platform's reader must return live
per-process RSS for a running child, which a fixture corpus that
exceeds `per_fixture_memory_mb` confirms (it must produce
`MEMORY_EXHAUSTED`, not `WORKER_CRASHED`). lihaaf's CI runs such a
corpus on Linux. The macOS and Windows readers compile, but no test
runs them, so their ceiling is unverified (see the README's platform
support).

---

## Glossary

- **Consumer crate** — the crate whose proc-macros are under test;
  the crate lihaaf builds as a dylib.
- **Fixture** — a `.rs` file in `fixture_dirs` that the harness
  compiles to validate one specific assertion (compile_fail,
  compile_pass).
- **Snapshot** — the `.stderr` sibling file for a compile_fail
  fixture, holding the expected normalized rustc stderr.
- **Bless** — overwrite a snapshot with the current normalized rustc
  stderr, conventionally done after intentional changes to either the
  fixture or the consumer crate's diagnostic output.
- **Dylib** — Rust dynamic library (`.so` on Linux, `.dylib` on
  macOS, `.dll` on Windows).
- **Worker** — one rustc child process invoked by the harness to
  compile one fixture.
- **Verdict** — the harness's final classification for a fixture
  (Section 10.1).
- **Outcome** — the harness's session-level classification (Section
  10.2), independent of per-fixture verdicts.
