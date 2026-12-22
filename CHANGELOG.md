# Changelog

All notable changes to lihaaf are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] — Unreleased

Fixture dependency resolution works with the Cargo artifact layout shipped in
Rust 1.100. The fixture-environment failures lihaaf can recognize — rustc
unable to load a crate lihaaf supplies, two builds of one crate meeting in a
fixture, rustc failing before it reports any diagnostic — now stop the session
instead of being compared against, or recorded into, snapshots. This is a
breaking release; the upgrade notes below list every change that can affect an
existing setup.

### Breaking changes and upgrade notes

- **Public enums are `#[non_exhaustive]`.** `Error`, `Outcome`, `ExitCode`,
  `Verdict`, `FixtureWarning`, and `MalformedSource` may gain variants within
  the 0.3 series, so a `match` on one of them needs a wildcard arm. `ExitCode`
  values still convert with `code as u8`. New in this release:
  `Error::Interrupted`, `Outcome::CrateLoadFailed`, `Outcome::DylibAmbiguous`,
  `Outcome::CargoMetadataFailed`, `ExitCode::CrateLoadFailed`, the
  `CrateLoadCause` enum, and the `VersionSelection` struct it carries.
- **`lihaaf::run` refuses compat command lines.** A `Cli` with `compat` set
  returns `Error::Cli` (usage code 2) from `run` instead of running a normal
  session that ignores every `--compat*` flag; compat mode runs through
  `cargo lihaaf --compat`. The binary already routed it there.
- **Enum variants with fields are `#[non_exhaustive]`.** The struct-like
  variants of `Error` (`Interrupted`, `Io`, `TomlParse`, `JsonParse`,
  `SubprocessSpawn`, `Cli`, `CompatPatchOverrideConflict`,
  `OverlayMirrorFailed`), every `Outcome` variant, the `Verdict` variants that
  carry data, `FixtureWarning::LargeSnapshot`, and
  `CrateLoadCause::DuplicateCrate` may gain fields within the 0.3 series. A
  pattern that names their fields needs `..` (`Error::Cli { clap_exit_code,
  .. }`), and they can no longer be built outside lihaaf. Matching on the
  variant alone (`Outcome::ConfigInvalid { .. }`) is unchanged.
- **Public structs are `#[non_exhaustive]`.** `Cli`, `Config`, `Suite`,
  `Report`, `FixtureResult`, and `CleanupFailure` can no longer be built with a
  struct literal outside lihaaf. Build a `Cli` with `lihaaf::cli::parse_from`
  (its fields stay public and can be adjusted before `run`, which re-validates
  them); `Config` and `Suite` come from `config::parse` / `config::load` or
  deserialization; the rest come from `run`.
- **Every error exits with one status, `Error::process_exit_status`.** The
  binary exited with clap's status (2) for a command line `parse_from`
  rejected, but with `Error::exit_code` — `CONFIG_INVALID`, 64 — for the
  same kind of error found later: `--package` naming no workspace member,
  an empty `--compat-cargo-test-argv`, compat flags a Rust caller cleared.
  Every error now exits with the new `Error::process_exit_status`: a
  command line lihaaf cannot use exits 2 wherever lihaaf finds it (those
  compat errors exited 64), `--help` and `--version` exit 0, and every
  other error exits with `Error::exit_code`, which is unchanged (it still
  classifies a usage error as `CONFIG_INVALID`). Rust programs that exit
  as `cargo lihaaf` does should call `process_exit_status`. A usage error
  returned after parsing prints as `error: ...` (it printed
  `lihaaf: error: ...`). The README and specification now list the usage
  status beside the exit codes; 2 is also `SNAPSHOT_MISSING`, and a usage
  error runs no fixture and prints no summary.
- **`Error::Session(Outcome)` is frozen as a tuple variant.** It is the one
  public variant with fields that is not `#[non_exhaustive]`: it holds
  exactly one `Outcome`, `Error::Session(outcome)` patterns keep compiling
  across releases, and more about a session-level failure goes into the
  `Outcome`, whose variants are `#[non_exhaustive]`. The stability policy
  states this exception.
- **`Cli` no longer implements clap's traits.** Replace `Cli::parse_from`,
  `Cli::try_parse_from`, and `Cli::command` with `lihaaf::cli::parse_from`. The
  public API no longer depends on clap's version.
- **`Config::raw_metadata` is no longer public.** It exposed a `toml::Value`;
  read the typed `Config` and `Suite` fields instead.
- **`Substitution` is nameable** as `lihaaf::config::Substitution`, the element
  type of `Suite::extra_substitutions`. It is `#[non_exhaustive]`, so values
  come only from deserialization, which validates them.
- **Failures while fixtures run come back with the partial report.**
  `lihaaf::run` returns the new `Error::Interrupted { outcome, report, .. }` when
  dispatch stops on `CRATE_LOAD_FAILED`, `TOOLCHAIN_DRIFT`, or a freshness
  drift. `report` holds the verdicts already reached (including snapshots
  already blessed) and `report.suites_run` the suites that finished. 0.2
  returned `Err(Error::Session(..))` for the drift outcomes and dropped the
  verdicts, and a fixture whose rustc could not load the supplied crates ended
  as a failing verdict inside `Ok(Report)`; it is now
  `Err(Error::Interrupted { outcome: Outcome::CrateLoadFailed { .. }, .. })`.
  Outcomes reached before any fixture runs stay `Error::Session`. A `rustc`
  that can no longer report its version when a suite's dispatch starts is now
  `TOOLCHAIN_DRIFT` (exit 67) rather than exit 64. The binary prints the partial aggregate and a
  line naming the interrupted suite, the finished suites, how many
  snapshots were blessed, and how many selected fixtures have no verdict and
  why. `report.unfinished` lists each of those fixtures as a
  `verdict::UnfinishedFixture` with an `Unfinished` reason (not started, an
  environment failure, or an out-of-memory retry that did not run), so the
  verdicts and that list account for every selected fixture once, later
  suites included. When an environment failure and a freshness drift stop
  one dispatch together, the outcome is `CRATE_LOAD_FAILED` (exit 68), the
  more severe, and the drift is the error's `concurrent` outcome, printed
  after it. Runs already active when
  dispatch stops finish and keep their verdicts. `Error::exit_code` covers
  every variant. A
  `--compat` report's `results.lihaaf` pass / fail counts include the verdicts
  an interrupted session reached (0.2 reported zero for any session error).
- **Every selected suite is checked and built before any fixture runs.** A
  configuration, build, or resolution error in a later suite used to surface
  after earlier suites had already run — and, with `--bless`, written
  snapshots. Now discovery, staged-workspace checks, builds, and `extern_crates`
  / `dev_deps` resolution run for every selected suite first. Multi-suite output
  changes accordingly: the build lines (`lihaaf: built <crate> dylib for suite
  "<name>" in ...`) come first, then each suite's `=== suite ===` section.
  Single-suite output is unchanged.
- **Stability policy.** The README, crate documentation, and spec now state
  one policy: lihaaf follows Cargo's semver rules, and before 1.0 the minor
  version is the compatibility boundary.
- **Suite builds target the host triple explicitly.** lihaaf now runs its
  Cargo builds with `--target <host>` (the host `rustc -vV` reports) and its
  own build directory, `target/lihaaf-build[-<suite>]/build`. The first run
  after upgrading rebuilds each suite from scratch, and the dylib Cargo
  produces moves under `target/lihaaf-build[-<suite>]/<host>/release/`.
  lihaaf's builds ignore an adopter's `build.target` and `build.build-dir`
  settings (the adopter's own builds are unaffected), Cargo applies
  `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` only to the crates the dylib links —
  not to proc macros or build scripts — and `-Zbuild-std` is not supported.
  A session whose environment sets either variable says so once, as a
  `lihaaf: warning:` line. When `CARGO_ENCODED_RUSTFLAGS` is set (Cargo then
  ignores `RUSTFLAGS`), lihaaf appends `-C prefer-dynamic` to it rather than to
  `RUSTFLAGS`; 0.2 lost the flag there, and every fixture failed to link.
- **One compiler and one Cargo for the whole session.** lihaaf compiled
  fixtures and captured the toolchain with `rustc` from `PATH` and built
  with `cargo` from `PATH`, so `RUSTC`, `build.rustc`, or a Cargo run by
  path could leave the dylib and the fixtures on different compilers. Now
  the compiler is the one `RUSTC` names, else `CARGO_BUILD_RUSTC`, else
  `rustc` on `PATH` (Cargo's order); lihaaf uses it for toolchain capture,
  the drift checks, and every fixture, and passes it to every Cargo run as
  `RUSTC`. A `build.rustc` set in a Cargo configuration file therefore no
  longer applies to lihaaf's builds — set `RUSTC` instead; a session where
  plain `cargo` would resolve a different compiler (compared by
  `rustc -vV` release, host, and commit hash) says so in a
  `lihaaf: warning:` line naming both, and one where that compiler cannot
  build at all says the two were not compared. Cargo is the
  program `CARGO` names (Cargo sets it when it runs `cargo lihaaf`), else
  `cargo` on `PATH`. `RUSTC_WRAPPER` / `RUSTC_WORKSPACE_WRAPPER` still
  apply to the dylib build only; fixtures never run through a wrapper.
  Cargo ignores a `RUSTC` that is not valid Unicode, so such a `RUSTC` or
  `CARGO_BUILD_RUSTC` is now `CONFIG_INVALID` (exit 64) instead of leaving
  the dylib and the fixtures on different compilers. Every Cargo and
  compiler run of a session starts in one directory, the workspace root
  (see the next note). Build-failure and `cargo metadata`
  invocation lines, and the rustc invocation `--verbose` prints for each
  fixture, are now rendered from the command that ran, as one line for a
  POSIX shell: `cd` to its directory, the environment it sets (a suite
  build's flags as `CARGO_ENCODED_RUSTFLAGS=$'...'`, with `\x1f`
  separators), the program, and every argument, each quoted. Paste it into
  bash, zsh, or ksh to rerun the command. `--verbose` used to print Rust's
  debug form of the command, and the build lines named paths in debug form
  and joined several `--features` into one.
- **A session runs in its workspace root, whatever directory it starts
  in.** 0.2 ran Cargo and every fixture's rustc in the directory
  `cargo lihaaf` was started in. Cargo records the sources of workspace
  members relative to the workspace root, and rustc quotes such a source
  in a diagnostic only when that path resolves from its own directory, so
  a session started in a member's directory, or anywhere else, recorded
  `note: ... defined here` spans without their source lines (and with
  other columns): one fixture blessed from two directories gave two
  snapshots. Every Cargo and compiler run of a session — toolchain
  capture, the drift checks, `cargo metadata`, the probe of Cargo's
  flags, the suite builds, and each fixture — now starts in the root of
  the workspace Cargo reports for the configuration package, so verdicts
  and snapshot bytes are the same from any starting directory. The
  starting directory only resolves a relative `--manifest-path` (or the
  search for `Cargo.toml` without one). Upgrade notes: a
  `.cargo/config.toml` or `rust-toolchain.toml` below the workspace root
  (in a member's directory) or in an unrelated starting directory no
  longer applies to lihaaf's runs — `cargo +<toolchain> lihaaf` and
  `RUSTUP_TOOLCHAIN` still choose the toolchain — and a relative
  `CARGO_TARGET_DIR` is relative to the workspace root. Snapshots blessed
  from another directory whose diagnostics point into a workspace
  member's sources need one re-bless, from any directory. `--list` no
  longer runs Cargo or rustc.
- **Configured rustflags reach the dylib build.** lihaaf set `RUSTFLAGS`
  for its builds to add `-C prefer-dynamic`, and Cargo ignores every
  configured `build.rustflags` / `target.<triple>.rustflags` while that
  variable is set — so flags from `.cargo/config.toml` or
  `CARGO_BUILD_RUSTFLAGS` (a `--cfg` that changes the crate's API, say)
  silently missed the dylib. lihaaf now asks Cargo which flags it
  resolves — from either variable or any configuration form (an array or a
  string, in `build.rustflags`, `target.<triple>.rustflags`, or a matching
  `target.<cfg>.rustflags`) — by building a dependency-free probe package
  under `target/lihaaf/cargo-probe/` whose build script reports them (one
  short Cargo run per session, written for the 2018 edition and long-stable
  APIs so any toolchain that builds a suite builds it). When the compiler
  plain `cargo` resolves cannot build the probe, lihaaf builds it once more
  with its own compiler; a probe that reports nothing either way is
  `DYLIB_BUILD_FAILED` with both builds' output. Every suite build then passes
  exactly those flags plus `-C prefer-dynamic` as `CARGO_ENCODED_RUSTFLAGS`
  and drops `RUSTFLAGS` from its environment. Dylibs built with configured
  flags can change compiled behavior, and the first run rebuilds each
  suite. Like the variables, configured flags apply only to the crates the
  dylib links, not to proc macros, build scripts, or fixtures. The
  once-per-session `RUSTFLAGS` warning now adds that Cargo ignores
  configured rustflags while the variable is set. The staged suite's
  dev-dependency collector now carries a crate doc and turns
  `unused_crate_dependencies` off with a crate attribute (it names its
  dependencies and never uses them), so flags such as `-D missing-docs`
  or `-D unused-crate-dependencies` apply to it cleanly. A forbid (`-F`)
  of that lint cannot be lifted by a crate attribute and fails a staged
  suite's build; deny it with `-D` instead.
- **lihaaf builds in the target directory Cargo uses.** It used
  `CARGO_TARGET_DIR` or the configuration package's own `target/`, so a
  workspace member built beside the workspace's target directory and a
  `build.target-dir` setting was ignored. The target directory now comes
  from `cargo metadata` (`CARGO_TARGET_DIR`, `build.target-dir`, or the
  workspace root's `target/`); `target/lihaaf*` directories may move there,
  and the first run rebuilds. Members of one workspace now share that
  target directory, and with it the session lock
  (`target/lihaaf/.session.lock`): a session started while another
  member's runs prints `lihaaf: waiting for another lihaaf session ...`
  and starts when it ends. Their default suites also share
  `target/lihaaf-build/` and `target/lihaaf/deps/`; each session rebuilds
  its fixture dependency directory, so one never sees another's. A
  `cargo metadata` failure now stops any session before it builds
  (exit 65).
- **Staged suites use the workspace Cargo reports.** A
  `build_targets = ["tests"]` suite took the first ancestor `Cargo.toml`
  with a `[workspace]` table as its workspace — for the `$WORKSPACE`
  root of its snapshots, the root tables and nearest `Cargo.lock` its
  staged workspace carries over, and the members a split `dylib_crate` is
  looked up in. It now asks Cargo (`cargo metadata --no-deps`, once per
  session when a staged suite runs), so `package.workspace`,
  `[workspace] exclude`, and a package that is its own workspace inside
  another are honored. Usual layouts keep their snapshot bytes; a package
  excluded from the workspace above it now normalizes against its own
  directory (`$WORKSPACE/src/lib.rs` rather than
  `$WORKSPACE/<package>/src/lib.rs`), and its snapshots need one re-bless.
  A manifest Cargo cannot load now stops a staged suite with Cargo's own
  error (`cargo metadata` failed, exit 65) before lihaaf's checks.
- **Standard-library paths no longer depend on `rust-src` or the
  toolchain's commit hash.** Without the `rust-src` component, rustc
  names standard-library sources `/rustc/<commit-hash>/library/...`,
  and snapshots recorded that hash, which changes with every toolchain.
  lihaaf now rewrites that prefix — for the commit hash `rustc -vV`
  reports — to `$RUST/lib/rustlib/src/rust/`, the form the same file
  takes when the component is installed; the pointer then loses its
  `:LINE:COL` and its body like any other `$RUST` span. Snapshots
  recorded without `rust-src` that contain `/rustc/<hash>/` paths need one
  re-bless; snapshots recorded with it are unchanged. rustc still lays out
  such diagnostics differently without the source (no quoted body, other
  spans and labels, a narrower gutter), and lihaaf does not normalize the
  layout, so a run without `rust-src` that compares or blesses a snapshot
  pointing into the standard library now prints a `lihaaf: warning:` line
  naming those fixtures, and a run with `rust-src` whose snapshots of such
  diagnostics differ names them as possibly recorded without it. Install
  `rust-src` wherever lihaaf runs.
- **`cargo metadata` failures are reported as such.** Reading the dependency
  declarations (`cargo metadata --no-deps`, run when a suite requests crates
  beyond the dylib) can fail; the session now ends with
  `Outcome::CargoMetadataFailed`, whose message names `cargo metadata`, what
  lihaaf ran it to read, its invocation, and its stderr. It shares exit code
  65 (`DYLIB_BUILD_FAILED`).
- **Unresolvable `extern_crates` / `dev_deps` entries are `CONFIG_INVALID`.**
  0.2 skipped an entry with no library in the suite's build graph, leaving
  fixtures to fail on an unresolved crate whose errors `--bless` could record.
  The error now names the entry and the actual cause, read from the build graph
  and `cargo metadata`: an optional dependency the suite's features leave off, a
  dependency declared for another platform, a `[dev-dependencies]` or
  `[build-dependencies]` entry the suite build does not link, a dependency of the
  configuration's package rather than the dylib's, a crate built only for proc
  macros, or no declaration at all. The fix it suggests validates when followed:
  feature advice names only features of the dylib package that enable the
  dependency, the advice to set `build_targets = ["tests"]` names the entries
  that must then move from `dev_deps` to `extern_crates`, and builds of one
  version that a selector cannot tell apart are explained rather than offered.
- **Named suites no longer drop inherited entries they cannot build.** A named
  suite that omits `dev_deps` / `extern_crates` inherits the top-level list, but
  not the top-level `features`; an inherited entry for, say, an optional
  dependency only the top-level features enable is now `CONFIG_INVALID` naming
  the inheritance. Give such a suite its own list — `extern_crates =
  ["<dylib_crate>"]` or `dev_deps = []` when it needs nothing more; a
  `build_targets = ["tests"]` suite needs at least one `dev_deps` entry, or no
  `build_targets` — or enable the feature in its `features`.
- **Declared dependencies resolve to the build their declaration names.** An
  entry naming a dependency the suite build compiles — by its key, or a renamed
  dependency by its package name — gets exactly the library that declaration
  names (its path, its source, a version its requirement accepts), however many
  other versions of the crate the graph holds. A renamed dependency reaches
  fixtures under its key even when the entry spells its package name (0.2
  passed it under the spelling). An `@<version>` that contradicts the
  declaration is `CONFIG_INVALID` naming the declaration — and the declaration
  that has that version, when there is one — instead of handing fixtures
  another crate under the declared name. The key of a renamed
  `[dev-dependencies]` / `[build-dependencies]` entry the suite build does not
  compile is `CONFIG_INVALID` too, rather than matched against a library that
  happens to share the key's name.
- **Declared registry and git dependencies resolve through `Cargo.lock`.**
  lihaaf now reads which package a registry or git declaration resolved to
  from the lockfile the suite build wrote (Cargo's record of the
  resolution, readable offline), instead of guessing from the graph. An
  optional dependency the build leaves off could be bound to another
  package of the same name that something else brought in, and a
  dependency `[patch]`ed to another source could be bound to an unpatched
  build from the declared source (or not resolve at all); both now get the
  declaration's own package or a `CONFIG_INVALID` naming why it was not
  built — the explanation of an optional dependency now comes from the
  features Cargo reports it enabled for the dylib package. When the
  lockfile cannot be read, or lists no matching dependency, such an entry
  is `CONFIG_INVALID` rather than a guess.
- **A declaration is matched only through its own edge.** A declaration
  of `leaf` was matched against every dependency named `leaf` that the
  declaring package's lockfile entry lists, and a path declaration against
  its directory alone, before lihaaf checked whether the build compiles
  it: a declaration the build leaves off — an optional `published = {
  package = "leaf", version = "1", optional = true }` beside a path
  `local = { package = "leaf", path = "../leaf" }`, a declaration for
  another platform, an optional path dependency another crate builds —
  received the library another declaration or dependency brought in, and
  an `@<version>` chose among builds other declarations resolved to. Now
  a declaration the build does not compile is `CONFIG_INVALID` naming why:
  an optional one is judged by the features Cargo reports it enabled for
  the dylib package, and a `[target.<platform>.*]` one by its platform,
  matched as Cargo matches it — the host triple, or for `cfg(...)` the
  target configuration `rustc --print cfg` prints with the suite builds'
  compiler flags (one short rustc run per session). A registry or git
  declaration's package is the lockfile dependency no other declaration
  of the package in that manifest can have resolved to, so a requirement
  that accepts several listed builds needs no version when the other
  declarations account for the rest; a version is needed, and chooses
  among those builds alone, only when the lockfile leaves several
  possible. A graph with two path packages of one name and version, a
  lockfile whose dependencies no assignment of the declarations accounts
  for, and a platform lihaaf cannot read are `CONFIG_INVALID` rather than
  a guess, and two records of one library file that disagree about its
  package are two libraries.
- **A declaration is matched only to packages of its own source.** Two
  declarations of one package from different sources — `published = {
  package = "leaf", version = "1" }` from crates.io beside `forked = {
  package = "leaf", version = "1", git = "..." }`, or two git repositories —
  could receive each other's builds: every listed `leaf` a requirement
  accepted was a candidate for either key, so `published@1.7` passed the fork
  as `published`, and when the crates.io package built only a `cdylib`, the
  fork was `published`'s only candidate even without a version. A registry or
  git declaration now resolves only to a package of the source it names (its
  registry, or its git repository and branch, tag, or revision) or to the
  package a `[patch]` of that source in the workspace root's `Cargo.toml`
  builds instead; a `[patch]` path names the directory the package must be
  built from. lihaaf does not read `[patch]` from Cargo configuration
  (`.cargo/config.toml`, `--config`), nor a `[patch.<registry-name>]` table,
  whose URL only configuration holds: a dependency either redirected is
  `CONFIG_INVALID` naming the package and the declarations — move the patch
  into the root manifest, keyed `crates-io` or by the patched source's URL. A
  git branch with characters a URL encodes (`branch = "feature/x"`) now
  resolves whichever way the lockfile spells it (a version 3 lockfile writes
  it as written, package ids percent-encode it), and a `[replace]`d
  dependency whose replacement shares its version — which lihaaf read as
  naming no package, because the lockfile names the replacement without its
  pinned commit — resolves to the replacement.
- **`cargo metadata` output is read strictly.** A dependency field
  lihaaf decides with that the output lacks, a package without its
  version, and a dependency kind lihaaf does not know used to become a
  `[dependencies]` entry accepting any version, a version of `""`, or a
  `[dependencies]` entry; a configuration manifest no listed package
  matched (it was compared by spelling where a path could not be
  resolved) lost that package's declarations. Each is now an error (exit
  64), and the configuration package is found by its manifest file.
- **Build-script search paths never add a crate search path.** A
  `cargo:rustc-link-search` value from a build script reached fixtures
  verbatim, so `dependency=`, `crate=`, `all=`, or an unqualified path made
  rustc search another directory for Rust crates beside lihaaf's fixture
  dependency directory — where a stale or different build of a crate could
  be found. Fixtures now receive such paths native-only (`all=` and
  unqualified paths as `native=`, plus `framework=` on Apple hosts); a
  Rust-only kind, a relative path, and a path from a build script lihaaf
  cannot place on the target or host side are not passed, each with a
  `lihaaf: warning:` line. A line of Cargo's message stream lihaaf cannot
  read now stops the session instead of being skipped. The loader search
  path (`LD_LIBRARY_PATH`) is joined once when the suite resolves; a
  directory that cannot be part of it is `CONFIG_INVALID`, where it used to
  leave fixtures with the caller's value.
- **Staged suites stage the graph the adopter declared.** In a
  `build_targets = ["tests"]` suite, a `dev_deps` entry naming a package
  renamed under several keys took the first alias, so `leaf@2` failed
  against a version-1 alias; every alias is now collected and the version
  chooses after the build. A `{ workspace = true }` dev-dependency renamed
  in `[workspace.dependencies]` is found by its package name. An inherited
  path dependency referred to twice is staged once (the second reference
  staged the staged copy, and the run failed). Platform-specific
  dev-dependencies of staged packages are dropped like top-level ones. A
  path dependency on another package named like `dylib_crate` is now
  `CONFIG_INVALID` instead of being replaced by the staged dylib, and so
  is a package named like the dev-dependency collector. Staged path
  dependencies move to `staged-path-deps/<name>-<hash>`, which no two
  packages share (the first run rebuilds them), and the messages for
  unsupported shapes say how to fix them.
- **Staged suites keep the workspace semantics of what they stage.** A
  `build_targets = ["tests"]` suite's staged root is a virtual workspace,
  whose default resolver is `1`, and it named none, so a lone package or
  a package+workspace root whose edition implies resolver 2 or 3 was
  staged under resolver 1 — which, among other differences, turns on the
  features of declarations for other platforms. A package outside any
  workspace also lost its `[profile.*]` (and its `[patch.*]` /
  `[replace]` were refused as a member's), and a path dependency from
  another workspace resolved its `workspace = true` values against the
  configuration package's workspace, building another dependency,
  edition, or lint level than its own. The staged root now names the
  resolver the workspace builds with (`[workspace] resolver`, else a root
  package's `[package] resolver` or its edition's, else `1`) and carries
  a lone package's profiles, patches, and replacements as its root's.
  Upgrade notes: a staged suite of a package whose edition implies a
  newer resolver than `1` now builds with it, as the package's own builds
  do, which can change the features its dependencies are compiled with; a
  staged path dependency that is no member of the configuration package's
  workspace and inherits a `[package]` field, `[lints]`, or a dependency
  is now `CONFIG_INVALID` (make it a member, give it its own values, or
  use the ordinary build); and an edition whose resolver lihaaf does not
  know, with no resolver named, is `CONFIG_INVALID`. In compat mode, a
  `--package` overlay of a virtual workspace that names no resolver now
  builds with resolver `1`, as the workspace does (it took the member's
  edition's), and the member's own `[profile.*]`, `[replace]`, and
  `[package] resolver`, which Cargo ignores outside the root, no longer
  take effect in the overlay.
- **Every selector a message offers resolves to the build it names.** The
  version advice cut each version to the shortest prefix no other offered
  version shared, after leaving out builds that share a version, so with
  two builds of `1.0.0` and one of `1.1.0` it could offer `foo@1`, which
  matches all three. lihaaf now tries each selector it would offer through
  the same resolution and offers only those that give exactly that build
  (`foo@1.1`); builds no version tells apart are explained instead. "Drop
  the version" is offered only when the entry then resolves, and when the
  duplicate-crate advice names another build to select, the entry it
  suggests is checked the same way (`VersionSelection::suggestions` holds
  them). A malformed `extern_crates` / `dev_deps` entry's message now
  says how to write one, and every resolution message has its
  `Why this matters:` and `Fix:` lines in that order.
- **The dylib crate's name in fixtures is reserved.** An entry naming the
  dylib crate used to be skipped whatever it said. It still passes nothing
  (fixtures always receive the managed dylib), but `"consumer@2"` for a
  dylib at another version, an entry that names both the dylib crate and
  a dependency renamed to its name, and an entry whose library fixtures
  would receive under the dylib's library name are now `CONFIG_INVALID`.
- **Ambiguous `extern_crates` / `dev_deps` entries are rejected.** An entry
  for a crate the suite build does not declare that matches several
  libraries — typically two semver-incompatible versions — is
  `CONFIG_INVALID`, listing the versions. Name one with `name@version` (for
  example `"rand_core@0.6"`). 0.2 picked one of the copies by file timestamp.
- **Crates built only for proc macros or build scripts are not fixture
  dependencies.** An entry naming a crate that Cargo compiled only as a
  build-time dependency (for example `syn` when only a proc macro uses it) is
  `CONFIG_INVALID`: the dylib does not link it. Make it a dependency of the
  dylib crate, or a `[dev-dependencies]` entry collected with
  `build_targets = ["tests"]`.
- **Entry syntax is validated up front.** An `extern_crates[1..]` or
  `dev_deps` entry that is not a crate name (ASCII letters, digits, `-`, `_`)
  with an optional `@<version>` is `CONFIG_INVALID` when the configuration
  loads.
- **Fixtures import the dylib crate by its library name.** 0.2 passed the
  dylib to fixtures as `--extern <dylib_crate>` (the package name, `-`
  written `_`); 0.3 passes it under its library name, as Cargo passes it to
  any crate that depends on the package. For a package whose `[lib] name`
  differs — `widget-tools` with `[lib] name = "widget_core"` — fixtures
  that wrote `use widget_tools::...` must now write
  `use widget_core::...`; the configuration still names the package
  (`dylib_crate = "widget-tools"`). Until a fixture is changed, rustc
  reports `widget_tools` unresolved (E0432, E0433, or E0463), and lihaaf
  prints a `lihaaf: warning:` line naming the fixture, the package name
  rustc could not find, and the library name to import instead — also
  under `--bless`, which would record that error as the snapshot. Change the
  imports first, then re-bless the compile_fail fixtures whose snapshots
  changed. Packages whose library name is the package name are unaffected.
- **`dylib_crate` must name a member of the workspace.** A `dylib_crate`
  that is not one package name (a version such as `"consumer@1.0"`, a name
  starting with a digit or holding other characters) is `CONFIG_INVALID`
  when the configuration loads, and one that names no member of the
  workspace `cargo metadata` reports for the configuration package — a path
  dependency outside the workspace, or a mistyped name — is `CONFIG_INVALID`
  listing the members, before anything is built. 0.2 handed such a name to
  `cargo rustc -p`, which built a non-member dependency or failed with
  Cargo's own error. Make the crate a member of the workspace.
- **The managed dylib copy moved.** It now lives in the suite's fixture
  dependency directory under Cargo's file name
  (`target/lihaaf/deps[-<suite>]/libconsumer.so`) instead of
  `target/lihaaf/lib<crate>-current-<hash>.so`; the manifest's
  `managed_dylib_path` and `--verbose` invocations show the new path. Copies at
  the old path are no longer used and can be deleted.
- **Fixture directories and selections are checked, not skipped.** A
  `fixture_dirs` entry that does not exist, is not a directory, resolves
  outside the crate root, or repeats another entry's directory is now
  `CONFIG_INVALID` naming each offending entry; 0.2 skipped it, so a
  mistyped directory beside a correct one silently dropped its fixtures.
  Only the default directories (`tests/lihaaf/compile_fail`,
  `tests/lihaaf/compile_pass`, used when the default suite omits
  `fixture_dirs`) may be absent. Inside a fixture directory, a `.rs`
  symlink (0.2 skipped it), a fixture name that is not UTF-8, and a
  `.stderr` snapshot with no `.rs` fixture beside it — a fixture renamed
  away from its snapshot, deleted, or given a mistyped extension — are
  `CONFIG_INVALID` too; delete stale snapshots or restore their fixtures.
  Other files and subdirectories are still left alone. A suite whose
  directories hold no fixture is `CONFIG_INVALID`, and so is a `--filter`
  that matches none of the selected suites' fixtures (0.2 ran nothing and
  exited 0); `--list` applies the same checks. Discovery now runs before
  the session lock and `--no-cache`, so these errors leave the target
  directory untouched.
- **`lihaaf: warning:` lines print even under `--quiet`.** Three new warnings
  describe build choices that are otherwise invisible: a library Cargo
  reported is ignored because lihaaf cannot use it (for example it lies outside
  the directories lihaaf gave Cargo; the line names the file and the reason),
  libraries were copied into the fixture dependency directory because the
  filesystem could not hard-link them, and compiler flags from the environment
  do not reach proc macros or build scripts. Scripts that expect `--quiet` to print
  only failing verdicts and the summary should tolerate these lines.
- **New exit code 68, `CRATE_LOAD_FAILED`.** A run that hits an unusable
  fixture environment ends with 68 instead of comparing the output against a
  snapshot (see Added). CI scripts that map exit codes should handle it;
  `--bless` never records such output.

- **Fixture paths must name one fixture unambiguously.** A fixture whose path
  from the crate root has a component that is not UTF-8, or — on Unix, where
  it is an ordinary file-name character — contains a backslash, is now
  `CONFIG_INVALID` (exit 64), naming the entry. Reports and `--filter` showed
  such a path lossily or read the backslash as a separator, so two fixtures
  could share a name, and a directory named `..\..` produced a work directory
  outside the session's tree. Rename the directory or file.
- **lihaaf's own directories must not be symbolic links.** A symbolic link (or
  a file) at `target/lihaaf`, `target/lihaaf/cargo-probe`,
  `target/lihaaf-build[-<suite>]`, or `target/lihaaf/.session.lock` now stops
  the session with exit code 64 naming the entry; remove it and run again. A
  target directory that is itself a link is unaffected.
- **lihaaf writes into and removes only directories that hold its marker.**
  Every directory lihaaf keeps between runs or removes on its own —
  `target/lihaaf/` with its `cargo-probe/` and `deps[-<suite>]/`,
  `target/lihaaf-build[-<suite>]/` and a staged suite's workspace in it, the
  session temp dir and each fixture's work directory, and in compat mode the
  staged overlay and the staged fixture tree — now holds a `.lihaaf-owned`
  file with one fixed line, written before the directory appears at its name;
  the directories inside them hold none and go with them. lihaaf writes into
  a directory at one of those names, or removes one with its contents, only
  while that file is there as a regular file with exactly that line, read
  from the directory as opened (on a filesystem that folds letter case,
  whichever directory the name opens). Anything else at one of those names —
  a directory without the file, a symbolic link, a file — stops the session
  with `CONFIG_INVALID` (exit 64), naming every such entry as not marked as
  lihaaf's own, before anything is written into it or removed; nothing in it
  or behind it changes. `--no-cache` used to delete such a directory with
  everything in it, and removed a link at one of those names as a link; it
  refuses both now. The file says whose a directory is, not where its
  contents came from: a directory that holds it is lihaaf's to remove with
  everything in it, as a target directory is Cargo's to `cargo clean`,
  including files placed in it later, and it guards against accidents, not
  against a program that writes it into a directory of its own or swaps
  directories while lihaaf runs. The check that no input of a run lies inside
  lihaaf's directories (next entry) stays as a best-effort second safeguard.
  A removal takes the file after every other entry (whatever the letter case
  of its name) and puts it back when a step after that fails, or says that it
  could not, and that the directory must then be deleted by hand; a removal
  killed between the file and the directory leaves an empty directory without
  the file, which the next run refuses, saying that it is empty and that an
  interrupted removal leaves one. Where the filesystem has no exclusive rename (NFS, for
  example) or the platform is not Linux or macOS, lihaaf looks a name up
  before it renames a new directory there, and an entry another program
  creates at the name in between can be replaced (on Unix, only an empty
  directory can be). Upgrade notes: releases
  before 0.3.0 wrote no marker, so the first run stops at the directories
  they left — delete `target/lihaaf/` and `target/lihaaf-build*/` (and
  `target/lihaaf-overlay/` in a checkout compat mode ran in) once by hand. A
  CI cache that restores `target/` from an earlier run restores them too:
  change its key, and any restore-key prefix that still matches the old
  caches, once.
- **Stricter fixture ownership.** These configurations are now
  `CONFIG_INVALID` (exit 64), each naming the offending entry: an empty
  `compile_fail_marker`, or one containing `/` or `\` (it matched every or no
  directory name, so every fixture silently became compile_fail or
  compile_pass); suite names that differ only in letter case (their build
  directories and manifests would merge on a case-insensitive filesystem);
  two suites whose fixture directories are one directory on disk through a
  symbolic link or `..` (checked for every suite, selected or not); a fixture
  directory reached through a link whose name and target disagree on
  containing the marker; a `fixture_dirs` entry, default ones included, that
  is a symbolic link to nothing; and a fixture directory, or the
  configuration package's directory, inside `target/lihaaf/`,
  `target/lihaaf-build*/`, or `target/lihaaf-session-*/`. That last check
  covers every suite's fixture directories — selected or not, whatever
  `--filter` keeps, holding fixtures, only helper modules, or nothing —
  runs under the session lock before anything is removed or recreated,
  and compares where directories are (through symbolic links, and by
  directory identity where the platform reports one); a fixture
  directory lihaaf cannot inspect is an error instead of counting as
  absent. It used to look at the selected fixtures only, so `--no-cache`,
  which removes every suite's build directory, and the dependency
  directories each run recreates could delete fixtures, snapshots, and
  helpers the run did not select. The check now also covers every member
  of the workspace (a dylib package elsewhere in it included), every
  package outside it that a path dependency names — a member's, or in
  turn such a package's, in any dependency table and for any platform —
  and in compat mode every trybuild fixture discovery found, also those
  `--compat-filter` or an unsupported shape leaves out: each could lie in
  a build directory `--no-cache` removed — a separate dylib member under
  `target/lihaaf-build/`, a path dependency (or a path dependency of one)
  in a target directory outside the workspace, a filtered-out fixture
  with the checkout's target directory given. A package is its directory,
  as Cargo builds it: one whose `Cargo.toml` is a symbolic link to another
  package's manifest is read and checked on its own, with path
  dependencies relative to its own directory. lihaaf reads each such
  package with `cargo metadata --no-deps` on its manifest, never the full
  resolve graph, so no network is needed. A package Cargo cannot load on
  its own — a sparse checkout of its workspace, whose `members` names a
  directory that is not there, or one inside another workspace's
  directory that the workspace neither lists nor excludes, both of which
  a dependent build accepts — does not stop the session: lihaaf reads the
  path dependencies its own manifest declares and prints a
  `lihaaf: warning:` line naming the package and what it could not read
  (dependencies inherited with `workspace = true`). A path dependency's
  manifest lihaaf cannot inspect stops the session with exit 64, naming
  the package. A name of lihaaf's in any letter case is lihaaf's
  (`target/LIHAAF-BUILD` is the directory `--no-cache` removes on a
  filesystem that folds case, and its fixtures were deleted), and lihaaf's
  directories are opened by the names it removes, not only found by a
  case-sensitive listing, before their identities are compared.
  Configuration parsing no longer folds `..` when it compares two suites'
  spellings; the on-disk check above replaces that comparison. The marker
  and letter-case rules also apply when a `Config` is deserialized, which now
  fails with the same message.
- **Deserializing a `Config` or `Suite` checks what parsing checks.** A
  `Suite` read through serde skipped the lint-name, memory-ceiling,
  timeout, edition, entry-shape, name, and marker rules, and a `Config`
  accepted `{"dylib_crate": "", "suites": []}`. Both now fail with the
  messages `config::parse` gives: a `Config` needs a valid `dylib_crate`,
  the default suite first, every suite's `extern_crates` starting with the
  dylib crate, and distinct suite names.
- **A staged suite's paths must be UTF-8.** A `build_targets = ["tests"]`
  suite whose project, dylib library, or path dependencies live at a path that
  is not valid UTF-8 is now `CONFIG_INVALID` (exit 64): Cargo manifests hold
  paths as UTF-8 strings, and lihaaf no longer writes a lossily converted one.
  A workspace `Cargo.lock` that is not a regular file is now an error instead
  of being skipped.
- **Compat mode refuses what it used to overwrite or guess at.** A symbolic
  link at `target/lihaaf-overlay` stops the run, and a generated path git
  cannot classify inside a repository is kept and reported (`cleanup_kept`)
  instead of removed. A recognized trybuild fixture, its snapshot, or a
  manifest inside `target/lihaaf-overlay/`, which compat mode regenerates,
  and a `--compat-report` naming a fixture, a fixture's snapshot (also one
  trybuild has yet to write), the package or workspace manifest, a
  `Cargo.lock`, the baseline sidecar, or a compat run lock, or lying in
  `target/lihaaf-overlay/`, now stop the run with exit 64 before anything
  is written; the overlay used to delete such a fixture, and the report
  replaced such a file when the comparison ended. Discovery now runs
  before the overlay is staged.
- **Compat compiles each trybuild fixture where it lives.** Conversion used
  to copy every fixture into one `compile_pass/` or `compile_fail/`
  directory by file name: a fixture's relative `mod` and `include!` inputs
  were missing there, so it failed to compile, and two fixtures with one
  name replaced each other (one kept the other's snapshot). The inner
  session is now given exactly the recognized fixtures and compiles each
  from its own path; the snapshot it is compared with, and the one
  `--bless` writes, is a copy staged at the fixture's path under
  `target/lihaaf-overlay/target/lihaaf-compat-converted/`, so `--bless`
  never writes the checkout's `.stderr` files and two fixtures named
  `check.rs` in different directories both run against their own
  snapshots. `--compat-filter` now matches the fixtures' paths in the
  checkout (`tests/ui/`); it matched the staged copies' paths, so a
  filter naming a test directory selected nothing. Every recognized
  fixture the run does not compile — unsupported, or not selected by the
  filter — is listed in the report's `excluded_fixtures` with the reason
  (that list was always empty).
- **Compat compares trybuild's names for a fixture's directory as
  lihaaf's `$DIR`.** trybuild writes a fixture's span lines relative to
  the package it runs in (`--> tests/ui/foo.rs:3:5`), and accepts the
  older `$DIR/tests/ui/foo.rs` and `$DIR/foo.rs` forms too; lihaaf names
  the fixture's directory `$DIR`, so every compile_fail fixture whose
  snapshot recent trybuild wrote was a `SNAPSHOT_DIFF`. The staged copy
  of each snapshot now names that directory `$DIR` whichever form trybuild
  recorded, and nothing else in it changes; the checkout's snapshots are
  never rewritten. `diff -r` between the checkout's snapshots and the
  staged copies therefore shows that rename as well.
- **Compat discovery finds the fixtures trybuild runs, by trybuild's
  rules.** A relative registered path is resolved against the package root
  only (discovery also looked beside the test file, naming files trybuild
  never runs); only a path containing `*` is a glob, matched as trybuild's
  `glob` crate matches it — `[a-z]` is a range, `[!...]` a negation, and
  `*` matches a leading `.` — so `"tests/ui/weird[1].rs"` names that one
  file instead of `weird1.rs`, and hidden files a glob matches are no
  longer dropped. Each `TestCases` value applies its registrations in
  order as trybuild does: a later registration changes the kind of a file
  an earlier glob matched, and overlapping globs name a file once.
  `let` bindings follow Rust's scopes, so a binding shadowed in an inner
  `{ ... }` scope no longer hides the outer `TestCases` after it, and
  closure, `for`, `match`, and `if let` bindings no longer pass for it. A
  fixture is named by its path from the compat root with its directory
  resolved, so for `--package` a member's fixture is now
  `<member-dir>/tests/ui/foo.rs` (it was `tests/ui/foo.rs`), and two
  spellings of one file are one fixture. A fixture trybuild runs more than
  once, one outside the compat root or behind a symbolic link, a directory
  a glob matched, and two fixtures sharing one snapshot are reported as
  `fixture_unsupported` errors instead of being run, and a `.pass()` /
  `.compile_fail()` call on a `TestCases` function parameter is reported
  as `discovery_unrecognized`.
- **Compat discovery reports the paths it cannot read.** A glob passed
  silently over an entry whose name is not UTF-8 and over a path whose
  inspection failed, and a literal whose path could not be inspected read
  as naming no file, so a fixture could drop out of the comparison
  without a word. Discovery now records a `discovery_unrecognized` entry
  for a path it cannot inspect (an error other than its absence, such as
  a link loop) and for a glob that would match a name that is not UTF-8
  (which glob expansion, and so trybuild, passes over).
- **Compat reports compare fixture by fixture.** The §3.3 envelope has a
  new `fixtures` list (added under `schema_version` 1): one entry per
  recognized fixture with trybuild's result, lihaaf's verdict, and the
  outcome — `match`, `mismatch`, `excluded`, or `incomplete`. Every count,
  `mismatch_examples`, and `excluded_fixtures` is now derived from those
  entries. The mismatches used to come from the baseline lines alone, so
  two fixtures that swapped results, or a fixture lihaaf never ran, could
  leave a clean report; they are now mismatches (or `incomplete`, with an
  `errors` entry). `results.lihaaf.pass` counts `BLESSED` with `OK` (it
  counted only `OK`), and a blessed fixture trybuild passed is a
  `snapshot_mismatch`, so `--bless` cannot turn a difference into a
  match. `results.lihaaf.exit_code` is the exit code the inner session
  ended with — `2` for `SNAPSHOT_MISSING`, `3` for `TIMEOUT`, and so on —
  instead of `1` for any failure. A run with `--list`, one
  with no recognized fixture to run, an interrupted one, and one in which
  trybuild ran a fixture discovery did not recognize each record an
  `errors` entry (`lihaaf_list_mode`, `lihaaf_session_failed`,
  `lihaaf_fixture_unfinished`, `baseline_fixture_unrecognized`, ...), so
  none reads as a clean comparison; `docs/compatibility-plan.md` §3.3
  lists them. The §5 gate (`compat_check_gate` and the gate workflow) now
  also requires the `fixtures` entries to show a complete comparison that
  the counts, `mismatch_count`, `mismatch_examples`, and
  `excluded_fixtures` match exactly, so an envelope written by an earlier
  lihaaf, which has no `fixtures`, cannot score. `excluded_fixtures`
  reasons, mismatch notes, and evidence details lose the absolute compat
  root like `errors[].detail`.
- **Every record of the inner session is accounted for once.** The join
  read a fixture's verdict, else the first record without a verdict, so a
  fixture reported both with a verdict and without one compared as the
  verdict, a second record without a verdict was ignored, and such a
  record for a fixture compat excluded, or never gave the session, went
  unreported. Each now takes one record per run fixture: more than one is
  a `lihaaf_result_unexpected` error and leaves the fixture `incomplete`,
  and a record no run fixture takes is an error too.
- **The §5 gate checks each exit code against its own side's results.**
  The gate required both exit codes to be `0`, or both to equal a
  `compat/baseline.toml` row's `expected_exit_code`. trybuild's
  `cargo test` exits 101 when a fixture fails, while lihaaf exits with
  its most severe verdict's code (`1` for `SNAPSHOT_DIFF`), so a pilot
  with any failing fixture could not score at all (issue #80). Now
  `results.lihaaf.exit_code` must be the code the run fixtures' verdicts
  imply (`0` exactly when every one is `OK` or `BLESSED`), and
  `results.baseline.exit_code` must be `0` exactly when trybuild failed
  no recognized fixture; the two may differ. A fixture both sides fail
  is a match, and a fixture only lihaaf fails is a mismatch that counts
  against `n_max`. Upgrade notes: remove `expected_exit_code` from
  `compat/baseline.toml` rows — the gate (`compat_parse_baseline`) and
  the gate workflow now reject the key instead of reading it; an envelope
  whose lihaaf exit code says more than its verdicts (a cleanup residue)
  or whose baseline failed with every fixture passing (another test, its
  build) cannot score — run only the trybuild test with
  `--compat-cargo-test-argv`.
- **The §5 gate checks each outcome against the fixture's two sides.** The
  gate checked an envelope's totals and lists against its per-fixture
  evidence, but took each fixture's claimed `outcome` and each mismatch's
  `mismatch_type` as written, so an otherwise consistent envelope could
  call a fixture trybuild passed and lihaaf crashed on a match and score at
  `n_max = 0`; it also accepted any non-zero baseline exit beside a
  recognized failure — the `-1` of a baseline killed by a signal included —
  and any schema version, mode, or crate name. The gate
  (`compat_check_gate`) now derives each run fixture's outcome and
  mismatch type from its `baseline` and `lihaaf` values with the same
  table the report's join uses, requires every excluded fixture to be
  `not_run` and listed with the reason its evidence gives, refuses kinds,
  baseline results, and lihaaf values it does not know, requires the
  baseline's exit code to be a status of its own (not negative), and reads
  only schema-1 `compat` envelopes of a Cargo package name. The pilot
  template's parse step checks the same rules — including each exit code,
  which it used to accept with a warning while setting `scoreable` — and
  now fails the job wherever the gate would not score; its `enrollable`
  output is gone (`scoreable` alone decides the stage-3 row). Both are
  tested against one corpus of envelopes,
  `tests/fixtures/compat-gate/corpus.json`
  (`scripts/run-pilot-gate-tests.sh` runs the template's script in CI).
- **A `.stderr` entry must be a regular file.** A snapshot path that is a
  symbolic link, a directory, or a FIFO is now `CONFIG_INVALID` (exit 64).
  Replace a symlinked snapshot with the file itself.
- **Each `features` entry names one Cargo feature.** `features = ["a,b"]`
  (or `"a b"`) enabled both features for the dylib — Cargo splits
  `--features` at commas and whitespace — while fixtures received one
  `--cfg feature="a,b"` that matched neither, so fixture code behind
  `#[cfg(feature = "a")]` silently did not compile. Such an entry is now
  `CONFIG_INVALID` naming the suite and the entries to write instead:
  change `features = ["a,b"]` to `features = ["a", "b"]`. So is an empty
  entry, a `dep:` name, or anything that is not a feature name optionally
  preceded by `<dependency>/` or `<dependency>?/`. A dependency's feature
  (`serde/derive`) still configures that dependency, but fixtures no
  longer receive `--cfg feature="serde/derive"`, which no Cargo build
  sets; list the dylib's own feature as well to compile fixture code
  behind it. `<dylib_crate>/<feature>` now gives fixtures
  `--cfg feature="<feature>"`, the cfg Cargo gives the dylib. For Rust
  callers, `Suite::features` is now a `Vec<lihaaf::config::Feature>`, a
  string type validated on every construction path (`as_str()`, `FromStr`,
  and deserialization from a string).
- **Lint entries must be lint names.** Each entry of a suite's list of
  lints to pass as `-A` is now ASCII letters, digits, `_`, and `-`, with
  `::` between a tool and its lint (`clippy::needless_collect`). Anything
  else is `CONFIG_INVALID` naming the entry: one starting with `@`, which
  rustc read as a file of further compiler arguments, or one such as
  `dead_code=1` or `a,b`, which named no lint. Unknown but well-formed names
  are still accepted; rustc warns about them.
- **Runs rustc did not finish are `WORKER_CRASHED`, never compared.** A run
  that reported an internal compiler error beside ordinary errors with exit
  status 1, that exited 0 while reporting errors — its closing `aborting due
  to` summary alone included — or that exited 0 without writing the fixture
  binary used to be compared with its snapshot (and blessed) or passed as
  `OK`; it is now `WORKER_CRASHED` (exit 5) naming the cause. So is a run
  whose stderr lihaaf could not read to the end — a read error, or a
  process rustc started holding the pipe open after rustc exited — and a
  fixture removed after discovery: lihaaf checks each fixture right before
  its rustc starts, and rustc's report that it cannot read the fixture is
  no longer taken for a diagnostic. A compile_pass fixture is `OK` only
  with a regular, non-empty binary in the attempt directory lihaaf created
  empty for that run. A compile_fail run whose errors normalization removes
  entirely (the suite's `strip_lines` / `strip_line_prefixes` took every
  line) is `WORKER_CRASHED` too: compared with an empty snapshot it
  matched every such failure, and `--bless` recorded an empty one.
- **A fixture's file name need not be a crate name.** rustc names a
  fixture's crate after its file stem and refuses a stem that is no crate
  name — `a.b.rs`, `with space.rs`, `-x.rs` — before it compiles a line;
  that refusal was compared with the fixture's snapshot, or blessed into
  it, and failed every such compile_pass fixture. lihaaf now passes such a
  fixture `--crate-name`, its stem with every character other than a
  letter, a digit, or `_` replaced by `_` (`a_b`), unless a crate-root
  `#![crate_name]` attribute (or a `cfg_attr` holding one) names the crate.
  lihaaf reads the source as Rust tokens to tell: a mention of `crate_name`
  in a comment, a string, or an identifier names nothing — such a fixture
  used to keep rustc's refusal of its stem, `WORKER_CRASHED` even for a
  body that compiles. rustc refusing the crate name of an invocation (an
  error with neither a code nor a span about a crate name) is
  `WORKER_CRASHED`, never compared. Fixtures whose stems are crate names
  are invoked as before, so their snapshots do not change; compat mode
  compiles trybuild fixtures the same way. Upgrade note: a snapshot of such a fixture recorded
  rustc's refusal of its file name; re-bless it (diagnostics that name the
  crate, `main` function not found in crate `a_b` say, show the new
  name).
- **rustc output lines that are not complete diagnostics are
  `MALFORMED_DIAGNOSTIC`.** A line of rustc's output starting with `{` that
  was not one of its JSON diagnostics (invalid JSON, another JSON value, a
  diagnostic without its rendered text, or with a rendered text, level, or
  code that is blank, or an error with neither a message nor a span) used
  to be dropped or to add nothing, so a snapshot could be compared or
  blessed without it; it now makes the verdict
  `MALFORMED_DIAGNOSTIC` (exit 7) at that line's byte offset
  (`MalformedSource::RustcJson`). A proc macro that prints such a line to
  stderr while it expands a fixture has to stop doing so.
  `Verdict::MalformedDiagnostic` now carries `total_bytes`, the length of the
  output or snapshot that was validated.
- **More environment failures stop the session with `CRATE_LOAD_FAILED`.**
  rustc reporting that its linker failed or is missing (also for a
  compile_pass fixture, which used to end as `EXPECTED_PASS_BUT_FAILED` while
  the session went on), that it cannot write the fixture's output, or that it
  cannot link one copy of a crate (`cannot satisfy dependencies so `std` only
  shows up once`) is now an environment failure (exit 68) with its own
  `CrateLoadCause` — `LinkerFailed`, `OutputUnwritable`, or `LinkageConflict`
  — and advice; so is a failed run whose only error is rustc's closing
  `aborting due to` summary (`NoDiagnostic`). For compile_fail fixtures such
  output used to reach the snapshot comparison, where `--bless` could record
  it.
- **Snapshot size ceilings apply to missing and matching snapshots.** Output
  past the 100,000-line hard ceiling used to be `SNAPSHOT_MISSING` when the
  snapshot was missing, and `--bless` created a snapshot from it; it is now
  `SNAPSHOT_DIFF_TOO_LARGE` (exit 6) and never blessed. Output past the
  10,000-line soft ceiling now gets its `LARGE_SNAPSHOT` warning when the
  snapshot matches or is missing too, and the warning stays when the fixture
  is blessed.
- **A snapshot that cannot be read is `WORKER_CRASHED`.** An I/O error reading
  a snapshot, or a fixture directory replaced during the run, used to be
  reported as `MALFORMED_DIAGNOSTIC` at byte offset 0 (exit 7); it is now
  `WORKER_CRASHED` (exit 5) whose cause quotes the error.
- **`--bless` says why it did not write a snapshot.** A snapshot `--bless`
  refused to write — another run changed it after the comparison, the fixture
  is gone, the write failed — kept its `SNAPSHOT_DIFF` / `SNAPSHOT_MISSING`
  verdict with no word of why. lihaaf now prints `lihaaf: warning: <fixture>:
  the snapshot was not blessed: <why> (<snapshot>)`, even under `--quiet`,
  and Rust callers find the reason in the new
  `FixtureResult::bless_failure` (`lihaaf::verdict::BlessFailure`).

### Fixed

- **Every configuration error says why it matters and how to fix it.**
  Many `CONFIG_INVALID` messages — invalid values, suite names, strip
  patterns, substitutions, staged-suite manifests, and a compiler that
  cannot report its identity or sysroot — gave the problem and sometimes
  the reason, but no `Fix:` line. Each now has its `Why this matters:` and
  `Fix:` lines, in that order, as the specification describes; the
  serde-deserialized `Suite` reports the same messages.
- **The summary says why a fixture crashed or its output was malformed.**
  A `WORKER_CRASHED` or `MALFORMED_DIAGNOSTIC` fixture showed only its label;
  the detail sections after the summary now print the crash's cause and
  where the malformed output was found (byte offset and length), in fixture
  order among the diffs — also under `--quiet` and for an interrupted
  session. `--verbose` now prints each fixture's raw rustc stderr after its
  run, as documented.
- **Compiler flags are resolved for the compiler the build runs.** When
  plain `cargo` resolves another compiler than lihaaf's (a `build.rustc`),
  lihaaf took the compiler flags its probe saw under that compiler, while
  every suite build runs lihaaf's — and a `target.'cfg(...)'.rustflags`
  table can match one compiler's target configuration and not the other's.
  lihaaf now builds the probe again with its own compiler in that case, and
  when Cargo names no compiler, and takes the flags from that build. The
  probe's report must also be the probe's: a package whose name merely
  contains `lihaaf-cargo-probe`, or a probe in another directory, no longer
  counts, and a malformed report (not hex, a missing value, flags that are
  not Unicode) is `DYLIB_BUILD_FAILED` instead of being read as no report.
- **The sysroot is read exactly.** lihaaf decoded the path `rustc --print
  sysroot` reports lossily, so a toolchain installed at a path that is not
  valid Unicode gave fixtures another directory as the standard library's
  search and loader path. It is now kept byte for byte, and only the line
  ending is removed (a path may end in a space).
- **A compiler that disappears mid-session is named as the cause.** When the
  session's `rustc` could no longer report its version during dispatch, the
  freshness drift showed an observed toolchain of empty fields; the message
  now quotes the error (`rustc could not be captured again ...`).
- **A staged suite accepts a dependency's feature.** A
  `build_targets = ["tests"]` suite qualified every `features` entry with
  the dylib package's name, so `serde/derive` became
  `consumer/serde/derive` and `consumer/b` became `consumer/consumer/b`,
  which Cargo rejects (`DYLIB_BUILD_FAILED`). The dylib's own features are
  now qualified once, and a dependency's feature passes as written.
- **No configured or reported value reaches a fixture's rustc as more
  flags.** rustc reads an argument that starts with `@` as a file of
  compiler arguments, also when it is the value that follows a flag: a
  lint entry `"@flags"` became `-A @flags` and made rustc read flags from
  that file, and a search path a build script reported could do the same. Every flag and its value are now one argument (`-Adead_code`,
  `-L<path>`, `--cfg=feature="x"`, `--extern=<name>=<path>`), which is also
  the form `--verbose` prints.
- **A fixture's own diagnostics are not mistaken for environment failures.**
  A codeless `compile_error!("extern location for <crate> does not exist: ...")`,
  or a `#[diagnostic::on_unimplemented]` note reading "there are multiple
  different versions of crate `std` in the dependency graph", used to end the
  session with `CRATE_LOAD_FAILED`. The extern-location error now counts only
  for exactly a crate and path lihaaf passed, and the duplicate-crate note
  only as rustc writes it: directly on the error, pointing at the two builds.
- **Compilers are always reaped, and lihaaf never waits forever for their
  output.** A timed-out or out-of-memory rustc is killed and reaped, as is one
  left running by any other early end of its monitoring (a failed wait, a
  panic in lihaaf); and lihaaf no longer waits without limit for a stderr pipe
  that a process rustc started still holds.
- **The snapshot diff runs in bounded memory.** The shortest-edit-script
  search kept one array the size of both inputs for every round, so two
  large snapshots that differ throughout could need gigabytes. The search now
  stops after 2,000 edits and keeps only the positions each round reaches;
  sides further apart are shown with every line between their common first
  and last lines replaced. Diffs within that budget are unchanged.
- **The `rust-src` warning no longer reads blessed snapshots back.** Whether a
  blessed snapshot points into the standard library is taken from the output
  the run blessed, so a snapshot that cannot be read again no longer drops a
  fixture from the warning silently.
- **A panic while handling one fixture no longer loses verdicts.** lihaaf
  reports a panic in its own handling of a fixture as that fixture's
  `WORKER_CRASHED` verdict (`lihaaf worker panicked: <message>`) and keeps
  running the others, with `-j 1` and in the worker pool alike; 0.2 aborted a
  serial session, and lost the fixture's verdict in a parallel one. A
  panicking worker always gives back its place in the pool — after an OOM the
  pool can run one fixture at a time, which a lost place would stall for good
  — and shared state survives the panic. A fixture whose verdict a failing
  worker lost before handing it on, or that no worker reached, is
  `WORKER_CRASHED` too, saying so; a printing failure loses no verdict.
- **An out-of-memory retry runs alone, after the parallelism drops.** When
  lihaaf killed a fixture's rustc for exceeding `per_fixture_memory_mb`, the
  retry ran at once, beside the other workers' fixtures, and the parallelism
  dropped only after it. Now the parallelism drops by one at the kill, no new
  fixture starts while a retry waits, the runs already active finish, and the
  retry runs alone; two fixtures killed together retry one after the other.
  The retry is checked for freshness like any run, and a session that stops
  while it waits reports the fixture as unfinished instead of running it.
- **A session directory lihaaf cannot remove is reported.** When the
  session's `target/lihaaf-session-<random>/` directory cannot be removed at
  the end of a run, the run is `CLEANUP_RESIDUE` (exit 8) and prints the path
  and the error; 0.2 left it behind without a word.
- **`jobs` of 0 is a usage error from Rust too.** `-j 0` was already
  rejected on the command line; a `Cli` changed in Rust to `jobs = Some(0)`
  ran one worker. `run` now rejects it as a usage error (exit 2) before
  anything runs. Likewise, compat mode's argument bundle
  (`CompatArgs::from_cli`) checks the command line itself: a `Cli` with
  `compat` cleared, or without `--compat-root` / `--compat-report`, is a
  usage error instead of a panic.
- **`--quiet` names the fixtures `--bless` rewrote.** Under `--quiet` a
  `BLESSED` fixture printed no line, though `--quiet` prints every verdict
  but `OK`; it now prints `lihaaf: BLESSED <fixture>`, so the snapshots to
  review with `git diff` are listed.
- **No partial runs on a misconfigured later suite.** No fixture runs, and
  nothing is blessed, until every selected suite has passed its checks and
  built (see the upgrade notes).
- **`--bless` records the classified run.** A drifted snapshot used to be
  blessed from a second rustc run, whose output nobody had classified; if that
  run saw a different environment its output was written anyway. The snapshot
  now holds exactly the normalized output of the run that produced the
  `SNAPSHOT_DIFF`, and rustc runs once per fixture.
- **Per-fixture work directories are distinct and private.** Work directory
  names were built by replacing path separators with `_`, so `ui_x/f.rs` and
  `ui/x_f.rs` shared one directory and parallel workers could delete each
  other's output, and rustc wrote each fixture's binary under the fixture's
  stem — for `...rs`, the stem `..`, one directory up. Each fixture now gets a
  new directory named by its position in the run,
  `target/lihaaf-session-<random>/<n>-<suite>/<NNNN>-<stem>/` (`<stem>` keeps
  only ASCII letters, digits, `-`, and `_`), created exclusively, and every
  rustc run compiles into its own `attempt-<k>/` as the file `fixture`. No
  fixture name or path becomes part of a path lihaaf creates or removes,
  cleanup does not follow a link inside the directory, and a verdict that
  goes missing is recovered for the fixture that was dispatched rather than
  for its report name. `--keep-output` keeps this layout; the README used to
  place it under the system's temporary directory.
- **Rust 1.100 build-dir layout.** Cargo 1.100 gives every compilation unit its
  own `<profile>/build/<package>/<hash>/out/` directory instead of a shared
  `<profile>/deps/`, so fixtures failed with `error[E0463]: can't find crate for
  <dylib_crate>`. The libraries fixtures receive now come from Cargo's
  `compiler-artifact` messages, which describe every unit under the shared,
  per-unit, and relocated (`build-dir`) layouts alike.
- **Fixtures receive the dylib's copy of a crate built twice.** When Cargo
  compiles a crate both for the dylib and, as a build-time dependency, for a
  proc macro or build script, fixtures now receive the copy compiled for the
  target — the one the dylib links. The choice used to depend on file
  timestamps and could hand fixtures the other copy, producing "multiple
  different versions of crate" type mismatches. The copies are told apart by
  where Cargo puts them under the explicit host `--target`, so per-package
  profile overrides (for example `[profile.release.package.<name>] debug = 2`)
  cannot misdirect the choice.
- **The dylib is identified by its exact package name.** A package whose
  source directory or library merely carries the `dylib_crate` name is no
  longer mistaken for it, and when Cargo reports several matching dylibs
  the session stops with `DYLIB_NOT_FOUND` listing them instead of taking the
  last one. The dylib's `--extern` uses its library name, so a package with a
  `[lib] name` different from the package name works (see the upgrade note
  on imports above).
- **Compat mode runs its fixtures again.** Since 0.2.0, which accepts
  fixture directories only inside the crate a session runs on, every
  `--compat` inner session stopped with `CONFIG_INVALID` ("zero existing
  directories"), and compat reports counted no lihaaf verdicts: the
  converted trybuild fixtures sat beside the staged overlay package
  (`target/lihaaf-compat-converted/`) rather than inside it. The inner
  session is now given its fixtures directly (see the upgrade notes), and
  their staged snapshots live in the overlay's own `target/`, at
  `target/lihaaf-overlay/target/lihaaf-compat-converted/` from the crate
  root, which the envelope's `generated_paths` report.
- **The staged build's offline note fires only for dependency failures.** A
  failed `build_targets = ["tests"]` build used to get a note about the
  offline cache and the copied `Cargo.lock` whenever its error output
  mentioned "offline" anywhere — a compile error or a build script's
  output included. The note now needs one of Cargo's own top-level lines,
  starting the line (`error: failed to download`,
  `error: no matching package named`, or `error: failed to get`; Cargo
  shows a build script's output indented), and no compile failure. An
  offline resolution that finds only other versions of a requirement in
  the cache — Cargo's `error: failed to select a version for the
  requirement ...` followed by its line about offline mode — gets the note
  too; the same error without `--offline`, a real version conflict, does
  not.
- **Native libraries from build scripts reach fixtures.** A crate the
  dylib links whose build script links a native library
  (`cargo:rustc-link-search` + `cargo:rustc-link-lib=dylib=`, as `-sys`
  crates do) made compile-pass fixtures fail to link: the library was not
  on any search path. Fixture rustc invocations now receive each such
  search path as `-L` — every `cargo:rustc-link-search` of the build
  scripts of the crates the dylib links, as Cargo passes them to crates
  that link those crates — and the search directories inside the build
  join the fixture rustc's `LD_LIBRARY_PATH`, which also lets proc macros
  load native libraries their build scripts produced.
- **Fixture paths are relative to the crate root behind a symlink.** When
  the path to the crate went through a symlink, fixtures were reported
  (and matched by `--filter`) as `outside-base/<absolute path>`; their
  paths are now relative to the crate root.
- **The standard-library search path follows the reported host.** The
  `LD_LIBRARY_PATH` entry for the toolchain's `libstd` uses the host triple
  `rustc -vV` reports instead of one guessed from the platform lihaaf was
  compiled for.
- **The staged suite workspace is written only inside the suite's build
  directory.** A `build_targets = ["tests"]` suite's workspace,
  `target/lihaaf-build-<suite>/lihaaf-suite-workspace/`, is now removed,
  recreated, and written through the opened build directory without
  following links, and the workspace's `Cargo.lock` is copied from its open
  file (a `Cargo.lock` that is not a regular file is now an error; it used to
  be skipped, so the staged build resolved without it). Paths written into the
  staged manifests used to go through a lossy conversion, so a path that is
  not UTF-8 named a different directory; such a path is now `CONFIG_INVALID`.
- **Libraries reach the fixture dependency directory only from regular
  files.** Libraries were hard-linked or copied by path, so a file replaced
  between the check and the placement — or a symbolic link at Cargo's dylib
  path — could put another file in the directory, a failed copy left a
  partial library behind, and the managed dylib was copied in after the other
  libraries, so a library whose name differed from it only in letter case
  could take its place on a case-insensitive filesystem. Each file is now
  opened once as a regular file; a hard link is checked, on Unix, to be that
  very file (elsewhere, without file identities, only to be a regular file),
  a copy is read from the open file and removed again if it fails, and the
  managed dylib is placed first. The freshness check also reads the managed
  copy through one open file and reports a copy replaced by another file —
  even with the same bytes — as drift of `managed_dylib_path`.
- **Nothing is written or deleted through a link in the target directory.**
  The session lock, `--no-cache`, the probe package, and the build followed a
  symbolic link planted at `target/lihaaf`, `target/lihaaf/.session.lock`,
  `target/lihaaf/cargo-probe`, or `target/lihaaf-build`: the lock created a
  file wherever the link pointed, and `--no-cache` deleted the directory named
  `deps` behind a linked `target/lihaaf`. lihaaf now opens the target directory
  once and reaches its own directories inside it by name without following
  links (through directory handles on Unix), refuses a link at any of those
  names, and removes trees entry by entry without leaving them. The session
  temp dir is created and removed the same way.
- **Compat staging and cleanup stay inside their directories.** The staged
  overlay was written, mirrored, and pruned after resolving
  `target/lihaaf-overlay` with `canonicalize`, so a symbolic link there sent the
  overlay manifest elsewhere and the stale-entry pass deleted that directory's
  files; a stale link inside the overlay was left in place; the copy fallback
  copied by path; fixture conversion overwrote one fixture with another of the
  same name; and cleanup removed a generated path whenever git failed, even
  inside a repository, by path through any link. Now the overlay, its mirror,
  and the converted fixtures are written and pruned through the opened overlay
  directory (a link at its name is refused; a stale link is removed as a link),
  files are copied from opened regular files, two fixtures converting to one
  file stop the run naming both, and cleanup removes a path only when git
  answers (or outside a git work tree), through its root without following
  links — otherwise the path is reported `kept` with an `errors[]` entry of
  type `cleanup_kept`. The overlay manifest is classified against the member
  root that holds it, so for a `--package` member it is now `ignored` (it
  lives in the member's `target/`) rather than removed.
- **Compat runs on one checkout take turns, and their roots are canonical.**
  The staged overlay, the converted fixtures, and the baseline sidecar have
  fixed locations, and a second `--compat` run replaced them while the first
  compiled from them (also two members of one workspace, which share the
  sidecar). A compat run now holds `target/.lihaaf-compat.lock` in the
  workspace root's `target/` (and the member's, for `--package`) from before
  staging until the envelope is written. `--compat-root` and the manifest
  paths are resolved to canonical paths first: a root spelled through a
  symbolic link or `..` used to make the envelope's inner-command rendering
  panic. Paths written into the overlay manifest keep backslashes on Unix
  (they were rewritten to `/`, naming another path), and a checkout at a path
  that is not UTF-8 is reported instead of written lossily.
- **Compat's inner session runs where its baseline runs.** The baseline
  `cargo test` ran in `--compat-root`, but the inner lihaaf session —
  toolchain capture, the probe of Cargo's flags, `cargo metadata`, the
  dylib build, and every fixture's rustc — ran in the directory
  `cargo lihaaf --compat` was started in. Started from outside the
  checkout, it built the dylib without the checkout's `.cargo/config.toml`
  flags, and a rustup proxy compiled with that directory's toolchain
  rather than the checkout's `rust-toolchain.toml`, while the report
  recorded the checkout's. The inner session now runs in the compat root
  (the workspace root for `--package`), and without rustup the recorded
  toolchain is the release line of the compiler identified there.
- **Compat's baseline reads the results trybuild prints.** The baseline
  parser read libtest's stdout, where trybuild prints nothing per fixture
  (its `test tests/ui/foo.rs ... ok` lines go to stderr), so every real
  fixture's baseline result was unknown and the baseline totals were 0.
  It also folded `::`, separators, and `.rs` when matching names (two
  fixtures could take one line) and counted a fixture again for every
  line naming it. The baseline now reads both streams, as bytes, and
  decides a fixture's result from exactly one line naming a path trybuild
  printed for it, whose verdict is the whole rest of the line (`ok`
  passes; `error`, `mismatch`, and `wip` fail), checking the kind trybuild
  names when it names one; no line, several lines, the other kind, an
  unknown verdict (`ok, but` included), or a path printed for two
  recognized fixtures leaves the result unknown, with the reason. Only
  libtest's own summary line is skipped, so a fixture under `results/` is
  read like any other, and a line that is not UTF-8 decides nothing. A
  trybuild result line naming a fixture discovery did not recognize is
  recorded from either stream (libtest's names for its own tests — Rust
  paths and doc tests, with ` - should panic` or a doc test's mode — are
  not).
- **A baseline terminated by a signal cannot score.** A baseline `cargo test`
  killed by a signal was recorded with exit code `-1` and nothing else, so
  one killed after trybuild printed a failing fixture looked like a
  finished run whose failure matched lihaaf's. The envelope now records an
  `errors[]` entry of type `baseline_terminated` naming the signal (or, on
  Windows, the abnormal status), and such a report cannot score.
- **Compat's baseline never rewrites the checkout's snapshots.** The baseline
  `cargo test` inherited lihaaf's environment, so a run started with
  `TRYBUILD=overwrite` (or `TRYBUILD=wip`) set had trybuild rewrite the
  checkout's `.stderr` files — or write new ones under `wip/` — during the
  comparison, which then scored what trybuild had just written. Compat now
  runs the baseline without `TRYBUILD` in its environment, whatever its
  value; the rest of the environment is still inherited.
- **Two suites can no longer share one fixture directory, and fixtures are
  rechecked before they run.** The cross-suite check compared configured
  spellings only, so a symbolic link let two suites use one directory (and
  overwrite each other's snapshots with `--bless`), while `..` after a link
  could equate different directories; it now also compares what the
  directories resolve to. An empty marker silently classified every fixture
  as compile_fail, a broken link at a default fixture directory counted as an
  absent one, and fixtures inside lihaaf's own target-directory trees could
  be deleted mid-run. Each suite's fixtures are also rechecked right before
  they dispatch: one deleted or replaced during the builds stops the session
  with `CONFIG_INVALID` instead of reaching rustc as a missing file.
- **Snapshots are read and blessed only as regular files in the fixture's own
  directory.** The comparison followed a symbolic link at the snapshot's path,
  and waited forever on a FIFO; `--bless` wrote through such a link, into a
  fixture directory that had been replaced during the run, or beside a fixture
  that had been deleted. Discovery now rejects a `.stderr` entry that is not a
  regular file; reads never follow a link or wait on a FIFO; and a snapshot is
  written only into the directory discovery read, while its fixture is still
  there. Concurrent sessions blessing the same snapshots — for example with
  different target directories — take turns through an advisory lock on the
  fixture directory, and a snapshot that changed after a session compared
  against it is left as the other writer recorded it (the fixture keeps its
  `SNAPSHOT_DIFF` or `SNAPSHOT_MISSING` verdict until the next run).
- **Writing a file never writes through a link planted beside it.**
  Snapshots, `manifest.json`, generated manifests, and compat reports were
  written to `<name>.lihaaf.tmp` with a truncating create that follows
  symbolic links, so a symbolic or hard link left at that predictable name
  redirected the write, and truncated the file it pointed at. Each write now
  goes to an exclusively created temporary file with a random hidden name
  (`.lihaaf-tmp-<16 hex digits>`) in the destination's directory, renamed onto
  the destination; nothing already in the directory is opened for writing.

### Added

- **Package names and dependency keys in `extern_crates` and `dev_deps`.** An
  entry may name a crate by the key it is declared under in `Cargo.toml`, by
  library name (`md5`), or by package name (`md-5`). A renamed dependency
  (`alias = { package = "realpkg" }`) is listed as `alias` or `realpkg` and
  reaches fixtures as `--extern alias=...`, the name Cargo gives it. In a
  `build_targets = ["tests"]` suite, entries name `[dev-dependencies]` entries
  by key or, for a renamed entry, by package name, and renamed entries are now
  collected (they used to be rejected); a package whose library is named
  differently (`pkg-a` with `[lib] name = "liba"`) is listed as `pkg-a` and
  imported as `liba`. The declarations come from `cargo metadata --no-deps`,
  which works offline even when the sources of dependencies the build never
  compiles were never downloaded; a staged suite's are read from its staged
  workspace. New dependency: `semver`, to match declared version requirements
  with Cargo's rules.
- **Version selectors in `extern_crates` and `dev_deps`.** `"name@version"`,
  with a partial version (`MAJOR`, `MAJOR.MINOR`, `MAJOR.MINOR.PATCH`, or
  `MAJOR.MINOR.PATCH-PRE`) matched like a Cargo package id spec, picks one of
  several versions of an undeclared crate in the suite's build graph. For a
  declared dependency it must agree with the declaration; it is needed only
  when the declaration's requirement accepts several builds.
- **`CRATE_LOAD_FAILED` (exit code 68).** lihaaf supplies every crate a fixture
  can see, so some rustc failures describe the fixture environment rather than
  the code under test. When a fixture's rustc
  - cannot load a crate lihaaf supplies — the dylib crate, an `extern_crates` /
    `dev_deps` entry, one of their dependencies, or a standard-library crate
    (E0463, the other crate-locator errors, or a missing `--extern` file),
  - reports that two different builds of a crate it supplies met (a note
    starting "there are multiple different versions of crate `x`", for an
    `x` the fixture can load from the build), whatever the error code, or
  - exits with an error status without reporting any error diagnostic (for
    example when it could not read an argument),

  lihaaf stops dispatching, prints the rustc output, and ends the session with
  68. That output is never compared against a snapshot or blessed, so a
  snapshot recorded while the environment was broken cannot produce a passing
  run. The message names the cause (missing crate, missing standard library,
  compiler or target mismatch, unusable library, duplicate crate, or no
  diagnostic) with matching advice; Rust callers get it as
  `Outcome::CrateLoadFailed { cause: CrateLoadCause, .. }`. When the duplicated
  crate came from an entry whose `@<version>` chose among several builds, the
  advice names the entry, its version, and the versions to choose instead
  (`CrateLoadCause::DuplicateCrate`'s `selection`). A crate an entry
  supplies counts under the name its `--extern` carries and its library name,
  not under the entry's spelling: an E0463 for a renamed dependency's package
  name, say, is the fixture's own diagnostic.

### Changed

- **lihaaf builds with Rust 1.88.** The minimum supported Rust version
  (`rust-version`) is 1.88 (it was 1.95), and CI runs the Cargo-backed test
  suite, with the committed `Cargo.lock`, on every release from 1.88 through
  1.100. rustc 1.92 and earlier word the note on a type error where two
  builds of one crate meet differently ("two different versions of crate
  `x` are being used; ..."), and rustc 1.88 and 1.89 end the trait error's
  note with a newline; lihaaf recognizes both as that environment failure
  (`CRATE_LOAD_FAILED`), never as a diagnostic to compare or bless. On rustc
  1.92 and earlier a diagnostic that points into a workspace member's
  source names it by its absolute path, so a snapshot records the
  normalized path without the quoted source that rustc 1.95 shows.
- **Compat mode is experimental.** `cargo lihaaf --compat`, its report
  schema, and its gate and pilot tooling are outside lihaaf's stability
  guarantees until compat mode is declared stable, so any release may change
  them; the README, the specification, the compatibility plan, and
  `--help` say so. Every compat run starts with the stderr line
  `lihaaf: warning: compat mode is experimental` (printed under `--quiet`
  too, outside the report, whose bytes do not change). Known open compat
  items are tracked in the issue tracker.
- **Configuration errors end with a fix that validates when followed.**
  Errors for `extern_crates`, named-suite `fixture_dirs`, a
  `build_targets` suite without `dev_deps`, and fixture directories now
  carry a `Fix:` line. Dependency advice follows what keeps a crate out of
  the build: an optional dependency the suite's features do turn on
  (through the feature table, or a `<dependency>/<feature>` entry in the
  suite's own `features`, as Cargo reads `--features`) is explained as
  declared for another platform, one that needs a feature and
  a platform names both, and a library built only as `cdylib` /
  `staticlib` is named as such. Advice that moves or removes a staged
  suite's only `dev_deps` entry also says to drop `build_targets`; advice
  for a host-only crate offers the staged route; and a named suite that
  inherits `dev_deps` is told to add the crate to a list of its own.
- **`--compat`'s default baseline runs the session's Cargo.** Without
  `--compat-cargo-test-argv`, the baseline ran `cargo test` from `PATH`;
  it now runs the Cargo the rest of the session uses (`CARGO`, which Cargo
  sets when it runs `cargo lihaaf`, else `cargo` on `PATH`) with `test`.
- **The pilot workflows read only fresh, complete compat evidence.** The
  stage-2 pilot template (`compat/templates/pilot-stage2.yml`) deletes any
  report at its path before the run, reads the envelope only when its own
  `cargo lihaaf --compat` exited 0 (which it does exactly when it wrote
  one), and rejects an envelope whose `commit` is not the checked-out fork
  commit; before, a failed run could leave an earlier report to be parsed
  and uploaded. It then checks the envelope's shape and per-fixture
  evidence as the §5 gate does: a missing, stale, malformed, or
  incomplete envelope fails the job, and the stage-3 `compat/baseline.toml`
  row (`n_max` alone) is proposed only for a run the gate could score,
  including that each exit code agrees with its own side's results. Its
  default `lihaaf_version`, and the pilot orchestrator's, is now `0.3.0`,
  the first release that records that evidence. The gate workflow's
  `compat/baseline.toml` check now accepts exactly what the gate's parser
  accepts — it passed an `n_max` beyond the u32 range, and it refuses
  `expected_exit_code` as the parser does — and its log no longer prints
  a gate verdict for the envelope it never evaluates.
- **The compat report quotes the words of its commands.** `commands.baseline`
  joined the baseline argv with spaces, so a word holding a space or quote
  read as several; each word is now quoted for a POSIX shell (plain words
  are unchanged), and the line is the command that ran. `commands.lihaaf`
  is documented as a description of the inner session, not a command to
  replay.
- **`--compat` names the normalization keys it ignores.** Compat mode runs
  lihaaf with synthetic metadata, so an upstream manifest's
  `extra_substitutions`, `strip_lines`, `strip_line_prefixes`, and
  `keep_foreign_span_bodies` have no effect there; a compat run now prints
  a `lihaaf: warning:` line naming the ones the manifest sets (top-level or
  per suite) instead of ignoring them silently.
- **Fixture dependency directory.** Each suite gets one lihaaf-owned
  directory, `target/lihaaf/deps` (named suites: `target/lihaaf/deps-<suite>`),
  holding the managed dylib copy and a hard link to every library a fixture
  may load: the libraries the dylib links, proc macros, and the Rust dylibs
  without an rlib that proc macros load (a copy where the filesystem cannot
  hard-link, with a warning). Build-time copies of crates that have an rlib,
  other builds of the dylib crate, and the staged dev-dependency collector are
  left out, and a file name is never overwritten: two libraries needing one
  name are `CONFIG_INVALID`, naming both packages. It
  is the only `-L dependency=` path and the first `LD_LIBRARY_PATH` entry of a
  fixture's rustc, so no Cargo directory is searched: a library that depends on
  the dylib crate now resolves to the managed copy instead of Cargo's own build
  output, and a later Cargo build cannot change what the session links. The
  command line stays short however large the dependency graph is: the rustc
  invocation `--verbose` prints shows this directory as its one
  `-L dependency=` argument, where 0.2 showed Cargo's `deps` directory.
  `--no-cache` removes these directories too; its `--help` text and its
  progress line now name everything it removes.
- **Dated design notes left the repository and the package.** Three
  internal notes under `docs/spec/` (`*-2026-05-19.md`) described how
  features were planned, not how lihaaf behaves; the specification and
  this changelog cover that behavior. The README's duplicated "Blessing
  snapshots" section is gone, and the migration guide's install step pins
  `X.Y.Z` instead of an old release.
- **The specification is `docs/spec/lihaaf.md`.** It was
  `docs/spec/lihaaf-v0.2.md`. Configuration diagnostics, `--help`, and the
  docs cite the new path. The specification now describes behavior without
  release labels; this changelog records which release changed what.

## [0.2.0] — 2026-06-17

Foreign diagnostic span bodies are now normalized so snapshots stay stable
across rustc versions and platforms. This is an additive normalization rule
under the README stability contract (minor-version bump); existing snapshots
that quote foreign source, or that carry a foreign span pointer tail, require a
one-time `cargo lihaaf --bless`.

### Added

- **Foreign-span body normalization** (default-on). When a `-->` or `:::` span
  pointer resolves to a non-fixture placeholder (`$RUST`, `$CARGO`,
  `$WORKSPACE`), the quoted source body collapses to a single kind-matched
  placeholder line (`$RUST_SRC` / `$CARGO_SRC` / `$WORKSPACE_SRC`) and the
  pointer's volatile `:LINE:COL` tail is stripped. Fixes the cross-version /
  cross-platform snapshot drift reported in #92. Fires on both primary `-->`
  and secondary `:::` spans; the fixture's own `$DIR` spans are untouched.
- **`keep_foreign_span_bodies`** per-suite boolean (default `false`). Opt a
  suite out of body-content suppression for upstream-regression detection. The
  pointer-tail strip stays unconditional. Per-suite REPLACE semantics.
- **Registry index hash collapse** in non-compat mode: the volatile
  `<host>-<16hex>` registry segment (for the `index.crates.io` and `github.com`
  hosts) collapses to the stable `$CARGO_HASH` token, making registry-path
  snapshots portable across machines.

### Changed

- Non-compat normalizer output is no longer byte-identical to v0.1 on registry
  paths that carried an index hash (now collapsed to `$CARGO_HASH`) or on
  foreign span pointer lines (tail stripped). A one-time re-bless is expected.

## [0.1.2] — 2026-05-21

Improve the user guide and CLI help. No runtime behavior change, no API
change, no manifest schema change, no exit-code change.

### Fixed (documentation)

- **Trybuild migration playbook**: clarified that `build_targets = ["tests"]`
  is not required for most sassi/djogi-style conversions, but is needed for the
  axum-macros split metadata/dylib shape where fixtures import metadata-side
  dev-deps such as `serde` or `axum-extra`.

- **Axum-macros grouped layout example**: mirrored the working conversion shape:
  repeat `features = ["macros"]` per suite, clear `dev_deps = []` on suites that
  do not need staged dev-dep collection, and set `build_targets = ["tests"]` on
  suites that do.

- **CLI help**: added short setup guidance for new users and surfaced the
  split-crate trybuild migration `build_targets = ["tests"]` rescue path in
  `cargo lihaaf --help`.

## [0.1.1] — 2026-05-21

Documentation-only release. No behavior change, no API change, no new
features. All gates (CLI surface, exit codes, snapshot byte format,
`[package.metadata.lihaaf]` schema) are byte-identical to 0.1.0.

### Fixed (documentation)

- **RSS sampling platform support** (README "Per-platform RSS sampling"):
  corrected stale "returns `None` / `WORKER_CRASHED`" language. macOS uses
  `libc::proc_pidinfo(PROC_PIDTASKINFO)` and Windows uses `OpenProcess` +
  `GetProcessMemoryInfo`; both platforms correctly surface runaway workers as
  `MEMORY_EXHAUSTED`. The forward-looking "v0.x lands proper sampling APIs"
  sentence is removed — this shipped in 0.1.0-beta.1.

- **Compat mode section added** (README "Compat mode"): `cargo lihaaf --compat`
  was a headline beta.4 feature with no README coverage. New section documents
  the migration workflow, key flags (`--compat`, `--compat-root`,
  `--compat-report`, `--package`), and the deterministic JSON envelope output.

- **Quick Start config keys** (README `[package.metadata.lihaaf]` snippet):
  added `extra_substitutions`, `strip_lines`, and `strip_line_prefixes` as
  commented-out optional entries with one-line descriptions. These keys shipped
  in beta.10 but were absent from the quick-start snippet. Also added a comment
  noting that `allow_lints` inherits from the default suite when omitted on a
  named suite.

- **`--package`/`-p` in Common flags table** (README): added the compat-mode
  workspace-member selector row, which was missing from the flags reference.

- **Dependencies section** (README): added `windows-sys` 0.59 (Windows RSS +
  session lock), `syn` 2 (compat fixture discovery), and `proc-macro2` 1
  (span-location support). Updated `libc` entry to mention macOS
  `proc_pidinfo` in addition to the existing Unix items.

- **`#[test]` integration classification** (README "What lihaaf is not"):
  removed "yet" and the implication of future support. This is classified
  as "NEVER" in spec §11.5; the sentence now reads without the qualifier.

- **Compat mode in crate-root docs** (`src/lib.rs` "Public surface"): added
  a bullet noting that `cargo lihaaf --compat` exists as a CLI feature for
  trybuild migration and that its Rust API surface is `#[doc(hidden)]`.

## [0.1.0-beta.10] — 2026-05-19

Delivers the `extra_substitutions` adopter-configuration framework (issue #45,
PR #68) with disjoint path-shape and banner-shape allowlists.

### Added

- **`extra_substitutions` config key** (#45, PR #68): list of
  `{ from, to }` literal-substring substitutions applied per-line during
  snapshot normalization, AFTER built-in path placeholders and BEFORE
  TypeId collapse. Adopters supply environment-specific path mappings
  (NixOS store paths, vendored toolchains, Bazel sandboxes) without
  forking lihaaf's normalizer defaults. `from` is gated by `is_path_like`;
  `to` is constrained only by no-newline. Substitutions apply
  left-to-right in declared order; earlier rules can feed later rules.

- **`strip_lines` and `strip_line_prefixes` config keys** (#45, PR #68):
  per-line drop matching with exact-equality and prefix semantics
  respectively. Operate at line granularity (whole-line drop), distinct
  from `extra_substitutions`'s substring-replacement semantics. Both
  keys gate via the disjunction `is_path_like || is_banner_shape`, so
  adopters can drop either path-noise (NixOS / vendored / sandbox
  paths) OR banner lines (rustc explain footers, macro-origin trailers,
  error-count summaries, CI deprecation banners, vendored-toolchain
  version banners).

- **`is_path_like` allowlist predicate**: validates
  `extra_substitutions.from`. Requires `/`, `\`, or full-string match
  of `^\$[A-Z][A-Za-z0-9_]*$` (uppercase-anchored bare placeholder).
  Leading-`$` guard rejects `$lowercase/path`, `$1/path`, and similar
  bypass attempts via the `/` branch. Rule 4(c) is full-string anchored
  to reject `$DIR-`, `$DIR.`, `$A!` style trailing-junk patterns.
  Interior `$lowercase` within paths (e.g., `/path/$nix/sub`) is
  accepted as path text per the OQ-B leading-only clarification.

- **`is_banner_shape` allowlist predicate**: validates strip patterns
  via disjunction with `is_path_like`. Three-layer hybrid: (A) shared
  preconditions — len ≥ 20, no `\n`, no leading whitespace, no leading
  `^`/`=`/`|`; (B) 11-entry anti-prefix REJECT list (`expected `,
  `found `, `the trait `, `the type `, `cannot find `, `mismatched types`,
  `consider `, `help: `, `warning: `, `error[`, `  `); (C) disjunction
  of either (C.1) one of 5 enumerated rustc/tool banner prefixes
  (`For more information about this error`, `error: aborting due to `,
  `note: this error originates from `, `info: `, `linker version: `)
  OR (C.2) structural banner shape — len ≥ 40, ASCII uppercase first
  byte, contains space, contains at least one deprecation marker
  (`deprecated`, `deprecation`, `Please update`, `actions to use`,
  `EOL`, `end-of-life`).

- **Per-suite REPLACE semantics**: all three new keys live on `Suite`
  (not `Config`). Omission on a named suite resolves to empty `[]`
  (REPLACE, no inheritance from default suite). Mirrors the `features`
  precedent.

- **Serde `Deserialize` validation closure**: `Substitution` deserializes
  via `#[serde(try_from = "RawSubstitution")]`; strip keys deserialize
  via `StripPattern` newtype with `#[serde(try_from = "String")]`.
  Closes the route that let the public API skip validation (the CLI TOML
  path was already safe via `validate_extra_substitutions`).
  Validation order across both paths now matches: `from` presence →
  `to` presence → `from` shape → newline-in-`to`.

- **Spec amendments** to `docs/spec/lihaaf.md`: §3.2 (schema), §3.4
  (validation rules), §3.6 (per-suite inheritance non-list), §6.2
  (adopter extras bullet), §6.5 (determinism tuple), and new §6.6
  (~120 lines covering adopter-facing predicate contracts, per-suite
  REPLACE semantics, structural-banner-shape framing, compat-mode
  unsupported status, full-string-anchor convention for bare
  placeholders, interior `$lowercase` acceptance clarification).

### Notes

- **Compat mode for v0.1.0-beta.10:** the three new keys are documented
  as *unsupported in compat mode*. Adopter manifests using them with
  `cargo lihaaf --compat ...` are silently no-op'd at the overlay
  layer; this is the documented v0.1.0 contract, not an implementation
  gap. Compat-mode support is presently unavailable.

- **76 new tests** added (444 → 451 lib tests since beta.9; 76 new
  reflects the full feature surface plus 6 regression
  tests plus 1 ordering-parity test). Coverage includes: predicate
  matrices (8 acceptance + 11+ rejection classes for `is_path_like`;
  banner-shape acceptance + structural-banner non-CI
  regression guards for `is_banner_shape`); field-level wiring through
  both validators; composition + interaction with built-in placeholders,
  TypeId collapse, and compat short-CARGO; serde-bypass closure tests
  for `Substitution` + both strip keys; TOML/serde ordering-parity
  test for multiply-malformed inputs.

- **No predicate or default behavior change** for adopters who do not
  set any of the three new keys. Byte-identical normalizer output vs
  beta.9 in the absence of configuration. The 13 existing normalizer
  unit tests at `src/normalize.rs:493-840` and every in-tree fixture
  snapshot pass unchanged.

## [0.1.0-beta.9] — 2026-05-18

Delivers workspace-member entry via `--package` / `-p` flag (issue #53, PR #61).
PR #61 also closes a 26-item follow-up across four classes: resolver path
normalization (12 sites), workspace-root non-table hard rejection (8 sites),
multi-registry `[patch.<registry>]` carry-down, and non-table member-local
patch rejection.

### Added

- Compat-mode `--package <pkg>` / `-p <pkg>` flag for workspace-member entry (PR #61). When `--compat-root` points at a workspace root, `--package` resolves the upstream manifest to the named workspace member. The workspace's `[workspace.*]`, ALL `[patch.<registry>]` subtables (crates-io and alt registries), `[replace]`, and `[profile.*]` tables are carried down into the staged overlay so the member's `{ workspace = true }` references and patch resolution match baseline cargo's behavior. Closes #53. Also includes: 12-site resolver path normalization, workspace-root non-table `[patch.<registry>]` hard rejection at 8 sites, multi-registry carry-down for all `[patch.<registry>]` subtables, and non-table member-local patch rejection for all registries.

  See `docs/compatibility-plan.md` §3.2.3 ("Workspace-member entry via `--package`") and `docs/spec/lihaaf.md` §8.2 for the adopter-facing surface. v0.1.0 scope is virtual workspaces only (workspace root declares `[workspace]` without `[package]`); the package+workspace shape is presently not supported and is rejected with a directed REJECT diagnostic.

## [0.1.0-beta.8] — 2026-05-18

Closes #40 (serde-json `ambiguous specification`) and #47 (cxx
`links = "cxxbridge1"` collision) via PR #56. Delivers the Option H
4-rule self-patch policy and a staged package-root mirror.

### Fixed

- Compat-mode now applies an intent-aware self-patch policy to `[patch.crates-io.<overlay-package-name>]` in the staged overlay (Option H, 4 rules):
  - Rule 1 (INJECT): if your upstream Cargo.toml does not self-patch the package-under-test, lihaaf injects `[patch.crates-io.<overlay-package-name>] = { path = "<staged-overlay-dir>" }`. Resolves the previously-failing serde-json case (`ambiguous specification`) and the family-completeness equivalents on anyhow-shape pilots.
  - Rule 2 (REMAP): if your upstream self-patches the package-under-test to a path that resolves to the upstream root crate (cxx-style `path = "."`), lihaaf rewrites the entry to point at the staged overlay directory. Resolves the previously-failing cxx case (`links = "cxxbridge1"` collision).
  - Rule 3: non-target `[patch.crates-io.<X>]` entries are preserved untouched.
  - Rule 4 (REJECT): if your upstream self-patches the package-under-test to a non-root path (vendored fork) or to a git source, lihaaf rejects with a clear error. The escape hatch (`--compat-allow-patch-override`) is presently unavailable; if you hit this case, file an issue.

  See `docs/compatibility-plan.md` §3.2.3 for the adopter-facing rule table.

- Compat-mode now creates a staged package-root mirror in the overlay directory. After writing the overlay `Cargo.toml`, lihaaf creates symlinks (or copies on platforms where symlinks are unavailable) for each top-level entry in the upstream package directory into the staged overlay dir. This ensures that `build.rs` scripts which read package-root-relative files via `CARGO_MANIFEST_DIR` (cxx: `src/cxx.cc`, `include/cxx.h`) or via cwd probes (anyhow: `src/nightly.rs`; thiserror: `build/probe.rs`) find the correct files during the overlay build. Upstream entries excluded from the mirror: `target/`, `.git/`, `Cargo.toml` (overlay-generated), `Cargo.lock`. Without this fix, cxx builds fail with a hard I/O error; anyhow and thiserror builds silently use incorrect cfg flags (silent-false probe pattern).

  Issues #40 and #47.

## [0.1.0-beta.7] — 2026-05-18

Bundles the `allow_lints` feature (issue #43) plus a NUL-byte rejection fix
across argv-bound config string fields (PR #54).

### Added
- **`allow_lints` config key** (#43, mirrors trybuild #302): new optional
  `Vec<String>` key in `[package.metadata.lihaaf]` and per-suite tables.
  Each entry is forwarded as `-A <lint>` to per-fixture rustc invocations,
  letting adopters suppress noisy lints (e.g. `unused_imports`, `dead_code`
  from bare rustc invocation paths) without per-fixture `#![allow(...)]`
  annotations. Inherits from the default suite when omitted on a named
  suite, mirroring the `dev_deps` precedent.
- **Compat-mode default `allow_lints = ["unexpected_cfgs"]`** in synthetic
  metadata as forward-only insurance: `unexpected_cfgs` is `--check-cfg`-
  gated and lihaaf does not currently pass `--check-cfg`, so the default
  is a no-op under v0.1.0 today. It will start mattering on the day
  lihaaf or rustc enables check-cfg-driven diagnostics. Adopters who want
  the opposite (i.e. surfacing `unexpected_cfgs` once enabled) must drop
  out of compat mode and use the v0.1 TOML-driven path.

### Fixed
- **NUL-byte rejection in argv-bound config strings** (`src/config.rs`):
  four config fields that flow to subprocess argv tokens (`allow_lints`,
  `features`, `dylib_crate`, plus their test corpus) now reject interior
  NUL bytes at config-parse time, surfacing as `CONFIG_INVALID` with a
  directed diagnostic. Previously these fields had no NUL check, so a
  NUL would pass validation and the spawn failure would surface as
  `WORKER_CRASHED` / `SubprocessSpawn` — actionable but misrouted.
  New `validate_features` and `validate_dylib_crate` private functions
  enforce the same structural rule. The `allow_lints` validator gains
  a NUL check ahead of its existing whitespace / quote / backslash
  rejection.

## [0.1.0-beta.6] — 2026-05-17

Targeted GA-blocker fix for compat-mode workspace identity. v0.1.0-beta.5
correctly resolved the manifest-name + envelope-determinism bugs, but the
post-publish refresh run
([Actions run 26000403851](https://github.com/TarunvirBains/lihaaf/actions/runs/26000403851))
revealed a new bug class: the staged overlay at
`<upstream>/target/lihaaf-overlay/Cargo.toml` collided with upstream
workspace identity for workspace-style crates. Three conversion attempts
(cxx, serde-json, thiserror) failed with
`package <X> is a member of the wrong workspace`; only anyhow
(single-crate, no `[workspace]`) succeeded. Tracked as issue #36; fixed
by PR #37.

### Fixed
- **Workspace-identity collision in staged overlay** (`src/compat/overlay.rs`):
  the overlay-materialization pipeline now applies a 5-branch decision
  tree to the upstream manifest before writing the staged overlay:
  1. **Explicit member** (`[package].workspace = "<path>"`) → REJECT
     with `Error::Cli { clap_exit_code: 2, ... }` and a directed
     diagnostic naming the ancestor pointer and pointing the user at
     the workspace root.
  2. **Implicit ancestor member** (walk-up finds an ancestor
     `Cargo.toml` declaring `[workspace]`) → REJECT with a
     directed diagnostic naming the ancestor manifest path. This
     conservative check catches the silent-graph-divergence case where
     baseline cargo inherits ancestor `[patch.crates-io]` /
     `[replace]` / `resolver` / `[profile]` / `[workspace.dependencies]`
     state but the lihaaf overlay would terminate cargo's walk-up at
     `target/lihaaf-overlay/Cargo.toml` — producing differing dependency
     graphs and false pass/fail compat results.
  3. **Implicit member via inheritance refs** (no local `[workspace]`
     and at least one `{ workspace = true }` reference in
     `[package]` / `[dependencies]` / `[dev-dependencies]` /
     `[build-dependencies]` / `[target.<cfg>.<deps>]` / `[lints]`) →
     REJECT (would otherwise strand the inheritance reference at cargo
     parse time).
  4. **Workspace root** (manifest has its own `[workspace]` table) →
     clone, strip the membership keys (`members`, `exclude`,
     `default-members`), preserve all inheritance / configuration
     tables (`workspace.dependencies`, `workspace.package`,
     `workspace.lints`, `workspace.metadata`, `resolver`, and any
     unknown forward-compat sub-keys). The overlay declares no members,
     so the upstream's path-dep crates remain owned by the upstream
     workspace; the preserved tables keep every `{ workspace = true }`
     reference resolvable.
  5. **Standalone single-crate** (no workspace markers, no ancestor
     workspace) → inject an empty `[workspace] = {}` table to terminate
     cargo's walk-up at the staged overlay.
- **`detect_implicit_ancestor_workspace` helper** (`src/compat/overlay.rs`):
  walks parent directories from `parent_of(parent_of(upstream))` upward
  via lexical `Path::parent()` traversal (no `canonicalize` —
  intentional, see Known limitations). Returns `Some(ancestor_path)`
  on the first parseable `Cargo.toml` declaring `[workspace]`. Malformed
  ancestor manifests emit a non-fatal stderr warning and the walk
  continues; only hard I/O errors propagate.
- **`manifest_has_inheritance_reference` helper** (`src/compat/overlay.rs`):
  detects `{ workspace = true }` shapes across all 10+ inheritance
  families (package fields via the dotted-style + table-style, every
  dependency table including target-conditional and dev/build variants,
  the top-level `[lints]` form, and per-namespace
  `[lints.{rust,clippy,rustdoc}]`). Strictly checks
  `value.is_bool() == Some(true)` so false positives like
  `[package.metadata] workspace = "foo"` (string value) don't fire.

### Known limitations
- Issue #38 — ancestor `workspace.exclude` array not honored in
  implicit-ancestor detection. Conservative false-positive rejection
  on intentionally-excluded descendants; low likelihood.
- Issue #39 — ancestor-walk doesn't follow symlinks. If upstream is
  reached via a symlink and the ancestor `[workspace]` lives only on
  the real path side, the walk misses it and the silent-divergence
  failure mode survives. Low likelihood.
- Issue #40 — serde_json `specification serde_json is ambiguous`
  remains. A separate failure mode (resolution-time, not
  manifest-parse-time) not addressed by this release.
- Workspace-member case (lihaaf invoked from a sub-crate within a
  workspace, NOT from the workspace root) is explicitly rejected with
  a clean diagnostic. Ancestor-workspace inheritance flattening is
  out-of-scope for v0.1 (would require cross-manifest reads).
- Windows path portability is presently limited to the Linux and macOS paths.

### Tests
- `tests/compat/overlay_determinism.rs`: new
  `staged_overlay_overrides_upstream_workspace_inheritance` pins the
  workspace-root preservation contract (R2).
- `tests/compat/overlay_determinism.rs`: new
  `cargo_accepts_workspace_inheritance_reference_in_overlay`
  (LIHAAF_RUN_CARGO_BUILD_TESTS=1 gate) — constructs the failing shape
  (`[workspace.dependencies] foo = { path = "..." }`
  + `[dependencies] foo = { workspace = true }`) and asserts cargo
  rustc succeeds end-to-end.
- `tests/compat/overlay_determinism.rs`: new
  `cargo_accepts_workspace_style_overlay_for_dylib_build`
  (LIHAAF_RUN_CARGO_BUILD_TESTS=1 gate) — constructs a real
  workspace-style upstream and asserts cargo rustc succeeds.
- `tests/compat/overlay_determinism.rs`: new
  `staged_overlay_rejects_workspace_member_manifest` and
  `staged_overlay_rejects_implicit_workspace_member_manifest` and
  `staged_overlay_rejects_manifest_with_ancestor_workspace` —
  variant-match assertions (not loose `format!("{err:?}").contains()`)
  so a future refactor swapping the error variant trips a panic
  instead of a silent test pass.
- `src/compat/overlay.rs::tests`: 17 new unit tests across all 5
  branches plus the new helper functions
  (`manifest_has_inheritance_reference_detects_every_family` covers
  10 inheritance shapes; `override_workspace_*` tests pin preservation,
  injection, idempotency, all rejection paths).
- Test counts at beta.6: 268 lib tests (was 251), 29
  `overlay_determinism` integration tests (was 22), 15
  `report_determinism` tests, 4 cargo-build-gated `cargo_accepts_*`
  tests (was 2).

### Changed
- **5-branch decision tree** in `override_workspace_inheritance`
  replaces the v0.1.0-beta.5 absolutization-only path. The
  absolutization pass for `[workspace] members/exclude/default-members`
  (carried over from beta.5) still runs but its output is harmlessly
  clobbered by the override; the unit tests on the absolutize pass
  call it directly so they remain pinned.
- **`src/compat/overlay.rs` module-level docs**: expanded with the
  decision-tree rationale; explains why empty workspace was wrong,
  why preserving inheritance tables matters, why implicit-via-refs
  needs rejection, why ancestor-walk is required for correctness, and
  why the workspace-member case is intentionally out-of-scope for v0.1.

## [0.1.0-beta.5] — 2026-05-17

Targeted GA-blocker fix for the compat-mode manifest staging path. The
v0.1.0-beta.4 release shipped the compat driver with the overlay
materialized as `<upstream>/Cargo.lihaaf.toml` (a sibling of the
upstream `Cargo.toml`). Cargo validates `--manifest-path` filenames at
startup and rejects any path whose last component is not literally
`Cargo.toml` — every stage-2 pilot fork (cxx, serde-json, anyhow,
thiserror) failed with `lihaaf_session_failed` / detail "the
manifest-path must be a path to a Cargo.toml file" on every CI run
([Actions run 25994537438](https://github.com/TarunvirBains/lihaaf/actions/runs/25994537438)).

### Fixed
- **Overlay staging path** (`src/compat/overlay.rs`): the materialized
  overlay now writes to `<upstream>/target/lihaaf-overlay/Cargo.toml`
  so cargo accepts `--manifest-path` without error. The `target/`
  subtree is treated as implicitly ignored by the cleanup classifier
  (existing `<target_root>/target/` short-circuit), so no fork-side
  `.gitignore` change is required.
- **Path-bearing TOML keys absolutized in the staged overlay**: cargo
  resolves every path-bearing manifest key against the parent
  directory of the manifest being parsed. The staged overlay lives
  two dirs deeper than the upstream `Cargo.toml`, so without
  absolutization cargo would search the empty staged dir for
  `src/lib.rs`, `build.rs`, path-deps, and workspace members. The
  overlay now absolutizes `[lib] path`, `[[bin]] path`,
  `[[example]] path`, `[[test]] path`, `[[bench]] path`,
  `[dependencies.X] path`, `[dev-dependencies.X] path`,
  `[build-dependencies.X] path`, `[target.*.<deps>] path`,
  `[workspace] members`, `[workspace] exclude`,
  `[workspace] default-members`, `[workspace.dependencies.X] path`,
  `[package].workspace`, `[package] build`, and
  `[patch.<registry>.X] path` (the `git`/`branch`/`tag`/`rev` fields
  in `[patch]` pass through verbatim; only `path`-form overrides are
  rewritten — fixing the cxx pilot pattern `cxx = { path = "." }`),
  and `[replace."<source-id>"] path` (the older soft-deprecated
  replacement form; same absolutization semantics and same family of
  failure as `[patch]`).
  Auto-discovery for `[[bin]]` / `[[example]]` / `[[test]]` /
  `[[bench]]` is explicitly disabled (`autobins = false`, etc.) so a
  future cargo version that hardens the empty-discovery case does not
  break the overlay.
- **`compat_root` absolutized at CLI entry boundary**: the production
  shape `--compat-root .` (used in `compat/templates/pilot-stage2.yml`)
  now receives a single-point absolutization in `CompatArgs::from_cli`
  via `current_dir().join()` before reaching any downstream consumer.
  Previously a relative `compat_root` caused every downstream `join`
  (converted-fixtures dir, overlay staging path, manifest path) to
  produce relative strings that cargo resolved against the staged
  manifest dir instead of the crate root, yielding a double-`target/`
  nonexistent-path failure on every real pilot run.
- **`fixture_dirs` resolution under the new staging path**
  (`src/compat/mod.rs`): the synthetic `[package.metadata.lihaaf]`
  block previously wrote `fixture_dirs` as repo-relative strings
  (`./target/lihaaf-compat-converted/{compile_pass,compile_fail}`).
  lihaaf's `discovery::collect` resolves relative paths against the
  manifest's parent dir, which under the new staging is
  `<compat_root>/target/lihaaf-overlay/` — a double-`target/` lookup
  that does not exist. The driver now absolutizes both paths against
  `<compat_root>` directly so the inner session sees the real
  on-disk locations regardless of where the overlay manifest is
  staged.
- **`commands.lihaaf` envelope field no longer leaks absolute paths**
  (`src/compat/mod.rs` `render_inner_command`): the `--manifest-path`
  argument was previously serialized via `overlay_manifest.to_string_lossy()`,
  embedding the runner-specific absolute checkout path (e.g.
  `/home/runner/work/my-crate/my-crate/target/lihaaf-overlay/Cargo.toml`).
  This violated the §3.3 determinism rule: two CI runners at different
  checkout roots produced non-identical envelope bytes. Fix: strip the
  `compat_root` prefix via `Path::strip_prefix` before serialization,
  producing the canonical repo-relative form `target/lihaaf-overlay/Cargo.toml`
  on every runner.
- **`errors[].detail` envelope field no longer leaks absolute paths**
  (`src/compat/report.rs` `normalize_error_detail_paths`): infrastructure
  errors — in particular `DylibBuildFailed` — embed the cargo invocation
  in their `Display` output, which includes absolute `--manifest-path`
  and `--target-dir` values (cargo requires both to be absolute).
  Without normalization, a failure envelope from any stage-2 pilot run
  contained runner-specific paths (e.g.
  `/home/runner/work/lihaaf/lihaaf/target/lihaaf-build`) in
  `errors[0].detail`, violating §3.3 determinism. Fix: a new
  `normalize_error_detail_paths` step strips the `compat_root` prefix
  from every `errors[].detail` string at the envelope write boundary,
  mirroring the `commands.lihaaf` normalization pattern. Local terminal
  output is unaffected — the `Display` impl is unchanged.
- **`mismatch_examples[].fixture` envelope field no longer leaks an
  absolute fallback path** (`src/util.rs` `relative_to`): structured
  path relativization now returns an error when the input is outside
  the expected base, forcing compat callers to choose an explicit
  non-absolute diagnostic rendering (`outside-base/...`) instead of
  silently serializing a runner-specific absolute path.

### Known limitations
- Windows path portability in `errors[].detail` and `mismatch_examples[].fixture` normalization is presently limited to the Linux and macOS paths.

### Changed
- **`docs/compatibility-plan.md` §3.2.3** rewritten to describe the
  staged-target overlay shape, the path-absolutization sub-procedure,
  and the cleanup-classifier short-circuit that covers it. The
  "sibling vs rewrite-then-restore vs `[patch]`" rationale subsection
  now reads as "staged-target vs sibling vs rewrite-then-restore vs
  `[patch]`", with the sibling row added as the v0.1.0-beta.4
  approach this release superseded.
- **`.gitignore`** no longer carries a dedicated `/Cargo.lihaaf.toml`
  entry — the staged overlay lives under `target/`, which the
  existing `/target` rule already covers.

### Tests
- `tests/compat/overlay_determinism.rs`: new
  `cargo_accepts_staged_overlay_for_dylib_build` test (gated behind
  `LIHAAF_RUN_CARGO_BUILD_TESTS=1`) invokes `cargo rustc` against the
  staged overlay with a synthetic `<upstream>/Cargo.toml` +
  `<upstream>/src/lib.rs` and asserts exit 0 — codifies the manual
  reproduction of that failure (PR #34).
- `tests/compat/overlay_determinism.rs`:
  `staged_overlay_carries_absolute_lib_path` and
  `staged_overlay_absolutizes_path_dependencies` pin the
  path-absolutization contract at the byte level so every CI lane
  (without the cargo-build env-var gate) bites a regression that
  drops or downgrades the rewrite.
- `tests/compat/overlay_determinism.rs`:
  `absolutizes_patch_path_entries` pins that
  `[patch.crates-io.X].path` entries are absolutized; regression for
  the cxx pilot `cxx = { path = "." }` / `cxx-build = { path =
  "gen/build" }` pattern.
- `tests/compat/overlay_determinism.rs`:
  `staged_overlay_absolutizes_workspace_key_classes` pins
  `[package].workspace`, `[workspace].default-members`, and
  `[workspace.dependencies.X].path` absolutization.
- `tests/compat/overlay_determinism.rs`:
  `cargo_accepts_rich_overlay_for_dylib_build` (gated
  behind `LIHAAF_RUN_CARGO_BUILD_TESTS=1`) exercises path-dep +
  `[patch.crates-io]` path entry in a single `cargo rustc` run — the
  richer production-failure shape that the
  minimal existing test would not have caught.
- `tests/compat/overlay_corpus/with_patch_section.{input,expected}.toml`
  updated to include a path-form patch entry (`demo-patched = { path =
  "." }`) alongside the existing `git`/`branch` entry, so the
  cross-binary determinism corpus bites any regression to `[patch.*.X]
  path` absolutization.
- `src/compat/overlay.rs` unit tests cover the explicit / implicit
  `[lib] path` injection, the `[target.*.dependencies.X] path`
  rewrite, the `[workspace] members` / `[workspace] exclude` rewrite,
  the `[package] build` injection rule (only when
  `<upstream>/build.rs` exists), the `autoX = false` disabling for
  non-lib targets, and the `[[bin]]` / `[[example]]` / `[[test]]` /
  `[[bench]]` `path =` rewrite; unit tests cover the three workspace key
  classes (`absolutizes_package_workspace_pointer`,
  `absolutizes_workspace_default_members`,
  `absolutizes_workspace_dependencies_path`), `[patch]` path entries
  (`absolutizes_patch_registry_path`,
  `absolutize_leaves_absolute_patch_path_unchanged`, which expect
  `Path::join` semantics, so `..` and `.` are preserved), `[replace]`
  (`absolutizes_replace_path`), and §3.3 envelope determinism
  (`render_inner_command_manifest_path_is_repo_relative`).
- `src/compat/cli.rs`: `from_cli_absolutizes_relative_compat_root`
  exercises `CompatArgs::from_cli` end-to-end with
  a relative `--compat-root` basename and asserts the resulting
  `compat_root` is absolute. Previously the test suite only checked
  absolutization implicitly via the overlay layer; this test bites a
  future regression that removes the `absolutize_required_path` call
  from `from_cli`.
- `tests/compat/overlay_determinism.rs`:
  `replace_paths_are_absolutized` pins that
  `[replace."<source-id>"].path` entries are absolutized in the
  overlay.
- `tests/compat/overlay_corpus/with_replace_section.{input,expected}.toml`
  added to the cross-binary determinism corpus so any regression to
  `[replace]` path absolutization is caught by the corpus test.

## [0.1.0-beta.4] — 2026-05-16

Headline addition: **compat mode** — a fork-driven workflow letting
adopters compare their trybuild baseline against lihaaf's per-fixture
verdicts via a deterministic §3.3 JSON envelope. Adopters opt in with
`cargo lihaaf --compat --compat-root <DIR> --compat-report <PATH>`. The
companion `compat/baseline.toml` ceiling table + `lihaaf-compat-gate.yml`
workflow ship empty / dry-run for beta-4 — pilot crates enroll
post-cut by PR-ing rows to `baseline.toml`. Closes #8 #9 #10 #11 #12.

The `[package.metadata.lihaaf]` schema, §3.3 envelope shape, exit codes,
and snapshot byte format are unchanged from v0.1.0-beta.3 — compat
mode is a NEW surface, not a modification of existing ones.

### Added
- **Compat-mode driver** (`src/compat/`): 10-step pipeline reading
  upstream `Cargo.toml`, materializing a sibling overlay (`Cargo.lihaaf.toml`)
  with synthetic `[package.metadata.lihaaf]`, running an argv-only
  baseline `cargo test`, discovering trybuild fixtures via syn AST walk,
  converting fixtures to `<compat_root>/target/lihaaf-compat-converted/{compile_pass,compile_fail}/`,
  invoking `lihaaf::run` in-process for the inner session, capturing
  the active toolchain via `rustup show active-toolchain`, and writing
  the §3.3 envelope atomically.
- **§5 pilot gate primitives** (`src/compat/gate.rs`): `Ceiling`,
  `GateOutcome::{Allow, NotEnrolled, Block}`, `parse_baseline`,
  `load_baseline`, `check_gate`. Gate enforces 5 rules from
  `docs/compatibility-plan.md:239-244`: errors empty, mismatch_count
  ≤ N_<crate>, both baseline+lihaaf exit codes equal expected,
  per-side totals match (with `excluded_fixtures` accounting).
- **§5 baseline schema**: `compat/baseline.toml` (top-level table per
  crate with `n_max: u32` + optional `expected_exit_code: Option<i32>`).
  Ships empty for v0.1.0-beta.4.
- **`compat/KNOWN_DIFFS.md`**: documents tracked divergences and v0.2
  resolution paths (wrapper-vs-per-fixture totals; Windows read-only
  cleanup; baseline.toml schema versioning).
- **CI workflow `lihaaf-compat-gate.yml`** (dry-run for beta-4): runs
  on `pull_request_target` against `compat/**` changes; BASE-ref-only
  checkout via `${{ github.event.pull_request.base.sha }}`;
  `permissions: contents: read`; embedded Python `tomllib` validator
  asserts `baseline.toml` schema. No untrusted code execution in
  elevated context.
- **Doc-hidden re-exports** (`src/lib.rs`): `CompatEnvelope` + 9 nested
  types + `compat_check_gate` / `compat_parse_baseline` /
  `compat_load_baseline` / `CompatGateCeiling` / `CompatGateOutcome`
  for the in-tree `gate_smoke` integration test and future out-of-tree
  CI runners.
- **`compat::cli::CompatArgs`** + 7 compat-mode CLI flags
  (`--compat`, `--compat-root`, `--compat-report`, `--compat-manifest`,
  `--compat-commit`, `--compat-filter`, `--compat-trybuild-macro`,
  `--compat-cargo-test-argv`). `Cli::validate_mode_consistency` blocks
  cross-mode mistakes at parse time.
- **Race-free path removal** (`src/util.rs::remove_path_race_free`):
  shared `remove_file` → `remove_dir` → `remove_dir_all` cascade with
  `#[cfg(windows)]` arms for ACCESS_DENIED dispatch. Used by
  `compat::cleanup`, `dylib::copy_dylib`, `dylib::symlink_dylib`,
  `session` `--no-cache` cleanup.

### Changed
- **Normalizer** (`src/normalize.rs`): added `compat_short_cargo: bool`
  flag and `$CARGO/<crate>-<ver>/...` short-form rewrite (§3.2.2 spec).
  Plumbed through `pub(crate) Cli::inner_compat_normalize` (`#[arg(skip)]`)
  + `NormalizationContext::with_compat_short_cargo` builder; compat
  driver flips the flag for inner-session normalization.
- **`session.rs` `--no-cache`**: replaced two `if .exists() { let _ = ... }`
  stat-then-act blocks with `util::remove_path_race_free` calls;
  errors now propagate instead of being silently swallowed.
- **`dylib.rs::copy_dylib` / `symlink_dylib`**: stat-then-act removal
  pattern replaced with `util::remove_path_race_free`.

### Fixed
- TOCTOU race in `compat::cleanup::remove_path_best_effort` (the
  stat-then-branch pattern that could follow a freshly-planted symlink
  out of the intended target tree).
- Linux EACCES misclassified as Windows ACCESS_DENIED in the cleanup
  cascade — `PermissionDenied` arm now `#[cfg(windows)]`-only.
- Windows read-only non-empty directory regression in cleanup step 2
  (RemoveDirectoryW returns `PermissionDenied`; now falls through to
  step 3).
- `compat::run` no longer pushes `baseline_unknown` into
  `envelope.errors[]`; the §5 gate's errors-empty rule consequently
  doesn't fire on the libtest wrapper line that every trybuild adopter
  produces.
- `rustup show active-toolchain` failure no longer short-circuits the
  envelope write; failures flow into `envelope.errors[]` as
  `toolchain_capture_failed` and the envelope is still emitted.
- `compat::run` calls `rustup` with `current_dir(&compat_root)` so the
  pilot fork's `rust-toolchain.toml` resolves correctly.
- `fixture_convert::convert_fixtures` removes the prior converted tree
  before recreating, eliminating stale `.stderr` snapshots that could
  corrupt re-run verdicts.
- TOCTOU in `fixture_convert.rs` stderr snapshot copy: replaced
  `src_stderr.exists()` pre-check with `match remove_file → ErrorKind::NotFound`.
- §5 gate now honors `expected_exit_code: Option<i32>` per crate row —
  pilots with documented non-zero baseline exits can pass the gate.
- `fixture_dirs` in the synthetic metadata block now points at the
  `compile_pass/` and `compile_fail/` child directories (lihaaf's
  discovery is non-recursive) and emits repo-relative forward-slash
  strings (byte-deterministic across Linux/macOS/Windows). Previous
  code pointed at the parent and used `to_string_lossy()` (platform-
  dependent backslashes on Windows).


## [0.1.0-beta.3] — 2026-05-14

Simplification pass over three spots the v0.1.0-beta.2 changes left more
complex than needed. No adopter-visible
behavior change — diagnostic text, public API surface, exit codes,
snapshot byte format, and `[package.metadata.lihaaf]` schema are
unchanged from v0.1.0-beta.2.

### Changed
- **Test consolidation (config):** Sixteen invalid-TOML tests in
  `src/config.rs::tests` now share an
  `assert_parse_rejects_with(toml, &[expected_substrings])` helper.
- **Test consolidation (normalize):** Eleven text-handling tests in
  `src/normalize.rs::tests` now share an
  `assert_normalizes(input, expected)` helper that uses the standard
  `/p` workspace + `/r` sysroot + `/p/x` fixture-directory triplet.
  Path-rewriting tests with custom context and long-type-note tests
  with multi-`contains` assertions retain their original setup.
- **Test consolidation (session):** All four `derive_crate_root_*`
  tests in `src/session.rs::tests` now share an
  `assert_derive_crate_root_equals(input, expected)` helper that
  also asserts the issue-14 empty-path invariant. Previously only
  two of the four tests carried the explicit guard; the helper
  uniformizes the family.


## [0.1.0-beta.2] — 2026-05-13

Retro simplification pass against the v0.1.0-beta.1 surface. No
behavior change visible to adopters. Internal cleanup only — diagnostic
text, public API surface, exit codes, snapshot byte format, and
`[package.metadata.lihaaf]` schema are unchanged from v0.1.0-beta.1.

### Changed
- **Test consolidation:** Four freshness drift tests (`release_line`,
  `host`, `commit_hash`, `sysroot`) now share an
  `assert_only_field_drifts(field, mutate)` helper that anchors to
  live `rustc` and asserts both the named field appears in the
  changed-fields diagnostic prefix AND the other three do not. The
  `release_line` test previously used a placeholder toolchain and
  skipped the absence-assertion; the new shape strengthens its
  regression bite.
- **Test consolidation:** Four `toolchain::matches` comparator tests
  (`release_line`, `host`, `commit_hash`, `sysroot`) now share an
  `assert_field_mutation_differs(mutate)` helper, mirroring the
  freshness helper above so the same parameterization pattern applies
  to both layers of the four-field comparator.
- **Platform-duplicate test removed:** Windows-only
  `synchronous_release_on_windows_drop` deleted from `lock.rs`. The
  cross-platform `drop_releases_lock_for_same_process_reacquire`
  already bites the same regression on Windows CI; the survivor's
  rustdoc now explicitly documents the Windows-specific behavior.
- **Corpus macro dedup:** The `corpus_error` and
  `corpus_error_with_n_lines` procedural macros in the integration
  corpus now share an `emit_compile_error(body)` helper for the
  shared 4-token `compile_error!(<body>);` emission sequence.
- **Corpus loop clarity:** `corpus_oom_allocate` now uses
  `buf.chunks_mut(4096)` instead of a manual stride index for
  page-touching. LLVM-equivalent codegen; reads as the documented
  intent.

## [0.1.0-beta.1] — 2026-05-13

First public beta. Adopters who pinned `0.1.0-alpha.4` should upgrade
straight to `0.1.0-beta.1`. The Rust library surface has narrowed (see
`### Changed`); adopters who imported internal module paths
(`lihaaf::dylib::*`, `lihaaf::worker::*`, etc.) must switch to the new
crate-root re-exports or to subprocess-spawning `cargo lihaaf`. The
CLI surface, exit codes, verdict catalog, snapshot byte format, and
`[package.metadata.lihaaf]` schema are unchanged from `0.1.0-alpha.4`.

### Added
- Local pre-commit guard (`scripts/scan-secrets.sh`) that scans staged diffs
  for credential-like patterns: database URLs with embedded credentials,
  environment-variable assignments with secret-shaped keys, private key
  blocks, and AWS access keys. Lines containing `<placeholder>` syntax are
  treated as documentation examples and skipped. Install per-clone via
  `scripts/install-pre-commit-hook.sh`; bypass for legitimate false positives
  with `git commit --no-verify`. `scripts/run-scan-tests.sh` exercises the
  scanner against 4 positive and 2 negative fixture files and is wired into
  CI as a step. `SECURITY.md` documents the pattern set, placeholder
  convention, bypass mechanism, and reporting contact.
- macOS and Windows RSS sampling for `MEMORY_EXHAUSTED` attribution
  (KR-5, issue #6). `sample_rss_kib` now uses
  `libc::proc_pidinfo(PROC_PIDTASKINFO)` on macOS and
  `OpenProcess` + `GetProcessMemoryInfo` on Windows, matching the
  existing Linux `/proc/<pid>/statm` semantics. The §5.4
  dynamic-parallelism cap reduction now fires on all three platforms
  after every harness-attributed `MEMORY_EXHAUSTED` kill; on other
  Unixes the OS OOMkiller backstops as before. Two additional Windows
  features (`Win32_System_Threading`, `Win32_System_ProcessStatus`)
  are added to the existing `windows-sys 0.59` dependency.
- Multi-suite configuration. Adopters can declare additional named
  feature-subset suites with `[[package.metadata.lihaaf.suite]]` array
  entries (each with `name`, `features`, `fixture_dirs`, and optional
  `extern_crates` / `dev_deps` / `edition` / `compile_fail_marker` /
  `fixture_timeout_secs` / `per_fixture_memory_mb` overrides), and
  each suite triggers an independent dylib build with that suite's
  feature set propagated to per-fixture rustc invocations. Per-suite
  manifests live at `target/lihaaf/manifest-<name>.json` and per-suite
  cargo target dirs live at `target/lihaaf-build-<name>/`. The default
  suite (built from the top-level `[package.metadata.lihaaf]` table)
  retains the legacy `target/lihaaf/manifest.json` and
  `target/lihaaf-build/` paths so adopters who never add a named suite
  see no cache-key change. New CLI flag `--suite NAME` (repeatable)
  limits the run to the named subset; without `--suite`, every defined
  suite runs in declared metadata order. Fixture directories must be
  disjoint across suites — validated at config parse time so two
  suites cannot collide on snapshot files. The new
  `Manifest::suite_name` field carries the suite identity for
  out-of-band tooling; manifests written by lihaaf <0.1.0-alpha.3
  default the field to `"default"` on read so legacy on-disk state
  keeps deserializing.
- Self-test corpus addition: a new `tests/lihaaf/compile_pass_suite_demo/`
  fixture and `[[package.metadata.lihaaf.suite]] name = "suite_demo"`
  entry in lihaaf's own Cargo.toml. The fixture references
  `lihaaf::SUITE_DEMO_MARKER` (a const exposed only when lihaaf is
  built with `--features suite_demo`); CI runs lihaaf against itself
  and any regression that drops feature propagation between the dylib
  build and the per-fixture rustc fails to link, biting the
  multi-suite invariant without needing a downstream adopter.

### Changed
- New CI gate: `tests/integration_corpus/`, a real-adopter-shaped
  integration corpus that exercises each lihaaf verdict class
  (`OK`, `SNAPSHOT_DIFF` with `LARGE_SNAPSHOT` warning,
  `SNAPSHOT_MISSING`, `TIMEOUT`, `MEMORY_EXHAUSTED`) end-to-end against
  a real proc-macro crate. The corpus uses a
  two-crate `serde + serde_derive` layout — a regular library
  (`integration_corpus`, which lihaaf builds as the `dylib_crate`)
  plus a sibling proc-macro crate (`integration_corpus_macros`,
  resolved out of the dylib's deps dir as an extra `--extern`). The
  proc-macro crate cannot itself be `dylib_crate` because cargo
  rejects `[lib] proc-macro = true` with `--crate-type=dylib`. The
  corpus is `publish = false` and is excluded from lihaaf's own
  package via the new root `[package].exclude` entry. CI runs the
  corpus after the existing self-test step and asserts each verdict
  label fires via four `grep -q` gates against the captured lihaaf
  output — any regression that renames or drops one of those labels
  (or the `LARGE_SNAPSHOT` warning) flips CI red here even if the
  rest of lihaaf still builds clean.
- Narrowed the public Rust library surface to a documented CLI-shape.
  The following modules — previously `pub mod` — are now `pub(crate)`:
  `diff`, `discovery`, `dylib`, `error`, `freshness`, `manifest`,
  `normalize`, `session`, `snapshot`, `toolchain`, `util`, `worker`.
  The `cli`, `config`, `exit`, and `verdict` modules remain `pub` (they
  define the v0.1 stable schema/catalog/argument-parsing contracts).
  Adopters who want a Rust-callable surface should use the new
  crate-root re-exports: `Cli`, `Config`, `Verdict`, `ExitCode`,
  `Error`, `Outcome`, `run`, `Report`. `Outcome` is part of the v0.1
  stable Rust surface because `Error::Session(Outcome)` is a public
  variant of the re-exported `Error` enum; Rust's E0446 rule (private
  type in public interface) makes `Outcome`'s public visibility
  load-bearing, so the re-export ratifies the de-facto contract.
  Pre-1.0 alpha precedent: v0.1.0-alpha.4 is the only published
  version and the CHANGELOG header already states the library API is
  non-stable across v0.1.x; adopters who imported internal module
  paths (`lihaaf::dylib::*`, `lihaaf::worker::*`, etc.) should switch
  to subprocess-spawning `cargo lihaaf` or to the crate-root
  re-exports above. Issue #3.
- The session reporter prints `lihaaf: === suite "<name>" ===` headers
  and per-suite aggregate lines (`lihaaf: suite "<name>": …`) when
  more than one suite runs in a session. Single-suite runs (adopters
  who never add a `[[suite]]` entry) keep their legacy output
  byte-identical: no header, no per-suite line, just the existing
  `lihaaf: <n> ok, …` final aggregate.
- `Err(Error::Session(outcome))` paths in `cargo-lihaaf` now print the
  outcome's diagnostic message to stderr before the exit-code mapping.
  Pre-v0.1.0-alpha.3 the binary exited with the right code but
  silently dropped the diagnostic body — adopters had to consult the
  exit-code table to interpret a session-level failure. The fix is
  behavior-only; the message bodies are unchanged from the existing
  `Display` impl on `Outcome`.
- `WorkerContext::new` signature changed: it now takes
  `dylib_crate: &str` and `suite: &Suite` in place of `&Config`.
  Library API (pre-1.0) — adopters who subprocess-spawn `cargo
  lihaaf` are unaffected. Adopters wiring lihaaf as a library
  (currently lihaaf's own bin and tests) update their call sites; the
  per-suite identity is what the worker now closes over.

### Fixed
- Concurrent `cargo lihaaf` invocations sharing a
  `CARGO_TARGET_DIR` are now serialized via a session-wide advisory
  file lock at `target/lihaaf/.session.lock`. Previously, two
  sessions could collide on `target/lihaaf/manifest-<suite>.json`,
  `target/lihaaf-build-<suite>/`, or the managed-dylib copy —
  most loudly when one side passed `--no-cache` and unconditionally
  deleted the other's mid-read state — and the race surfaced as
  intermittent `DylibBuildFailed`, `DylibNotFound`, spurious
  `FreshnessDrift` on `managed_dylib_path` / `dylib_sha256`, or
  `MalformedDiagnostic` on a partially-deleted snapshot. The lock
  is acquired after the `--list` short-circuit (so `--list` does
  not block) and before the `--no-cache` deletion sweep, and held
  for the remainder of the session. On contention, lihaaf emits
  `lihaaf: waiting for another lihaaf session to release <path>
  ...` to stderr BEFORE blocking, and (if the wait exceeded 50 ms)
  follows up with `lihaaf: acquired session lock after N ms` after
  the lock is granted; single-session runs hit the fast path and
  emit neither line. Cross-platform via `libc::flock(LOCK_EX)` on
  Unix (in an `EINTR` retry loop) and `LockFileEx` on Windows
  (with an explicit `UnlockFileEx` in `Drop` so a fast back-to-back
  same-process re-acquire does not race the OS's deferred
  `CloseHandle` release). Crash recovery is automatic: a process
  that dies holding the lock releases it via OS handle cleanup,
  no stale-lockfile removal needed. New Windows dependency
  `windows-sys 0.59` under `cfg(windows)` only; Unix uses the
  existing `libc` dep. Issue #1.
- Toolchain drift comparator now widens its key to
  `(release_line, host, commit_hash, sysroot)`. The previous
  comparator compared only `release_line`, so two materially different
  toolchains — e.g. rustup stable rustc 1.95.0 vs. a custom local
  build with the same release line, or the same release line on a
  different host triple — compared equal and bypassed the
  toolchain-drift hard-fail. The widening only catches MORE drift, never less,
  so existing pass cases stay passing. Known caveat: when `rustc` is
  a custom local build, `commit-hash:` is absent and `commit_hash`
  is the empty string; two such builds with the same other fields
  still compare equal on that field. Users running custom rustc
  builds operate outside the stable-channel safety net by design;
  the `sysroot` comparison usually catches this in practice. Issue
  #4.
- Session temp directory creation now creates the workspace target
  parent directory first. Clean CI checkouts that run lihaaf before any
  other crate-local Cargo command no longer fail with
  `No such file or directory` while creating
  `<crate>/target/lihaaf-session-*`.
- Per-fixture `rustc` invocations now set `CARGO_MANIFEST_DIR` to the
  consumer crate root (the directory containing the consumer's
  `Cargo.toml`). Cargo sets this automatically on `cargo build` /
  `cargo test`, but lihaaf's per-fixture rustc spawns bypass cargo,
  so it had to be supplied explicitly. Without it, any proc macro
  that calls `proc_macro_crate::crate_name("...")` (the dominant
  pattern for renamed-dependency resolution — used by `serde`,
  `inventory`, and most modern derive macros) failed at
  macro-expansion time with `` `CARGO_MANIFEST_DIR` env variable not
  set ``, blocking the compile-fail / compile-pass assertion before
  it could run. Issue #14.
- Relative `--manifest-path` values (notably the bare
  `--manifest-path Cargo.toml`) are now absolutized at session
  startup before the crate-root derivation runs. Previously,
  `Path::parent` of a single-component relative path returned
  `Some("")` instead of `None`, so the
  `.unwrap_or_else(|| ".".into())` fallback was bypassed and
  `CARGO_MANIFEST_DIR=""` could propagate to the per-fixture rustc —
  a path shape Cargo itself never emits. The fix matches Cargo's
  shape exactly (absolute, no symlink resolution). Issue #14 follow-up.

## [0.1.0-alpha.1] — 2026-05-11

First public release on crates.io. Pre-1.0 alpha — the CLI surface
(flag names, exit codes, verdict catalog, `manifest.json` schema, and
`[package.metadata.lihaaf]` schema) is the stable v0.1 contract; the
library API is non-stable and may shift across v0.1.x. Adopters
should subprocess-spawn `cargo lihaaf` rather than depend on
`lihaaf::*` paths from Rust.

### Added
- Initial v0.1 implementation per `docs/spec/lihaaf.md`:
  cargo subcommand `cargo-lihaaf`, session-startup dylib build via
  `cargo rustc --crate-type=dylib --message-format=json-render-diagnostics`,
  per-fixture rustc dispatch with `--extern` linking, hand-rolled
  Myers diff (no regex), stdlib-only stderr normalizer, RAM-aware
  worker pool with OOM containment (Linux: `/proc/<pid>/statm`
  sampling), snapshot bless mode, `[package.metadata.lihaaf]` config
  parsing, fixture discovery with `compile_fail_marker` directory
  classification, full rustdoc on every public item.
- The full v0.1 specification at `docs/spec/lihaaf.md`. The
  underlying mechanism (inventory propagation across the dylib
  boundary) was validated end-to-end before any v0.1 code was written;
  the spec's §13 states the prerequisites the design relies on.
- Self-test corpus under `tests/lihaaf/{compile_pass,compile_fail}/`
  with `[package.metadata.lihaaf]` self-references; CI runs
  `cargo lihaaf` against this corpus end-to-end on every push.
- New `freshness` module: per-dispatch re-check of the four spec
  §4.5 invariants (managed-dylib existence / mtime / SHA-256 /
  rustc release line). Drift surfaces as
  `Outcome::FreshnessDrift { invariant, detail }` mapped to exit
  code 67 (same class as `TOOLCHAIN_DRIFT`).
- New `ParallelismGate` permit pool driving the spec §5.4 dynamic
  parallelism reduction. Every harness-attributed OOM kill drops
  the cap by 1 (floor: 1) for all subsequent dispatches across
  every worker.
- New `FixtureWarning::LargeSnapshot { expected_lines, actual_lines }`
  variant + `lihaaf: LARGE_SNAPSHOT <path> (<expected>/<actual> lines)`
  reporter line for spec §7.2 complexity-ceiling soft-warning case.
- `--no-cache` (spec §8.2) is now wired: removes
  `target/lihaaf/manifest.json` and `target/lihaaf-build/` before
  stage 3 to fully bypass any prior cache + cargo's incremental.
- §3.3 aggregate counts line emitted alongside the wall-clock line:
  `lihaaf: <n> ok, <n> failed, <n> timeout, <n> memory_exhausted`.

### Changed
- Stderr UTF-8 validation is now strict per spec §7.2: invalid bytes
  surface as `MALFORMED_DIAGNOSTIC` with the precise byte offset
  (`Utf8Error::valid_up_to()`) instead of being silently substituted
  via `from_utf8_lossy`. Snapshot files validated the same way; the
  zero-offset placeholder in the snapshot path is replaced with the
  real offset.
- Normalizer no longer drops `error: aborting due to N previous
  error[s]` or `For more information about this error, try \`rustc
  --explain ...\``. Spec §6.3 preserves diagnostic text byte-for-
  byte; the prior trybuild-mimicking drops violated the §6.2 / §6.3
  enumeration. Existing adopters need to re-bless once.
- `-j 0` is now a clap parse error per spec §5.2 ("explicit is
  better"). The previous silent coercion to `-j 1` is gone along
  with the defensive `compute_parallelism` `.max(1)`.
- Session-temp parent directory is now preserved on
  `CLEANUP_RESIDUE` (spec §5.3 / §10.2), not just on
  `--keep-output`. The path emits on stderr at session end so
  adopters can find the residue.
- `toml` crate bumped 0.8 → 1.x.
- Unix `kill(2)` and `sysconf(_SC_PAGESIZE)` route through the
  `libc` crate instead of hand-rolled `extern "C"` blocks.
- Spec §4.5 amended to acknowledge the v0.1 hard-fail policy on
  freshness divergence; in-session rebuild is presently not supported.
  The four §4.5 invariants now share §4.6's hard-fail behavior
  (exit code 67) explicitly. This brings the spec text in line with
  shipping behavior.
