# Compatibility Plan: Trybuild-derived Real-World Validation

**Status: experimental.** Compat mode (`cargo lihaaf --compat`), the §3.3 report
schema, and the gate and pilot tooling this plan describes are outside lihaaf's
stability guarantees until compat mode is declared stable: any release may
change them. Every compat run prints `lihaaf: warning: compat mode is
experimental` on stderr first; the report itself does not change. Known open
compat items are tracked in the issue tracker.

Goal: build confidence before release by proving lihaaf in the same fixture ecosystems that already validate against trybuild.

This plan starts with deterministic, repeatable checks and grows into a CI matrix.

For dev-dep-heavy fixture suites, the normal adopter path is
`build_targets = ["tests"]`, not the compat overlay mechanism below.
That path synthesizes one isolated
suite workspace per opted-in suite, builds the staged dylib package and
a synthetic dev-deps collector in the same Cargo resolver graph, and
does not insert promoted `dev_deps` into the dylib crate manifest.
Compat-mode Option H/self-patch policy remains scoped to the
`cargo lihaaf --compat` overlay design in §3.2.3; it is not part of
the direct `build_targets` suite workspace path used by the current
axum-macros gate.

## 1) Design principle

Treat the compatibility runner as a **feature of lihaaf itself**: one consistent command path that produces one deterministic report.

The compat driver runs both halves:

- `cargo lihaaf` executes fixtures and emits the §3.3 envelope directly.
- `cargo test` runs the baseline; the driver captures libtest output to a `baseline_capture.json` sidecar and aggregates the relevant fields into the §3.3 envelope under `results.baseline`.

The two formats stay distinct on disk (libtest output is structurally different from lihaaf's verdict catalog), and the aggregation step is the only translator. That keeps the design honest: lihaaf owns its own report, and the baseline comparison is bounded to the fields §3.3 names.

Baseline extraction is intentionally conservative. Compat mode records the original `cargo test` command result as the coarse baseline. Fixture-level baseline status may only be reported when it is derived from explicitly recognized trybuild invocations and stable path matches; otherwise the fixture baseline is `unknown` and the report must say why. Concretely, a fixture's baseline result is the result line trybuild prints for it to stderr (`test tests/ui/foo.rs ... ok`, with ` [should pass]` / ` [should fail to compile]` when a run holds both kinds): exactly one line naming a path the fixture was registered (or a glob expanded it) as, matched exactly, whose verdict is the whole rest of the line. `ok` passes; `error`, `mismatch`, and `wip` fail. No such line (the baseline did not run the fixture), several (duplicate evidence), a line naming the other kind, an unknown verdict, or a path printed for two recognized fixtures leaves the result unknown, with the reason. Both streams are read alike, as bytes: a line that is not UTF-8 decides nothing, only libtest's summary line (`test result: ok. ...`) is skipped as one, and a line naming a path discovery did not recognize, with a trybuild verdict, on either stream, is a `baseline_fixture_unrecognized` error (libtest's names for its own tests, Rust paths and doc tests, are not). The §5 pilot gate enforces the §3.3 envelope's mismatch ceiling and per-side exit-code rule; it does NOT enforce `unknown_count == 0` (the libtest wrapper line alone produces `unknown_count >= 1` on every adopter run). `results.baseline.unknown_count` remains a diagnostic field operators can inspect; the implementation must not infer fixture-level truth from arbitrary libtest output.

## 2) What we want to validate

For each target crate, validate all of the following:

1. Baseline check
   - Run the crate’s existing trybuild tests (`cargo test` with fixture path filter if needed).
   - Record: pass/fail and failure messages.

2. Generated-lihaaf fixture check
   - Convert the same trybuild fixture set into lihaaf fixtures.
   - Run `cargo lihaaf` with equivalent filter constraints.

3. Result parity
   - Compare fixture counts and verdict outcomes in a stable form.
   - Record normalized diagnostics diffs only where lihaaf output differs from baseline.

4. Determinism
   - Re-run same command twice in clean environment and require stable report bytes (ignoring duration fields).

5. Performance envelope
   - Capture wall-clock and worker utilization.
   - Keep a before/after note so speedup claims rest on measurements.

6. Upstream PR check
   - Prepare changes in a fork of the target crate:
     - fixture conversion shim
     - minimal `cargo lihaaf` harness/config adjustment
     - deterministic manifest overlay support (no manual one-off steps)
   - Open or update a PR back to the upstream project.
   - PR is considered “completed” only if it can be reviewed without local, non-committable steps.

## 3) Deterministic “compat mode” inside lihaaf

Implement compat as an existing-tool feature: a `--compat` mode that takes explicit, reproducible inputs and emits the §3.3 envelope.

### 3.1 Command shape

```bash
cargo lihaaf --compat \
  --compat-root /path/to/target-crate \
  --compat-cargo-test-argv '["cargo", "test"]' \
  --compat-report /tmp/compat-run.json
```

Required options when `--compat` is set:

- `--compat-root <dir>` — target crate checkout path
- `--compat-report <path>` — §3.3 envelope output path, which the run replaces when the comparison ends. It must be a path of its own: one naming a recognized fixture, a fixture's snapshot (also one trybuild has yet to write), the package or workspace manifest, a `Cargo.lock`, the baseline sidecar, or a compat run lock, or lying inside `target/lihaaf-overlay/`, stops the run with exit 64 before anything is written. Paths are compared where they are (through symbolic links and `..`, by directory identity where the platform reports one), and file names ignoring letter case.

Optional options when `--compat` is set:

- `--compat-cargo-test-argv <json-array>` — baseline command (default: `cargo test`, run with the Cargo that runs lihaaf — `CARGO`, else `cargo` on `PATH`)

  The argv value is a JSON array of command arguments, for example `["cargo", "test", "--test", "ui"]`. Compat mode must not execute this value through a shell. This keeps fork CI reproducible and avoids shell quoting or injection differences across platforms.

  The baseline inherits the run's environment except `TRYBUILD`: with `TRYBUILD=overwrite` or `TRYBUILD=wip` set, trybuild writes snapshots into the checkout instead of comparing against them, so a comparison would change the files it compares. Compat removes the variable from the baseline's environment, whatever its value.
- `--compat-manifest <path>` — override the target crate's `Cargo.toml` (see §3.2.3)
- `--package <pkg>` / `-p <pkg>` — workspace-member package selector. Required when `--compat-root` points at a workspace root (a `Cargo.toml` declaring `[workspace]` without `[package]`); see §3.2.3 ("Workspace-member entry via `--package`") for the resolver semantics. Mutually exclusive with `--compat-manifest` (which supplies an explicit manifest path, bypassing the resolver).
- `--compat-commit <sha>` — recorded in envelope for traceability
- `--compat-filter <substr>` — substring filter on the fixtures' paths in the checkout, the names the report uses (compat-mode equivalent of `--filter`); a fixture no filter selects is listed in `excluded_fixtures` with the reason `not selected by --compat-filter`
- `--compat-trybuild-macro <path>` — additional discovery patterns for crates that wrap Trybuild in custom macros (see §3.2.1)

**Flag-shadowing rule.** When `--compat` is set, the compat-prefixed flags shadow the standard flags:

- `--compat-filter` shadows `--filter` (in compat mode, the standard `--filter` is a mode error)
- `--compat-manifest` shadows `--manifest-path` (same shadowing rule)

When `--compat` is unset, every `--compat-*` flag is rejected as a mode error. This preserves the stable command-line contract (`docs/spec/lihaaf.md` §8.5): existing scripts that use `--filter` and `--manifest-path` continue to work, and new compat-mode users learn the compat-prefixed surface without polluting it from non-compat flags.

**Compat-mode interactions with other flags.** The remaining stable flags (`docs/spec/lihaaf.md` §8.2) carry the same semantics in compat mode unless explicitly shadowed above. The table below records the policy for every stable flag so adopters do not have to guess:

| Flag | Compat-mode policy | Rationale |
|---|---|---|
| `--filter <substr>` | shadowed by `--compat-filter` (parse error if used) | filter target is fixture path; compat run owns the surface |
| `--manifest-path <path>` | shadowed by `--compat-manifest` (parse error if used) | user-facing manifest surface is compat-prefixed |
| `--bless` | pass-through, staged copies only | a differing fixture's output is written to its staged snapshot copy (§3.2), never the checkout's `.stderr`, so the operator can compare the two; the fixture's verdict is `BLESSED`, which counts as a lihaaf pass but, against a trybuild pass, as a `snapshot_mismatch` (§3.3) — blessing cannot turn a divergence into a match, and the next run stages fresh copies |
| `--no-cache` | pass-through | stage-3 dylib build runs the same way; useful when pilot crate changes between runs |
| `--list` | pass-through, unscoreable | the inner session lists the fixtures it would run and compiles none; the envelope is still written, with every fixture `incomplete` and a `lihaaf_list_mode` error, so it cannot pass for a comparison |
| `--quiet` / `-q` | pass-through | formatting only |
| `--verbose` / `-v` | pass-through | formatting only |
| `--use-symlink` | pass-through | runner-internal dylib placement; orthogonal to compat |
| `--keep-output` | pass-through | runner-internal residue control; orthogonal to compat |
| `-j <n>` / `--jobs <n>` | pass-through | worker parallelism; orthogonal to compat |
| `--help` / `-h`, `--version` / `-V` | pre-mode (no compat interaction) | clap exits before compat-mode argument parsing runs; behavior is the same as without `--compat` |
| `-p <pkg>` / `--package <pkg>` | compat-mode-only, required when `--compat-root` is a workspace root | resolves the member manifest; see §3.2.3 |

No compat-prefixed flag in §3.1 collides with any pass-through flag above; the only shadowings are the two named in the flag-shadowing rule.

### 3.2 Deterministic fixture conversion rules

For each crate in compat mode, do one deterministic transform pass:

- Discover Trybuild fixture invocations in crate test code (§3.2.1): one entry per fixture file trybuild runs, with its kind and the paths trybuild prints for it. Discovery reads only the checkout and runs before compat writes anything: a recognized fixture, its snapshot, or a manifest inside `target/lihaaf-overlay/` — which the run regenerates, converted fixtures included — stops the run with exit 64, as does a `--compat-report` that would replace an input (§3.1).
- Build the conversion manifest: every recognized fixture is either run or excluded with a reason — unsupported (§3.2.1), or not selected by `--compat-filter`. The manifest is the one list the driver hands to the inner session, joins with the baseline, and reports.
- Run each fixture where it lives: the inner session is given exactly the manifest's run fixtures and compiles each from its own path (its directory resolved), so its `mod` declarations, `include!` / `include_str!` files, and `#[path]` modules resolve as they do under trybuild, and `$DIR` in its normalized output is that directory.
- Stage the snapshots: each run fixture's `.stderr` snapshot (when it has one) is copied, beside a copy of the fixture, to `<member>/target/lihaaf-overlay/target/lihaaf-compat-converted/<report path>`. The comparison reads that copy and `--bless` writes it; the checkout's `.stderr` files are never written. The staged tree is recreated on every run. Snapshot vocabulary alignment is handled by a compat-mode normalizer flag (§3.2.2); no separate translation pass is needed.
- Ensure the target crate can emit a dylib via the manifest overlay mechanism (§3.2.3).
- Preserve one-to-one fixture identity in the report via stable IDs: fixture path relative to the repository root, forward-slash form, ASCII byte order. Two fixtures with one file name in different directories are two fixtures with their own snapshots.
- Do **not** mutate unrelated crate source in ways that could affect behavior.

### 3.2.1 Fixture invocation discovery

Discovery uses static AST analysis via `syn`. Implementing this as a string-scan would produce non-deterministic matches across crate styles; AST analysis bounds the set of recognized shapes and produces the same result on every run from clean state.

**Recognized invocation patterns.** The discovery pass walks every `tests/*.rs` file in the target crate and recognizes:

1. **Direct `TestCases` calls** — `trybuild::TestCases::new()` followed by `.pass(<lit>)` or `.compile_fail(<lit>)` chained terminators. The literal argument is the fixture path, absolute or relative to the package root: trybuild resolves it from the directory `cargo test` runs it in, and discovery resolves it the same way — never from the test file's directory.
2. **Glob arguments** — a literal containing an asterisk is a glob, expanded as trybuild expands it with the `glob` crate: from the package root, `?` matching one character, `*` any run of characters (a leading `.` included), `[...]` / `[!...]` a character from (or not from) a set of characters and ranges such as `[a-z]`. A literal without an asterisk names one file even when it contains `?` or `[`. Discovery reimplements the crate's matching (no `glob` dependency). `**` and patterns the crate rejects are unrecognized.
3. **`#[test]`-wrapped invocations** — `#[test] fn <name>() { let t = trybuild::TestCases::new(); t.compile_fail(...); ... }`. The discovery pass descends into `#[test]` bodies and applies pattern 1 inside. Bindings follow Rust's scopes: a binding in an inner `{ ... }` scope, closure, `match` arm, `for` loop, or `if let` / `while let` body shadows an outer one only there, and a function or module starts without the bindings around it.

**Registration rules.** Each `TestCases` value is one trybuild run with its own test list, built in source order as trybuild builds it: a path a glob of the same value already produced takes the kind of a later registration (`t.pass("tests/ui/*.rs"); t.compile_fail("tests/ui/bad.rs");` makes `bad.rs` compile_fail), and any other registration adds a test. A file trybuild would run more than once — registered twice, before a glob that also matches it, under two spellings, or in two `TestCases` values — is one fixture that compat cannot run one-to-one.

**Fixture identity.** A fixture is the file trybuild compiles, its directory resolved through symbolic links and `..`. The report names it by its path relative to the repository root (`--compat-root`; for `--package`, the workspace root, so a member's fixture is `<member-dir>/tests/ui/foo.rs`), forward-slash. Two spellings of one file are one fixture; two files with one name in different directories are two.

**Unsupported fixtures.** A recognized fixture compat cannot run one-to-one — one trybuild runs more than once, one outside the repository root, one that is itself a symbolic link or not a regular file (a directory a glob matched), one whose path cannot be named unambiguously (not UTF-8, or a backslash in a name on Unix), and two fixtures sharing one snapshot file (`foo.rs` and `foo` both use `foo.stderr`) — is not run: it is listed in `excluded_fixtures` with the reason, and — when `--compat-filter` selects it — reported as an `errors` entry of type `fixture_unsupported` naming the fixture and why.

**Unrecognized shapes.** Anything that does not match the patterns above (dynamically-built fixture lists, macro-expansion-time generation, custom wrapper macros without `--compat-trybuild-macro` registration, a `TestCases` a function receives as a parameter, a literal naming no file, a glob matching none, a path discovery cannot inspect — an error other than its absence, such as a link loop — and a glob that would match an entry whose name is not UTF-8, which glob expansion, and so trybuild, passes over) produces an `errors` entry of type `discovery_unrecognized` in the §3.3 envelope, naming the file and line of the unrecognized AST node. Fixture-set discovery continues; unrecognized shapes do not abort.

**Custom wrapper escape hatch.** `--compat-trybuild-macro <path>` accepts a fully-qualified macro path (e.g. `mycrate::ui_tests`) that the AST walk treats as an alias for `trybuild::TestCases::new()`. The argument is a path, not a regex or substring. Multiple `--compat-trybuild-macro` flags are allowed and OR'd.

**Determinism guarantee.** For the enumerated patterns, two runs from clean state produce the same fixture-set ordering (sorted by repo-relative path, forward-slash, ASCII byte order). For unrecognized shapes, the determinism guarantee covers the `discovery_unrecognized` entries only — the patterns themselves stay out of scope until they enter the recognized set in a later version.

### 3.2.2 Snapshot vocabulary alignment

Trybuild's checked-in `.stderr` snapshots use the same four placeholder names lihaaf does: `$DIR`, `$WORKSPACE`, `$RUST`, `$CARGO`. `$WORKSPACE` and `$RUST` rewrite to the same forms in both normalizers. The other two diverge.

**The fixture's own directory.** Trybuild's current normalization (`RelativeToDir` and later, in trybuild 1.0.116's `src/normalize.rs`) names the fixture's directory on `-->` / `:::` lines relative to the package trybuild runs in — `--> tests/ui/foo.rs:3:5` — and that is the form `TRYBUILD=overwrite` writes. Snapshots older trybuild versions wrote use `$DIR/tests/ui/foo.rs` or `$DIR/foo.rs`, and trybuild still accepts all three, because it compares a snapshot against every one of its normalizations. lihaaf compiles each compat fixture where it lives and names that directory `$DIR` (`--> $DIR/foo.rs:3:5`), as in a normal session. So that a snapshot trybuild accepts compares equal to lihaaf's output of the same diagnostic, the compat driver rewrites the first two forms to `$DIR/foo.rs` in the staged copy of each snapshot (`fixture_convert::name_fixture_dir_as_lihaaf`); the adopter's snapshot is never changed, and nothing else in the copy is. The staged copies, and what `--bless` writes into them, are therefore in lihaaf's form — what the adopter's snapshots will say after migrating.

**`$CARGO`.**

- Trybuild emits `$CARGO/<crate>-<ver>/<rest>` — registry host directory and 16-byte index hash stripped (see `trybuild/src/normalize.rs:304-317`). Trybuild recognizes both `/registry/src/github.com-<hash>/` (cargo ≤ 1.69 layouts and `[source]` overrides) and `/registry/src/index.crates.io-<hash>/` (cargo ≥ 1.70 sparse registry) via a two-branch `find().or_else()` (`trybuild/src/normalize.rs:305-306`).
- Lihaaf emits `$CARGO/registry/src/index.crates.io-<hash>/<crate>-<ver>/<rest>` — full registry layout preserved via a literal-prefix substitution (see `lihaaf/src/normalize.rs:83`, which does `push_path(reg, "$CARGO/registry")`).

A direct first-run comparison would diff on any fixture that references a dep's source path.

**Resolution: compat-mode normalization convergence.** Lihaaf's normalizer gains a compat-mode flag (`NormalizationContext::compat_short_cargo`) that emits Trybuild's shorter `$CARGO/<crate>-<ver>/<rest>` form. The compat driver sets the flag. Non-compat lihaaf ALSO collapses the registry index hash (the `<host>-<16hex>` segment, for the `index.crates.io` and `github.com` hosts) to the stable placeholder token `$CARGO_HASH` so registry-path snapshots are portable across machines — the non-compat output keeps the `$CARGO/registry/src/.../` shape but with the volatile per-machine hash replaced (`$CARGO/registry/src/$CARGO_HASH/<crate>-<ver>/<rest>`). It is therefore no longer byte-identical to the earlier normalizer, which kept the hash, on registry paths that carried one; that one-time change is called out in the CHANGELOG. With the compat flag set, all four placeholders converge on the same **shape** between the two normalizers, and the comparison is direct — no translation table, no runtime lookup of the registry index hash, no compat-only translator module. Ordering note: in compat mode the `compat_short_cargo` rewrite (composition step 5) runs BEFORE foreign-span suppression (composition step 7), so a shortened `$CARGO/<crate>-<ver>/src/lib.rs:3:1` pointer is correctly detected as a `$CARGO/` foreign pointer by the suppression stage and has its `:LINE:COL` tail stripped and any following body suppressed per the standard rule. The two stages compose cleanly because suppression keys on the already-shortened `$CARGO/` prefix.

**Scope-asymmetry caveat.** Trybuild gates all four placeholder rewrites to lines whose prefix is `--> ` or `::: ` (the `if prefix.is_some()` branch at `trybuild/src/normalize.rs:190`). Lihaaf's substitution loop applies on every line (`lihaaf/src/normalize.rs:100,117-124`). On real rustc output the gap is small — rustc almost always emits absolute paths on span lines only — but a path embedded inside a `note:` body, a panic message, or other inline diagnostic text will be rewritten by lihaaf and left verbatim by Trybuild. That divergence surfaces in the §3.3 envelope as a `snapshot_mismatch` entry of subtype `non_span_path_rewrite` and counts toward `mismatch_count` against the §5 gate. The compat driver does not narrow lihaaf's substitution scope to match Trybuild — narrowing would silently change non-compat lihaaf's contract on the same line shapes and is a separate design decision; instead, the asymmetry is surfaced and accepted as part of `N_<crate>`.

**Foreign-span body suppression is a deliberate lihaaf-only normalization in compat mode.** In compat mode, lihaaf suppresses foreign span bodies — for BOTH primary `-->` and secondary `:::` spans whose pointer resolves to a non-fixture placeholder (`$RUST` / `$CARGO` / `$WORKSPACE`) — to a kind-matched `$*_SRC` placeholder, and strips the foreign pointer's `:LINE:COL` tail (also on both marker kinds), as a core behavior; but trybuild does NOT — trybuild only blanks the gutter line numbers and keeps the source text. So for any fixture that triggers a foreign span (primary OR secondary), the compat comparison envelope will show a trybuild-vs-lihaaf difference (a `snapshot_mismatch` entry). This is INTENTIONAL: the compat report correctly surfaces the new normalization behavior as a diff rather than hiding it. Adopters migrating from trybuild who see `$RUST_SRC` / `$CARGO_SRC` / `$WORKSPACE_SRC` (or a tail-stripped foreign pointer, on either a `-->` or `:::` line) in the lihaaf column of the compat report can confirm these are normalized foreign span bodies, not regressions. (Cross-ref: the §9.2 "What 'agreement' means" carve-out.)

**Placeholder source-of-truth (cross-checked against trybuild source).**

| Placeholder | Trybuild source | lihaaf source | Status |
|---|---|---|---|
| `$DIR` | `trybuild/src/normalize.rs:185, 247, 460` (and the package-relative form of `RelativeToDir`) | `lihaaf/src/normalize.rs:79` | trybuild's package-relative and `$DIR/<dir>/` forms are rewritten to `$DIR/` in the staged snapshot (see above) |
| `$WORKSPACE` | `trybuild/src/normalize.rs:261, 464` | `lihaaf/src/normalize.rs:80` | identity |
| `$RUST` | `trybuild/src/normalize.rs:284, 289, 299` | `lihaaf/src/normalize.rs:81` | identity (Trybuild has three branches for different rustup layouts; all converge on `$RUST`) |
| `$CARGO` | `trybuild/src/normalize.rs:317` | `lihaaf/src/normalize.rs:83` | resolved via the compat-mode normalization flag above |

**Implementation surface.** Lihaaf's existing normalizer (`src/normalize.rs`) substitutes `$CARGO/registry` via a literal-prefix `push_path` call (line 83) executed inside the `replace_advancing` loop (line 116). In NON-COMPAT mode the literal-prefix substitution is retained for the `$CARGO/registry` PREFIX, and the registry index hash that follows it (the `<host>-<16hex>` segment) is collapsed to the stable placeholder token `$CARGO_HASH`, leaving `$CARGO/registry/src/$CARGO_HASH/<crate>-<ver>/<rest>` (see the secondary-span normalization work). In COMPAT mode the `$CARGO/registry` literal prefix is NOT pushed (it is gated off); the existing `rewrite_cargo_short` post-pass instead matches the RAW `<cargo_registry>/src/<host>-<hash>/` segment and strips it entirely to the short form `$CARGO/<crate>-<ver>/<rest>`, so `$CARGO_HASH` does NOT appear in compat output. The two modes do NOT scan the same input bytes — compat operates on the raw filesystem registry path as a post-pass, non-compat operates within the `$CARGO/registry` prefix substitution — but they share the same hash-RECOGNITION shape (`<host>-<16 lowercase hex>` followed by `/`, for the `index.crates.io` and `github.com` hosts) and the same structural rejection rules; they differ only in whether the `registry/src/.../` shell is kept (non-compat) or stripped (compat). Compat-mode adds:

1. A new `compat_short_cargo: bool` field on `NormalizationContext`, default `false`. Non-compat callers leave it `false`; their registry-path output keeps the `$CARGO/registry/src/.../` shape but with the volatile `<host>-<16hex>` index hash collapsed to the stable placeholder token `$CARGO_HASH` (the cross-machine-portability fix), so it is byte-identical to other machines' non-compat output but NOT to the output of the earlier normalizer, which kept the hash, on paths that contained a registry hash.
2. A new compat-mode helper alongside `push_path` (call it `push_cargo_short` or similar) that does **structural** hash-shape recognition rather than a literal-prefix replace. The helper walks the line bytes looking for `/registry/src/github.com-` or `/registry/src/index.crates.io-`; on a match, it checks that the next 16 bytes are ASCII lowercase hex (using stdlib `u8::is_ascii_hexdigit` filtered to lowercase, plus explicit byte-range comparison — no regex per §6.1) and the byte after the hash is `/`. When all three conditions hold, the helper strips `/registry/src/<host>-<hash>` and emits `$CARGO/<crate>-<ver>/<rest>`. The byte-walker style mirrors Trybuild's own logic at `trybuild/src/normalize.rs:304-317` and stays inside lihaaf's "no regex" rule.
3. Selection logic: when `compat_short_cargo` is `true`, the compat helper runs in place of the literal-prefix `$CARGO/registry` substitution. When `false`, the existing `push_path("$CARGO/registry")` substitution runs as before.

**Scope and tests.** Roughly ~30–50 lines of Rust (the helper + the bool field + the selection branch + unit tests). Tests under `src/normalize.rs` assert: (a) compat-mode output for an `index.crates.io-<hash>` input matches Trybuild's `$CARGO/<crate>-<ver>/<rest>` form; (b) the older `github.com-<hash>` form is handled identically; (c) a path with no registry segment is left unchanged; (d) with the flag `false`, the `<host>-<16hex>` index hash is collapsed to the stable placeholder token `$CARGO_HASH` (so `$CARGO/registry/src/index.crates.io-<hash>/<crate>-<ver>/<rest>` becomes `$CARGO/registry/src/$CARGO_HASH/<crate>-<ver>/<rest>`) while the `$CARGO/registry/src/.../` shell is retained, and two machines with different registry hashes produce identical non-compat output. The hash collapse recognizes the two cargo-used registry hosts (`index.crates.io` and `github.com`) only — alternate or private registry hosts are not currently supported. No new top-level module; no regex.

### 3.2.3 Manifest overlay mechanism

The target crate's `Cargo.toml` may or may not declare `[lib] crate-type = ["dylib"]`. The compat driver handles both cases internally without exposing a `--manifest-path` flag to the user — the user-facing surface is `--compat-manifest <path>` (defaulting to the upstream `Cargo.toml` discovered from `--compat-root`).

When the upstream manifest already declares dylib crate-type, the driver still materializes a staged overlay (uniform §3.3 envelope classification — the overlay always exists, the `overlay.upstream_already_has_dylib` flag records whether the dylib declaration was a real change or a redundant one). When the upstream manifest does not declare dylib crate-type, the same staged overlay carries the `[lib] crate-type = ["dylib", "rlib", ...]` canonicalization. In both cases the dylib build's internal `cargo rustc` invocation is pointed at the staged overlay, not the upstream `Cargo.toml`. The staged form keeps the upstream manifest byte-identical and isolates the overlay to a file the user does not edit. Cargo's own `--manifest-path` flag is the driver's internal stage-3 build flag, not the user's lihaaf CLI flag (which is shadowed in compat mode per §3.1).

**Why the staged overlay lives at `<upstream>/target/lihaaf-overlay/Cargo.toml`.** Cargo validates the `--manifest-path` filename at startup and rejects any path whose last component is not literally `Cargo.toml` (exit code 1, "the manifest-path must be a path to a Cargo.toml file"). Staging the overlay under `<upstream>/target/lihaaf-overlay/Cargo.toml` satisfies that constraint while keeping the file isolated from the upstream `Cargo.toml`. The `<target_root>/target/` subtree is treated as implicitly ignored by the cleanup classifier (see `src/compat/cleanup.rs` for the `<target_root>/target/` short-circuit), so the overlay never pollutes the fork's worktree regardless of whether the fork's `.gitignore` covers it.

**Why a staged-target overlay (vs. sibling, rewrite-then-restore, or `[patch]`).**

- **Sibling-manifest overlay** (`<upstream>/Cargo.lihaaf.toml` next to the upstream `Cargo.toml`) fails Cargo's `--manifest-path` filename check because the last component is not literally `Cargo.toml`.
- **Rewrite-then-restore** touches the upstream `Cargo.toml` mid-run; a concurrent file watcher, IDE, or another `cargo` process observing the worktree sees the modified state, and a crash before restore leaves the worktree dirty.
- **`[patch]` overlays** target dependency resolution, not crate-type declaration; they cannot add `crate-type = ["dylib"]`. The overlay passes through `[patch.<registry>.X]` `git`/`branch`/`tag`/`rev` keys verbatim. For `[patch.<registry>.X]` entries whose key names a crate OTHER than the crate-under-test, the `path` sub-key is absolutized with the same semantics as `[dependencies.X] path`. For the self-crate key (`[patch.crates-io.<overlay-package-name>]`), lihaaf applies the Option H intent-aware self-patch policy (REMAP or INJECT — see §3.2.3.1 below) rather than plain absolutization — plain absolutization would produce a self-loop or leave the resolver unable to find the correct source.

#### §3.2.3.1 Option H self-patch policy (4-rule table)

When the upstream Cargo.toml contains `[patch.crates-io]` entries relevant to the crate-under-test, lihaaf applies the following four rules in order:

- **Rule 1 (INJECT):** If your upstream Cargo.toml has no `[patch.crates-io]` entry for the crate-under-test, lihaaf injects one pointing at the staged overlay directory (`<upstream>/target/lihaaf-overlay/`). This covers two upstream shapes: **serde-json-shape**, where a workspace member or path-dep references the crate-under-test by its registry name (`<crate> = "X.Y"`) — without injection, cargo's resolver sees the staged-overlay package and the registry-resolved package as two competing sources and fails with `ambiguous specification`; and **anyhow-shape**, where no in-graph entity back-references the crate by registry name — injection is benign here (cargo collapses the unused patch), and lihaaf applies it precautionarily so every Rule-1 overlay carries the same shape regardless of upstream dep-graph topology.

- **Rule 2 (REMAP):** If your upstream has `[patch.crates-io.<crate>] = { path = "." }` (or any path-form that resolves to the upstream root crate), lihaaf rewrites the entry to point at the staged overlay directory. cargo's resolver re-anchors `.` relative to the staged overlay manifest, but lihaaf emits the absolute form for determinism and clarity. The semantic intent (`patch crates-io.<crate> with the equivalent-to-root path-source`) is preserved. This covers cxx-shape pilots that carry `[patch.crates-io.cxx] = { path = "." }` in their upstream `Cargo.toml`; without REMAP, the resolver sees two competing sources (`links = "cxxbridge1"` collision).

- **Rule 3 (no action by self-patch policy):** If your upstream has `[patch.crates-io.<other>]` entries for crates OTHER than the crate-under-test (e.g., cxx's `[patch.crates-io.cxx-build] = { path = "gen/build" }`), lihaaf preserves them untouched (the existing path-absolutization scheme applies). These entries are orthogonal to the self-patch policy.

- **Rule 4 (REJECT):** If your upstream has `[patch.crates-io.<crate>]` pointing somewhere else — a vendored fork, a git source, a non-root path — lihaaf rejects with a clear error. An explicit override policy is not supported.

**Emission form.** Both Rule 1 (INJECT) and Rule 2 (REMAP) emit `[patch.crates-io.<crate>] = { path = "<absolutized-staged-overlay-dir>" }` — the same absolute-path form used everywhere else in the overlay for determinism. This matches the §3.2.3 byte-determinism guarantee: two compat-mode runs from clean state against the same upstream, using the same lihaaf binary, produce a byte-identical overlay.

**Why REMAP rather than preserve-as-is.** cargo anchors `[patch.crates-io.X].path` relative to the manifest DECLARING the patch, not the manifest the path was copied from. If lihaaf preserved cxx's `path = "."` verbatim in the staged overlay manifest, cargo would re-anchor `.` against the staged overlay dir — which happens to work for cxx (the staged overlay dir IS the overlay root), but the reasoning is accidental and the produced overlay would contain a relative path in violation of the absolutization contract. lihaaf emits the absolute form explicitly to prevent confusion and guarantee determinism.

**Known limitation — symlinked compat-roots.** Ensure your `--compat-root` argument and your upstream's `[patch.crates-io]` entries use the same form (real path or symlinked path); otherwise Rule 2's lexical path comparison may fall to Rule 4 REJECT. The lexical normalizer collapses `//` repeated separators on Unix but does NOT resolve symlinks — if your upstream `[patch]` path and your `--compat-root` path refer to the same directory via different symlink chains, they compare unequal at the lexical layer.
- **Staged-target overlay** keeps the upstream manifest byte-identical, satisfies cargo's filename check, isolates the overlay to a file the user never edits, lives under the cargo-ignored `target/` subtree (so no `.gitignore` entry is needed in the fork), and crash-recovers cleanly (the staged file is just leftover state under `target/`).

**Overlay file contents.** The staged manifest is produced by reading the upstream `Cargo.toml` once and re-serializing with:

1. `[lib] crate-type` set to `["dylib", "rlib"]` if absent, or extended in-place if present (the `rlib` is retained so the `cargo test` baseline still works).
2. Every path-bearing key absolutized against the upstream crate dir. Cargo resolves path-bearing keys against the manifest's parent directory; the staged overlay lives two directories deeper than the upstream `Cargo.toml`, so relative paths must be rewritten to absolute (forward-slash) form before serialization. The covered key set is: `[lib] path`, `[[bin]] path`, `[[example]] path`, `[[test]] path`, `[[bench]] path`, `[dependencies.X] path`, `[dev-dependencies.X] path`, `[build-dependencies.X] path`, `[target.*.<deps>] path`, `[workspace] members`, `[workspace] exclude`, `[workspace] default-members`, `[workspace.dependencies.X] path`, `[package].workspace`, `[package] build`, `[patch.<registry>.X] path` (see note below on `[patch]` handling), and `[replace."<source-id>"] path` (the older soft-deprecated replacement form; same absolutization semantics as `[patch]`). The `[lib] path` is unconditionally injected to point at the upstream `src/lib.rs` so cargo's auto-discovery does not search the (empty) staged dir. `[package] build` is injected when the upstream carries a `build.rs` so the build script still compiles correctly under the overlay. Auto-discovery for `[[bin]]`, `[[example]]`, `[[test]]`, `[[bench]]` is explicitly disabled (`autobins = false`, etc.) because the staged dir has no `src/bin/` / `tests/` / `examples/` / `benches/` to discover from.
3. All other dependency semantics are preserved. The generated overlay is intentionally canonicalized and is not a byte-for-byte copy of the upstream manifest.
4. Table key order sorted in cargo's canonical order (`package`, `lib`, `bin`, `dependencies`, `dev-dependencies`, `build-dependencies`, `features`, `workspace`, then alphabetical for the long tail).
5. No comments — upstream `Cargo.toml` comments are dropped in the overlay. If a comment carries load-bearing meaning (e.g. a `[patch]` rationale), the overlay records the comment text in the §3.3 envelope under `overlay.dropped_comments` rather than preserving it in the TOML. No trailing whitespace, line endings `\n`.

**Serializer choice.** The compat driver serializes the overlay through the existing `toml` crate dependency (`Cargo.toml:39`, currently `toml = "1"`), pinned to the same major version lihaaf itself depends on. Adopting `toml_edit` or any other serializer is out of scope because it would change the byte-determinism surface across lihaaf versions. Two lihaaf binaries built against the same `toml` 1.x patch level produce byte-identical overlays; two binaries built against different `toml` 1.x patch levels are expected to match in practice but are only guaranteed by the test below.

**Determinism guarantee.** Two compat-mode runs from clean state against the same upstream `Cargo.toml`, run by the same lihaaf binary, produce a byte-identical `target/lihaaf-overlay/Cargo.toml`. A test asserting this lives at `tests/compat/overlay_determinism.rs`. Cross-binary determinism (across `toml` 1.x patch upgrades) is asserted by a second test against a small fixture corpus checked into `tests/compat/overlay_corpus/`; the corpus is regenerated whenever the `toml` dependency is bumped, and divergence triggers an `overlay_serializer_drift` error in the §3.3 envelope rather than silently changing the overlay bytes.

**Determinism caveat: absolutized paths bake in the upstream crate dir.** Because the path-absolutization step writes the upstream crate's absolute path into the overlay TOML, two runs from clean state against the **same** crate dir produce byte-identical overlays; two runs from clean state against **different** crate dirs (e.g. CI runners with different checkout paths) produce overlays that differ in the absolutized-path fields but match in every other byte. The §3.3 envelope's determinism contract (`mismatch_count`, `errors`, `crate_name`, etc.) is unaffected because the envelope never embeds the overlay's path fields verbatim — `commands.lihaaf` contains the overlay manifest path only as a shell-friendly hint, not as a determinism input.

**Dirty-worktree rule.** Generated overlays, staged fixture and snapshot copies, and generated Lihaaf snapshots must either live under an ignored compat output directory or be deliberately included in the PR payload. A compat run must not leave ambiguous untracked files in the fork. The report must list every generated path and classify it as `committed`, `ignored`, or `cleaned`. The staged overlay at `target/lihaaf-overlay/Cargo.toml` always classifies as `ignored` via the cleanup classifier's `<target_root>/target/` short-circuit, regardless of the fork's `.gitignore` state.

**Cleanup.** The staged overlay lives under `target/lihaaf-overlay/`, which the cleanup classifier's `<target_root>/target/` short-circuit treats as implicitly ignored — the file is preserved across runs by design (cargo owns the `target/` subtree). Cleanup runs on normal exit and on panic via `std::panic::set_hook` — the panic hook fires during stack unwinding and `Drop` covers panic / early-return paths, so the cleanup itself is guaranteed across the normal-exit, error-return, and panic axes for the OTHER generated artifacts (converted fixtures, sidecar files). **SIGINT/SIGTERM cleanup is OUT OF SCOPE** — installing a signal handler would either pull in a new crate (`ctrlc` / `signal-hook`) or hand-roll cross-platform FFI; both expand the dependency surface for marginal gain. If the driver is interrupted by signal mid-run, generated paths may remain in the worktree; `--keep-output` is the supported recovery surface for inspecting that residue, and re-running `cargo lihaaf --compat` (without `--keep-output`) cleans up next time. The single exception is `--keep-output`, which preserves all generated paths for local debugging (§8.2 of the spec); the report records the residue paths and classifies them `kept` instead of `cleaned`. A panic during overlay generation itself (i.e. before the exit hook is registered) is treated as a defect and the panic message names the partial path so the operator can remove it manually.

**Cleanup never guesses and never leaves its root.** A generated path is removed only when that is provably safe: outside a git work tree nothing can be committed, and inside one git must answer that the path is neither tracked nor ignored. When git cannot answer (it is missing, or fails — for example on a repository it refuses to read), the path is kept, the report classifies it `kept`, and an `errors[]` entry of type `cleanup_kept` names it and says why. A removal opens the root the path was generated under and every directory below it without following a symbolic link: a path behind a link is kept the same way, and a directory is removed with its contents — never what a link inside it points at — only when it holds lihaaf's `.lihaaf-owned` marker, which lihaaf writes into the directories it creates (one without it is kept the same way; everything in a marked directory goes with it). The staged overlay (`target/lihaaf-overlay/`) and everything compat writes inside it are reached the same way, and are lihaaf's own directories with that marker: a symbolic link at `target/lihaaf-overlay`, or a directory there without the marker, stops the run rather than redirecting or pruning the overlay, its mirror, or the stale-entry pass — and each fixture's snapshot is staged at the fixture's own report path, so no fixture's copy can replace another's.

**Workspace-member entry via `--package`.** When the adopter's target crate is a workspace MEMBER (e.g. axum-macros inside the tokio-rs/axum workspace), compat mode resolves the entry shape via `--compat-root <workspace-root>` + `--package <member-pkg>`. The resolver reads the workspace root's `[workspace.members]` array, expands globs against the workspace-root directory (`crates/*`, `axum-*`, explicit nested literals like `crates/foo`; deep globs `**` and parent traversal `..` are rejected with directed diagnostics), and matches a member by its declared `[package].name`.

The staged overlay is built at `<workspace-root>/<member-dir>/target/lihaaf-overlay/Cargo.toml` (the per-member staging dir, not the workspace-root's `target/`). The workspace root's `[workspace.dependencies]`, `[workspace.package]`, `[workspace.lints]`, `[workspace.metadata]`, `[workspace.resolver]`, `[replace]`, and `[profile.*]` tables are carried down into the staged overlay's `[workspace]` and top-level tables — the root naming no resolver builds with resolver `1`, the default of a virtual workspace, which the overlay (a package with a `[workspace]` of its own, whose default would be the member's edition's) writes out, and the member's own `[profile.*]`, `[replace]`, and `[package] resolver`, which Cargo ignores outside the root, are dropped — along with ALL `[patch.<registry>]` subtables (crates-io, vendored aliases, named alt registries), so `{ workspace = true }` inheritance references in the member's manifest resolve, and the dependency-graph + patch resolution match baseline cargo's behavior at the workspace-root level. Path-bearing keys (`[workspace.dependencies.<name>].path`, `[workspace.package.readme]`, `[workspace.package.license-file]`, `[patch.<registry>.<name>].path`, `[replace.<id>].path`) are absolutized against the WORKSPACE ROOT directory before write so cargo at overlay build time resolves them correctly from the deeper staging dir.

The over-broad implicit-ancestor REJECT is suppressed when `--package` is supplied: the adopter has explicitly named the target, so the "accidental member entry" hypothesis no longer applies and the carry-down closes the divergent-dependency-graph risk the REJECT was designed to catch. Without `--package`, the REJECT continues to fire for workspace-member subdirectory entries — that case remains the "accidental entry" guard, and the augmented diagnostic suggests `--compat-root <ws-root> --package <pkg-name>` as the actionable fix.

Cargo's own `[package].name` field is NOT workspace-inheritable (see https://doc.rust-lang.org/cargo/reference/workspaces.html#the-package-table for the inheritable-keys list), so the resolver can trust the literal string at the member's `package.name`. The match is case-sensitive.

The Option H 4-rule self-patch policy composes with the carry-down in **root-first, member-second** order: the effective `[patch.crates-io]` table is computed from the workspace root (absolutized against workspace_root), then Option H's 4 rules run against the merged table with the MEMBER as the "self" target. The 4-rule policy applies only to `[patch.crates-io]` — non-crates-io registry tables are carried verbatim (path-absolutized) without additional self-patch logic. A member-level `[patch.<registry>]` of any registry is REJECTed (cargo itself errors on member-level `[patch]`; the resolver matches by surfacing a directed diagnostic naming the offending registry key).

The baseline `cargo test` invocation runs at the workspace ROOT, not the member dir; cargo writes `Cargo.lock` at the workspace root and the baseline must find it there. Adopters who want to compare only the target member's pass/fail must override the baseline argv: `--compat-cargo-test-argv '["cargo","test","-p","<pkg>"]'` — the compat driver does NOT inject `-p <pkg>` automatically (so adopters can choose a workspace-wide baseline if they prefer).

**Scope: virtual workspaces only.** The workspace root manifest must declare `[workspace]` WITHOUT `[package]`. The package+workspace shape (root carries both `[package]` and `[workspace]`, e.g. some smaller multi-crate repos) is not supported — the resolver REJECTs that shape with a directed diagnostic that names the supported shape.

### 3.3 Report format

Write one deterministic JSON envelope:

```json
{
  "schema_version": 1,
  "mode": "compat",
  "crate_name": "serde-json",
  "commit": "abcdef123",
  "commands": {
    "baseline": "cargo test --test trybuild_tests",
    "lihaaf": "cargo lihaaf --compat --compat-root ."
  },
  "results": {
    "baseline": {"pass": 125, "fail": 0, "unknown_count": 1, "exit_code": 0, "dur_ms": 42000},
    "lihaaf": {"pass": 123, "fail": 1, "exit_code": 1, "dur_ms": 9000, "toolchain": "stable-x86_64-unknown-linux-gnu"},
    "mismatch_count": 1
  },
  "mismatch_examples": [
    {
      "fixture": "tests/ui/bar.rs",
      "mismatch_type": "snapshot_mismatch",
      "notes": "baseline: pass, lihaaf: SNAPSHOT_DIFF"
    }
  ],
  "errors": [],
  "excluded_fixtures": [
    {"fixture": "tests/ui/skip.rs", "reason": "not selected by --compat-filter"}
  ],
  "generated_paths": [
    {"path": "target/lihaaf-overlay", "class": "generated_dir"}
  ],
  "overlay": {"generated": true, "dropped_comments": [], "upstream_already_has_dylib": false},
  "toolchain": "rustc 1.95.0 (59807616e 2026-04-14)",
  "fixtures": [
    {"fixture": "tests/ui/bar.rs", "kind": "compile_fail", "baseline": "pass", "lihaaf": "SNAPSHOT_DIFF", "outcome": "mismatch", "detail": "baseline: pass, lihaaf: SNAPSHOT_DIFF"},
    {"fixture": "tests/ui/foo.rs", "kind": "compile_fail", "baseline": "pass", "lihaaf": "OK", "outcome": "match"},
    {"fixture": "tests/ui/skip.rs", "kind": "compile_fail", "baseline": "pass", "lihaaf": "not_run", "outcome": "excluded", "detail": "not selected by --compat-filter"}
  ]
}
```

(The example is abridged: its counts stand for more fixtures than it lists.)

**One comparison, per fixture.** Every recognized fixture has one `fixtures` entry, and every other field is derived from those entries:

- `baseline` is the fixture's trybuild result (§1): `pass`, `fail`, or `unknown` when trybuild printed no result for it, or more than one, or one compat cannot read.
- `lihaaf` is the fixture's lihaaf verdict label, `unfinished` when the session reported it without a verdict (it stopped first, or the fixture's compiler found its environment unusable), or `not_run` when it is excluded or no session reported it.
- `outcome` is `excluded` for a fixture compat did not run (it is listed in `excluded_fixtures` with the same reason in `detail`); `incomplete` when either side has no result (an `errors` entry says why); otherwise `match` or `mismatch` (listed in `mismatch_examples`). An infrastructure verdict (`TIMEOUT`, `MEMORY_EXHAUSTED`, `WORKER_CRASHED`, `MALFORMED_DIAGNOSTIC`) is a mismatch of type `infra_error`. Otherwise lihaaf `OK` against a trybuild pass is a match, and against a trybuild failure a `baseline_only_fail` mismatch; any other lihaaf verdict against a trybuild failure is a match, and against a trybuild pass a mismatch: `snapshot_mismatch` (`SNAPSHOT_DIFF`, `SNAPSHOT_DIFF_TOO_LARGE`, `BLESSED`), `verdict_mismatch` (`EXPECTED_FAIL_BUT_PASSED`, `EXPECTED_PASS_BUT_FAILED`), or `lihaaf_only_fail` (`SNAPSHOT_MISSING`). `BLESSED` means the output differed from the snapshot, so a run with `--bless` cannot turn a divergence into a match.
- `results.baseline.pass` / `fail` count the fixtures, excluded ones included, whose `baseline` is `pass` / `fail`; `results.lihaaf.pass` counts the run fixtures whose verdict passes (`OK`, `BLESSED`) and `results.lihaaf.fail` those with any other verdict; `mismatch_count` counts the `mismatch` outcomes. Two fixtures whose results swapped therefore show as two mismatches, even though every total agrees.
- `results.baseline.unknown_count` is diagnostic only: the result lines compat could not assign to a recognized fixture (the trybuild `#[test]` wrapper's own line among them) plus recognized fixtures without a single result.
- `results.lihaaf.exit_code` is the exit code the inner session ended with, as `cargo lihaaf` would exit for it: the most severe verdict (`SNAPSHOT_MISSING` exits 2, a snapshot diff 1), an unfinished fixture as `WORKER_CRASHED`, cleanup residue, or the session outcome that stopped it. It is `64` when compat had no fixture to run.

**What makes a report unscoreable.** Each of these adds an `errors` entry, so the §5 gate refuses the report:

- `fixture_unsupported`: a selected fixture compat cannot run one-to-one (§3.2.1).
- `discovery_unrecognized`: a registration discovery cannot read.
- `baseline_fixture_unknown`: a run fixture without one readable trybuild result.
- `baseline_fixture_unrecognized`: trybuild ran a fixture discovery did not recognize.
- `lihaaf_fixture_unfinished` / `lihaaf_fixture_missing`: a run fixture without a lihaaf verdict (the session stopped, was interrupted, or did not report it).
- `lihaaf_result_unexpected`: the session reported a fixture compat did not give it (or excluded), or reported one fixture more than once — two verdicts, a verdict and a record without one, or two records without one. A record without a verdict is accounted for like a result.
- `lihaaf_list_mode`: `--list` lists the fixtures and compiles none, so nothing was compared.
- `lihaaf_session_failed`: the session did not run (for example, compat recognized no fixture to run), or stopped.
- `baseline_terminated`: the baseline did not exit with a status of its own — it was terminated by a signal (`results.baseline.exit_code` is then `-1`) or, on Windows, ended with an abnormal (negative) status — so trybuild may not have printed every result.
- `toolchain_capture_failed`, `cleanup_kept`, `cleanup_failed`.

`cargo lihaaf --compat` exits 0 whenever it writes the envelope, whatever the comparison found; the envelope is the result. A consumer must therefore read the envelope it just wrote (delete any earlier one first) and judge it by its fields, as the §5 gate does.

**Stability rules.**

- `schema_version` is the integer envelope schema version (currently `1`). A breaking change to the envelope shape increments this; additive fields do not. `fixtures` is such an addition: an envelope without it reads back with no evidence, which the §5 gate refuses to score.
- `mismatch_examples` is sorted by `fixture` (repo-relative, forward-slash, ASCII byte order). `errors` is sorted by `file` then `line`. `excluded_fixtures` and `fixtures` are sorted by `fixture`.
- All `fixture` and `file` paths are repo-relative, forward-slash, never absolute. The target crate's repo root is the relative root. Structured path conversion uses a fallible prefix strip; an out-of-root absolute trybuild literal is rendered with an explicit non-absolute `outside-base/...` diagnostic prefix rather than serializing the runner's absolute path.
- Free-text strings (`errors[].detail`, `excluded_fixtures[].reason`, `mismatch_examples[].notes`, `fixtures[].detail`) are normalized: the absolute `compat_root` prefix is stripped from any embedded path before serialization. Infrastructure errors (e.g. `DylibBuildFailed`) embed the cargo invocation, which uses absolute `--manifest-path` and `--target-dir` values. The normalization is applied at the envelope write boundary via the same prefix-stripping mechanism as `commands.lihaaf`. Local terminal output from `cargo lihaaf --compat` still shows absolute paths; only the §3.3 envelope artifact is normalized.
- `commands` is for reading, one line per side with every word quoted for a POSIX shell: `commands.baseline` is the baseline argv that ran (pasted in the compat root, without `TRYBUILD` in the environment, it runs again; tooling should read the argv the baseline sidecar records), and `commands.lihaaf` describes the inner session as a `cargo lihaaf` command line with a repo-relative `--manifest-path` — not a command to replay, since the session runs in-process with compat's fixtures, staged snapshots, and normalization, and its `--filter` words stand for the `--compat-filter` selection.
- `dur_ms` fields are non-deterministic and explicitly excluded from determinism checks (per §2 item 4, Determinism). Every other field is part of the determinism guarantee.

**Fields the §5 gate reads.**

- `errors` length (gate: `errors == []`)
- `schema_version`, `mode`, and `crate_name` (gate: schema 1, `compat`, a Cargo package name)
- `results.baseline.exit_code` and `results.lihaaf.exit_code` (gate: each agrees with its own side's `fixtures` entries — lihaaf's is the exit code its verdicts imply, the baseline's is a status of its own (never negative, the signal sentinel `-1` included) that is `0` exactly when trybuild failed no recognized fixture; the two need not be equal)
- `results.baseline.pass + results.baseline.fail` and the matching `results.lihaaf.*` totals (gate: equal unless `excluded_fixtures` accounts for the delta)
- `fixtures` (gate: at least one fixture compared, none `incomplete`, none listed twice, every `kind`, `baseline`, and `lihaaf` value one the gate knows, every `outcome` — and every mismatch's `mismatch_type` — the one the entry's `baseline` and `lihaaf` give it by the rules above, every excluded fixture `not_run` and listed in `excluded_fixtures` with its `detail` as the reason, and every count, `mismatch_count`, `mismatch_examples`, and `excluded_fixtures` exactly what the entries show). The pilot workflow's parse step checks the same rules, and both are tested against one corpus of envelopes (`tests/fixtures/compat-gate/corpus.json`).
- `results.mismatch_count` (gate: `<= N_<crate>`, see §5)

### 3.4 Toolchain resolution in compat mode

Compat mode interacts with two toolchain-drift mechanisms:

1. **Pilot pinning** (§4 — "one pinned toolchain") — every pilot fork runs against a toolchain recorded in the fork's `rust-toolchain.toml`.
2. **Lihaaf freshness check** (`docs/spec/lihaaf.md` §4.5, §4.6) — every fixture dispatch re-validates `rustc --version --verbose` against the dylib's build-time rustc and hard-fails with exit code 67 on drift.

These two mechanisms are compatible if and only if the dylib build and every fixture dispatch resolve to the same `rust-toolchain.toml`. Compat mode enforces this:

- The compat driver invokes `rustup show active-toolchain` in the compat root and records the resolved toolchain string in the §3.3 envelope under `results.lihaaf.toolchain`. Without rustup it records the release line of the compiler the inner session runs, identified in the same directory.
- Every Cargo and compiler run of the inner session — toolchain capture, the probe of Cargo's flags, `cargo metadata`, the dylib build, and each fixture's rustc — starts in the compat root (the workspace root for `--package`), the directory the baseline `cargo test` runs in, whatever directory `cargo lihaaf --compat` was started in. Both sides therefore read the same `.cargo/config.toml` files and the same `rust-toolchain.toml`.
- The dylib is built inside the same `rust-toolchain.toml` resolution as the fixture dispatch loop. The freshness check still runs per-dispatch and still hard-fails on drift; in compat mode, drift is impossible by construction unless the toolchain mutates mid-session.
- A rustup proxy passes the toolchain it chose to the programs it runs in `RUSTUP_TOOLCHAIN`, which overrides any `rust-toolchain.toml`. `cargo lihaaf` is started by Cargo's proxy, so every run inherits the toolchain chosen for the directory `cargo lihaaf --compat` was started in. Start it from the checkout (as the pilot workflow does with `--compat-root .`) for the checkout's `rust-toolchain.toml` to apply.
- The pilot fork's `rust-toolchain.toml` is the source of truth for the resolution. The compat driver does not override it.

If the fork has no `rust-toolchain.toml`, the compat driver records the resolved toolchain in the §3.3 envelope and proceeds (no toolchain file is materialized; the resolution comes from `rustup`'s default, usually stable). For pilot reproducibility, the fork commits a `rust-toolchain.toml` once the pilot's baseline run is recorded; subsequent runs against the committed toolchain are byte-deterministic.

**Compat-mode narrowed correctness claim.** The spec's full §4.5 invariant set (file existence, mtime, SHA-256, rustc version) and §4.6 hard-fail behavior are preserved unchanged. The claim compat mode adds: pilot reproducibility depends on a committed `rust-toolchain.toml` in the fork, not on lihaaf's rustc-version drift detection.

**Precondition: no concurrent cargo activity during a compat run.** The §4.5 invariants are checked per fixture dispatch. A concurrent `cargo build` in the same worktree (IDE save, another shell, file watcher) can replace the dylib mid-session and trip the SHA-256 or mtime invariant, hard-failing the run with exit 67. Compat-mode pilots run in CI by default (§4.4), where this is not a concern. For local pilot runs, close other cargo activity in the worktree before invoking `cargo lihaaf --compat`.

**Concurrent compat runs take turns.** The staged overlay, the converted fixtures, and the baseline sidecar have fixed locations, so two compat runs on one checkout would replace each other's inputs mid-run. A compat run therefore holds an advisory lock, `target/.lihaaf-compat.lock`, in the workspace root's `target/` and, for a `--package` member, in the member's, from before the overlay is staged until the envelope is written; a second run prints a waiting line and starts when the first finishes. The roots are resolved to their canonical paths first, so another spelling of the same checkout (a symbolic link, `..`) waits on the same locks.

## 4) Pilot crate plan (fork-driven)

Fork workflow:

- Create/refresh a short list of target forks.
- Run compat checks from each fork locally using the same pinned commit.
- If changes are needed to run lihaaf, push deterministic compatibility adjustments to the fork and update a PR.
- Track PR outcomes (`open`, `merged`, `needs changes`, `rejected`) in the compatibility report metadata.

Initial fork shortlist (from `trybuild` reverse-dependency scan + fixture count pass):

| Candidate crate | Downloads (crates.io sample entry) | Max version | Fixture files (`tests/*.rs + *.stderr`) | Repo | Upstream PR expectation | Why |
| --- | ---: | --- | ---: | --- | --- |
| `derive_more` | 31,380,040 | `2.1.1` | 173 | https://github.com/JelteF/derive_more *(fork: `derive_more-lihaaf`)* | Prefer PR (if maintainer-friendly) | heavy compile-fail coverage, pure macro ecosystem |
| `cxx` | 1,752,744 | `1.0.194` | 171 | https://github.com/dtolnay/cxx *(fork: `cxx-lihaaf`)* | Fork-only run; no PR dependency | large parser/FFI macro tests, macro-heavy |
| `axum-macros` | 1,510,918 | `0.5.1` | 158 | https://github.com/tokio-rs/axum *(fork: `axum-macros-lihaaf`)* | Prefer PR (if maintainer-friendly) | public API-heavy macro crate with many fixtures |
| `bon` | 2,859,535 | `3.9.1` | 115 | https://github.com/elastio/bon *(fork: `bon-lihaaf`)* | Prefer PR (if maintainer-friendly) | derive-heavy and macro-heavy compile-fail surface |
| `rocket_codegen` | 4,529,987 | `0.5.1` | 116 | https://github.com/rwf2/Rocket *(fork: `rocket_codegen-lihaaf`)* | Prefer PR (if maintainer-friendly) | web-framework macro patterns + migration-relevant fixtures |

**Coverage-matrix requirement.** The pilot set must span the macro-shape matrix below, not merely meet the `>=140` fixture threshold:

| Shape | Pilot coverage required | Why |
|---|---|---|
| derive macros | yes (`derive_more`, `bon`) | most common adopter shape |
| function-like proc-macros | yes (`cxx`) | parser/codegen-heavy diagnostics |
| attribute proc-macros | yes (`axum-macros`, `rocket_codegen`) | wraps user functions; different diagnostic shapes |
| glob-style fixture lookup | yes (`derive_more`) | exercises the §3.2.1 glob path |
| `#[test]`-wrapped Trybuild | yes (`axum-macros`) | exercises the §3.2.1 descend-into-test path |
| custom wrapper macro | optional | exercises `--compat-trybuild-macro`; can be skipped when no recognized pilot uses one |

A pilot set that meets the `>=140` threshold but misses a row above is not a complete gate set. Add a smaller crate to fill the row before declaring §7's "pilot set is stable" criterion satisfied.

Backlog / stretch candidates if the first pass is healthy:

- `modular-bitfield-msb` (171 fixtures, lower download share)
- `binrw` (161 fixtures)
- `doku` (143 fixtures)
- Stretch fork naming rule: `<crate>-lihaaf` for all planned target forks.

Observed result from this search pass:

- No reverse-dependency crate met `>=200` fixture files in the sampled set.
- `derive_more` and `cxx` are the best high-signal options to start (both >170 fixtures).
- Keep the shortlist editable as counts change; re-run this scan before each milestone.
- `cxx` qualifies as a high-fidelity local validation target because it is closely tied to a first-party trybuild workflow; treat it as fork-only while preserving its data in the fork+CI evidence path.
- `cxx` is fork-only with no in-tree corpus carve-out. An earlier draft considered "moved inside lihaaf" as a fallback for the case where upstream PRs are blocked; that option is closed because an in-tree pinned corpus would drift from upstream and the compat signal would degrade into a self-consistency check — the opposite of §8's deterministic-against-the-ecosystem promise. If `cxx`'s maintainers reject the PR, the pilot result records that and `cxx` remains a fork-only data point.

Selection gate for pilots:

1. Priority-1: keep candidates with fixture count >=140 and high downloads.
2. Priority-2: keep candidates below 140 only if they expose a different ecosystem pattern (macro style, proc-macro constraints, platform constraints).
3. Any candidate requiring local manifest edits must be routed through temporary deterministic manifest overlay only.

Phased rollout:

1. Pilot (3–5 crates): identify blockers and normalize adapter.
2. Ramp (10–15 crates): collect stable pass-rate stats.
3. Gate set (20+ crates): add to CI matrix once mismatch rate is consistently low.

For each new crate run:

- one pinned toolchain (e.g. stable)
- one pinned dependency revision
- full log and JSON artifact retained for 30 days

### 4.4 Distribution into fork CI

The compat workflow assumes `cargo lihaaf` is callable inside the fork's CI environment. Two paths are admissible:

1. **`cargo install` from crates.io** (recommended for pilots):
   ```yaml
   - name: Install lihaaf
     run: cargo install lihaaf --version 0.3.0 --locked
   ```
   Trade-off: 30–60s install cost per CI run, paid every run unless cached. Cache key includes the lihaaf version and the rustc version. No upstream-manifest modification.
2. **Pinned binary from a release asset** (not currently published): a lihaaf release workflow would attach a static-linked `cargo-lihaaf` binary to GitHub releases, and fork CI would download it directly. Trade-off: faster install, requires lihaaf to maintain the release-asset pipeline.

The compat plan does **not** support adding lihaaf as a dev-dependency in the fork's upstream `Cargo.toml`. That would touch the upstream manifest, which §3.2.3 forbids. Forks that need a deeper integration than `cargo install` carry that integration in the fork's own `Cargo.toml` only when the fork itself authors the change deliberately (and accepts that the staged overlay will canonicalize that dependency through its own re-serialization); the compat driver never injects dependencies into the staged overlay on behalf of the fork.

**Sample fork CI workflow.**

```yaml
# .github/workflows/lihaaf-compat.yml in the fork
name: lihaaf compat
on: [push, pull_request]
jobs:
  compat:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Show active toolchain
        run: rustup show active-toolchain
      - name: Install lihaaf
        run: cargo install lihaaf --version 0.3.0 --locked
      - name: Run compat
        run: cargo lihaaf --compat --compat-root . --compat-report /tmp/compat-report.json
      - uses: actions/upload-artifact@v4
        with:
          name: compat-report
          path: /tmp/compat-report.json
```

## 5) CI integration plan

Add a dedicated job (not merged into default quick checks):

- Matrix over `[{crate, commit, fixture_count}]`
- Steps:
  1. checkout target crate at pinned commit
  2. run compatibility mode
  3. parse JSON report
  4. enforce gating thresholds

Initial gating thresholds (per pilot crate, all expressed as concrete fields in the §3.3 envelope):

- `errors == []` — no infra or command failures
- each exit code agrees with its own side's per-fixture results: `results.lihaaf.exit_code` is the most severe exit code of the run fixtures' lihaaf verdicts (`0` exactly when every one is `OK` or `BLESSED`; a session that ended for a reason its verdicts do not show, such as a cleanup residue, cannot score), and `results.baseline.exit_code` is a status of the baseline's own — never negative, which stands for a signal (`-1`) or an abnormal end — and `0` exactly when trybuild failed no recognized fixture (a baseline that failed with every fixture passing failed elsewhere — another test, its build — and cannot score). The two exit codes need not be equal: a fixture both sides fail is a match, and one only lihaaf fails is a mismatch that counts against `N_<crate>` below. `compat/baseline.toml` rows carry no exit-code expectation (`expected_exit_code` is refused).
- `results.mismatch_count <= N_<crate>` — `N_<crate>` is a concrete integer per pilot crate, frozen at pilot-merge time at the value the first stable run produced
- `results.baseline.pass + results.baseline.fail == results.lihaaf.pass + results.lihaaf.fail` — or the delta is accounted for by entries in `excluded_fixtures`
- the per-fixture evidence (`fixtures`) shows a complete comparison: at least one fixture compared, none `incomplete`, none listed twice, each outcome and mismatch type the one the entry's two sides give it, each excluded fixture without a verdict and listed with its reason, and the counts, `mismatch_count`, `mismatch_examples`, and `excluded_fixtures` exactly what it shows — so an empty, listed-only, interrupted, or partly unrecognized run, an envelope written without evidence, or one whose evidence contradicts itself cannot score

**`N_<crate>` shrinking process.** Each `N_<crate>` lives in a tracked file (`compat/baseline.toml`) keyed by crate name. The CI gate reads the value from that file. Decrementing `N_<crate>` is a PR that touches `compat/baseline.toml` — the gate continues to pass at the new lower N because the bug that caused the prior mismatch was fixed. CI does not enforce a trend; it enforces the value committed at the time the run executes. The shrinking trajectory is enforced by review (PRs only ever decrement `N_<crate>`, never increment).

**One-time `N_<crate>` baseline migration for foreign-span normalization.** Foreign-span body suppression (and the foreign pointer-tail strip) is an intentional lihaaf-only normalization that trybuild does not apply, so any pilot fixture quoting a foreign (`$RUST` / `$CARGO` / `$WORKSPACE`) primary or secondary span — or carrying a foreign pointer tail — produces a `snapshot_mismatch` against the trybuild reference and increments `results.mismatch_count`. These diffs are CORRECT behavior (§3.2.2 foreign-span note, the §9.2 agreement carve-out), not harness bugs. As a ONE-TIME exception to the decrement-only rule above, the release that introduced foreign-span normalization (see the CHANGELOG) MAY re-freeze the affected `N_<crate>` values in `compat/baseline.toml` UPWARD to the new stable `mismatch_count` each pilot's first stable run under that normalization produces, PROVIDED the increase is fully accounted for by intentional foreign-span suppression diffs (verified fixture-by-fixture: every newly-counted mismatch must be a foreign-span normalization diff, not a regression) and recorded in `compat/KNOWN_DIFFS.md` with the per-fixture rationale. After this one-time re-freeze, the decrement-only convention resumes: subsequent PRs may only lower the re-frozen `N_<crate>`. (Alternatively, where a pilot's affected fixtures are few and individually enumerable, they MAY instead be listed in `excluded_fixtures` — §5 gate item, lines 294/434 — so the count delta is accounted for without raising `N_<crate>`; the pilot owner picks whichever is cleaner per pilot, baseline re-freeze for a broad sweep or `excluded_fixtures` for a handful, and records the choice in `KNOWN_DIFFS.md`.)

Add a dashboard-style artifact upload (`compat-report.json`) so regressions are diagnosable quickly.

## 6) Issue triage process for mismatches

When lihaaf diverges from trybuild baseline:

1. Capture exact fixture and fixture output.
2. Classify mismatch:
   - baseline gap (adopter crate issue or flake)
   - normalization mismatch
     When a normalization mismatch is an INTENTIONAL lihaaf-only normalization (e.g. the foreign-span body suppression / pointer-tail strip, which trybuild does not apply), it is NOT a harness bug — do NOT "fix in lihaaf first". Instead record it in `compat/KNOWN_DIFFS.md` as an expected divergence and account for its `mismatch_count` contribution via the one-time `N_<crate>` baseline migration (or `excluded_fixtures`) described in §5. Verify fixture-by-fixture that each such diff is genuinely the intentional normalization (a foreign-span diff) and not a real regression masquerading as one before accepting it into the baseline.
   - harness policy mismatch
   - environment dependency
3. If harness bug, fix in lihaaf first.
4. If fixture-format mismatch, add adapter rule and document exception.
5. Treat every incompatibility as a GitHub issue with exact fixture evidence; non-blocking items still count as value expansion opportunities.
6. Keep a `compat/KNOWN_DIFFS.md` with rationale + status.

## 7) Readiness criteria

The compatibility effort is complete when:

- compat mode is merged and documented (§3 implemented end-to-end, including §3.2.1–§3.2.3 and §3.4)
- the pilot set is stable: no hardening regressions, and the §4 coverage matrix has at least one pilot per row
- at least one external crate suite is fully reproduced **with a fork CI workflow that uploads the §3.3 envelope as a GitHub Actions artifact** (the gate is not satisfied by a local-run JSON pasted into a PR comment — the gate is the artifact attached to a green CI run, per §4.4)
- CI gate is in place per §5 with per-crate `N_<crate>` values committed to `compat/baseline.toml`
- release notes explicitly list any permanent incompatibilities and link to the `compat/KNOWN_DIFFS.md` rationale (§6)

## 8) Why this is the right path

This gives us real confidence with low ceremony:

- deterministic inputs,
- deterministic comparisons,
- deterministic reporting.

No hidden behavior. No “works on one project” claim. Just clear evidence before release.
